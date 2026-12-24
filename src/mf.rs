use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};

use windows::core::{Interface, GUID, PWSTR};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};
use windows::Win32::System::Variant::VARIANT;

use crate::image::I420;
use crate::video::{AccessUnit, KEYFRAME_SECS};
use crate::BoxErr;

const PROBE_FRAMES: u32 = 30;
const PROBE_TIME: Duration = Duration::from_secs(10);
const INPUT_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_PENDING: usize = 30;
const PROVIDES_SAMPLES: u32 =
    (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;

pub struct MfEncoder {
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    codec: Option<ICodecAPI>,
    name: String,
    input: u32,
    output: u32,
    provides_samples: bool,
    output_size: u32,
    header: Vec<u8>,
    frame: Duration,
    wanted: usize,
    pending: usize,
}

impl MfEncoder {
    pub fn new(width: usize, height: usize, fps: u32, bitrate_kbps: u32) -> Result<Self, BoxErr> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_LITE)?;
        }
        for activate in hardware_encoders()? {
            let name = friendly_name(&activate);
            match Self::open(&activate, &name, width, height, fps, bitrate_kbps) {
                Ok(encoder) => return Ok(encoder),
                Err(e) => {
                    crate::log_warn!("{name} can't encode {width}x{height}@{fps}: {e}");
                    let _ = unsafe { activate.ShutdownObject() };
                }
            }
        }
        Err("no usable GPU encoder".into())
    }

    fn open(
        activate: &IMFActivate,
        name: &str,
        width: usize,
        height: usize,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Self, BoxErr> {
        let mut encoder = unsafe {
            let transform: IMFTransform = activate.ActivateObject()?;
            let attributes = transform.GetAttributes()?;
            if attributes.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) == 0 {
                return Err("it isn't asynchronous".into());
            }
            attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);

            let (mut input, mut output) = ([0], [0]);
            if transform.GetStreamIDs(&mut input, &mut output).is_err() {
                (input, output) = ([0], [0]);
            }
            let codec: Option<ICodecAPI> = transform.cast().ok();
            let bitrate = bitrate_kbps * 1000;
            if let Some(codec) = &codec {
                for (property, value) in [
                    (&CODECAPI_AVLowLatencyMode, VARIANT::from(true)),
                    (&CODECAPI_AVEncCommonRateControlMode, VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32)),
                    (&CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(bitrate)),
                    (&CODECAPI_AVEncMPVGOPSize, VARIANT::from(fps * KEYFRAME_SECS)),
                    (&CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32)),
                ] {
                    let _ = codec.SetValue(property, &value);
                }
            }

            let output_type = video_type(&MFVideoFormat_H264, width, height, fps)?;
            output_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            output_type.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Base.0 as u32)?;
            output_type.SetUINT32(&MF_MT_MAX_KEYFRAME_SPACING, fps * KEYFRAME_SECS)?;
            transform.SetOutputType(output[0], &output_type, 0)?;
            transform.SetInputType(input[0], &video_type(&MFVideoFormat_NV12, width, height, fps)?, 0)?;

            let info = transform.GetOutputStreamInfo(output[0])?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Self {
                events: transform.cast()?,
                codec,
                name: name.to_owned(),
                input: input[0],
                output: output[0],
                provides_samples: info.dwFlags & PROVIDES_SAMPLES != 0,
                output_size: info.cbSize.max((width * height * 3 / 2) as u32),
                header: vec![],
                frame: Duration::from_secs(1) / fps,
                wanted: 0,
                pending: 0,
                transform,
            }
        };
        encoder.probe(width, height)?;
        Ok(encoder)
    }

    fn probe(&mut self, width: usize, height: usize) -> Result<(), BoxErr> {
        let image = I420::black(width, height);
        for i in 0..PROBE_FRAMES {
            let units = self.encode_at(&image, self.frame * i, i == 0, Duration::from_millis(50))?;
            if units.iter().any(|(data, _)| nal_types(data).any(|nal| nal == 7)) {
                return Ok(());
            }
        }
        Err("it made no pictures".into())
    }

    pub fn set_bitrate(&mut self, kbps: u32) -> Result<(), BoxErr> {
        let codec = self.codec.as_ref().ok_or("the GPU encoder has no settings")?;
        unsafe { codec.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(kbps * 1000)) }?;
        Ok(())
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn encode(&mut self, image: &I420, pts: Duration, force_key: bool) -> Result<Vec<AccessUnit>, BoxErr> {
        let units = self.encode_at(image, PROBE_TIME + pts, force_key, self.frame / 4)?;
        let units = units.into_iter().filter_map(|(data, time)| {
            let key = nal_types(&data).any(|nal| nal == 5);
            Some(AccessUnit { data, key, pts: time.checked_sub(PROBE_TIME)? })
        });
        Ok(units.collect())
    }

    fn encode_at(
        &mut self,
        image: &I420,
        time: Duration,
        force_key: bool,
        patience: Duration,
    ) -> Result<Vec<(Vec<u8>, Duration)>, BoxErr> {
        let mut units = vec![];
        let start = Instant::now();
        self.pump(&mut units)?;
        while self.wanted == 0 {
            if start.elapsed() > INPUT_TIMEOUT {
                return Err("the GPU encoder stopped taking pictures".into());
            }
            std::thread::sleep(Duration::from_millis(1));
            self.pump(&mut units)?;
        }

        if force_key
            && let Some(codec) = &self.codec
            && let Err(e) = unsafe { codec.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32)) }
        {
            crate::log_warn!("{} refused a keyframe request: {e}", self.name);
        }
        let sample = nv12_sample(image, time, self.frame)?;
        unsafe { self.transform.ProcessInput(self.input, &sample, 0) }.map_err(|e| format!("ProcessInput: {e}"))?;
        self.wanted -= 1;
        self.pending += 1;
        if self.pending > MAX_PENDING {
            return Err("the GPU encoder stopped making pictures".into());
        }

        let fed = Instant::now();
        loop {
            self.pump(&mut units)?;
            if self.pending == 0 || fed.elapsed() >= patience {
                return Ok(units);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn pump(&mut self, units: &mut Vec<(Vec<u8>, Duration)>) -> Result<(), BoxErr> {
        loop {
            let event = match unsafe { self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => event,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                Err(e) => return Err(format!("GetEvent: {e}").into()),
            };
            unsafe { event.GetStatus()?.ok()? };
            let kind = MF_EVENT_TYPE(unsafe { event.GetType()? } as i32);
            if kind == METransformNeedInput {
                self.wanted += 1;
            } else if kind == METransformHaveOutput {
                units.extend(self.take_output()?);
            }
        }
    }

    fn take_output(&mut self) -> Result<Option<(Vec<u8>, Duration)>, BoxErr> {
        let sample = if self.provides_samples { None } else { Some(empty_sample(self.output_size)?) };
        let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: self.output,
            pSample: ManuallyDrop::new(sample),
            ..Default::default()
        }];
        let mut status = 0;
        let result = unsafe { self.transform.ProcessOutput(0, &mut buffers, &mut status) };
        let [buffer] = buffers;
        let sample = ManuallyDrop::into_inner(buffer.pSample);
        drop(ManuallyDrop::into_inner(buffer.pEvents));
        match result {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                unsafe {
                    let output_type = self.transform.GetOutputAvailableType(self.output, 0)?;
                    self.transform.SetOutputType(self.output, &output_type, 0)?;
                }
                self.header.clear();
                return Ok(None);
            }
            Err(e) => return Err(format!("ProcessOutput: {e}").into()),
        }
        self.pending = self.pending.saturating_sub(1);
        let sample = sample.ok_or("the GPU encoder gave no sample")?;
        let time = unsafe { sample.GetSampleTime()? };
        let mut data = sample_bytes(&sample)?;
        if nal_types(&data).any(|nal| nal == 5) && !nal_types(&data).any(|nal| nal == 7) {
            data.splice(0..0, self.sequence_header()?.iter().copied());
        }
        Ok((!data.is_empty()).then(|| (data, Duration::from_nanos(time.max(0) as u64 * 100))))
    }

    fn sequence_header(&mut self) -> Result<&[u8], BoxErr> {
        if self.header.is_empty() {
            unsafe {
                let output_type = self.transform.GetOutputCurrentType(self.output)?;
                self.header = vec![0; output_type.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)? as usize];
                output_type.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut self.header, None)?;
            }
        }
        Ok(&self.header)
    }
}

impl Drop for MfEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
        }
    }
}

fn nal_types(data: &[u8]) -> impl Iterator<Item = u8> + '_ {
    data.windows(4).filter(|w| w[..3] == [0, 0, 1]).map(|w| w[3] & 0x1f)
}

fn hardware_encoders() -> Result<Vec<IMFActivate>, BoxErr> {
    let kind = |subtype| MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: subtype };
    let (input, output) = (kind(MFVideoFormat_NV12), kind(MFVideoFormat_H264));
    let mut found: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0;
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &mut found,
            &mut count,
        )?;
        let encoders = (0..count as usize).filter_map(|i| found.add(i).read()).collect();
        CoTaskMemFree(Some(found.cast()));
        Ok(encoders)
    }
}

fn friendly_name(activate: &IMFActivate) -> String {
    let (mut name, mut len) = (PWSTR::null(), 0);
    unsafe {
        if activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut name, &mut len).is_err() {
            return "GPU encoder".into();
        }
        let text = name.to_string().unwrap_or_default();
        CoTaskMemFree(Some(name.0.cast()));
        text
    }
}

fn video_type(format: &GUID, width: usize, height: usize, fps: u32) -> windows::core::Result<IMFMediaType> {
    unsafe {
        let kind = MFCreateMediaType()?;
        kind.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        kind.SetGUID(&MF_MT_SUBTYPE, format)?;
        kind.SetUINT64(&MF_MT_FRAME_SIZE, ((width as u64) << 32) | height as u64)?;
        kind.SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1)?;
        kind.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
        kind.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        kind.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        kind.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        kind.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        kind.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        Ok(kind)
    }
}

fn nv12_sample(image: &I420, time: Duration, duration: Duration) -> windows::core::Result<IMFSample> {
    let (y, u, v) = image.planes();
    let size = image.data.len();
    unsafe {
        let buffer = MFCreateMemoryBuffer(size as u32)?;
        let mut data = std::ptr::null_mut();
        buffer.Lock(&mut data, None, None)?;
        let (luma, chroma) = std::slice::from_raw_parts_mut(data, size).split_at_mut(y.len());
        luma.copy_from_slice(y);
        for ((uv, &u), &v) in chroma.chunks_exact_mut(2).zip(u).zip(v) {
            uv.copy_from_slice(&[u, v]);
        }
        buffer.Unlock()?;
        buffer.SetCurrentLength(size as u32)?;

        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime((time.as_nanos() / 100) as i64)?;
        sample.SetSampleDuration((duration.as_nanos() / 100) as i64)?;
        Ok(sample)
    }
}

fn empty_sample(size: u32) -> windows::core::Result<IMFSample> {
    unsafe {
        let sample = MFCreateSample()?;
        sample.AddBuffer(&MFCreateMemoryBuffer(size)?)?;
        Ok(sample)
    }
}

fn sample_bytes(sample: &IMFSample) -> windows::core::Result<Vec<u8>> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let (mut data, mut len) = (std::ptr::null_mut(), 0);
        buffer.Lock(&mut data, None, Some(&mut len))?;
        let bytes = std::slice::from_raw_parts(data, len as usize).to_vec();
        buffer.Unlock()?;
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "needs a GPU encoder"]
    fn follows_a_new_bitrate() {
        let (width, height) = (1920, 1080);
        let mut encoder = MfEncoder::new(width, height, 60, 8000).unwrap();
        let mut noise = 1u32;
        let mut frame = 0;
        let mut kbps = |encoder: &mut MfEncoder| {
            let mut bytes = 0;
            for _ in 0..120 {
                let mut image = I420::black(width, height);
                for px in image.data.iter_mut() {
                    noise ^= noise << 13;
                    noise ^= noise >> 17;
                    noise ^= noise << 5;
                    *px = 100 + (noise % 24) as u8;
                }
                let units = encoder.encode(&image, encoder.frame * frame, false).unwrap();
                bytes += units.iter().map(|unit| unit.data.len()).sum::<usize>();
                frame += 1;
            }
            bytes * 8 / 2000
        };
        let before = kbps(&mut encoder);
        encoder.set_bitrate(2000).unwrap();
        kbps(&mut encoder);
        let after = kbps(&mut encoder);
        println!("{}: {before} then {after} kbps", encoder.name());
        assert!(after * 2 < before);
    }

    #[test]
    #[ignore = "needs a GPU encoder"]
    fn reaches_60_fps() {
        for (width, height) in [(1920, 1080), (3440, 1440), (3840, 2160)] {
            let kbps = crate::quality::bitrate_kbps(width, height, 60);
            let mut encoder = match MfEncoder::new(width, height, 60, kbps) {
                Ok(encoder) => encoder,
                Err(e) => {
                    println!("{width}x{height}: {e}");
                    continue;
                }
            };
            let mut decoder = openh264::decoder::Decoder::new().unwrap();
            let (mut units, mut late, mut wait) = (vec![], Duration::ZERO, Duration::ZERO);
            let mut source = vec![0u8; width * height * 4];
            const FRAMES: u32 = 180;
            let mut next = Instant::now();
            for i in 0..FRAMES {
                for (n, px) in source.chunks_exact_mut(4).enumerate() {
                    let (x, y) = (n % width + i as usize * 5, n / width);
                    let block = ((x / 24 * 7919 + y / 24 * 104729) % 97) as u8;
                    px.copy_from_slice(&[block, 100 + block, 200 - block, 255]);
                }
                let mut image = I420::black(width, height);
                crate::image::draw_bgra(&source, width, height, &mut image);
                next = (next + Duration::from_micros(16_667)).max(Instant::now());
                std::thread::sleep(next - Instant::now());
                let (start, pts) = (Instant::now(), Duration::from_micros(i as u64 * 16_667));
                let made = encoder.encode(&image, pts, i == 0 || i == 100).unwrap();
                wait += start.elapsed();
                late += made.iter().map(|unit| pts - unit.pts).sum::<Duration>();
                units.extend(made);
            }
            let bytes: usize = units.iter().map(|unit| unit.data.len()).sum();
            let keys: Vec<_> = units.iter().filter(|u| u.key).map(|u| (u.pts, nal_types(&u.data).collect::<Vec<_>>())).collect();
            let decoded = units.iter().filter(|u| matches!(decoder.decode(&u.data), Ok(Some(_)))).count();
            println!(
                "{width}x{height}: {}, {:?} per picture, {} of {FRAMES} pictures, {decoded} decoded, {:?} late, {} kbps of {kbps}, keys {keys:?}",
                encoder.name(),
                wait / FRAMES,
                units.len(),
                late / units.len().max(1) as u32,
                bytes * 8 / 1000 / 3,
            );
        }
    }
}
