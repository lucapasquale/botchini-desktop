use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, E_ACCESSDENIED, HWND, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::HiDpi::{SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_capture::dxgi_duplication_api::{DxgiDuplicationApi, DxgiDuplicationFormat, Error};
use windows_capture::monitor::Monitor;

use crate::capture::{window_pid, Shared};
use crate::image::{draw_cursor, CursorImage};
use crate::window::WindowInfo;
use crate::BoxErr;

const COVERED_POLL: Duration = Duration::from_millis(50);
const SETTLE: Duration = Duration::from_millis(300);
const RETRY: Duration = Duration::from_millis(500);
const GIVE_UP: Duration = Duration::from_secs(10);
const FRAME_WAIT_MS: u32 = 100;
const NOT_ROTATED: i32 = 1;

pub struct ScreenCapture {
    stop: Arc<AtomicBool>,
    gave_up: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ScreenCapture {
    pub fn start(window: &WindowInfo, shared: Shared, covered: Arc<AtomicBool>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let gave_up = Arc::new(AtomicBool::new(false));
        let (hwnd, stopped, failed) = (window.hwnd, stop.clone(), gave_up.clone());
        let thread = std::thread::spawn(move || {
            if let Err(e) = run(HWND(hwnd as *mut _), &shared, &covered, &stopped) {
                crate::log_warn!("could not capture the screen: {e}");
                failed.store(true, Ordering::Relaxed);
            }
        });
        Self { stop, gave_up, thread: Some(thread) }
    }

    pub fn gave_up(&self) -> bool {
        self.gave_up.load(Ordering::Relaxed)
    }

    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|thread| thread.is_finished())
    }
}

impl Drop for ScreenCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if self.thread.take().is_some_and(|thread| thread.join().is_err()) {
            crate::log_warn!("the screen capture crashed");
        }
    }
}

pub fn check(window: &WindowInfo) -> Result<(), BoxErr> {
    let hwnd = window.hwnd;
    std::thread::spawn(move || {
        use_real_pixels();
        Screen::open(monitor_of(HWND(hwnd as *mut _))).map(drop)
    })
    .join()
    .unwrap_or_else(|_| Err("the screen capture crashed".into()))
}

fn run(window: HWND, shared: &Shared, covered: &AtomicBool, stop: &AtomicBool) -> Result<(), BoxErr> {
    use_real_pixels();
    let mut screen: Option<Screen> = None;
    let mut cursor = Cursor::default();
    let mut clear_at = Instant::now();
    let mut next = Instant::now();
    let mut failing_since: Option<Instant> = None;

    while !stop.load(Ordering::Relaxed) {
        if !unsafe { IsWindow(Some(window)) }.as_bool() {
            shared.closed.store(true, Ordering::Relaxed);
            return Ok(());
        }
        if !in_view(window) {
            covered.store(true, Ordering::Relaxed);
            screen = None;
            failing_since = None;
            clear_at = Instant::now() + SETTLE;
        }
        if Instant::now() < clear_at {
            std::thread::sleep(COVERED_POLL);
            continue;
        }
        covered.store(false, Ordering::Relaxed);

        let monitor = monitor_of(window);
        if screen.as_ref().is_some_and(|screen| screen.monitor != monitor) {
            screen = None;
        }
        if screen.is_none() {
            match Screen::open(monitor) {
                Ok(opened) => screen = Some(opened),
                Err(e) => {
                    if is_locked(&e) {
                        failing_since = None;
                    } else if failing_since.get_or_insert_with(Instant::now).elapsed() > GIVE_UP {
                        return Err(e);
                    }
                    std::thread::sleep(RETRY);
                    continue;
                }
            }
        }
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
        next = Instant::now() + shared.gap;
        match screen.as_mut().map(|screen| screen.grab(window, shared, &mut cursor)) {
            Some(Err(e)) => {
                if failing_since.get_or_insert_with(Instant::now).elapsed() > GIVE_UP {
                    return Err(e);
                }
                screen = None;
                std::thread::sleep(COVERED_POLL);
            }
            _ => failing_since = None,
        }
    }
    Ok(())
}

fn is_locked(error: &BoxErr) -> bool {
    matches!(error.downcast_ref(), Some(Error::WindowsError(e)) if e.code() == E_ACCESSDENIED)
}

fn use_real_pixels() {
    unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

fn monitor_of(window: HWND) -> HMONITOR {
    unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) }
}

fn is_cloaked(window: HWND) -> bool {
    let mut cloaked = 0u32;
    let _ = unsafe { DwmGetWindowAttribute(window, DWMWA_CLOAKED, (&raw mut cloaked).cast(), 4) };
    cloaked != 0
}

fn is_shown(window: HWND) -> bool {
    unsafe { IsWindowVisible(window).as_bool() && !IsIconic(window).as_bool() && !is_cloaked(window) }
}

fn bounds(window: HWND) -> RECT {
    let mut rect = RECT::default();
    let size = size_of::<RECT>() as u32;
    unsafe {
        if DwmGetWindowAttribute(window, DWMWA_EXTENDED_FRAME_BOUNDS, (&raw mut rect).cast(), size).is_err() {
            let _ = GetWindowRect(window, &mut rect);
        }
    }
    rect
}

fn overlap(a: &RECT, b: &RECT) -> Option<RECT> {
    let both = RECT {
        left: a.left.max(b.left),
        top: a.top.max(b.top),
        right: a.right.min(b.right),
        bottom: a.bottom.min(b.bottom),
    };
    (both.left < both.right && both.top < both.bottom).then_some(both)
}

fn in_view(window: HWND) -> bool {
    if !is_shown(window) {
        return false;
    }
    let area = bounds(window);
    let friendly = [window_pid(window), std::process::id()];
    let mut above = window;
    while let Ok(next) = unsafe { GetWindow(above, GW_HWNDPREV) } {
        above = next;
        if covers(above, &area, &friendly) {
            return false;
        }
    }
    true
}

fn covers(window: HWND, area: &RECT, friendly: &[u32]) -> bool {
    let style = WINDOW_EX_STYLE(unsafe { GetWindowLongPtrW(window, GWL_EXSTYLE) } as u32);
    !style.contains(WS_EX_TOPMOST)
        && !style.contains(WS_EX_TRANSPARENT)
        && is_shown(window)
        && !friendly.contains(&window_pid(window))
        && !(style.contains(WS_EX_LAYERED) && is_see_through(window))
        && overlap(&bounds(window), area).is_some()
}

fn is_see_through(window: HWND) -> bool {
    let (mut key, mut alpha, mut flags) = (COLORREF::default(), 255, LAYERED_WINDOW_ATTRIBUTES_FLAGS::default());
    unsafe { GetLayeredWindowAttributes(window, Some(&mut key), Some(&mut alpha), Some(&mut flags)) }.is_ok()
        && flags.contains(LWA_ALPHA)
        && alpha == 0
}

struct Screen {
    monitor: HMONITOR,
    area: RECT,
    duplication: DxgiDuplicationApi,
    started: bool,
}

impl Screen {
    fn open(monitor: HMONITOR) -> Result<Self, BoxErr> {
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        unsafe { GetMonitorInfoW(monitor, &mut info) }.ok()?;
        let duplication =
            DxgiDuplicationApi::new_options(Monitor::from_raw_hmonitor(monitor.0), &[DxgiDuplicationFormat::Bgra8])?;
        if duplication.duplication_desc().Rotation.0 > NOT_ROTATED {
            return Err("rotated monitors are not supported".into());
        }
        Ok(Self { monitor, area: info.rcMonitor, duplication, started: false })
    }

    fn grab(&mut self, window: HWND, shared: &Shared, cursor: &mut Cursor) -> Result<(), BoxErr> {
        let mut frame = match self.duplication.acquire_next_frame(FRAME_WAIT_MS) {
            Err(Error::Timeout) => return Ok(()),
            frame => frame?,
        };
        self.started |= frame.frame_info().LastPresentTime != 0;
        if !self.started || !in_view(window) {
            return Ok(());
        }
        let screen = RECT {
            right: self.area.right.min(self.area.left + frame.width() as i32),
            bottom: self.area.bottom.min(self.area.top + frame.height() as i32),
            ..self.area
        };
        let Some(crop) = overlap(&bounds(window), &screen) else { return Ok(()) };
        let mut buffer = frame.buffer_crop(
            (crop.left - screen.left) as u32,
            (crop.top - screen.top) as u32,
            (crop.right - screen.left) as u32,
            (crop.bottom - screen.top) as u32,
        )?;
        let (width, height) = (buffer.width() as usize, buffer.height() as usize);
        let pitch = buffer.row_pitch() as usize;
        shared.store(buffer.as_raw_buffer(), pitch, width, height, |bgra| {
            if let Some((image, x, y)) = cursor.current() {
                draw_cursor(bgra, width, height, image, x - crop.left, y - crop.top);
            }
        });
        Ok(())
    }
}

#[derive(Default)]
struct Cursor {
    handle: isize,
    image: Option<CursorImage>,
    hotspot: (i32, i32),
}

impl Cursor {
    fn current(&mut self) -> Option<(&CursorImage, i32, i32)> {
        let mut info = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
        unsafe { GetCursorInfo(&mut info) }.ok()?;
        if info.flags != CURSOR_SHOWING {
            return None;
        }
        if self.handle != info.hCursor.0 as isize {
            self.handle = info.hCursor.0 as isize;
            self.image = self.load(info.hCursor.into());
        }
        let at = info.ptScreenPos;
        Some((self.image.as_ref()?, at.x - self.hotspot.0, at.y - self.hotspot.1))
    }

    fn load(&mut self, icon: HICON) -> Option<CursorImage> {
        unsafe {
            let mut info = ICONINFO::default();
            GetIconInfo(icon, &mut info).ok()?;
            self.hotspot = (info.xHotspot as i32, info.yHotspot as i32);
            let colored = !info.hbmColor.is_invalid();
            let source = if colored { info.hbmColor } else { info.hbmMask };
            let mut bitmap = BITMAP::default();
            GetObjectW(source.into(), size_of::<BITMAP>() as i32, Some((&raw mut bitmap).cast()));
            let _ = DeleteObject(info.hbmMask.into());
            if colored {
                let _ = DeleteObject(info.hbmColor.into());
            }
            let (width, height) = (bitmap.bmWidth, if colored { bitmap.bmHeight } else { bitmap.bmHeight / 2 });
            Some(CursorImage {
                width: width as usize,
                height: height as usize,
                on_black: draw_icon(icon, width, height, 0)?,
                on_white: draw_icon(icon, width, height, 255)?,
            })
        }
    }
}

fn draw_icon(icon: HICON, width: i32, height: i32, background: u8) -> Option<Vec<u8>> {
    if width <= 0 || height <= 0 {
        return None;
    }
    let header = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    unsafe {
        let mut bits = std::ptr::null_mut();
        let bitmap = CreateDIBSection(None, &header, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        let dc = CreateCompatibleDC(None);
        let previous = SelectObject(dc, bitmap.into());
        let pixels = std::slice::from_raw_parts_mut(bits.cast::<u8>(), (width * height * 4) as usize);
        pixels.fill(background);
        let drawn = DrawIconEx(dc, 0, 0, icon, width, height, 0, None, DI_NORMAL);
        let _ = GdiFlush();
        let pixels = pixels.to_vec();
        SelectObject(dc, previous);
        let _ = DeleteDC(dc);
        let _ = DeleteObject(bitmap.into());
        drawn.ok().map(|()| pixels)
    }
}
