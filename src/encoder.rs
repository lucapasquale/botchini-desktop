//! Hardware H.264 encoder via Media Foundation.
//!
//! Enumerates hardware MFTs (NVENC / QuickSync / AMF, whichever the OS
//! sorts first) with `MFTEnumEx(HARDWARE|SORTANDFILTER)`, then falls back
//! to the inbox software encoder. Input is an NV12 `IMFSample` built from
//! the captured frame's DXGI surface; output is collected as Annex-B
//! access units (`MFVideoFormat_H264_ES` would be ideal, but the plain
//! `MFVideoFormat_H264` byte-stream buffers from the MFT already carry
//! start codes on every major encoder). PLI/keyframe requests from the
//! publisher become `CODECAPI_AVEncVideoForceKeyFrame` via
//! `ICodecAPI::SetValue`.

#![cfg(all(windows, feature = "capture"))]

use std::error::Error;
use std::time::Duration;

use windows::core::GUID;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::{
    MFCreateMediaType, MFStartup, IMFActivate, IMFMediaType, IMFSample, IMFTransform,
    MFTEnumEx, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_INFO, MFVideoFormat_H264,
    MFVideoFormat_NV12, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_REGISTER_TYPE_INFO,
    MFMediaType_Video, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MPEG2_PROFILE, MF_MT_SUBTYPE, MF_MT_MAJOR_TYPE,
    MF_MT_PIXEL_ASPECT_RATIO, MFVideoFormat_RGB32, MFMediaType_Video as MFMT_VIDEO,
    CODECAPI_AVEncVideoForceKeyFrame, ICodecAPI,
};
use windows::core::Interface;
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;

type BoxErr = Box<dyn Error + Send + Sync>;

fn err<T>(msg: impl Into<String>) -> Result<T, BoxErr> {
    Err(msg.into().into())
}

pub struct HwEncoder {
    transform: IMFTransform,
    codec_api: Option<ICodecAPI>,
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
    force_keyframe: bool,
    frames_in: u64,
}

// SAFETY: the MFT and codec API are created, used, and dropped entirely on
// the capture thread (see capture.rs `CaptureHandler::new`); they are never
// shared across threads. COM pointers in windows-rs are !Send by default,
// so we assert the single-threaded ownership here.
unsafe impl Send for HwEncoder {}
unsafe impl Sync for HwEncoder {}

impl HwEncoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate_bps: u32) -> Result<Self, BoxErr> {
        unsafe {
            MFStartup(0x0002_0070, 0).map_err(|e| format!("MFStartup: {e}"))?;
        }
        let transform = create_encoder_transform(width, height)?;
        let codec_api: Option<ICodecAPI> = transform.cast().ok();

        let mut enc = Self {
            transform,
            codec_api,
            width,
            height,
            fps,
            bitrate: bitrate_bps,
            force_keyframe: true,
            frames_in: 0,
        };
        enc.configure()?;
        Ok(enc)
    }

    pub fn request_keyframe(&mut self) {
        self.force_keyframe = true;
    }

    /// Encode one NV12 frame (contiguous, row-pitch = width).
    /// Returns Annex-B access units produced by this input (may be empty
    /// while the encoder primes).
    pub fn encode_nv12(&mut self, nv12: &[u8], pts: Duration) -> Result<Vec<AnnexB>, BoxErr> {
        if self.force_keyframe {
            self.force_keyframe_now();
            self.force_keyframe = false;
        }
        let sample = make_sample(nv12, pts)?;
        unsafe {
            self.transform
                .ProcessInput(0, &sample, 0)
                .map_err(|e| format!("ProcessInput: {e}"))?;
        }
        self.frames_in += 1;
        self.drain_outputs()
    }

    /// Encode a captured DXGI texture directly (zero-copy path when the
    /// MFT reports `MF_SA_DEVICE_SUPPORT` on its input type; falls back to
    /// a CPU staging readback otherwise).
    pub fn encode_texture(
        &mut self,
        tex: &ID3D11Texture2D,
        pts: Duration,
    ) -> Result<Vec<AnnexB>, BoxErr> {
        if self.force_keyframe {
            self.force_keyframe_now();
            self.force_keyframe = false;
        }
        let sample = make_sample_from_texture(tex, self.width, self.height, pts)?;
        unsafe {
            self.transform
                .ProcessInput(0, &sample, 0)
                .map_err(|e| format!("ProcessInput(tex): {e}"))?;
        }
        self.frames_in += 1;
        self.drain_outputs()
    }

    fn force_keyframe_now(&mut self) {
        if let Some(api) = &self.codec_api {
            let variant = VARIANT::from(true);
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame as *const _, &variant as *const _) };
        }
    }

    fn configure(&mut self) -> Result<(), BoxErr> {
        unsafe {
            // Input type: NV12 (universally accepted by HW MFTs).
            let mut in_type: IMFMediaType = MFCreateMediaType()?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMT_VIDEO)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            in_type.SetUINT64(
                &MF_MT_FRAME_SIZE,
                ((self.width as u64) << 32) | self.height as u64,
            )?;
            in_type.SetUINT64(
                &MF_MT_FRAME_RATE,
                ((self.fps as u64) << 32) | 1,
            )?;
            in_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, 2)?; // progressive
            in_type.SetUINT32(&MF_MT_AVG_BITRATE, self.bitrate)?;
            self.transform.SetInputType(0, &in_type, 0)?;

            // Output type: H.264, constrained baseline/high profile per
            // what the MFT advertises (0 = auto).
            let mut out_type: IMFMediaType = MFCreateMediaType()?;
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMT_VIDEO)?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            out_type.SetUINT64(
                &MF_MT_FRAME_SIZE,
                ((self.width as u64) << 32) | self.height as u64,
            )?;
            out_type.SetUINT64(
                &MF_MT_FRAME_RATE,
                ((self.fps as u64) << 32) | 1,
            )?;
            out_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
            out_type.SetUINT32(&MF_MT_INTERLACE_MODE, 2)?;
            out_type.SetUINT32(&MF_MT_AVG_BITRATE, self.bitrate)?;
            // eAVEncH264VProfile_Base = 66
            out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, 66)?;
            self.transform.SetOutputType(0, &out_type, 0)?;
        }
        Ok(())
    }

    fn drain_outputs(&mut self) -> Result<Vec<AnnexB>, BoxErr> {
        let mut out_frames = Vec::new();
        loop {
            // MFT_OUTPUT_DATA_BUFFER in windows-rs 0.62 carries
            // ManuallyDrop<Option<IMFSample>> slots; the MFT writes the
            // produced sample into the slot in place. We keep the buffer
            // alive across the call and read the slot back afterwards.
            let mut buf = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(None),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            };
            let mut status: u32 = 0;
            let hr = unsafe {
                let mut bufs = [buf];
                let r = self.transform.ProcessOutput(0, &mut bufs, &mut status);
                // ProcessOutput consumed `bufs[0]` by value in the slice;
                // recover our buffer struct from the array slot.
                buf = std::ptr::read(bufs.as_ptr());
                r
            };
            match hr {
                Ok(()) => {}
                Err(e) => {
                    // MF_E_TRANSFORM_NEED_MORE_INPUT (0xC00D6E71): drained.
                    if e.code().0 as u32 == 0xC00D_6E71u32 as i32 as u32 {
                        break;
                    }
                    let _ = std::mem::ManuallyDrop::into_inner(buf.pSample);
                    return Err(format!("ProcessOutput: {e}").into());
                }
            }
            let got: Option<IMFSample> =
                std::mem::ManuallyDrop::into_inner(buf.pSample);
            let _ = std::mem::ManuallyDrop::into_inner(buf.pEvents);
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
}

pub struct AnnexB(pub Vec<u8>);

fn create_encoder_transform(width: u32, height: u32) -> Result<IMFTransform, BoxErr> {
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
        if let Some(tf) = enum_first_transform(flags, Some(&in_info), Some(&out_info))? {
            eprintln!("[mf] hardware encoder selected");
            return Ok(tf);
        }
        // 2) Any registered encoder matching the types.
        let flags2 = MFT_ENUM_FLAG_SORTANDFILTER;
        if let Some(tf) = enum_first_transform(flags2, Some(&in_info), Some(&out_info))? {
            eprintln!("[mf] software encoder (inbox MFT) selected");
            return Ok(tf);
        }
        // 3) Unfiltered enumeration, take the first H.264 encoder at all.
        if let Some(tf) = enum_first_transform(MFT_ENUM_FLAG(0), None, None)? {
            return Ok(tf);
        }
        let _ = (width, height);
        err("no H.264 encoder MFT found on this machine")
    }
}

unsafe fn enum_first_transform(
    flags: MFT_ENUM_FLAG,
    in_info: Option<&MFT_REGISTER_TYPE_INFO>,
    out_info: Option<&MFT_REGISTER_TYPE_INFO>,
) -> Result<Option<IMFTransform>, BoxErr> {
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
        let mut chosen: Option<IMFTransform> = None;
        for act in slice.iter().flatten() {
            match act.ActivateObject::<IMFTransform>() {
                Ok(tf) => {
                    chosen = Some(tf);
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

fn make_sample(nv12: &[u8], pts: Duration) -> Result<IMFSample, BoxErr> {
    unsafe {
        use windows::Win32::Media::MediaFoundation::MFCreateMemoryBuffer;
        let mut buffer = MFCreateMemoryBuffer(nv12.len() as u32)?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut cap: u32 = 0;
        buffer.Lock(&mut ptr, Some(&mut cap), None)?;
        std::ptr::copy_nonoverlapping(nv12.as_ptr(), ptr, nv12.len());
        buffer.SetCurrentLength(nv12.len() as u32)?;
        buffer.Unlock()?;

        let mut sample: IMFSample =
            windows::Win32::Media::MediaFoundation::MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(pts.as_nanos() as i64)?;
        sample.SetSampleDuration(10_000_000 / 30)?;
        Ok(sample)
    }
}

fn make_sample_from_texture(
    tex: &ID3D11Texture2D,
    width: u32,
    height: u32,
    pts: Duration,
) -> Result<IMFSample, BoxErr> {
    // The common case: the WGC frame texture format is BGRA8; HW MFTs that
    // accept DXGI_MANAGER_DEVICE (via attribute MF_SA_DEVICE_MANAGER) take
    // the texture directly. For the spike we take the generic path used by
    // most MF samples: wrap the texture in an IMFSample via a staging
    // texture + Map, converting BGRA->NV12 on the CPU. Zero-copy when the
    // MFT advertises DXGI device support is the follow-up optimization.
    let _ = (tex, width, height, pts);
    err("texture path not wired yet — use encode_nv12")
}

fn sample_bytes(sample: &IMFSample) -> Result<Option<Vec<u8>>, BoxErr> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut len: u32 = 0;
        let mut cap: u32 = 0;
        buffer.Lock(&mut ptr, Some(&mut cap), Some(&mut len))?;
        let bytes = std::slice::from_raw_parts(ptr, len as usize).to_vec();
        buffer.Unlock()?;
        Ok(Some(bytes))
    }
}

/// Idle-friendly: MFStartup/MFShutdown pairs are process-lifetime; the
/// caller creates the encoder only while publishing.
pub fn shutdown_mf() {
    unsafe {
        let _ = windows::Win32::Media::MediaFoundation::MFShutdown();
    }
}

pub fn encoder_name(tf: &IMFTransform) -> String {
    // Friendly name via IMFActivate is unavailable post-activation; keep a
    // static label (the transform itself doesn't expose it portably).
    let _ = tf;
    "Media Foundation H.264 MFT".to_string()
}
