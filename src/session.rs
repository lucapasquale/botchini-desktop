//! One publishing session: starts the capture, the encoders and the publisher, and stops
//! them together.

#[cfg(windows)]
use std::cell::RefCell;
#[cfg(windows)]
use std::sync::atomic::AtomicU32;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use crate::audio::AudioEncoder;
use crate::bitrate;
#[cfg(windows)]
use crate::loopback::Apps;
use crate::pattern::{self, Pattern};
use crate::publisher::{Msg, Publisher, Stats};
use crate::video::{self, VideoConfig, VideoSource};
#[cfg(windows)]
use crate::window::Target;
use crate::{telemetry, BoxErr};

#[cfg(not(windows))]
pub const CANCELED: &str = "canceled";
#[cfg(windows)]
const DISCORD_CHECK: Duration = Duration::from_secs(1);

pub enum Source {
    Pattern { width: usize, height: usize },
    #[cfg(windows)]
    Share(crate::window::Target),
    #[cfg(not(windows))]
    Share(crate::platform::Share),
}

pub struct Config {
    pub whip_url: String,
    pub stream_key: String,
    pub stun: Vec<String>,
    pub video: VideoConfig,
    pub resolution: crate::quality::Resolution,
    #[cfg(windows)]
    pub hide_border: bool,
    /// Stops by itself after this long.
    pub duration: Option<Duration>,
}

/// What the UI shows and controls while a session runs.
#[derive(Default)]
pub struct Session {
    pub stop: Arc<AtomicBool>,
    pub stats: Stats,
    /// `Ok` once the audio flows, `Err` with the reason there is none.
    pub audio: Mutex<Option<Result<(), String>>>,
    #[cfg(windows)]
    pub title: Mutex<Option<String>>,
    #[cfg(windows)]
    pub covered: Arc<AtomicBool>,
}

impl Session {
    fn set_audio(&self, state: Result<(), String>) {
        if let Err(e) = &state {
            crate::log_error!("no audio: {e}");
        }
        *self.audio.lock().unwrap() = Some(state);
    }
}

/// Publishes until the source ends or the session is stopped. Returns why it ended.
pub fn run(config: Config, source: Source, session: &Arc<Session>) -> Result<&'static str, BoxErr> {
    let (tx, rx) = mpsc::channel();
    let epoch = Instant::now();
    let keyframe = Arc::new(AtomicBool::new(true));
    let bitrate = Arc::new(bitrate::Shared::default());
    // Separate from `session.stop`, since the threads also have to end when publishing fails
    let done = Arc::new(AtomicBool::new(false));

    // The capture starts first, so a window that can't be captured never opens a room
    #[cfg(windows)]
    let audio_pid = Arc::new(AtomicU32::new(match &source {
        Source::Share(Target::Window(window)) => window.pid,
        _ => 0,
    }));
    let app = match &source {
        Source::Pattern { .. } => None,
        #[cfg(windows)]
        Source::Share(Target::Window(window)) => crate::app_name::of(window),
        #[cfg(windows)]
        Source::Share(Target::Screen(_)) => None,
        #[cfg(not(windows))]
        Source::Share(share) => share.app(),
    };
    let video_source: Box<dyn VideoSource> = match &source {
        &Source::Pattern { width, height } => Box::new(Pattern { width, height }),
        #[cfg(windows)]
        Source::Share(target) => capture_target(target, &config, session, &audio_pid)?,
        #[cfg(not(windows))]
        Source::Share(share) => {
            crate::platform::capture(share, config.resolution.limit(), config.video.fps, &session.stop)?
        }
    };

    let video = {
        let (keyframe, bitrate, done, tx) = (keyframe.clone(), bitrate.clone(), done.clone(), tx.clone());
        std::thread::spawn(move || {
            if let Err(e) = video::run(video_source, config.video, epoch, keyframe, bitrate, done, tx.clone()) {
                let _ = tx.send(Msg::Failed(format!("video encoder: {e}")));
            }
        })
    };
    let audio = {
        let (session, done, tx) = (session.clone(), done.clone(), tx.clone());
        std::thread::spawn(move || {
            // The video goes on without audio, and the UI says so
            let result = run_audio(
                source,
                epoch,
                done,
                tx,
                &session,
                #[cfg(windows)]
                &audio_pid,
            );
            if let Err(e) = result {
                session.set_audio(Err(e.to_string()));
            }
        })
    };

    telemetry::start_session(session.clone());
    let publisher = Publisher {
        whip_url: config.whip_url,
        stream_key: config.stream_key,
        app,
        stun: config.stun,
        epoch,
        keyframe,
        bitrate,
    };
    let deadline = config.duration.map(|d| epoch + d);
    let result = publisher.run(rx, tx, &session.stats, &session.stop, deadline);

    done.store(true, Ordering::Relaxed);
    let _ = video.join();
    let _ = audio.join();
    let stats = &session.stats;
    crate::log_info!(
        "session ended after {:.1}s: {} ({} video frames, {} audio packets, {} keyframe requests)",
        epoch.elapsed().as_secs_f64(),
        match &result {
            Ok(reason) => reason.to_string(),
            Err(e) => format!("error: {e}"),
        },
        stats.video_frames.load(Ordering::Relaxed),
        stats.audio_packets.load(Ordering::Relaxed),
        stats.keyframe_requests.load(Ordering::Relaxed),
    );
    telemetry::end_session();
    result
}

#[cfg(windows)]
fn capture_target(
    target: &Target,
    config: &Config,
    session: &Arc<Session>,
    audio_pid: &Arc<AtomicU32>,
) -> Result<Box<dyn VideoSource>, BoxErr> {
    use crate::capture::{list_windows, monitor_size, Capture, Size};

    let (fps, limit) = (config.video.fps, config.resolution.limit());
    let on_screen = config.hide_border
        && crate::screen::check(target)
            .inspect_err(|e| crate::log_warn!("could not hide the border: {e}"))
            .is_ok();
    let covered = session.covered.clone();
    let capture = move |target: &Target, size| {
        if on_screen {
            return Ok(Capture::start_on_screen(target, size, fps, covered.clone()));
        }
        Capture::start(target, size, fps)
    };
    let window = match target {
        Target::Window(window) if crate::league::is_league(window) => window,
        _ => return Ok(Box::new(capture(target, Size::UpTo(limit.0, limit.1))?)),
    };
    let (session, audio_pid) = (session.clone(), audio_pid.clone());
    let (width, height) = config.resolution.canvas(monitor_size(window).unwrap_or((1920, 1080)));
    Ok(Box::new(crate::league::LeagueCapture::start(
        window,
        Box::new(list_windows),
        Box::new(move |window| Ok(Box::new(capture(&Target::Window(window.clone()), Size::Exactly(width, height))?))),
        Box::new(move |window| {
            audio_pid.store(window.pid, Ordering::Relaxed);
            *session.title.lock().unwrap() = Some(window.title.clone());
        }),
    )?))
}

fn run_audio(
    source: Source,
    epoch: Instant,
    done: Arc<AtomicBool>,
    tx: mpsc::Sender<Msg>,
    session: &Session,
    #[cfg(windows)] audio_pid: &AtomicU32,
) -> Result<(), BoxErr> {
    match source {
        Source::Pattern { .. } => {
            session.set_audio(Ok(()));
            pattern::beep(epoch, done, tx)
        }
        #[cfg(windows)]
        // Apps opened from the desktop are children of Explorer, so its audio would be
        // nearly everything, Discord included
        Source::Share(Target::Window(window)) if window.process.eq_ignore_ascii_case("explorer.exe") => {
            Err("File Explorer windows are shared without sound".into())
        }
        #[cfg(windows)]
        Source::Share(Target::Window(_)) => {
            share_audio(epoch, &done, tx, session, || Ok(Apps::Only(audio_pid.load(Ordering::Relaxed))))
        }
        #[cfg(windows)]
        Source::Share(Target::Screen(_)) => {
            let find = || crate::discord::running().map(|pid| Apps::Except(pid.unwrap_or(std::process::id())));
            let mut found = (Instant::now(), find());
            share_audio(epoch, &done, tx, session, move || {
                if found.0.elapsed() > DISCORD_CHECK {
                    found = (Instant::now(), find());
                }
                found.1.clone()
            })
        }
        #[cfg(not(windows))]
        Source::Share(share) => {
            let mut encoder = AudioEncoder::new(tx)?;
            let stop = || done.load(Ordering::Relaxed);
            crate::platform::record(&share, epoch, stop, &mut encoder, || session.set_audio(Ok(())))
        }
    }
}

#[cfg(windows)]
fn share_audio(
    epoch: Instant,
    done: &AtomicBool,
    tx: mpsc::Sender<Msg>,
    session: &Session,
    apps: impl FnMut() -> Result<Apps, String>,
) -> Result<(), BoxErr> {
    let apps = RefCell::new(apps);
    let wanted = || (apps.borrow_mut())();
    let mut encoder = AudioEncoder::new(tx)?;
    while !done.load(Ordering::Relaxed) {
        let current = wanted();
        let stop = || done.load(Ordering::Relaxed) || wanted() != current;
        let started = || session.set_audio(Ok(()));
        let result = match current.clone() {
            Ok(apps) => crate::loopback::run(apps, epoch, stop, &mut encoder, started),
            Err(e) => Err(e.into()),
        };
        match result {
            Ok(()) if !stop() => return Ok(()),
            Ok(()) => {}
            Err(e) => {
                session.set_audio(Err(e.to_string()));
                while !stop() {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
    Ok(())
}
