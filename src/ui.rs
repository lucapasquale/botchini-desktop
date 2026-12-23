//! The app's window (plain Win32 controls): stream key, window list and a start button.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, GetSysColorBrush, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, COLOR_BTNFACE,
    DEFAULT_CHARSET, FW_NORMAL, OUT_DEFAULT_PRECIS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::Shell::{ShellExecuteW, NINF_KEY, NIN_BALLOONUSERCLICK, NIN_SELECT};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::capture::{list_windows, WindowInfo};
use crate::login::{self, Login};
use crate::session::{self, Config, Session, Source};
use crate::tray::{self, Instance, MenuIds, Tray};
use crate::update::{self, Update};
use crate::BoxErr;

const ID_REFRESH: usize = 1;
const ID_LIST: usize = 2;
const ID_START: usize = 3;
const ID_LOGIN: usize = 4;
const MENU: MenuIds = MenuIds { open: 10, stop: 11, startup: 12, quit: 13 };
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;
const ESCAPE: usize = IDCANCEL.0 as usize;
const REOPEN_DELAY: Duration = Duration::from_millis(300);
/// Posted by the session thread when it ends.
const WM_SESSION_ENDED: u32 = WM_APP + 1;
const WM_LOGIN_ENDED: u32 = WM_APP + 3;
const WM_UPDATED: u32 = WM_APP + 2;
const LISTBOX_ERROR: isize = -1;
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

struct Ui {
    window: HWND,
    key: HWND,
    login: HWND,
    refresh: HWND,
    list: HWND,
    start: HWND,
    status: HWND,
    windows: Vec<WindowInfo>,
    config: Box<dyn Fn(String) -> Config>,
    whip_url: String,
    running: Option<Running>,
    logging_in: Option<LoggingIn>,
    tray: Tray,
    instance: Option<Instance>,
    update: Option<Update>,
    hidden_at: Option<Instant>,
    /// Quitting was asked for while streaming: the app exits once the session is over.
    closing: bool,
}

struct LoggingIn {
    cancel: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<Result<Login, String>>,
}

struct Running {
    session: Arc<Session>,
    thread: std::thread::JoinHandle<Result<&'static str, String>>,
    title: String,
    live_since: Option<Instant>,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

/// Runs in the tray until the user quits. `config` builds a session's settings from
/// the stream key.
pub fn run(
    saved_key: Option<String>,
    whip_url: String,
    update_url: String,
    start_hidden: bool,
    config: Box<dyn Fn(String) -> Config>,
) -> Result<(), BoxErr> {
    let Some(single_instance) = Instance::acquire()? else {
        if !start_hidden {
            tray::open_running_instance();
        }
        return Ok(());
    };
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hIcon: tray::idle_icon()?,
            hbrBackground: GetSysColorBrush(COLOR_BTNFACE),
            lpszClassName: tray::WINDOW_CLASS,
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            return Err("could not register the window class".into());
        }

        let dpi = GetDpiForSystem() as i32;
        let px = move |v: i32| v * dpi / 96;
        let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
        let mut rect = windows::Win32::Foundation::RECT { left: 0, top: 0, right: px(520), bottom: px(476) };
        AdjustWindowRectEx(&mut rect, style, false, WS_EX_TOOLWINDOW)?;
        let window = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class.lpszClassName,
            w!("Botchini Desktop"),
            style,
            0,
            0,
            rect.right - rect.left,
            rect.bottom - rect.top,
            None,
            None,
            Some(instance.into()),
            None,
        )?;

        let font = CreateFontW(
            -px(14), 0, 0, 0, FW_NORMAL.0 as i32, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Segoe UI"),
        );
        let control = |class: PCWSTR, text: PCWSTR, style: u32, (x, y, w, h): (i32, i32, i32, i32), id: usize| {
            let border = if style & WS_BORDER.0 != 0 { WS_EX_CLIENTEDGE } else { WINDOW_EX_STYLE(0) };
            let hwnd = CreateWindowExW(
                border, class, text, WINDOW_STYLE(style & !WS_BORDER.0) | WS_CHILD | WS_VISIBLE,
                px(x), px(y), px(w), px(h), Some(window), Some(HMENU(id as *mut _)), Some(instance.into()), None,
            )?;
            SendMessageW(hwnd, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            windows::core::Result::Ok(hwnd)
        };
        let tab = WS_TABSTOP.0;
        control(w!("STATIC"), w!("Log in, or paste a stream key from your server's screens page"), 0, (16, 14, 488, 20), 0)?;
        let key = control(
            w!("EDIT"), w!(""), tab | WS_BORDER.0 | (ES_PASSWORD | ES_AUTOHSCROLL) as u32, (16, 36, 308, 28), 0,
        )?;
        let login = control(w!("BUTTON"), w!("Log in with Discord"), tab, (334, 36, 170, 28), ID_LOGIN)?;
        control(w!("STATIC"), w!("Window to share"), 0, (16, 82, 300, 20), 0)?;
        let refresh = control(w!("BUTTON"), w!("Refresh"), tab, (414, 74, 90, 28), ID_REFRESH)?;
        let list = control(
            w!("LISTBOX"), w!(""),
            tab | WS_BORDER.0 | WS_VSCROLL.0 | (LBS_NOTIFY | LBS_NOINTEGRALHEIGHT) as u32,
            (16, 108, 488, 250), ID_LIST,
        )?;
        let start = control(
            w!("BUTTON"), w!("Start streaming"), tab | BS_DEFPUSHBUTTON as u32, (16, 370, 488, 38), ID_START,
        )?;
        let status = control(w!("STATIC"), w!(""), SS_NOPREFIX_STYLE, (16, 418, 488, 50), 0)?;

        let mut ui = Ui {
            window, key, login, refresh, list, start, status, whip_url,
            windows: vec![], config, running: None, logging_in: None, tray: Tray::new(window)?,
            instance: Some(single_instance), update: None, hidden_at: None, closing: false,
        };
        let first_run = saved_key.is_none();
        if let Some(saved) = saved_key {
            SetWindowTextW(key, &HSTRING::from(saved))?;
        }
        ui.refresh();
        if !start_hidden {
            ui.open();
        }
        if first_run {
            ui.tray.notify("Botchini Desktop is in the tray", "Click its icon to pick a window. Right-click it to quit.");
        }
        UI.with(|cell| *cell.borrow_mut() = Some(ui));
        TASKBAR_CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), Ordering::Relaxed);
        install_update(window, update_url);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            if !IsDialogMessageW(window, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        UI.with(|cell| {
            if let Some(ui) = cell.borrow().as_ref() {
                ui.tray.remove();
            }
        });
    }
    Ok(())
}

/// Window titles in the status line are shown as they are, `&` included.
const SS_NOPREFIX_STYLE: u32 = 0x80;

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == tray::WM_TRAY && lparam.0 as u32 & 0xffff == WM_CONTEXTMENU {
        let streaming = UI.with(|cell| cell.try_borrow().is_ok_and(|ui| ui.as_ref().is_some_and(|ui| ui.running.is_some())));
        if let Err(e) = tray::show_menu(hwnd, &MENU, streaming) {
            crate::log_warn!("could not show the tray menu: {e}");
        }
        return LRESULT(0);
    }
    // Changing a control sends messages back here while the state is borrowed. None of
    // those is one of ours, so they go to the default handler
    let handled = UI.with(|cell| {
        let Ok(mut cell) = cell.try_borrow_mut() else { return false };
        let Some(ui) = cell.as_mut() else { return false };
        match msg {
            WM_COMMAND => {
                let (id, notification) = (wparam.0 & 0xffff, (wparam.0 >> 16) as u32);
                match (id, notification) {
                    (ID_REFRESH, BN_CLICKED) => ui.refresh(),
                    (ID_START, BN_CLICKED) => ui.toggle(),
                    (ESCAPE, BN_CLICKED) => ui.hide(),
                    (id, BN_CLICKED) if id == MENU.open => ui.open(),
                    (id, BN_CLICKED) if id == MENU.stop => ui.stop(),
                    (id, BN_CLICKED) if id == MENU.startup => ui.toggle_startup(),
                    (id, BN_CLICKED) if id == MENU.quit => ui.quit(),
                    (ID_LOGIN, BN_CLICKED) => ui.toggle_login(),
                    (ID_LIST, LBN_DBLCLK) if ui.running.is_none() && ui.logging_in.is_none() => ui.toggle(),
                    _ => return false,
                }
                true
            }
            WM_TIMER => {
                ui.show_progress();
                true
            }
            WM_SESSION_ENDED => {
                ui.session_ended();
                true
            }
            WM_LOGIN_ENDED => {
                ui.login_ended();
                true
            }
            WM_UPDATED => {
                ui.updated(unsafe { *Box::from_raw(lparam.0 as *mut Update) });
                true
            }
            WM_CLOSE => {
                ui.hide();
                true
            }
            WM_ACTIVATE if wparam.0 as u32 & 0xffff == WA_INACTIVE => {
                if ui.logging_in.is_none() {
                    ui.hide();
                }
                true
            }
            tray::WM_OPEN => {
                ui.open();
                true
            }
            tray::WM_TRAY => {
                match lparam.0 as u32 & 0xffff {
                    NIN_SELECT => ui.tray_clicked(),
                    NIN_KEYSELECT | NIN_BALLOONUSERCLICK => ui.open(),
                    _ => {}
                }
                true
            }
            _ if msg == TASKBAR_CREATED.load(Ordering::Relaxed) => {
                ui.tray.add();
                true
            }
            _ => false,
        }
    });
    if handled {
        LRESULT(0)
    } else {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }
}

fn install_update(window: HWND, url: String) {
    if url == "off" {
        return;
    }
    let notify = window.0 as isize;
    std::thread::spawn(move || loop {
        match update::install_latest(&url) {
            Ok(Some(update)) => {
                let update = LPARAM(Box::into_raw(Box::new(update)) as isize);
                let _ = unsafe { PostMessageW(Some(HWND(notify as *mut _)), WM_UPDATED, WPARAM(0), update) };
                return;
            }
            Ok(None) => {}
            Err(e) => crate::log_warn!("could not update: {e}"),
        }
        std::thread::sleep(update::CHECK_INTERVAL);
    });
}

impl Ui {
    fn set_status(&self, text: &str) {
        let _ = unsafe { SetWindowTextW(self.status, &HSTRING::from(text)) };
    }

    fn selected(&self) -> Option<&WindowInfo> {
        let index = unsafe { SendMessageW(self.list, LB_GETCURSEL, None, None) }.0;
        if index == LISTBOX_ERROR { None } else { self.windows.get(index as usize) }
    }

    fn is_open(&self) -> bool {
        unsafe { IsWindowVisible(self.window) }.as_bool()
    }

    fn open(&mut self) {
        if self.closing {
            return;
        }
        unsafe {
            if !self.is_open() {
                if self.running.is_none() {
                    self.list_windows();
                }
                if let Some(at) = self.tray.popup_position() {
                    let _ = SetWindowPos(self.window, None, at.x, at.y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
                }
                let _ = ShowWindow(self.window, SW_SHOW);
            }
            let _ = SetForegroundWindow(self.window);
        }
    }

    fn hide(&mut self) {
        if self.is_open() {
            let _ = unsafe { ShowWindow(self.window, SW_HIDE) };
            self.hidden_at = Some(Instant::now());
            self.restart_if_idle();
        }
    }

    fn tray_clicked(&mut self) {
        if self.hidden_at.is_none_or(|at| at.elapsed() > REOPEN_DELAY) {
            self.open();
        }
    }

    fn toggle_startup(&self) {
        if let Err(e) = tray::set_starts_with_windows(!tray::starts_with_windows()) {
            crate::log_warn!("could not change starting with Windows: {e}");
            self.tray.notify("Could not change Start with Windows", &e.message());
        }
    }

    fn stop(&self) {
        if let Some(running) = &self.running {
            running.session.stop.store(true, Ordering::Relaxed);
            let _ = unsafe { EnableWindow(self.start, false) };
            self.set_status("Stopping…");
        }
    }

    fn quit(&mut self) {
        self.closing = true;
        let _ = unsafe { ShowWindow(self.window, SW_HIDE) };
        match &self.running {
            // The room is closed on the server before the app goes away
            Some(_) => self.stop(),
            None => unsafe { PostQuitMessage(0) },
        }
    }

    fn refresh(&mut self) {
        self.list_windows();
        self.set_status("Pick a window and start streaming.");
    }

    fn list_windows(&mut self) {
        let selected = self.selected().map(|w| w.title.clone());
        self.windows = list_windows();
        unsafe {
            SendMessageW(self.list, LB_RESETCONTENT, None, None);
            for window in &self.windows {
                let line = HSTRING::from(format!("{}   ({})", window.title, window.process));
                SendMessageW(self.list, LB_ADDSTRING, None, Some(LPARAM(line.as_ptr() as isize)));
            }
            if let Some(index) = self.windows.iter().position(|w| Some(&w.title) == selected.as_ref()) {
                SendMessageW(self.list, LB_SETCURSEL, Some(WPARAM(index)), None);
            }
        }
    }

    fn typed_key(&self) -> String {
        let mut buf = [0u16; 512];
        let len = unsafe { GetWindowTextW(self.key, &mut buf) } as usize;
        String::from_utf16_lossy(&buf[..len]).trim().to_owned()
    }

    fn updated(&mut self, update: Update) {
        crate::log_info!("updated to {}", update.version);
        self.update = Some(update);
        self.restart_if_idle();
    }

    fn restart_if_idle(&mut self) {
        if self.running.is_some() || self.logging_in.is_some() || self.closing || self.is_open() {
            return;
        }
        let Some(update) = self.update.take() else { return };
        let key = self.typed_key();
        if !key.is_empty() && let Err(e) = crate::save_key(&key) {
            crate::log_warn!("could not save the stream key: {e}");
        }
        self.instance = None;
        match update.restart() {
            Ok(()) => {
                self.closing = true;
                unsafe { PostQuitMessage(0) }
            }
            Err(e) => {
                crate::log_warn!("could not restart: {e}");
                self.instance = Instance::acquire().ok().flatten();
                self.set_status(&format!("Updated to {}. Reopen the app to use it.", update.version));
            }
        }
    }

    fn toggle(&mut self) {
        if self.running.is_some() {
            return self.stop();
        }
        let key = self.typed_key();
        if key.is_empty() {
            return self.set_status("Log in with Discord first.");
        }
        let Some(window) = self.selected().cloned() else {
            return self.set_status("Pick a window from the list first.");
        };
        if let Err(e) = crate::save_key(&key) {
            crate::log_warn!("could not save the stream key: {e}");
        }

        let session = Arc::new(Session::default());
        let config = (self.config)(key);
        let title = window.title.clone();
        let thread = {
            let session = session.clone();
            // Window handles are plain numbers, but the type isn't allowed across threads
            let notify = self.window.0 as isize;
            std::thread::spawn(move || {
                let run = || session::run(config, Source::Window(window), &session).map_err(|e| e.to_string());
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
                    .unwrap_or_else(|_| Err("internal error, see botchini-desktop.log".into()));
                let _ = unsafe {
                    PostMessageW(Some(HWND(notify as *mut _)), WM_SESSION_ENDED, WPARAM(0), LPARAM(0))
                };
                result
            })
        };
        self.tray.set_live(Some(title.clone()));
        self.running = Some(Running { session, thread, title, live_since: None });
        self.set_streaming(true);
        self.set_status("Connecting…");
    }

    fn toggle_login(&mut self) {
        if let Some(logging_in) = &self.logging_in {
            return logging_in.cancel.store(true, Ordering::Relaxed);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let thread = {
            let cancel = cancel.clone();
            let whip_url = self.whip_url.clone();
            let notify = self.window.0 as isize;
            std::thread::spawn(move || {
                let run = || login::run(&whip_url, &cancel, open_browser).map_err(|e| e.to_string());
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
                    .unwrap_or_else(|_| Err("internal error, see botchini-desktop.log".into()));
                let _ = unsafe {
                    PostMessageW(Some(HWND(notify as *mut _)), WM_LOGIN_ENDED, WPARAM(0), LPARAM(0))
                };
                result
            })
        };
        self.logging_in = Some(LoggingIn { cancel, thread });
        self.set_logging_in(true);
        self.set_status("Finish logging in on your browser…");
    }

    fn set_logging_in(&self, logging_in: bool) {
        unsafe {
            for control in [self.key, self.start] {
                let _ = EnableWindow(control, !logging_in);
            }
            let label = if logging_in { w!("Cancel login") } else { w!("Log in with Discord") };
            let _ = SetWindowTextW(self.login, label);
        }
    }

    fn login_ended(&mut self) {
        let Some(logging_in) = self.logging_in.take() else { return };
        let result = logging_in.thread.join().unwrap_or_else(|_| Err("internal error".into()));
        self.set_logging_in(false);
        match result {
            Ok(login) => {
                let _ = unsafe { SetWindowTextW(self.key, &HSTRING::from(&login.stream_key)) };
                if let Err(e) = crate::save_key(&login.stream_key) {
                    crate::log_warn!("could not save the stream key: {e}");
                }
                self.open();
                self.set_status(&format!("Logged in as {} on {}. Pick a window and start streaming.", login.user, login.server));
            }
            Err(e) => {
                crate::log_warn!("login failed: {e}");
                self.set_status(&format!("Login failed: {e}."));
            }
        }
        self.restart_if_idle();
    }

    fn set_streaming(&self, streaming: bool) {
        unsafe {
            for control in [self.key, self.login, self.refresh, self.list] {
                let _ = EnableWindow(control, !streaming);
            }
            let _ = EnableWindow(self.start, true);
            let label = if streaming { w!("Stop streaming") } else { w!("Start streaming") };
            let _ = SetWindowTextW(self.start, label);
            // Only ticks during a session, so the idle app never wakes up
            if streaming {
                SetTimer(Some(self.window), 1, 1000, None);
            } else {
                let _ = KillTimer(Some(self.window), 1);
            }
        }
    }

    fn show_progress(&mut self) {
        let Some(running) = &mut self.running else { return };
        let stats = &running.session.stats;
        if running.session.stop.load(Ordering::Relaxed) || !stats.connected.load(Ordering::Relaxed) {
            return;
        }
        let live = running.live_since.get_or_insert_with(Instant::now).elapsed().as_secs();
        let audio = match &*running.session.audio.lock().unwrap() {
            None => "Audio is starting".to_string(),
            Some(Ok(())) => "With the app's audio".to_string(),
            Some(Err(e)) => format!("NO AUDIO: {e}"),
        };
        let text = format!(
            "LIVE {:02}:{:02}, {}x{}: {}\r\n{audio}",
            live / 60,
            live % 60,
            stats.width.load(Ordering::Relaxed),
            stats.height.load(Ordering::Relaxed),
            running.title,
        );
        self.set_status(&text);
    }

    fn session_ended(&mut self) {
        let Some(running) = self.running.take() else { return };
        let result = running.thread.join().unwrap_or_else(|_| Err("internal error".into()));
        if let Err(e) = &result {
            crate::log_error!("stream failed: {e}");
        }
        if self.closing {
            return unsafe { PostQuitMessage(0) };
        }
        self.tray.set_live(None);
        self.set_streaming(false);
        self.list_windows();
        let status = match result {
            Ok(reason) => format!("Stream ended: {reason}."),
            Err(e) => format!("Stream failed: {e}"),
        };
        self.set_status(&status);
        if !self.is_open() {
            self.tray.notify("Botchini Desktop", &status);
        }
        self.restart_if_idle();
    }
}

fn open_browser(url: &str) -> Result<(), BoxErr> {
    let result = unsafe { ShellExecuteW(None, w!("open"), &HSTRING::from(url), None, None, SW_SHOWNORMAL) };
    if result.0 as usize > 32 { Ok(()) } else { Err("could not open the browser".into()) }
}
