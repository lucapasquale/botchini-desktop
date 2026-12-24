//! The video thread: takes the newest picture at a fixed rate and encodes it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};

use openh264::encoder::{
    BitRate, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, RateControlMode,
    UsageType, VuiConfig,
};
use openh264::formats::YUVSlices;
use openh264_sys2::{
    SBitrateInfo, SEncParamExt, ENCODER_OPTION_BITRATE, ENCODER_OPTION_SVC_ENCODE_PARAM_EXT, SM_FIXEDSLCNUM_SLICE,
    SPATIAL_LAYER_ALL,
};
use openh264::{OpenH264API, Timestamp};

use crate::bitrate;
use crate::image::I420;
use crate::publisher::Msg;
use crate::quality::bitrate_kbps;
use crate::BoxErr;

/// Seconds between unprompted keyframes. The server asks for one whenever a viewer needs it.
pub const KEYFRAME_SECS: u32 = 4;

pub trait VideoSource: Send {
    /// Puts the newest picture in `image`, and leaves it alone when nothing changed, so
    /// the previous one is sent again. `false` = the source is gone.
    fn update(&mut self, image: &mut Option<I420>, elapsed: Duration) -> bool;
}

#[derive(Clone, Copy)]
pub struct VideoConfig {
    pub fps: u32,
    pub bitrate_kbps: Option<u32>,
    #[cfg(windows)]
    pub gpu: bool,
}

/// Encodes until the source ends or `stop` flips. Every access unit has to reach the
/// server, in order: each one is a reference for the next.
pub fn run(
    mut source: Box<dyn VideoSource>,
    config: VideoConfig,
    epoch: Instant,
    keyframe: Arc<AtomicBool>,
    bitrate: Arc<bitrate::Shared>,
    stop: Arc<AtomicBool>,
    out: Sender<Msg>,
) -> Result<(), BoxErr> {
    let interval = Duration::from_secs(1) / config.fps.max(1);
    let mut image = None;
    let mut encoder: Option<VideoEncoder> = None;
    let mut on_gpu = None;
    let mut next = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        let pts = epoch.elapsed();
        if !source.update(&mut image, pts) {
            let _ = out.send(Msg::SourceEnded);
            return Ok(());
        }
        if let Some(image) = &image {
            if encoder.is_none() {
                let made = VideoEncoder::new(image.width, image.height, config)?;
                bitrate.max_kbps.store(made.bitrate_kbps, Ordering::Relaxed);
                encoder = Some(made);
                let _ = out.send(Msg::VideoSize(image.width as u32, image.height as u32));
            }
            let encoder = encoder.as_mut().unwrap();
            let target = bitrate.target_kbps.load(Ordering::Relaxed);
            if target > 0 && target != encoder.bitrate_kbps {
                encoder.set_bitrate(target);
            }
            let units = encoder.encode(image, pts, keyframe.swap(false, Ordering::Relaxed))?;
            if on_gpu != Some(encoder.on_gpu()) {
                on_gpu = Some(encoder.on_gpu());
                let _ = out.send(Msg::OnGpu(encoder.on_gpu()));
            }
            for AccessUnit { data, key, pts } in units {
                if out.send(Msg::Video { data, pts, key, queued: Instant::now() }).is_err() {
                    return Ok(());
                }
            }
        }

        next += interval;
        let now = Instant::now();
        match next.checked_duration_since(now) {
            Some(wait) => std::thread::sleep(wait),
            // Too slow to keep up: drop to the rate the machine manages, without a burst after
            None => next = now,
        }
    }
    Ok(())
}

pub struct AccessUnit {
    pub data: Vec<u8>,
    pub key: bool,
    pub pts: Duration,
}

enum Backend {
    Software(Software),
    #[cfg(windows)]
    Gpu(crate::mf::MfEncoder),
}

struct VideoEncoder {
    backend: Backend,
    #[cfg(windows)]
    fps: u32,
    bitrate_kbps: u32,
}

impl VideoEncoder {
    fn new(width: usize, height: usize, config: VideoConfig) -> Result<Self, BoxErr> {
        let fps = config.fps;
        let bitrate_kbps = config.bitrate_kbps.unwrap_or_else(|| bitrate_kbps(width, height, fps));
        let encoder = |backend| Self {
            backend,
            #[cfg(windows)]
            fps,
            bitrate_kbps,
        };
        #[cfg(windows)]
        if config.gpu {
            match crate::mf::MfEncoder::new(width, height, fps, bitrate_kbps) {
                Ok(gpu) => {
                    crate::log_info!("video encoder: {} {width}x{height}@{fps} at {bitrate_kbps} kbps", gpu.name());
                    return Ok(encoder(Backend::Gpu(gpu)));
                }
                Err(e) => crate::log_warn!("encoding on the CPU: {e}"),
            }
        }
        Ok(encoder(Backend::Software(Software::new(width, height, fps, bitrate_kbps)?)))
    }

    fn set_bitrate(&mut self, kbps: u32) {
        self.bitrate_kbps = kbps;
        let result = match &mut self.backend {
            Backend::Software(encoder) => encoder.set_bitrate(kbps),
            #[cfg(windows)]
            Backend::Gpu(gpu) => gpu.set_bitrate(kbps),
        };
        if let Err(e) = result {
            crate::log_warn!("could not change the bitrate to {kbps} kbps: {e}");
        }
    }

    fn on_gpu(&self) -> bool {
        !matches!(self.backend, Backend::Software(_))
    }

    fn encode(&mut self, image: &I420, pts: Duration, force_key: bool) -> Result<Vec<AccessUnit>, BoxErr> {
        #[cfg(windows)]
        if let Backend::Gpu(gpu) = &mut self.backend {
            match gpu.encode(image, pts, force_key) {
                Ok(units) => return Ok(units),
                Err(e) => crate::log_warn!("encoding on the CPU from now on: {e}"),
            }
            self.backend =
                Backend::Software(Software::new(image.width, image.height, self.fps, self.bitrate_kbps)?);
        }
        match &mut self.backend {
            Backend::Software(encoder) => encoder.encode(image, pts, force_key),
            #[cfg(windows)]
            Backend::Gpu(_) => Ok(vec![]),
        }
    }
}

struct Software {
    encoder: Encoder,
    force_key: bool,
}

impl Software {
    fn new(width: usize, height: usize, fps: u32, bitrate_kbps: u32) -> Result<Self, BoxErr> {
        crate::log_info!("video encoder: openh264 {width}x{height}@{fps} at {bitrate_kbps} kbps");
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get() / 2).clamp(1, 4);
        let slices = threads.min(height / 64).max(1);
        let encoder_config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bitrate_kbps * 1000))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            .rate_control_mode(RateControlMode::Bitrate)
            // The encoder can only hold the bitrate if it may drop a frame under heavy motion
            .skip_frames(true)
            .usage_type(UsageType::CameraVideoRealTime)
            .intra_frame_period(IntraFramePeriod::from_num_frames(fps * KEYFRAME_SECS))
            .num_threads(slices as u16)
            .vui(VuiConfig::bt709());
        let mut encoder = Self {
            encoder: Encoder::with_api_config(OpenH264API::from_source(), encoder_config)?,
            force_key: true,
        };
        encoder.encode(&I420::black(width, height), Duration::ZERO, false)?;
        if let Err(e) = encoder.split_in_slices(slices) {
            crate::log_warn!("encoding on one core: {e}");
        }
        encoder.force_key = true;
        Ok(encoder)
    }

    fn set_bitrate(&mut self, kbps: u32) -> Result<(), BoxErr> {
        let mut bitrate = SBitrateInfo { iLayer: SPATIAL_LAYER_ALL, iBitrate: kbps as i32 * 1000 };
        match unsafe { self.encoder.raw_api().set_option(ENCODER_OPTION_BITRATE, (&raw mut bitrate).cast()) } {
            0 => Ok(()),
            status => Err(format!("openh264 returned {status}").into()),
        }
    }

    fn split_in_slices(&mut self, slices: usize) -> Result<(), BoxErr> {
        let mut params = SEncParamExt::default();
        let status = unsafe {
            let api = self.encoder.raw_api();
            let params = (&raw mut params).cast();
            match api.get_option(ENCODER_OPTION_SVC_ENCODE_PARAM_EXT, params) {
                0 => {
                    let params = &mut *params.cast::<SEncParamExt>();
                    params.sSpatialLayers[0].sSliceArgument.uiSliceMode = SM_FIXEDSLCNUM_SLICE;
                    params.sSpatialLayers[0].sSliceArgument.uiSliceNum = slices as u32;
                    params.iMultipleThreadIdc = slices as u16;
                    api.set_option(ENCODER_OPTION_SVC_ENCODE_PARAM_EXT, (&raw mut *params).cast())
                }
                status => status,
            }
        };
        if status != 0 {
            return Err(format!("could not split the picture in {slices} slices: {status}").into());
        }
        Ok(())
    }

    fn encode(&mut self, image: &I420, pts: Duration, force_key: bool) -> Result<Vec<AccessUnit>, BoxErr> {
        self.force_key |= force_key;
        if self.force_key {
            self.encoder.force_intra_frame();
        }
        let (w, h) = (image.width, image.height);
        let yuv = YUVSlices::new(image.planes(), (w, h), (w, w / 2, w / 2));
        let encoded = self.encoder.encode_at(&yuv, Timestamp::from_millis(pts.as_millis() as u64))?;
        let key = matches!(encoded.frame_type(), FrameType::IDR);
        let data = encoded.to_vec();
        if data.is_empty() {
            return Ok(vec![]);
        }
        self.force_key &= !key;
        Ok(vec![AccessUnit { data, key, pts }])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> VideoConfig {
        VideoConfig { fps: 30, bitrate_kbps: Some(2000), #[cfg(windows)] gpu: false }
    }

    #[test]
    fn starts_with_a_keyframe_and_makes_one_when_asked() {
        let image = I420::black(320, 180);
        let mut encoder = VideoEncoder::new(320, 180, config()).unwrap();
        let mut encode = |i: u64, force| {
            let unit = encoder.encode(&image, Duration::from_millis(i * 33), force).unwrap().remove(0);
            (unit.data, unit.key)
        };
        let (first, key) = encode(0, false);
        assert!(key);
        assert!(first.starts_with(&[0, 0, 0, 1, 0x67]), "parameter sets come first");
        assert!(!encode(1, false).1);
        assert!(encode(2, true).1);
    }

    #[test]
    fn follows_a_new_bitrate() {
        let mut encoder = Software::new(640, 384, 30, 4000).unwrap();
        let mut noise = 1u32;
        let mut kbps = |encoder: &mut Software, start: u64| {
            let bytes: usize = (start..start + 60)
                .map(|i| {
                    let mut image = I420::black(640, 384);
                    for px in image.data.iter_mut() {
                        noise ^= noise << 13;
                        noise ^= noise >> 17;
                        noise ^= noise << 5;
                        *px = 100 + (noise % 24) as u8;
                    }
                    let units = encoder.encode(&image, Duration::from_millis(i * 33), false).unwrap();
                    units.iter().map(|unit| unit.data.len()).sum::<usize>()
                })
                .sum();
            bytes * 8 / 2000
        };
        let before = kbps(&mut encoder, 0);
        encoder.set_bitrate(1000).unwrap();
        kbps(&mut encoder, 60);
        let after = kbps(&mut encoder, 120);
        assert!(after * 2 < before, "{before} then {after} kbps");
    }

    #[test]
    fn splits_the_picture_to_use_every_thread() {
        let mut encoder = Software::new(640, 384, 30, 2000).unwrap();
        encoder.split_in_slices(4).unwrap();
        let data = encoder.encode(&I420::black(640, 384), Duration::ZERO, true).unwrap().remove(0).data;
        let slices = data.windows(4).filter(|w| w[..3] == [0, 0, 1] && w[3] & 0x1f == 5).count();
        assert_eq!(slices, 4);
    }

    #[test]
    fn decodes_back_to_the_same_colors() {
        use openh264::formats::YUVSource;
        let mut image = I420::black(320, 180);
        crate::image::draw_bgra(&[0, 0, 255, 255].repeat(320 * 180), 320, 180, &mut image);
        let mut encoder = VideoEncoder::new(320, 180, config()).unwrap();
        let data = encoder.encode(&image, Duration::ZERO, true).unwrap().remove(0).data;
        let mut decoder = openh264::decoder::Decoder::new().unwrap();
        let decoded = decoder.decode(&data).unwrap().expect("a picture");
        for (got, want) in [(decoded.y()[5000], 63), (decoded.u()[2000], 102), (decoded.v()[2000], 240)] {
            assert!(got.abs_diff(want) < 6, "{got} != {want}");
        }
    }
}
