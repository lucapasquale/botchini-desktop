//! Botchini desktop: shares one window, with only that app's audio, to the Botchini
//! server over WHIP, using a per-user stream key.
//!
//! Without arguments on Windows it opens the window picker. `--window` and `--pattern`
//! publish straight from the command line.

// A double-click must not open a console next to the app
#![windows_subsystem = "windows"]

#[cfg(any(windows, test))]
mod app_name;
mod audio;
mod bitrate;
#[cfg(windows)]
mod capture;
#[cfg(any(windows, test))]
mod grid;
mod image;
#[cfg(any(windows, test))]
mod league;
mod logger;
#[cfg(any(windows, test))]
mod login;
#[cfg(windows)]
mod loopback;
#[cfg(windows)]
mod mf;
mod pattern;
#[cfg(windows)]
mod picker;
mod publisher;
mod quality;
#[cfg(windows)]
mod screen;
mod session;
mod telemetry;
#[cfg(windows)]
mod theme;
#[cfg(windows)]
mod tray;
#[cfg(windows)]
mod ui;
#[cfg(any(windows, test))]
mod update;
mod video;
mod whip;
#[cfg(any(windows, test))]
mod window;

use std::error::Error;
use std::path::PathBuf;
use std::process::ExitCode;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use quality::{Quality, Resolution, MAX_FPS};
use session::{Config, Session, Source};
use video::VideoConfig;

#[cfg(windows)]
const SETTINGS: &str = "settings.json";

pub type BoxErr = Box<dyn Error + Send + Sync>;

#[derive(Debug, Clone, Parser)]
#[command(name = "botchini-desktop", version, about = "Shares one window to Botchini, with its audio")]
struct Args {
    /// Full WHIP URL, e.g. https://botchini.example.com/api/whip
    #[arg(long, env = "BOTCHINI_WHIP_URL", default_value = "https://botchini.luca.codes/api/whip")]
    whip_url: String,

    /// Per-user stream key (shown once on the screens page, OBS tab). Falls
    /// back to BOTCHINI_STREAM_KEY, then to a small config file next to the exe.
    #[arg(long, env = "BOTCHINI_STREAM_KEY")]
    stream_key: Option<String>,

    /// STUN URL for ICE. Repeatable.
    #[arg(long = "stun", default_value = "stun:stun.l.google.com:19302")]
    stun: Vec<String>,

    /// Test-pattern size: WIDTHxHEIGHT, e.g. 1280x720.
    #[arg(long, default_value = "1280x720")]
    size: String,

    /// Largest resolution to stream. Defaults to 1080p, or to the app's last choice.
    #[arg(long)]
    resolution: Option<Resolution>,

    /// Frames per second. Defaults to 60, or to the app's last choice.
    #[arg(long)]
    fps: Option<u32>,

    /// Windows only: capture the screen under the window, which has no yellow border on Windows 10.
    /// Notifications and overlays on top of the window show in the stream.
    #[arg(long)]
    hide_border: bool,

    /// Video bitrate target in kbps (CBR). Defaults to one that suits the resolution and fps.
    #[arg(long)]
    bitrate_kbps: Option<u32>,

    /// Seconds to publish, then stop. 0 = until interrupted (or target closes).
    #[arg(long, default_value_t = 0)]
    duration_secs: u64,

    /// Publish the synthetic test pattern (moving bar + beep) instead of a window.
    #[arg(long)]
    pattern: bool,

    /// Windows only: share the first window whose title contains this, without the UI.
    #[arg(long)]
    window: Option<String>,

    /// Where logs and stream metrics go, or `off`. Defaults to the server of the WHIP URL.
    #[arg(long, env = "BOTCHINI_TELEMETRY_URL")]
    telemetry_url: Option<String>,

    #[arg(long, env = "BOTCHINI_LOKI_ENDPOINT", hide = true)]
    loki_endpoint: Option<String>,

    #[arg(long, env = "BOTCHINI_PROM_ENDPOINT", hide = true)]
    prom_endpoint: Option<String>,

    /// Windows only: encode the video on the CPU, even with a GPU that can.
    #[arg(long)]
    cpu: bool,

    #[arg(long, hide = true)]
    media_foundation: bool,

    /// Windows only: where the app looks for its latest release when it opens, or `off`.
    #[cfg(windows)]
    #[arg(long, env = "BOTCHINI_UPDATE_URL", default_value = update::LATEST_RELEASE_URL)]
    update_url: String,

    /// Windows only: start in the tray, without opening the window.
    #[cfg(windows)]
    #[arg(long)]
    tray: bool,

    /// Windows only: list capturable windows and exit.
    #[arg(long)]
    list_windows: bool,
}

impl Args {
    fn telemetry_disabled(&self) -> bool {
        [&self.loki_endpoint, &self.prom_endpoint]
            .into_iter()
            .flatten()
            .any(|endpoint| endpoint.trim().eq_ignore_ascii_case("off"))
    }

    fn quality(&self, default: Quality) -> Quality {
        Quality {
            resolution: self.resolution.unwrap_or(default.resolution),
            fps: self.fps.unwrap_or(default.fps).clamp(1, MAX_FPS),
            hide_border: self.hide_border || default.hide_border,
        }
    }
}

fn main() -> ExitCode {
    // Being a windowed app, output only shows up when attached to the terminal it came from
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
    // ureq is built without a TLS crypto provider, so one has to be installed
    let _ = rustls::crypto::ring::default_provider().install_default();

    let args = Args::parse();
    logger::Logger::init();
    if !args.telemetry_disabled() {
        telemetry::init(telemetry::endpoint(args.telemetry_url.as_deref(), &args.whip_url));
    }
    std::panic::set_hook(Box::new(|info| crate::log_error!("panic: {info}")));
    crate::log_info!("botchini-desktop {} starting (whip={})", env!("CARGO_PKG_VERSION"), args.whip_url);

    let result = run(args);
    if let Err(e) = &result {
        crate::log_error!("failed: {e}");
    }
    telemetry::flush();
    if result.is_ok() { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

fn run(args: Args) -> Result<(), BoxErr> {
    #[cfg(windows)]
    if args.list_windows {
        for w in capture::list_windows() {
            println!("{:<28} {:<28} {}", w.process, app_name::of(&w).unwrap_or_default(), w.title);
        }
        return Ok(());
    }

    let key = args.stream_key.clone().or_else(load_key);
    telemetry::set_key(key.as_deref().map(str::trim).filter(|key| !key.is_empty()));
    let source = match (&args.window, args.pattern) {
        #[cfg(windows)]
        (Some(title), _) => Source::Window(
            capture::list_windows()
                .into_iter()
                .find(|w| w.title.contains(title.as_str()))
                .ok_or_else(|| format!("no window title contains '{title}'"))?,
        ),
        #[cfg(windows)]
        (None, false) => {
            let (whip_url, update_url) = (args.whip_url.clone(), args.update_url.clone());
            let (tray, quality) = (args.tray, args.quality(load_quality()));
            let config = Box::new(move |key, quality| config(&args, key, quality));
            return ui::run(key, whip_url, update_url, tray, quality, config);
        }
        _ => {
            let (width, height) = parse_size(&args.size)?;
            Source::Pattern {
                width: (width.clamp(16, 3840) & !1) as usize,
                height: (height.clamp(16, 2160) & !1) as usize,
            }
        }
    };

    let key = key.map(|k| k.trim().to_owned()).filter(|k| !k.is_empty()).ok_or(
        "no stream key: pass --stream-key, set BOTCHINI_STREAM_KEY, or create stream-key.txt \
         next to the app (log in from the app's window, or get one on your server's screens page)",
    )?;
    let session = Arc::new(Session::default());
    #[cfg(unix)]
    install_sigint(session.stop.clone());
    session::run(config(&args, key, args.quality(Quality::default())), source, &session)?;
    Ok(())
}

fn config(args: &Args, stream_key: String, quality: Quality) -> Config {
    Config {
        whip_url: args.whip_url.clone(),
        stream_key,
        stun: args.stun.clone(),
        video: VideoConfig {
            fps: quality.fps,
            bitrate_kbps: args.bitrate_kbps.map(|kbps| kbps.clamp(100, 50_000)),
            #[cfg(windows)]
            gpu: !args.cpu,
        },
        #[cfg(windows)]
        resolution: quality.resolution,
        #[cfg(windows)]
        hide_border: quality.hide_border,
        duration: (args.duration_secs > 0).then(|| Duration::from_secs(args.duration_secs)),
    }
}

fn parse_size(s: &str) -> Result<(u32, u32), Box<dyn Error + Send + Sync>> {
    let (w, h) = s
        .split_once('x')
        .ok_or_else(|| format!("bad --size '{s}', expected WIDTHxHEIGHT").to_string())?;
    Ok((
        w.trim().parse().map_err(|_| format!("bad width in '{s}'"))?,
        h.trim().parse().map_err(|_| format!("bad height in '{s}'"))?,
    ))
}

/// The stream key is kept next to the app.
fn key_path() -> Option<PathBuf> {
    beside_exe("stream-key.txt")
}

fn beside_exe(name: &str) -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.parent()?.join(name))
}

#[cfg(windows)]
fn load_quality() -> Quality {
    let settings = beside_exe(SETTINGS).and_then(|path| std::fs::read_to_string(path).ok()).unwrap_or_default();
    let saved = Quality::from_json(&serde_json::from_str(&settings).unwrap_or_default());
    Quality { hide_border: saved.hide_border && !capture::can_hide_border(), ..saved }
}

#[cfg(windows)]
fn save_quality(quality: Quality) -> std::io::Result<()> {
    std::fs::write(beside_exe(SETTINGS).ok_or(std::io::ErrorKind::NotFound)?, quality.to_json().to_string())
}

fn load_key() -> Option<String> {
    let key = std::fs::read_to_string(key_path()?).ok()?.trim().to_owned();
    (!key.is_empty()).then_some(key)
}

#[cfg(windows)]
fn save_key(key: &str) -> std::io::Result<()> {
    if load_key().as_deref() == Some(key) {
        return Ok(());
    }
    std::fs::write(key_path().ok_or(std::io::ErrorKind::NotFound)?, key)
}

#[cfg(windows)]
fn delete_key() -> std::io::Result<()> {
    match std::fs::remove_file(key_path().ok_or(std::io::ErrorKind::NotFound)?) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Unix: flip `stop` on SIGINT/SIGTERM so the loop exits cleanly and the
/// WHIP DELETE goes out.
#[cfg(unix)]
fn install_sigint(stop: Arc<AtomicBool>) {
    use std::sync::OnceLock;
    static FLAG: OnceLock<Arc<AtomicBool>> = OnceLock::new();
    let _ = FLAG.set(stop);
    extern "C" fn handler(_sig: i32) {
        if let Some(f) = FLAG.get() {
            f.store(true, Ordering::Relaxed);
        }
    }
    unsafe {
        unsafe extern "C" {
            fn signal(signum: i32, handler: usize) -> usize;
        }
        signal(2, handler as *const () as usize);
        signal(15, handler as *const () as usize);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_telemetry_options_still_turn_it_off() {
        let disabled = |args: &[&str]| Args::parse_from([&["app"], args].concat()).telemetry_disabled();
        assert!(disabled(&["--loki-endpoint", "off"]));
        assert!(disabled(&["--prom-endpoint", "OFF"]));
        assert!(!disabled(&["--loki-endpoint", "https://example.com"]));
        assert!(!disabled(&[]));
    }

    #[test]
    fn options_win_over_saved_quality() {
        let saved = Quality { resolution: Resolution::P720, fps: 15, hide_border: false };
        let quality = |args: &[&str]| Args::parse_from([&["app"], args].concat()).quality(saved);
        assert_eq!(quality(&[]), saved);
        assert_eq!(quality(&["--resolution", "source"]), Quality { resolution: Resolution::Source, ..saved });
        assert_eq!(quality(&["--fps", "500"]), Quality { fps: 60, ..saved });
        assert_eq!(quality(&["--hide-border"]), Quality { hide_border: true, ..saved });
    }

    #[test]
    fn parses_sizes() {
        assert_eq!(parse_size("1280x720").unwrap(), (1280, 720));
        assert!(parse_size("720p").is_err());
        assert!(parse_size("axb").is_err());
    }
}
