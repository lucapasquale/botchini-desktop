//! Window listing and capture (Windows.Graphics.Capture).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::{BOOL, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GetClassLongPtrW, GetClassNameW, GetWindowLongPtrW, GetWindowTextW,
    GetWindowThreadProcessId, IsWindowVisible, SendMessageTimeoutW, GCLP_HICON, GWL_EXSTYLE, HICON, ICON_BIG,
    ICON_SMALL2, SMTO_ABORTIFHUNG, WM_GETICON, WS_EX_TOOLWINDOW,
};
use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl};
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

use crate::image::{draw_bgra, fit, I420};
use crate::video::VideoSource;
use crate::BoxErr;

const MAX_WIDTH: usize = 1920;
const MAX_HEIGHT: usize = 1080;
/// Copying a frame off the GPU is expensive, so the extra ones of a high refresh rate
/// monitor are skipped. Low enough to keep every frame at 60 Hz.
const MIN_FRAME_GAP: Duration = Duration::from_millis(12);

#[derive(Clone, Debug)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub title: String,
    /// Executable name, like `chrome.exe`.
    pub process: String,
    /// Process that owns the window's content, and so its audio.
    pub pid: u32,
}

/// Windows that can be shared, the same ones the user sees in Alt+Tab.
pub fn list_windows() -> Vec<WindowInfo> {
    let mut handles: Vec<HWND> = Vec::new();
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&raw mut handles as isize)) };
    let own_pid = unsafe { GetCurrentProcessId() };
    handles.into_iter().filter_map(window_info).filter(|w| w.pid != own_pid).collect()
}

unsafe extern "system" fn collect(hwnd: HWND, out: LPARAM) -> BOOL {
    unsafe { (*(out.0 as *mut Vec<HWND>)).push(hwnd) };
    true.into()
}

fn window_info(hwnd: HWND) -> Option<WindowInfo> {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool()
            || GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0
        {
            return None;
        }
        // Suspended store apps and windows on other virtual desktops are "visible" but cloaked
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&raw mut cloaked).cast(), 4);
        if cloaked != 0 {
            return None;
        }
        let mut buf = [0u16; 512];
        let len = GetWindowTextW(hwnd, &mut buf) as usize;
        let title = String::from_utf16_lossy(&buf[..len]);
        if title.trim().is_empty() || class_name(hwnd) == "Progman" {
            return None;
        }
        let pid = content_pid(hwnd);
        Some(WindowInfo { hwnd: hwnd.0 as isize, title, process: process_name(pid), pid })
    }
}

pub fn window_icon(window: &WindowInfo) -> Option<HICON> {
    let hwnd = HWND(window.hwnd as *mut _);
    let ask = |kind: u32| {
        let mut icon = 0;
        unsafe {
            SendMessageTimeoutW(
                hwnd, WM_GETICON, WPARAM(kind as usize), LPARAM(0), SMTO_ABORTIFHUNG, 50, Some(&mut icon),
            )
        };
        icon
    };
    [ICON_BIG, ICON_SMALL2]
        .into_iter()
        .map(ask)
        .find(|&icon| icon != 0)
        .or_else(|| Some(unsafe { GetClassLongPtrW(hwnd, GCLP_HICON) }).filter(|&icon| icon != 0))
        .map(|icon| HICON(icon as *mut _))
}

fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
    String::from_utf16_lossy(&buf[..len])
}

fn window_pid(hwnd: HWND) -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid
}

/// Store apps live inside a frame that belongs to another process, which plays no sound.
fn content_pid(hwnd: HWND) -> u32 {
    let pid = window_pid(hwnd);
    if class_name(hwnd) != "ApplicationFrameWindow" {
        return pid;
    }
    let mut children: Vec<HWND> = Vec::new();
    let _ = unsafe { EnumChildWindows(Some(hwnd), Some(collect), LPARAM(&raw mut children as isize)) };
    children.into_iter().map(window_pid).find(|&child| child != 0 && child != pid).unwrap_or(pid)
}

fn process_name(pid: u32) -> String {
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    unsafe {
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let found =
            QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(process);
        if found.is_err() {
            return String::new();
        }
    }
    let path = String::from_utf16_lossy(&buf[..len as usize]);
    path.rsplit('\\').next().unwrap_or_default().to_owned()
}

/// Newest captured picture, packed BGRA.
#[derive(Default)]
struct Picture {
    bgra: Vec<u8>,
    width: usize,
    height: usize,
    fresh: bool,
}

#[derive(Clone, Default)]
struct Shared {
    picture: Arc<Mutex<Picture>>,
    closed: Arc<AtomicBool>,
}

pub struct WindowCapture {
    shared: Shared,
    control: Option<CaptureControl<Handler, BoxErr>>,
    picture: Picture,
}

impl WindowCapture {
    pub fn start(window: &WindowInfo) -> Result<Self, BoxErr> {
        // Hiding the yellow border needs Windows 11, and asking for it before that is an error
        let border = match GraphicsCaptureApi::is_border_settings_supported() {
            Ok(true) => DrawBorderSettings::WithoutBorder,
            _ => DrawBorderSettings::Default,
        };
        let shared = Shared::default();
        let settings = Settings::new(
            Window::from_raw_hwnd(window.hwnd as *mut _),
            CursorCaptureSettings::Default,
            border,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Default,
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            shared.clone(),
        );
        let control = Handler::start_free_threaded(settings)
            .map_err(|e| format!("could not capture the window: {e}"))?;
        Ok(Self { shared, control: Some(control), picture: Picture::default() })
    }
}

impl VideoSource for WindowCapture {
    fn update(&mut self, image: &mut Option<I420>, _elapsed: Duration) -> bool {
        let finished = self.control.as_ref().is_none_or(|c| c.is_finished());
        if finished || self.shared.closed.load(Ordering::Relaxed) {
            return false;
        }
        {
            // Swapping the buffers keeps the capture thread from waiting for the conversion
            let mut newest = self.shared.picture.lock().unwrap();
            if !newest.fresh {
                return true;
            }
            newest.fresh = false;
            std::mem::swap(&mut *newest, &mut self.picture);
        }
        let Picture { bgra, width, height, .. } = &self.picture;
        let image = image.get_or_insert_with(|| {
            let (w, h) = fit(*width, *height, MAX_WIDTH, MAX_HEIGHT);
            I420::black(w, h)
        });
        draw_bgra(bgra, *width, *height, image);
        true
    }
}

impl Drop for WindowCapture {
    fn drop(&mut self) {
        if let Some(Err(e)) = self.control.take().map(|c| c.stop()) {
            crate::log_warn!("stopping the capture: {e}");
        }
    }
}

struct Handler {
    shared: Shared,
    last: Option<Instant>,
}

impl GraphicsCaptureApiHandler for Handler {
    type Flags = Shared;
    type Error = BoxErr;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self { shared: ctx.flags, last: None })
    }

    fn on_frame_arrived(&mut self, frame: &mut Frame, _: InternalCaptureControl) -> Result<(), BoxErr> {
        if self.last.is_some_and(|at| at.elapsed() < MIN_FRAME_GAP) {
            return Ok(());
        }
        self.last = Some(Instant::now());

        let mut buffer = frame.buffer()?;
        let (width, height) = (buffer.width() as usize, buffer.height() as usize);
        let pitch = buffer.row_pitch() as usize;
        let rows = buffer.as_raw_buffer();

        let mut picture = self.shared.picture.lock().unwrap();
        picture.bgra.clear();
        for row in rows.chunks(pitch).take(height) {
            picture.bgra.extend_from_slice(&row[..width * 4]);
        }
        (picture.width, picture.height, picture.fresh) = (width, height, true);
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), BoxErr> {
        self.shared.closed.store(true, Ordering::Relaxed);
        Ok(())
    }
}
