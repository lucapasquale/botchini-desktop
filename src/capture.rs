//! Window listing, window and screen capture (Windows.Graphics.Capture).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::{BOOL, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    EnumDisplaySettingsW, GetMonitorInfoW, MonitorFromWindow, DEVMODEW, ENUM_CURRENT_SETTINGS, MONITORINFOEXW,
    MONITOR_DEFAULTTONEAREST,
};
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
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings, GraphicsCaptureItemType,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

use crate::image::{draw_bgra, fit, I420};
use crate::screen::ScreenCapture;
use crate::video::VideoSource;
use crate::window::{Target, WindowInfo};
use crate::BoxErr;

/// Copying a frame off the GPU is expensive, so the extra ones of a high refresh rate
/// monitor are skipped. Low enough to keep every frame at 60 Hz.
const MIN_FRAME_GAP: Duration = Duration::from_millis(12);

fn frame_gap(fps: u32) -> Duration {
    Duration::from_millis(360 / fps.max(1) as u64).max(MIN_FRAME_GAP)
}

#[derive(Clone, Copy)]
pub enum Size {
    UpTo(usize, usize),
    Exactly(usize, usize),
}

pub fn monitor_size(window: &WindowInfo) -> Option<(usize, usize)> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    let mut mode = DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
    unsafe {
        let monitor = MonitorFromWindow(HWND(window.hwnd as *mut _), MONITOR_DEFAULTTONEAREST);
        GetMonitorInfoW(monitor, (&raw mut info).cast()).ok().ok()?;
        EnumDisplaySettingsW(PCWSTR(info.szDevice.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode).ok().ok()?;
    }
    (mode.dmPelsWidth > 0 && mode.dmPelsHeight > 0)
        .then_some((mode.dmPelsWidth as usize, mode.dmPelsHeight as usize))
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
        let path = process_path(pid);
        let process = path.rsplit('\\').next().unwrap_or_default().to_owned();
        Some(WindowInfo { hwnd: hwnd.0 as isize, title, process, path, pid })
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

pub fn window_pid(hwnd: HWND) -> u32 {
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

fn process_path(pid: u32) -> String {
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
    String::from_utf16_lossy(&buf[..len as usize])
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
pub struct Shared {
    picture: Arc<Mutex<Picture>>,
    pub closed: Arc<AtomicBool>,
    pub gap: Duration,
}

impl Shared {
    pub fn store(&self, rows: &[u8], pitch: usize, width: usize, height: usize, finish: impl FnOnce(&mut [u8])) {
        let mut picture = self.picture.lock().unwrap();
        picture.bgra.clear();
        for row in rows.chunks(pitch).take(height) {
            picture.bgra.extend_from_slice(&row[..width * 4]);
        }
        finish(&mut picture.bgra);
        (picture.width, picture.height, picture.fresh) = (width, height, true);
    }
}

enum Control {
    Graphics(Option<CaptureControl<Handler, BoxErr>>),
    Screen { capture: ScreenCapture, target: Target, fps: u32 },
}

pub fn can_hide_border() -> bool {
    GraphicsCaptureApi::is_border_settings_supported().unwrap_or(false)
}

pub struct Capture {
    shared: Shared,
    control: Control,
    picture: Picture,
    size: Size,
}

impl Capture {
    pub fn start(target: &Target, size: Size, fps: u32) -> Result<Self, BoxErr> {
        let shared = Shared { gap: frame_gap(fps), ..Default::default() };
        let control = match target {
            Target::Window(window) => begin(Window::from_raw_hwnd(window.hwnd as *mut _), &shared),
            Target::Screen(screen) => begin(Monitor::from_raw_hmonitor(screen.monitor as *mut _), &shared),
        };
        let control = control.map_err(|e| format!("could not capture {}: {e}", target.title()))?;
        Ok(Self { shared, control: Control::Graphics(Some(control)), picture: Picture::default(), size })
    }

    pub fn start_on_screen(target: &Target, size: Size, fps: u32, covered: Arc<AtomicBool>) -> Self {
        let shared = Shared { gap: frame_gap(fps), ..Default::default() };
        let capture = ScreenCapture::start(target, shared.clone(), covered);
        let control = Control::Screen { capture, target: target.clone(), fps };
        Self { shared, control, picture: Picture::default(), size }
    }
}

fn begin<T>(item: T, shared: &Shared) -> Result<CaptureControl<Handler, BoxErr>, BoxErr>
where
    T: TryInto<GraphicsCaptureItemType> + Send + 'static,
{
    // Hiding the yellow border needs Windows 11, and asking for it before that is an error
    let border = if can_hide_border() { DrawBorderSettings::WithoutBorder } else { DrawBorderSettings::Default };
    let settings = Settings::new(
        item,
        CursorCaptureSettings::Default,
        border,
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        shared.clone(),
    );
    Ok(Handler::start_free_threaded(settings).map_err(|e| e.to_string())?)
}

impl VideoSource for Capture {
    fn update(&mut self, image: &mut Option<I420>, _elapsed: Duration) -> bool {
        if let Control::Screen { capture, target, fps } = &self.control
            && capture.gave_up()
        {
            match Self::start(target, self.size, *fps) {
                Ok(capture) => *self = capture,
                Err(e) => {
                    crate::log_warn!("{e}");
                    return false;
                }
            }
        }
        let finished = match &self.control {
            Control::Graphics(control) => control.as_ref().is_none_or(|c| c.is_finished()),
            Control::Screen { capture, .. } => capture.is_finished(),
        };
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
            let (w, h) = match self.size {
                Size::UpTo(max_w, max_h) => fit(*width, *height, max_w, max_h),
                Size::Exactly(w, h) => (w, h),
            };
            I420::black(w, h)
        });
        draw_bgra(bgra, *width, *height, image);
        true
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Control::Graphics(control) = &mut self.control
            && let Some(Err(e)) = control.take().map(|c| c.stop())
        {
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
        if self.last.is_some_and(|at| at.elapsed() < self.shared.gap) {
            return Ok(());
        }
        self.last = Some(Instant::now());

        let mut buffer = frame.buffer()?;
        let (width, height) = (buffer.width() as usize, buffer.height() as usize);
        let pitch = buffer.row_pitch() as usize;
        self.shared.store(buffer.as_raw_buffer(), pitch, width, height, |_| {});
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), BoxErr> {
        self.shared.closed.store(true, Ordering::Relaxed);
        Ok(())
    }
}
