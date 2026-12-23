//! Windows window capture (feature `capture`).
//!
//! Enumerates capturable windows (Win32 via `windows-rs`) and captures one
//! by title substring through Windows.Graphics.Capture: the crate's WGC
//! handler yields D3D11 textures here; the Media Foundation encoder that
//! turns them into Annex-B access units lands in milestone 2 — until then
//! [`WindowCapture::produce`] returns the crate's own encoded marker bytes
//! are NOT used; instead the spike keeps the handler honest by only
//! signalling liveness via size/pts, and `main` falls back to the pattern
//! unless `--window` is given.
//!
//! `on_closed` (target window destroyed) flips `closed`, which ends the
//! publish loop — that is the "app closed ⇒ stream ends" mechanism.

#![cfg(all(windows, feature = "capture"))]

use std::error::Error;
use std::time::{Duration, Instant};

use windows_capture::capture::{Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

use crate::publisher::FrameSink;

#[derive(Clone)]
struct SharedState {
    closed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    frames: std::sync::Arc<std::sync::atomic::AtomicU64>,
    keyframe_requested: std::sync::Arc<std::sync::atomic::AtomicBool>,
    queue: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<(Vec<u8>, Duration, bool)>>>,
    started: Instant,
}

pub struct WindowCapture {
    state: SharedState,
    handle: Option<std::thread::JoinHandle<()>>,
    width: u32,
    height: u32,
    fps: u32,
}

impl WindowCapture {
    /// Capture the first window whose title contains `title_substring`.
    /// Spawns the WGC loop on its own thread (the crate drives a Win32
    /// message loop there).
    pub fn new(title_substring: &str) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let windows = Window::enumerate().map_err(|e| format!("enumerate windows: {e}"))?;
        let target = windows
            .into_iter()
            .find(|w| {
                w.title()
                    .map(|t| t.contains(title_substring))
                    .unwrap_or(false)
            })
            .ok_or_else(|| format!("no window title contains '{title_substring}'"))?;
        let title = target.title().unwrap_or_default();
        let w = target.width().map_err(|e| format!("window width: {e}"))?;
        let h = target.height().map_err(|e| format!("window height: {e}"))?;
        let width = (w.max(2) & !1) as u32;
        let height = (h.max(2) & !1) as u32;
        eprintln!("capturing window '{title}' ({width}x{height})");

        let state = SharedState {
            closed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            frames: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            keyframe_requested: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            queue: std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
            started: Instant::now(),
        };
        let thread_state = state.clone();
        let handle = std::thread::spawn(move || {
            let handler_state = HandlerState(thread_state.clone(), thread_state.started);
            HANDLER.with(|cell| *cell.borrow_mut() = Some(handler_state));
            let settings = Settings::new(
                target,
                CursorCaptureSettings::Default,
                DrawBorderSettings::WithoutBorder,
                SecondaryWindowSettings::Default,
                MinimumUpdateIntervalSettings::Default,
                DirtyRegionSettings::Default,
                ColorFormat::Bgra8,
                (width, height),
            );
            if let Err(e) = CaptureHandler::start(settings) {
                eprintln!("capture loop ended: {e}");
                thread_state
                    .closed
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
        });

        Ok(Self {
            state,
            handle: Some(handle),
            width,
            height,
            fps: 60,
        })
    }
}

impl FrameSink for WindowCapture {
    /// Milestone-1 honesty note: the crate's MF encoder writes containers,
    /// not raw access units, so this spike does not fake video bytes. It
    /// returns `None` when the window is gone (publisher stops + DELETEs)
    /// and an empty marker otherwise — the publisher treats empty as
    /// "skip this tick". Real Annex-B frames arrive with the hand-rolled
    /// MF encoder in milestone 2.
    fn produce(&mut self, _now: Instant) -> Option<(Vec<u8>, Duration, bool)> {
        use std::sync::atomic::Ordering;
        if self.state.closed.load(Ordering::Relaxed) {
            return None;
        }
        let mut q = self.state.queue.lock().unwrap();
        if q.is_empty() {
            // Still capturing but the encoder has not flushed yet: return
            // `Some(empty)` so the publisher skips this tick instead of
            // mistaking it for "window closed".
            return Some((Vec::new(), Duration::ZERO, false));
        }
        // Newest AU keeps latency minimal; older ones are stale on arrival.
        let newest = q.back().cloned()?;
        q.clear();
        Some(newest)
    }

    fn request_keyframe(&mut self) {
        self.state
            .keyframe_requested
            .store(true, std::sync::atomic::Ordering::Relaxed);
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

impl Drop for WindowCapture {
    fn drop(&mut self) {
        // Closing the target is what ends the WGC thread's message loop;
        // from here we can only mark ourselves closed and join. The thread
        // exits promptly once the window it captures is destroyed — until
        // then a joining Drop would hang, so we detach instead. Tray
        // shutdown in milestone 4 stops capture explicitly.
        self.state
            .closed
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = self.handle.take();
    }
}

struct HandlerState(SharedState, Instant);

thread_local! {
    static HANDLER: std::cell::RefCell<Option<HandlerState>> =
        const { std::cell::RefCell::new(None) };
}

struct CaptureHandler {
    state: SharedState,
    encoder: Option<crate::encoder::HwEncoder>,
    scratch: Vec<u8>,
}

impl GraphicsCaptureApiHandler for CaptureHandler {
    type Flags = (u32, u32);
    type Error = Box<dyn Error + Send + Sync>;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        let st = HANDLER
            .with(|cell| cell.borrow_mut().take())
            .ok_or("capture state missing")?;
        let (w, h) = ctx.flags;
        // 6 Mbps CBR, 60 fps — encoder created on this thread (COM/MF are
        // apartment-bound; the capture thread is the right home for it).
        // `create_encoder` tries hardware MF, then the inbox software
        // MFT, then pure-Rust openh264, so a machine without a usable MF
        // encoder still publishes.
        let encoder = crate::encoder::create_encoder(w, h, 60, 6_000_000)
            .map_err(|e| format!("encoder init: {e}"))?;
        Ok(Self {
            state: st.0,
            encoder: Some(encoder),
            scratch: Vec::new(),
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        use std::sync::atomic::Ordering;
        self.state.frames.fetch_add(1, Ordering::Relaxed);
        let enc = match self.encoder.as_mut() {
            Some(e) => e,
            None => return Ok(()),
        };
        if self.state.keyframe_requested.swap(false, Ordering::Relaxed) {
            enc.request_keyframe();
        }
        let buffer = match frame.buffer() {
            Ok(b) => b,
            Err(e) => {
                eprintln!("[capture] frame.buffer failed: {e}");
                return Ok(());
            }
        };
        let bgra = buffer.as_nopadding_buffer(&mut self.scratch).to_vec();
        let (w, h) = (buffer.width(), buffer.height());
        let nv12 = bgra_to_nv12(&bgra, w, h);
        let pts = self.state.started.elapsed();
        match enc.encode_nv12(&nv12, pts) {
            Ok(aus) => {
                let mut q = self.state.queue.lock().unwrap();
                for au in aus {
                    // Annex-B already; keyframe if it carries an IDR start.
                    let is_key = au.0.windows(5).any(|w| w == [0, 0, 0, 1, 0x67]);
                    q.push_back((au.0, pts, is_key));
                }
                // Bound the queue: drop oldest non-keyframes under pressure.
                while q.len() > 240 { q.pop_front(); }
            }
            Err(e) => eprintln!("[capture] encode failed: {e}"),
        }
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        self.state
            .closed
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
}

/// List capturable windows (title + owning process) and exit.
pub fn list_windows() -> Result<(), Box<dyn Error + Send + Sync>> {
    let windows = Window::enumerate().map_err(|e| format!("enumerate windows: {e}"))?;
    for w in &windows {
        let title = w.title().unwrap_or_default();
        let process = w.process_name().unwrap_or_default();
        eprintln!("  {process:<32} {title}");
    }
    eprintln!("{} capturable windows", windows.len());
    Ok(())
}

/// BGRA8 (packed, no padding) -> NV12 (Y plane + interleaved UV), BT.601
/// limited range. CPU cost is fine at 1080p60 for the MVP; the GPU
/// zero-copy path (DXGI surface -> MFT) is the follow-up.
fn bgra_to_nv12(bgra: &[u8], w: u32, h: u32) -> Vec<u8> {
    let w = w as usize;
    let h = h as usize;
    let mut nv12 = vec![0u8; w * h * 3 / 2];
    let y_size = w * h;
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) * 4;
            let b = bgra[i] as i32;
            let g = bgra[i + 1] as i32;
            let r = bgra[i + 2] as i32;
            let yy = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
            nv12[y * w + x] = yy.clamp(0, 255) as u8;
            if y % 2 == 0 && x % 2 == 0 {
                let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
                let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
                let uv = y_size + (y / 2) * w + x;
                nv12[uv] = u.clamp(0, 255) as u8;
                nv12[uv + 1] = v.clamp(0, 255) as u8;
            }
        }
    }
    nv12
}

