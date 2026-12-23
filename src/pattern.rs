//! Synthetic source (moving bar + beep), to prove the path to the server without a capture.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::audio::{AudioEncoder, CHANNELS, SAMPLE_RATE};
use crate::image::I420;
use crate::publisher::Msg;
use crate::video::VideoSource;
use crate::BoxErr;

pub struct Pattern {
    pub width: usize,
    pub height: usize,
}

impl VideoSource for Pattern {
    fn update(&mut self, image: &mut Option<I420>, elapsed: Duration) -> bool {
        *image = Some(render(self.width, self.height, elapsed.as_secs_f64()));
        true
    }
}

/// Horizontal gradient, a sweeping vertical bar, and a top-left block that inverts every
/// second so a frozen picture is obvious.
fn render(width: usize, height: usize, t: f64) -> I420 {
    let mut image = I420::black(width, height);
    let bar = ((t * 0.25).fract() * width as f64) as usize;
    let block = if t as u64 % 2 == 0 { 235 } else { 40 };
    let (luma, chroma) = image.data.split_at_mut(width * height);
    for (y, row) in luma.chunks_exact_mut(width).enumerate() {
        for (x, px) in row.iter_mut().enumerate() {
            *px = if x < width / 4 && y < height / 6 {
                block
            } else if x.abs_diff(bar) < 8 {
                235
            } else {
                32 + (x * 127 / width) as u8
            };
        }
    }
    let (u, v) = chroma.split_at_mut(width * height / 4);
    u.fill(110);
    v.fill(140);
    image
}

/// A short 440 Hz beep every second.
pub fn beep(epoch: Instant, stop: Arc<AtomicBool>, out: Sender<Msg>) -> Result<(), BoxErr> {
    let mut encoder = AudioEncoder::new(out)?;
    let mut sent = 0u64;
    while !stop.load(Ordering::Relaxed) {
        let elapsed = epoch.elapsed();
        let now = (elapsed.as_secs_f64() * SAMPLE_RATE as f64) as u64;
        let pcm: Vec<i16> = (sent..now)
            .flat_map(|i| {
                let on = i % SAMPLE_RATE < SAMPLE_RATE / 5;
                let phase = i as f64 * 440.0 * std::f64::consts::TAU / SAMPLE_RATE as f64;
                [if on { (phase.sin() * 8000.0) as i16 } else { 0 }; CHANNELS]
            })
            .collect();
        sent = now;
        if !encoder.push(&pcm, elapsed)? {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}
