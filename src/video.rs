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
use openh264::{OpenH264API, Timestamp};

use crate::image::I420;
use crate::publisher::Msg;
use crate::quality::bitrate_kbps;
use crate::BoxErr;

/// Seconds between unprompted keyframes. The server asks for one whenever a viewer needs it.
const KEYFRAME_SECS: u32 = 4;

pub trait VideoSource: Send {
    /// Puts the newest picture in `image`, and leaves it alone when nothing changed, so
    /// the previous one is sent again. `false` = the source is gone.
    fn update(&mut self, image: &mut Option<I420>, elapsed: Duration) -> bool;
}

#[derive(Clone, Copy)]
pub struct VideoConfig {
    pub fps: u32,
    pub bitrate_kbps: Option<u32>,
    /// Try the experimental Media Foundation encoder first (Windows).
    pub media_foundation: bool,
}

/// Encodes until the source ends or `stop` flips. Every access unit has to reach the
/// server, in order: each one is a reference for the next.
pub fn run(
    mut source: Box<dyn VideoSource>,
    config: VideoConfig,
    epoch: Instant,
    keyframe: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    out: Sender<Msg>,
) -> Result<(), BoxErr> {
    let interval = Duration::from_secs(1) / config.fps.max(1);
    let mut image = None;
    let mut encoder: Option<VideoEncoder> = None;
    let mut next = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        let pts = epoch.elapsed();
        if !source.update(&mut image, pts) {
            let _ = out.send(Msg::SourceEnded);
            return Ok(());
        }
        if let Some(image) = &image {
            if encoder.is_none() {
                encoder = Some(VideoEncoder::new(image.width, image.height, config)?);
                let _ = out.send(Msg::VideoSize(image.width as u32, image.height as u32));
            }
            let force = keyframe.swap(false, Ordering::Relaxed);
            let units = encoder.as_mut().unwrap().encode(image, pts, force)?;
            if force && !units.iter().any(|(_, key)| *key) {
                keyframe.store(true, Ordering::Relaxed);
            }
            for (data, key) in units {
                if out.send(Msg::Video { data, pts, key }).is_err() {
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

/// Encoded access unit (Annex-B) and whether it is a keyframe.
type AccessUnit = (Vec<u8>, bool);

enum VideoEncoder {
    Software(Software),
    #[cfg(windows)]
    MediaFoundation(crate::mf::MfEncoder),
}

impl VideoEncoder {
    fn new(width: usize, height: usize, config: VideoConfig) -> Result<Self, BoxErr> {
        let bitrate_kbps = config.bitrate_kbps.unwrap_or_else(|| bitrate_kbps(width, height, config.fps));
        #[cfg(windows)]
        if config.media_foundation {
            match crate::mf::MfEncoder::new(
                width as u32,
                height as u32,
                config.fps,
                bitrate_kbps * 1000,
            ) {
                Ok(encoder) => {
                    crate::log_info!("video encoder: {} {width}x{height}", encoder.name());
                    return Ok(Self::MediaFoundation(encoder));
                }
                Err(e) => crate::log_warn!("Media Foundation encoder unavailable ({e}), using openh264"),
            }
        }
        crate::log_info!("video encoder: openh264 {width}x{height}@{} at {bitrate_kbps} kbps", config.fps);
        Ok(Self::Software(Software::new(config.fps, bitrate_kbps)?))
    }

    fn encode(&mut self, image: &I420, pts: Duration, force_key: bool) -> Result<Vec<AccessUnit>, BoxErr> {
        match self {
            Self::Software(encoder) => encoder.encode(image, pts, force_key),
            #[cfg(windows)]
            Self::MediaFoundation(encoder) => encoder.encode(image, pts, force_key),
        }
    }
}

struct Software(Encoder);

impl Software {
    fn new(fps: u32, bitrate_kbps: u32) -> Result<Self, BoxErr> {
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get() / 2).clamp(1, 4);
        let encoder_config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bitrate_kbps * 1000))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            .rate_control_mode(RateControlMode::Bitrate)
            // The encoder can only hold the bitrate if it may drop a frame under heavy motion
            .skip_frames(true)
            .usage_type(UsageType::CameraVideoRealTime)
            .intra_frame_period(IntraFramePeriod::from_num_frames(fps * KEYFRAME_SECS))
            .num_threads(threads as u16)
            .vui(VuiConfig::bt601());
        Ok(Self(Encoder::with_api_config(OpenH264API::from_source(), encoder_config)?))
    }

    fn encode(&mut self, image: &I420, pts: Duration, force_key: bool) -> Result<Vec<AccessUnit>, BoxErr> {
        if force_key {
            self.0.force_intra_frame();
        }
        let (w, h) = (image.width, image.height);
        let yuv = YUVSlices::new(image.planes(), (w, h), (w, w / 2, w / 2));
        let encoded = self.0.encode_at(&yuv, Timestamp::from_millis(pts.as_millis() as u64))?;
        let key = matches!(encoded.frame_type(), FrameType::IDR);
        let data = encoded.to_vec();
        Ok(if data.is_empty() { vec![] } else { vec![(data, key)] })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> VideoConfig {
        VideoConfig { fps: 30, bitrate_kbps: Some(2000), media_foundation: false }
    }

    #[test]
    fn starts_with_a_keyframe_and_makes_one_when_asked() {
        let image = I420::black(320, 180);
        let mut encoder = VideoEncoder::new(320, 180, config()).unwrap();
        let mut encode = |i: u64, force| {
            encoder.encode(&image, Duration::from_millis(i * 33), force).unwrap().remove(0)
        };
        let (first, key) = encode(0, false);
        assert!(key);
        assert!(first.starts_with(&[0, 0, 0, 1, 0x67]), "parameter sets come first");
        assert!(!encode(1, false).1);
        assert!(encode(2, true).1);
    }

    #[test]
    fn decodes_back_to_the_same_colors() {
        use openh264::formats::YUVSource;
        let mut image = I420::black(320, 180);
        crate::image::draw_bgra(&[0, 0, 255, 255].repeat(320 * 180), 320, 180, &mut image);
        let mut encoder = VideoEncoder::new(320, 180, config()).unwrap();
        let (data, _) = encoder.encode(&image, Duration::ZERO, true).unwrap().remove(0);
        let mut decoder = openh264::decoder::Decoder::new().unwrap();
        let decoded = decoder.decode(&data).unwrap().expect("a picture");
        for (got, want) in [(decoded.y()[5000], 82), (decoded.u()[2000], 90), (decoded.v()[2000], 240)] {
            assert!(got.abs_diff(want) < 6, "{got} != {want}");
        }
    }
}
