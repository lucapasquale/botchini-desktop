use clap::ValueEnum;
use serde_json::{json, Value};

use crate::image::fit;

pub const MAX_FPS: u32 = 60;
#[cfg(windows)]
pub const FRAME_RATES: [u32; 3] = [15, 30, 60];

#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
pub enum Resolution {
    #[value(name = "720p")]
    P720,
    #[value(name = "1080p")]
    P1080,
    Source,
}

impl Resolution {
    pub fn limit(self) -> (usize, usize) {
        match self {
            Self::P720 => (1280, 720),
            Self::P1080 => (1920, 1080),
            Self::Source => (3840, 2160),
        }
    }

    pub fn canvas(self, monitor: (usize, usize)) -> (usize, usize) {
        let (width, height) = self.limit();
        match self {
            Self::Source => fit(monitor.0, monitor.1, width, height),
            _ => (width, height),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Quality {
    pub resolution: Resolution,
    pub fps: u32,
    pub hide_border: bool,
}

impl Default for Quality {
    fn default() -> Self {
        Self { resolution: Resolution::P1080, fps: 60, hide_border: false }
    }
}

impl Quality {
    pub fn from_json(settings: &Value) -> Self {
        let default = Self::default();
        Self {
            resolution: settings["resolution"]
                .as_str()
                .and_then(|name| Resolution::from_str(name, true).ok())
                .unwrap_or(default.resolution),
            fps: settings["fps"]
                .as_u64()
                .filter(|fps| (1..=MAX_FPS as u64).contains(fps))
                .map_or(default.fps, |fps| fps as u32),
            hide_border: settings["hide_border"].as_bool().unwrap_or(default.hide_border),
        }
    }

    pub fn to_json(self) -> Value {
        let resolution = self.resolution.to_possible_value().map(|value| value.get_name().to_owned());
        json!({ "resolution": resolution, "fps": self.fps, "hide_border": self.hide_border })
    }
}

pub fn bitrate_kbps(width: usize, height: usize, fps: u32) -> u32 {
    let base = match fps {
        ..=15 => 4500.0,
        16..=30 => 6000.0,
        _ => 8000.0,
    };
    let area = (width * height) as f64 / (1920.0 * 1080.0);
    (base * area.powf(0.75)).clamp(1000.0, 16_000.0) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_survive_a_round_trip() {
        for (resolution, hide_border) in
            [(Resolution::P720, true), (Resolution::P1080, false), (Resolution::Source, true)]
        {
            let quality = Quality { resolution, fps: 15, hide_border };
            assert_eq!(Quality::from_json(&quality.to_json()), quality);
        }
    }

    #[test]
    fn unusable_settings_fall_back_to_1080p60() {
        let default = Quality { resolution: Resolution::P1080, fps: 60, hide_border: false };
        for settings in [Value::Null, json!({ "resolution": "8k", "fps": 0 }), json!({ "resolution": 1, "fps": "30" })] {
            assert_eq!(Quality::from_json(&settings), default);
        }
    }

    #[test]
    fn source_follows_the_monitor_up_to_4k() {
        assert_eq!(Resolution::Source.canvas((2560, 1440)), (2560, 1440));
        assert_eq!(Resolution::Source.canvas((7680, 4320)), (3840, 2160));
        assert_eq!(Resolution::P720.canvas((2560, 1440)), (1280, 720));
    }

    #[test]
    fn bitrate_grows_with_the_picture() {
        assert_eq!(bitrate_kbps(1920, 1080, 30), 6000);
        assert_eq!(bitrate_kbps(1920, 1080, 60), 8000);
        assert!(bitrate_kbps(1280, 720, 60) < 8000);
        assert_eq!(bitrate_kbps(3840, 2160, 60), 16_000);
        assert_eq!(bitrate_kbps(16, 16, 15), 1000);
    }
}
