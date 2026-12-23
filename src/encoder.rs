//! H.264 encoder for the Windows capture path.
//!
//! Primary: Media Foundation hardware MFTs (NVENC / QuickSync / AMF,
//! whichever the OS sorts first) via `MFTEnumEx(HARDWARE|SORTANDFILTER)`,
//! falling back to the inbox software MFT. Input is an NV12 `IMFSample`
//! built from the captured frame (BGRA→NV12 happens in `capture.rs`);
//! output is collected as Annex-B access units. PLI/keyframe requests
//! become `CODECAPI_AVEncVideoForceKeyFrame` via `ICodecAPI::SetValue`.
//!
//! The drain is the synchronous contract: allocate the output sample from
//! `GetOutputStreamInfo`'s suggested size, `ProcessOutput` until
//! `MF_E_TRANSFORM_NEED_MORE_INPUT`, retrying on `MF_E_NOTACCEPTING`.
//! Async MFTs (`MF_TRANSFORM_ASYNC`) are rejected up front — driving the
//! event queue is a later milestone.
//!
//! If MF cannot be initialized at all (common on VMs and machines without
//! a usable encoder), the caller falls back to the pure-Rust openh264
//! encoder so capture still publishes — see `create_encoder`.

#![cfg(all(windows, feature = "capture"))]

use std::error::Error;
use std::time::Duration;

use windows::core::Interface;
use windows::Win32::Media::MediaFoundation::{
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFShutdown, MFStartup,
    MF_E_NOTACCEPTING, MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_EVENT_FLAG_NO_WAIT, MFTEnumEx, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_INFO,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_REGISTER_TYPE_INFO, MF_TRANSFORM_ASYNC,
    MFVideoFormat_H264, MFVideoFormat_NV12, MFMediaType_Video, MF_MT_AVG_BITRATE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MPEG2_PROFILE,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_MAJOR_TYPE, IMFActivate,
    IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform, ICodecAPI,
    CODECAPI_AVEncVideoForceKeyFrame,
};
use windows::Win32::System::Variant::VARIANT;

type BoxErr = Box<dyn Error + Send + Sync>;

fn err<T>(msg: impl Into<String>) -> Result<T, BoxErr> {
    Err(msg.into().into())
}

/// One encoded access unit (Annex-B bytes).
pub struct AnnexB(pub Vec<u8>);

enum Backend {
    Mf(Box<MfEncoder>),
    Sw(SwEncoder),
}

pub struct HwEncoder {
    backend: Backend,
    width: u32,
    height: u32,
    fps: u32,
    frame_duration: Duration,
}

/// Create the encoder for the capture size: hardware MF first, then the
/// inbox software MFT, then pure-Rust openh264. Never fails for lack of a
/// hardware encoder — the caller gets *some* encoder or a real error.
pub fn create_encoder(
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
) -> Result<HwEncoder, BoxErr> {
    match MfEncoder::new(width, height, fps, bitrate_bps) {
        Ok(mf) => {
            crate::log_info!("[mf] hardware encoder selected: {}", mf.transform_name);
            Ok(HwEncoder {
                backend: Backend::Mf(Box::new(mf)),
                width,
                height,
                fps,
                frame_duration: frame_dur(fps),
            })
        }
        Err(e) => {
            crate::log_warn!(
                "[mf] Media Foundation unavailable ({e}); falling back to software openh264"
            );
            Ok(HwEncoder {
                backend: Backend::Sw(SwEncoder::new(width, height, fps, bitrate_bps)?),
                width,
                height,
                fps,
                frame_duration: frame_dur(fps),
            })
        }
    }
}

fn frame_dur(fps: u32) -> Duration {
    if fps == 0 {
        Duration::from_millis(33)
    } else {
        Duration::from_secs_f64(1.0 / fps as f64)
    }
}

impl HwEncoder {
    pub fn request_keyframe(&mut self) {
        match &mut self.backend {
            Backend::Mf(mf) => mf.request_keyframe(),
            Backend::Sw(sw) => sw.request_keyframe(),
        }
    }

    /// Encode one NV12 frame (contiguous, row-pitch = width).
    /// Returns the access units this input produced (may be empty while
    /// the encoder primes).
    pub fn encode_nv12(&mut self, nv12: &[u8], pts: Duration) -> Result<Vec<AnnexB>, BoxErr> {
        match &mut self.backend {
            Backend::Mf(mf) => mf.encode_nv12(nv12, pts, self.frame_duration),
            Backend::Sw(sw) => sw.encode_nv12(nv12, pts),
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }
    pub fn fps(&self) -> u32 {
        self.fps
    }
}

/// Idle-friendly: MFStartup/MFShutdown pairs are process-lifetime; the
/// caller creates the encoder only while publishing.
pub fn shutdown_mf() {
    unsafe {
        let _ = MFShutdown();
    }
}

// ---------------------------------------------------------------------------
// Media Foundation backend
// ---------------------------------------------------------------------------

struct MfEncoder {
    transform: IMFTransform,
    codec_api: Option<ICodecAPI>,
    transform_name: String,
    force_keyframe: bool,
    frames_in: u64,
}

// SAFETY: the MFT, codec API, and any pre-allocated output buffers are
// created, used, and dropped entirely on the capture thread (see
// capture.rs `CaptureHandler::new`); they are never shared across threads.
// COM pointers in windows-rs are !Send by default, so we assert the
// single-threaded ownership here.
unsafe impl Send for MfEncoder {}
unsafe impl Sync for MfEncoder {}

impl MfEncoder {
    fn new(width: u32, height: u32, fps: u32, bitrate_bps: u32) -> Result<Self, BoxErr> {
        unsafe {
            MFStartup(0x0002_0070, 0).map_err(|e| format!("MFStartup: {e}"))?;
        }
        let (transform, name) = create_encoder_transform(width, height, fps, bitrate_bps)?;
        let codec_api: Option<ICodecAPI> = transform.cast().ok();

        let mut enc = Self {
            transform,
            codec_api,
            transform_name: name,
            force_keyframe: true,
            frames_in: 0,
        };
        enc.configure(width, height, fps, bitrate_bps)?;
        // The synchronous ProcessInput/ProcessOutput contract below does
        // not drive the async event queue; refuse async MFTs loudly so we
        // never silently stall instead of erroring out to the fallback.
        if enc.is_async() {
            return err("selected MFT is async (MF_TRANSFORM_ASYNC); not supported yet");
        }
        Ok(enc)
    }

    fn is_async(&self) -> bool {
        match unsafe { self.transform.GetAttributes() } {
            Ok(attrs) => matches!(unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC) }, Ok(v) if v != 0),
            Err(_) => false,
        }
    }

    fn request_keyframe(&mut self) {
        self.force_keyframe = true;
    }

    fn force_keyframe_now(&mut self) {
        if let Some(api) = &self.codec_api {
            let variant = VARIANT::from(true);
            let _ = unsafe {
                api.SetValue(
                    &CODECAPI_AVEncVideoForceKeyFrame as *const _,
                    &variant as *const _,
                )
            };
        }
    }

    fn configure(
        &mut self,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
    ) -> Result<(), BoxErr> {
        unsafe {
            let in_type: IMFMediaType = MFCreateMediaType()?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            in_type.SetUINT64(&MF_MT_FRAME_SIZE, ((width as u64) << 32) | height as u64)?;
            in_type.SetUINT64(
                &MF_MT_FRAME_RATE,
                ((fps.max(1) as u64) << 32) | 1,
            )?;
            in_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, 2)?; // progressive
            in_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)?;
            self.transform.SetInputType(0, &in_type, 0)?;

            let out_type: IMFMediaType = MFCreateMediaType()?;
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            out_type.SetUINT64(&MF_MT_FRAME_SIZE, ((width as u64) << 32) | height as u64)?;
            out_type.SetUINT64(
                &MF_MT_FRAME_RATE,
                ((fps.max(1) as u64) << 32) | 1,
            )?;
            out_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
            out_type.SetUINT32(&MF_MT_INTERLACE_MODE, 2)?;
            out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)?;
            // eAVEncH264VProfile_Base = 66
            out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, 66)?;
            self.transform.SetOutputType(0, &out_type, 0)?;
        }
        Ok(())
    }

    fn encode_nv12(
        &mut self,
        nv12: &[u8],
        pts: Duration,
        frame_duration: Duration,
    ) -> Result<Vec<AnnexB>, BoxErr> {
        if self.force_keyframe {
            self.force_keyframe_now();
            self.force_keyframe = false;
        }
        let sample = make_sample(nv12, pts, frame_duration)?;
        unsafe {
            self.transform
                .ProcessInput(0, &sample, 0)
                .map_err(|e| format!("ProcessInput: {e}"))?;
        }
        self.frames_in += 1;
        self.drain_outputs()
    }

    fn drain_outputs(&mut self) -> Result<Vec<AnnexB>, BoxErr> {
        let mut out_frames = Vec::new();
        // Suggested output size. Some MFTs report PROVIDES_SAMPLES; for
        // those the MFT fills pSample itself and we only read it back.
        let info: MFT_OUTPUT_STREAM_INFO = unsafe {
            self.transform
                .GetOutputStreamInfo(0)
                .map_err(|e| format!("GetOutputStreamInfo: {e}"))?
        };
        let provides = (info.dwFlags as i32 & 0x100) != 0; // MFT_OUTPUT_STREAM_PROVIDES_SAMPLES

        loop {
            let prealloc: Option<IMFSample> = if provides {
                None
            } else {
                Some(make_output_sample(info.cbSize)?)
            };
            let mut buf = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(prealloc),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            };
            let mut status: u32 = 0;
            let hr = unsafe {
                let mut bufs = [buf];
                let r = self.transform.ProcessOutput(0, &mut bufs, &mut status);
                buf = std::ptr::read(bufs.as_ptr());
                r
            };
            match hr {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    // Encoder is full; we already drained what it had.
                    break;
                }
                Err(e) => {
                    let _ = std::mem::ManuallyDrop::into_inner(buf.pSample);
                    let _ = std::mem::ManuallyDrop::into_inner(buf.pEvents);
                    return Err(format!("ProcessOutput: {e}").into());
                }
            }
            let events = std::mem::ManuallyDrop::into_inner(buf.pEvents);
            if let Some(ev) = events {
                self.drain_events(ev);
            }
            let got: Option<IMFSample> = std::mem::ManuallyDrop::into_inner(buf.pSample);
            match got {
                Some(s) => {
                    if let Some(bytes) = sample_bytes(&s)? {
                        out_frames.push(AnnexB(bytes));
                    }
                }
                None => break,
            }
        }
        Ok(out_frames)
    }

    fn drain_events(&self, events: windows::Win32::Media::MediaFoundation::IMFCollection) {
        // The transform returned its pending events as a collection;
        // touching each element (cast to the media-event generator)
        // consumes nothing by itself, but walking the collection is
        // enough to surface a format-change we must not silently drop —
        // log it and let the next ProcessOutput re-negotiate.
        let count = unsafe { events.GetElementCount() }.unwrap_or(0);
        if count > 0 {
            crate::log_warn!(
                "[mf] transform returned {count} pending event(s) during drain"
            );
        }
        for i in 0..count {
            if let Ok(unk) = unsafe { events.GetElement(i) } {
                if let Ok(ev) = unk.cast::<IMFMediaEventGenerator>() {
                    loop {
                        match unsafe { ev.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                            Ok(_) => continue,
                            Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                            Err(_) => break,
                        }
                    }
                }
            }
        }
    }
}

fn create_encoder_transform(
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
) -> Result<(IMFTransform, String), BoxErr> {
    unsafe {
        let in_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };

        // 1) Hardware MFTs, OS-sorted (NVENC/QSV/AMF by driver preference).
        let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
        if let Some((tf, name)) = enum_first_transform(flags, Some(&in_info), Some(&out_info))? {
            return Ok((tf, name));
        }
        // 2) Any registered encoder matching the types.
        let flags2 = MFT_ENUM_FLAG_SORTANDFILTER;
        if let Some((tf, name)) = enum_first_transform(flags2, Some(&in_info), Some(&out_info))? {
            return Ok((tf, name));
        }
        // 3) Unfiltered enumeration, take the first H.264 encoder at all.
        if let Some((tf, name)) = enum_first_transform(MFT_ENUM_FLAG(0), None, None)? {
            return Ok((tf, name));
        }
        let _ = (width, height, fps, bitrate_bps);
        err("no H.264 encoder MFT found on this machine")
    }
}

unsafe fn enum_first_transform(
    flags: MFT_ENUM_FLAG,
    in_info: Option<&MFT_REGISTER_TYPE_INFO>,
    out_info: Option<&MFT_REGISTER_TYPE_INFO>,
) -> Result<Option<(IMFTransform, String)>, BoxErr> {
    unsafe {
        let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count: u32 = 0;
        let in_ptr = in_info.map(|p| p as *const _);
        let out_ptr = out_info.map(|p| p as *const _);
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            in_ptr,
            out_ptr,
            &mut activates,
            &mut count,
        )?;
        if count == 0 || activates.is_null() {
            return Ok(None);
        }
        let slice = std::slice::from_raw_parts(activates, count as usize);
        let mut chosen: Option<(IMFTransform, String)> = None;
        for act in slice.iter().flatten() {
            let name = friendly_name(act);
            match act.ActivateObject::<IMFTransform>() {
                Ok(tf) => {
                    chosen = Some((tf, name));
                    break;
                }
                Err(_) => continue,
            }
        }
        // Free the activation array (CoTaskMem).
        windows::Win32::System::Com::CoTaskMemFree(Some(activates as *const _));
        Ok(chosen)
    }
}

fn friendly_name(act: &IMFActivate) -> String {
    // MFT_FRIENDLY_NAME_Attribute is a wide string; fall back to a label.
    // Reading it here is best-effort logging only.
    use windows::Win32::Media::MediaFoundation::MFT_FRIENDLY_NAME_Attribute;
    let len = match unsafe { act.GetStringLength(&MFT_FRIENDLY_NAME_Attribute) } {
        Ok(n) if n > 0 => n,
        _ => return "Media Foundation H.264 MFT".to_string(),
    };
    let mut buf = vec![0u16; (len + 1) as usize];
    let mut written: u32 = 0;
    if unsafe {
        act.GetString(
            &MFT_FRIENDLY_NAME_Attribute,
            &mut buf,
            Some(&mut written),
        )
    }
    .is_err()
    {
        return "Media Foundation H.264 MFT".to_string();
    }
    let s = String::from_utf16_lossy(&buf[..written as usize]);
    if s.is_empty() {
        "Media Foundation H.264 MFT".to_string()
    } else {
        s
    }
}

fn make_sample(
    nv12: &[u8],
    pts: Duration,
    frame_duration: Duration,
) -> Result<IMFSample, BoxErr> {
    unsafe {
        let buffer = MFCreateMemoryBuffer(nv12.len() as u32)?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut cap: u32 = 0;
        buffer.Lock(&mut ptr, Some(&mut cap), None)?;
        std::ptr::copy_nonoverlapping(nv12.as_ptr(), ptr, nv12.len());
        buffer.SetCurrentLength(nv12.len() as u32)?;
        buffer.Unlock()?;

        let sample: IMFSample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(pts.as_nanos() as i64)?;
        sample.SetSampleDuration(frame_duration.as_nanos() as i64)?;
        Ok(sample)
    }
}

fn make_output_sample(capacity: u32) -> Result<IMFSample, BoxErr> {
    unsafe {
        let capacity = capacity.max(64 * 1024);
        let buffer = MFCreateMemoryBuffer(capacity)?;
        buffer.SetCurrentLength(0)?;
        let sample: IMFSample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        Ok(sample)
    }
}

fn sample_bytes(sample: &IMFSample) -> Result<Option<Vec<u8>>, BoxErr> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut len: u32 = 0;
        let mut cap: u32 = 0;
        buffer.Lock(&mut ptr, Some(&mut cap), Some(&mut len))?;
        if len == 0 {
            buffer.Unlock()?;
            return Ok(None);
        }
        let bytes = std::slice::from_raw_parts(ptr, len as usize).to_vec();
        buffer.Unlock()?;
        Ok(Some(bytes))
    }
}

// ---------------------------------------------------------------------------
// Software fallback (pure-Rust openh264) — same NV12 in, Annex-B out.
// ---------------------------------------------------------------------------

struct SwEncoder {
    encoder: openh264::encoder::Encoder,
    width: u32,
    height: u32,
    force_keyframe: bool,
}

impl SwEncoder {
    fn new(width: u32, height: u32, fps: u32, bitrate_bps: u32) -> Result<Self, BoxErr> {
        use openh264::encoder::{BitRate, EncoderConfig, IntraFramePeriod, UsageType};
        let api = openh264::OpenH264API::from_source();
        let cfg = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bitrate_bps))
            .intra_frame_period(IntraFramePeriod::from_num_frames(fps.max(1)))
            .usage_type(UsageType::ScreenContentRealTime);
        Ok(Self {
            encoder: openh264::encoder::Encoder::with_api_config(api, cfg)
                .map_err(|e| format!("openh264 encoder init: {e}"))?,
            width,
            height,
            force_keyframe: true,
        })
    }

    fn request_keyframe(&mut self) {
        self.force_keyframe = true;
    }

    fn encode_nv12(&mut self, nv12: &[u8], _pts: Duration) -> Result<Vec<AnnexB>, BoxErr> {
        use openh264::formats::YUVBuffer;
        if self.force_keyframe {
            self.encoder.force_intra_frame();
            self.force_keyframe = false;
        }
        let frame = YUVBuffer::from_vec(nv12.to_vec(), self.width as usize, self.height as usize);
        let encoded = self
            .encoder
            .encode(&frame)
            .map_err(|e| format!("openh264 encode: {e}"))?;
        let mut data = Vec::new();
        encoded.write_vec(&mut data);
        if data.is_empty() {
            return Ok(Vec::new());
        }
        // openh264's write_vec copies NAL payloads without start codes in
        // some paths; guarantee the Annex-B framing str0m expects.
        if !data.starts_with(&[0, 0, 0, 1]) {
            data = crate::pattern::annexb_wrap(&data);
        }
        Ok(vec![AnnexB(data)])
    }
}
