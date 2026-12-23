//! One publishing session: starts the capture, the encoders and the publisher, and stops
//! them together.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(windows)]
use crate::audio::AudioEncoder;
use crate::pattern::{self, Pattern};
use crate::publisher::{Msg, Publisher, Stats};
use crate::video::{self, VideoConfig, VideoSource};
use crate::{metrics, BoxErr};

pub enum Source {
    Pattern { width: usize, height: usize },
    #[cfg(windows)]
    Window(crate::capture::WindowInfo),
}

pub struct Config {
    pub whip_url: String,
    pub stream_key: String,
    pub stun: Vec<String>,
    pub video: VideoConfig,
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
    // Separate from `session.stop`, since the threads also have to end when publishing fails
    let done = Arc::new(AtomicBool::new(false));

    // The capture starts first, so a window that can't be captured never opens a room
    let label = match &source {
        Source::Pattern { .. } => "pattern",
        #[cfg(windows)]
        Source::Window(_) => "window",
    };
    let video_source: Box<dyn VideoSource> = match &source {
        &Source::Pattern { width, height } => Box::new(Pattern { width, height }),
        #[cfg(windows)]
        Source::Window(window) => Box::new(crate::capture::WindowCapture::start(window)?),
    };

    let video = {
        let (keyframe, done, tx) = (keyframe.clone(), done.clone(), tx.clone());
        std::thread::spawn(move || {
            if let Err(e) = video::run(video_source, config.video, epoch, keyframe, done, tx.clone()) {
                let _ = tx.send(Msg::Failed(format!("video encoder: {e}")));
            }
        })
    };
    let audio = {
        let (session, done, tx) = (session.clone(), done.clone(), tx.clone());
        std::thread::spawn(move || {
            // The video goes on without audio, and the UI says so
            if let Err(e) = run_audio(source, epoch, done, tx, &session) {
                session.set_audio(Err(e.to_string()));
            }
        })
    };

    if let Some(m) = metrics::Metrics::get() {
        m.start_session(session.clone(), label, config.video);
    }
    let publisher =
        Publisher { whip_url: config.whip_url, stream_key: config.stream_key, stun: config.stun, epoch, keyframe };
    let deadline = config.duration.map(|d| epoch + d);
    let result = publisher.run(rx, tx, &session.stats, &session.stop, deadline);

    done.store(true, Ordering::Relaxed);
    let _ = video.join();
    let _ = audio.join();
    if let Some(m) = metrics::Metrics::get() {
        m.end_session();
    }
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
    result
}

fn run_audio(
    source: Source,
    epoch: Instant,
    done: Arc<AtomicBool>,
    tx: mpsc::Sender<Msg>,
    session: &Session,
) -> Result<(), BoxErr> {
    match source {
        Source::Pattern { .. } => {
            session.set_audio(Ok(()));
            pattern::beep(epoch, done, tx)
        }
        #[cfg(windows)]
        Source::Window(window) => {
            // Apps opened from the desktop are children of Explorer, so its audio would be
            // nearly everything, Discord included
            if window.process.eq_ignore_ascii_case("explorer.exe") {
                return Err("File Explorer windows are shared without sound".into());
            }
            let encoder = AudioEncoder::new(tx)?;
            crate::loopback::run(window.pid, epoch, done, encoder, || session.set_audio(Ok(())))
        }
    }
}
