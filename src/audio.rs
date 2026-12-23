//! Turns captured PCM into a steady stream of 20 ms Opus packets.

use std::sync::mpsc::Sender;
use std::time::Duration;

use crate::publisher::Msg;
use crate::BoxErr;

pub const SAMPLE_RATE: u64 = 48_000;
pub const CHANNELS: usize = 2;
/// Samples per channel in one Opus packet (20 ms).
const PACKET: usize = 960;
/// How far the audio may fall behind the clock before silence fills the gap.
const MAX_LAG: u64 = SAMPLE_RATE / 10;
/// Lag left after filling a gap, so a late packet still fits.
const TARGET_LAG: u64 = SAMPLE_RATE / 25;
/// How far it may run ahead before the excess is dropped.
const MAX_LEAD: u64 = SAMPLE_RATE / 5;

/// Keeps captured audio on the session clock. An app that plays nothing may deliver no
/// samples at all, and sound cards drift from the system clock.
#[derive(Default)]
struct Timeline {
    buffer: Vec<i16>,
    /// Position of the start of `buffer`, in samples per channel since the session began.
    position: u64,
}

impl Timeline {
    fn push(&mut self, pcm: &[i16]) {
        self.buffer.extend_from_slice(pcm);
    }

    /// Next full packet and its position, given the current session time in samples.
    fn sync(&mut self, now: u64) {
        let end = self.position + (self.buffer.len() / CHANNELS) as u64;
        if end + MAX_LAG < now {
            let missing = (now - TARGET_LAG - end) as usize;
            self.buffer.resize(self.buffer.len() + missing * CHANNELS, 0);
        } else if end > now + MAX_LEAD {
            let excess = ((end - now) as usize * CHANNELS).min(self.buffer.len());
            self.buffer.drain(..excess);
        }
    }

    fn pop(&mut self) -> Option<(Vec<i16>, u64)> {
        if self.buffer.len() < PACKET * CHANNELS {
            return None;
        }
        let packet = self.buffer.drain(..PACKET * CHANNELS).collect();
        let position = self.position;
        self.position += PACKET as u64;
        Some((packet, position))
    }
}

pub struct AudioEncoder {
    timeline: Timeline,
    opus: opus::Encoder,
    out: Sender<Msg>,
}

impl AudioEncoder {
    pub fn new(out: Sender<Msg>) -> Result<Self, BoxErr> {
        let mut opus =
            opus::Encoder::new(SAMPLE_RATE as u32, opus::Channels::Stereo, opus::Application::Audio)?;
        opus.set_bitrate(opus::Bitrate::Bits(128_000))?;
        Ok(Self { timeline: Timeline::default(), opus, out })
    }

    /// Takes interleaved 48 kHz stereo samples (possibly none), and sends what is due at
    /// `elapsed` session time. `false` = nobody is listening anymore.
    pub fn push(&mut self, pcm: &[i16], elapsed: Duration) -> Result<bool, BoxErr> {
        self.timeline.push(pcm);
        self.timeline.sync((elapsed.as_secs_f64() * SAMPLE_RATE as f64) as u64);
        while let Some((packet, position)) = self.timeline.pop() {
            let data = self.opus.encode_vec(&packet, 4000)?;
            if self.out.send(Msg::Audio { data, position }).is_err() {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain(t: &mut Timeline) -> Vec<(bool, u64)> {
        std::iter::from_fn(|| t.pop()).map(|(p, at)| (p.iter().any(|&s| s != 0), at)).collect()
    }

    #[test]
    fn steady_audio_passes_untouched() {
        let mut t = Timeline::default();
        let mut packets = vec![];
        for i in 1..=100u64 {
            t.push(&[7; 480 * CHANNELS]);
            t.sync(i * 480);
            packets.extend(drain(&mut t));
        }
        assert_eq!(packets.len(), 50);
        assert!(packets.iter().enumerate().all(|(i, &(sound, at))| sound && at == i as u64 * 960));
    }

    #[test]
    fn silence_fills_gaps_and_sound_resumes_on_time() {
        let mut t = Timeline::default();
        t.sync(SAMPLE_RATE);
        let silent = drain(&mut t);
        assert!(silent.iter().all(|&(sound, _)| !sound));
        t.push(&[7; PACKET * CHANNELS]);
        t.sync(SAMPLE_RATE + 960);
        let (sound, at) = *drain(&mut t).last().unwrap();
        assert!(sound);
        assert!(SAMPLE_RATE.abs_diff(at) <= MAX_LAG);
    }

    #[test]
    fn a_fast_sound_card_does_not_pile_up_delay() {
        let mut t = Timeline::default();
        for i in 1..=1000u64 {
            t.push(&[7; 500 * CHANNELS]);
            t.sync(i * 480);
            drain(&mut t);
        }
        assert!(t.position <= 1000 * 480 + MAX_LEAD);
    }

    #[test]
    fn encodes_opus_packets() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut encoder = AudioEncoder::new(tx).unwrap();
        assert!(encoder.push(&[100; PACKET * CHANNELS * 2], Duration::from_millis(40)).unwrap());
        assert_eq!(rx.try_iter().count(), 2);
    }
}
