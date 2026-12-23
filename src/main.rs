//! Botchini desktop publisher — spike (steps 1–2).
//!
//! Publishes a synthetic H.264 test pattern over WHIP to the Botchini server
//! using a per-user stream key, so the capture→encode→WHIP path can be proven
//! end-to-end (the pattern shows up on the guild's screens page) before the
//! real Windows capture lands. `--capture` (Windows-only) enumerates and
//! captures real windows instead of the pattern.
//!
//! Audio is deliberately **not** in this spike: step 3 adds WASAPI process
//! loopback, which captures only the chosen app's audio (never the system
//! mix, so the user's Discord is never retransmitted).

mod logger;
mod metrics;
mod pattern;
mod publisher;
mod whip;

#[cfg(all(windows, feature = "capture"))]
mod capture;
#[cfg(all(windows, feature = "capture"))]
mod encoder;

use std::error::Error;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Parser;
use publisher::{FrameSink, Publisher};

#[derive(Debug, Parser)]
#[command(
    name = "botchini-desktop",
    about = "Publishes one window to Botchini over WHIP (spike: synthetic pattern)"
)]
struct Args {
    /// Full WHIP URL, e.g. https://botchini.example.com/api/whip
    /// Defaults to the production endpoint so a bare double-click/terminal
    /// run has a sensible target instead of dying at argument parsing.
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

    /// Frames per second of the test pattern.
    #[arg(long, default_value_t = 30)]
    fps: u32,

    /// Video bitrate target in kbps (CBR).
    #[arg(long, default_value_t = 6000)]
    bitrate_kbps: u32,

    /// Seconds to publish, then stop. 0 = until interrupted (or target closes).
    #[arg(long, default_value_t = 0)]
    duration_secs: u64,

    /// Windows only (--features capture): capture this window title substring
    /// instead of the test pattern. First match wins.
    #[arg(long)]
    window: Option<String>,

    /// Loki push endpoint (base URL, e.g. https://grafana-alloy.luca.codes).
    /// Falls back to BOTCHINI_LOKI_ENDPOINT. Unset = stderr-only logging.
    #[arg(long, env = "BOTCHINI_LOKI_ENDPOINT")]
    loki_endpoint: Option<String>,

    /// Prometheus remote-write endpoint (full URL). Falls back to
    /// BOTCHINI_PROM_ENDPOINT. Unset = metrics collected locally only.
    #[arg(long, env = "BOTCHINI_PROM_ENDPOINT")]
    prom_endpoint: Option<String>,

    /// Windows only: list capturable windows and exit.
    #[arg(long)]
    list_windows: bool,
}

fn main() -> ExitCode {
    // rustls needs an explicit process-default crypto provider when built
    // with `rustls-no-provider` (ureq). Without this the first HTTPS call
    // panics with "No CryptoProvider for Rustls".
    let _ = rustls::crypto::ring::default_provider().install_default();

    // Earliest possible trace: a pre-parse startup line in the log file.
    // A missing required argument (double-click, bare terminal run) kills
    // clap before Logger::init — without this, that failure is invisible.
    if let Some(path) = logger::default_log_file() {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let args: Vec<String> = std::env::args().collect();
            let _ = writeln!(
                f,
                "{{\"level\":\"info\",\"message\":\"process started: {}\",\"service\":\"botchini-desktop\"}}",
                args.join(" ").replace('\\', "\\\\").replace('"', "\\\"")
            );
        }
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // Last-resort surface: log it (stderr + file + Loki) before dying,
            // so a double-click failure is never silent.
            crate::log_error!("startup/publish failed: {e:#}");
            if let Some(l) = logger::Logger::get() {
                l.shutdown();
            }
            if let Some(m) = metrics::Metrics::get() {
                m.shutdown();
            }
            eprintln!("botchini-desktop: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn Error + Send + Sync>> {
    let args = Args::parse();

    // Observability first: structured logs (stderr + optional Loki) and
    // Prometheus remote-write are live before any publishing work, so even
    // a failed startup leaves a trace in Grafana.
    let _log = logger::Logger::init(args.loki_endpoint.clone());
    let metrics = metrics::Metrics::init(args.prom_endpoint.clone());
    crate::log_info!(
        "botchini-desktop starting (whip={}, window={:?})",
        args.whip_url,
        args.window
    );
    metrics.push();
    let source_label = if args.window.is_some() { "window" } else { "pattern" };
    metrics.set_stats(|s| {
        s.source = source_label.to_string();
        s.bitrate_kbps = args.bitrate_kbps;
    });

    #[cfg(all(windows, feature = "capture"))]
    if args.list_windows {
        return capture::list_windows().map_err(|e| e.into());
    }

    let key = match args.stream_key.clone().or_else(load_key_file) {
        Some(k) if !k.trim().is_empty() => k.trim().to_owned(),
        _ => {
            return Err(
                "no stream key: pass --stream-key, set BOTCHINI_STREAM_KEY, or create \
                 stream-key.txt next to the exe (mint one on your guild's screens page, \
                 OBS tab)"
                    .into(),
            )
        }
    };

    let (width, height) = parse_size(&args.size)?;
    let width = width.clamp(16, 3840) & !1;
    let height = height.clamp(16, 2160) & !1;

    let stop = Arc::new(AtomicBool::new(false));

    #[cfg(unix)]
    install_sigint(stop.clone());

    let started = Instant::now();
    let deadline = if args.duration_secs > 0 {
        Some(started + Duration::from_secs(args.duration_secs))
    } else {
        None
    };

    #[cfg(all(windows, feature = "capture"))]
    let mut sink: Box<dyn FrameSink> = if let Some(title) = &args.window {
        Box::new(capture::WindowCapture::new(title)?)
    } else {
        Box::new(pattern::Pattern::new(width, height, args.fps, args.bitrate_kbps))
    };
    #[cfg(not(all(windows, feature = "capture")))]
    let mut sink: Box<dyn FrameSink> =
        Box::new(pattern::Pattern::new(width, height, args.fps, args.bitrate_kbps));

    eprintln!(
        "publishing {}x{} @ {}fps, {:.1} Mbps CBR → {}",
        sink.width(),
        sink.height(),
        sink.fps(),
        args.bitrate_kbps as f64 / 1000.0,
        args.whip_url
    );

    let mut pubr = Publisher::new(&args.whip_url, &key, &args.stun)?;
    metrics.set_stats(|s| {
        s.streaming = true;
        s.width = sink.width();
        s.height = sink.height();
        s.fps = sink.fps();
    });
    crate::log_info!("publishing to {}", args.whip_url);
    let run_result = pubr.run(&mut *sink, stop, deadline);
    metrics.set_stats(|s| {
        s.streaming = false;
        s.frames_sent = pubr.frames_sent();
        s.keyframes_requested = pubr.keyframes_requested();
    });
    metrics.push();
    run_result?;

    let elapsed = started.elapsed();
    crate::log_info!(
        "stopped after {:.1}s ({} frames, {} keyframe requests)",
        elapsed.as_secs_f64(),
        pubr.frames_sent(),
        pubr.keyframes_requested()
    );
    if let Some(l) = logger::Logger::get() {
        l.shutdown();
    }
    metrics.shutdown();
    Ok(())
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

fn load_key_file() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let path = exe.parent()?.join("stream-key.txt");
    let text = std::fs::read_to_string(path).ok()?;
    let key = text.trim().to_owned();
    (!key.is_empty()).then_some(key)
}

/// Unix: flip `stop` on SIGINT/SIGTERM so the loop exits cleanly and the
/// WHIP DELETE goes out. On Windows the tray build owns lifecycle via IPC;
/// the console spike relies on Ctrl-C killing the process (the server
/// idles the room out a couple of minutes later either way).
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
        signal(2, handler as usize);
        signal(15, handler as usize);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sizes() {
        assert_eq!(parse_size("1280x720").unwrap(), (1280, 720));
        assert!(parse_size("720p").is_err());
        assert!(parse_size("axb").is_err());
    }
}
