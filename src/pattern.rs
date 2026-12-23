//! Synthetic H.264 test pattern for the spike.
//!
//! Draws a moving gradient + pulsing block and encodes it with `openh264`
//! (pure Rust, no native deps) at CBR, 1 s GOP (IDR every second, SPS/PPS
//! repeated), no B-frames — the same profile the server documents for OBS.
//! This proves the WHIP path end-to-end; milestone 2 swaps this software
//! encoder for Media Foundation hardware encode behind the same
//! [`FrameSink`] trait.

use std::time::{Duration, Instant};

use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameType, IntraFramePeriod};
use openh264::formats::YUVBuffer;
use openh264::OpenH264API;

use crate::publisher::FrameSink;

pub struct Pattern {
    width: u32,
    height: u32,
    fps: u32,
    encoder: Encoder,
    started: Instant,
    deadline: Instant,
}

impl Pattern {
    pub fn new(width: u32, height: u32, fps: u32, bitrate_kbps: u32) -> Self {
        let api = OpenH264API::from_source();
        let cfg = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bitrate_kbps * 1000))
            .intra_frame_period(IntraFramePeriod::from_num_frames(fps))
            .usage_type(openh264::encoder::UsageType::ScreenContentRealTime);
        let encoder = Encoder::with_api_config(api, cfg).expect("openh264 encoder init");
        Self {
            width,
            height,
            fps,
            encoder,
            started: Instant::now(),
            deadline: Instant::now() + Duration::from_secs(3600 * 12),
        }
    }

    /// Test-only constructor with a finite duration.
    #[allow(dead_code)]
    pub fn with_duration(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        dur: Duration,
    ) -> Self {
        let mut p = Self::new(width, height, fps, bitrate_kbps);
        p.deadline = p.started + dur;
        p
    }
}

impl FrameSink for Pattern {
    fn produce(&mut self, now: Instant) -> Option<(Vec<u8>, Duration, bool)> {
        if now >= self.deadline {
            return None;
        }
        let t = now.duration_since(self.started).as_secs_f64();
        let yuv = render_pattern(self.width, self.height, t);
        let frame = YUVBuffer::from_vec(yuv, self.width as usize, self.height as usize);
        let encoded = self.encoder.encode(&frame).ok()?;

        let keyframe = matches!(encoded.frame_type(), FrameType::IDR | FrameType::I);
        let mut data = Vec::new();
        encoded.write_vec(&mut data);
        if data.is_empty() {
            return None;
        }
        // openh264's write_vec copies NAL payloads without start codes in
        // some paths; guarantee Annex-B framing str0m's packetizer expects.
        if !data.starts_with(&[0, 0, 0, 1]) {
            data = annexb_wrap(&data);
        }
        Some((data, Duration::from_secs_f64(t), keyframe))
    }

    fn width(&self) -> u32 {
        self.width
    }
    fn height(&self) -> u32 {
        self.height
    }
    fn fps(&self) -> u32 {
        self.fps
    }
}

/// Wraps raw NAL payloads (no start codes) into a single Annex-B access
/// unit. Splits an existing Annex-B stream into NALs and re-emits each
/// with a 4-byte start code, which is normalization-safe either way.
pub fn annexb_wrap(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 16);
    let mut starts: Vec<usize> = Vec::new();
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i);
            i += 3;
        } else if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 0 && data[i + 3] == 1 {
            starts.push(i);
            i += 4;
        } else {
            i += 1;
        }
    }
    if starts.is_empty() {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(data);
        return out;
    }
    for (idx, &s) in starts.iter().enumerate() {
        let sc_len = if data[s + 2] == 1 { 3 } else { 4 };
        let nal_start = s + sc_len;
        let nal_end = starts.get(idx + 1).copied().unwrap_or(data.len());
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&data[nal_start..nal_end]);
    }
    out
}

/// One YUV420 frame: horizontal gradient, a sweeping vertical bar, and a
/// top-left block that inverts every second so a frozen picture is obvious.
fn render_pattern(width: u32, height: u32, t: f64) -> Vec<u8> {
    let mut yuv = vec![16u8; (width * height * 3 / 2) as usize];
    let y_size = (width * height) as usize;
    let u_size = (width * height / 4) as usize;
    let bar_x = ((t * 0.25) % 1.0 * width as f64) as u32;
    let tick = (t as u64) % 2 == 0;

    for yy in 0..height {
        let row = yy as usize * width as usize;
        for xx in 0..width {
            let grad = (xx * 255 / width.max(1)) as u8;
            let mut v = 32u8.saturating_add(grad / 2);
            if xx.abs_diff(bar_x) < 8 {
                v = 235;
            }
            if xx < width / 4 && yy < height / 6 {
                v = if tick { 240 } else { 40 };
            }
            yuv[row + xx as usize] = v;
        }
    }
    let u_off = y_size;
    let v_off = y_size + u_size;
    for i in 0..u_size {
        let x = (i % (width / 2).max(1) as usize) as u32;
        yuv[u_off + i] = 90u8.saturating_add((x % 128) as u8 / 2);
        yuv[v_off + i] = 160u8.saturating_sub((x % 128) as u8 / 2);
    }
    yuv
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pattern_produces_keyframe_first() {
        let mut p = Pattern::with_duration(160, 90, 15, 800, Duration::from_secs(2));
        let now = Instant::now();
        let (data, _pts, keyframe) = p.produce(now).expect("first frame");
        assert!(keyframe, "first access unit must be IDR/I");
        assert!(!data.is_empty());
        assert!(data.windows(4).any(|w| w == [0, 0, 0, 1]), "Annex-B start code");
    }

    #[test]
    fn annexb_wrap_normalizes() {
        let raw = [0x67, 0x42, 0x00, 0x1e];
        let wrapped = annexb_wrap(&raw);
        assert_eq!(&wrapped[..4], &[0, 0, 0, 1]);
        let already = [0u8, 0, 0, 1, 0x67, 0x42];
        let out = annexb_wrap(&already);
        assert_eq!(&out[..6], &[0, 0, 0, 1, 0x67, 0x42]);
    }
}
