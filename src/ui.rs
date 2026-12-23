//! The app's window (plain Win32 controls): Discord login, then window picker and a start button.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::HFONT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus};
use windows::Win32::UI::Shell::{ShellExecuteW, NINF_KEY, NIN_BALLOONUSERCLICK, NIN_SELECT};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::capture::list_windows;
use crate::login::{self, Login};
use crate::session::{self, Config, Session, Source};
use crate::theme::{self, px, Kind};
use crate::tray::{self, Instance, MenuIds, Tray};
use crate::update::{self, Update};
use crate::whip::KEY_REFUSED;
use crate::{picker, BoxErr};

const ID_START: usize = IDOK.0 as usize;
const ID_LIST: usize = 5;
const ID_REFRESH: usize = 3;
const ID_LOGIN: usize = 4;
const MENU: MenuIds = MenuIds { open: 10, stop: 11, startup: 12, quit: 13, logout: 14 };
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;
const ESCAPE: usize = IDCANCEL.0 as usize;
const REOPEN_DELAY: Duration = Duration::from_millis(300);
/// Posted by the session thread when it ends.
const WM_SESSION_ENDED: u32 = WM_APP + 1;
const WM_LOGIN_ENDED: u32 = WM_APP + 3;
const WM_UPDATED: u32 = WM_APP + 2;
const PICK_A_WINDOW: &str = "Pick a window and start streaming.";
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

struct Ui {
    window: HWND,
    login: HWND,
    login_status: HWND,
    refresh: HWND,
    list: HWND,
    start: HWND,
    status: HWND,
    main_view: Vec<HWND>,
    key: Option<String>,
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
            hbrBackground: theme::with(|theme| theme.background),
            lpszClassName: tray::WINDOW_CLASS,
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            return Err("could not register the window class".into());
        }

        picker::register()?;
        let style = WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN;
        let mut rect = windows::Win32::Foundation::RECT { left: 0, top: 0, right: px(520), bottom: px(530) };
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

        theme::style_frame(window);

        let control = |class: PCWSTR, text: PCWSTR, style: u32, (x, y, w, h): (i32, i32, i32, i32), id: usize, font: HFONT| {
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0), class, text, WINDOW_STYLE(style) | WS_CHILD,
                px(x), px(y), px(w), px(h), Some(window), Some(HMENU(id as *mut _)), Some(instance.into()), None,
            )?;
            SendMessageW(hwnd, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            windows::core::Result::Ok(hwnd)
        };
        let (text, strong, title) = theme::with(|theme| (theme.text, theme.strong, theme.title));
        let tab = WS_TABSTOP.0;
        let (button, label) = (w!("BUTTON"), w!("STATIC"));

        let login = control(button, w!("Log in with Discord"), tab, (150, 243, 220, 44), ID_LOGIN, strong)?;
        let login_status = control(label, w!(""), SS_NOPREFIX_STYLE | SS_CENTER_STYLE, (40, 303, 440, 60), 0, text)?;

        let logo = control(label, w!(""), SS_ICON_STYLE | SS_REALSIZECONTROL_STYLE, (16, 14, 28, 28), 0, text)?;
        SendMessageW(logo, STM_SETICON, Some(WPARAM(tray::logo(px(28))?.0 as usize)), None);
        let brand = control(label, w!("BOTCHINI"), SS_CENTERIMAGE_STYLE, (54, 14, 200, 28), 0, title)?;
        let refresh = control(button, w!("Refresh"), tab, (414, 13, 90, 30), ID_REFRESH, strong)?;
        let list = control(picker::CLASS, w!("Windows"), tab, (16, 58, 488, 350), ID_LIST, text)?;
        let start = control(button, w!("Start streaming"), tab | BS_DEFPUSHBUTTON as u32, (16, 420, 488, 42), ID_START, strong)?;
        let status = control(label, w!(""), SS_NOPREFIX_STYLE, (16, 474, 488, 44), 0, text)?;

        theme::set_text_color(brand, theme::BRAND);
        theme::set_button_kind(login, Kind::Primary);
        theme::set_button_kind(refresh, Kind::Secondary);
        theme::set_button_kind(start, Kind::Primary);

        let mut ui = Ui {
            window, login, login_status, refresh, list, start, status, whip_url,
            main_view: vec![logo, brand, refresh, list, start, status],
            key: saved_key.map(|key| key.trim().to_owned()).filter(|key| !key.is_empty()),
            config, running: None, logging_in: None, tray: Tray::new(window)?,
            instance: Some(single_instance), update: None, hidden_at: None, closing: false,
        };
        let first_run = ui.key.is_none();
        ui.show_view();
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
const SS_CENTER_STYLE: u32 = 0x1;
const SS_CENTERIMAGE_STYLE: u32 = 0x200;
const SS_ICON_STYLE: u32 = 0x3;
const SS_REALSIZECONTROL_STYLE: u32 = 0x40;

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == tray::WM_TRAY && lparam.0 as u32 & 0xffff == WM_CONTEXTMENU {
        let (streaming, logged_in) = UI.with(|cell| {
            let ui = cell.try_borrow().ok();
            let ui = ui.as_ref().and_then(|ui| ui.as_ref());
            (ui.is_some_and(|ui| ui.running.is_some()), ui.is_some_and(|ui| ui.key.is_some()))
        });
        if let Err(e) = tray::show_menu(hwnd, &MENU, streaming, logged_in) {
            crate::log_warn!("could not show the tray menu: {e}");
        }
        return LRESULT(0);
    }
    match msg {
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => return theme::control_color(wparam, lparam),
        WM_NOTIFY => {
            if let Some(result) = theme::draw_button(lparam) {
                return result;
            }
        }
        _ => {}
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
                    (id, BN_CLICKED) if id == MENU.logout => {
                        ui.log_out();
                        ui.open();
                    }
                    (id, BN_CLICKED) if id == MENU.quit => ui.quit(),
                    (ID_LOGIN, BN_CLICKED) => ui.toggle_login(),
                    (ID_LIST, LBN_DBLCLK) if ui.running.is_none() => ui.toggle(),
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
        self.write_status(text, theme::MUTED);
    }

    fn set_error(&self, text: &str) {
        self.write_status(text, theme::ERROR);
    }

    fn write_status(&self, text: &str, color: u32) {
        let label = if self.key.is_some() { self.status } else { self.login_status };
        let _ = unsafe { SetWindowTextW(label, &HSTRING::from(text)) };
        theme::set_text_color(label, color);
    }

    fn show_view(&mut self) {
        let logged_in = self.key.is_some();
        let show = |control: HWND, on: bool| {
            let _ = unsafe { ShowWindow(control, if on { SW_SHOW } else { SW_HIDE }) };
        };
        self.main_view.iter().for_each(|&control| show(control, logged_in));
        [self.login, self.login_status].into_iter().for_each(|control| show(control, !logged_in));
        if logged_in {
            self.refresh();
        } else {
            picker::set_windows(vec![]);
            self.set_status("");
        }
        self.focus();
    }

    fn focus(&self) {
        let control = match (&self.key, &self.running) {
            (None, _) => self.login,
            (_, Some(_)) => self.start,
            _ => self.list,
        };
        if self.is_open() {
            let _ = unsafe { SetFocus(Some(control)) };
        }
    }

    fn log_out(&mut self) {
        if self.running.is_some() || self.key.is_none() {
            return;
        }
        self.key = None;
        crate::telemetry::set_key(None);
        self.show_view();
        if let Err(e) = crate::delete_key() {
            crate::log_warn!("could not delete the stream key: {e}");
            self.set_error("Could not delete stream-key.txt, delete it to stay logged out.");
        }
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
                if self.running.is_none() && self.key.is_some() {
                    self.list_windows();
                }
                picker::show_thumbnails();
                if let Some(at) = self.tray.popup_position() {
                    let _ = SetWindowPos(self.window, None, at.x, at.y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
                }
                let _ = ShowWindow(self.window, SW_SHOW);
            }
            let _ = SetForegroundWindow(self.window);
        }
        self.focus();
    }

    fn hide(&mut self) {
        if self.is_open() {
            let _ = unsafe { ShowWindow(self.window, SW_HIDE) };
            picker::hide_thumbnails();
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
        self.set_status(PICK_A_WINDOW);
    }

    fn list_windows(&self) {
        picker::set_windows(list_windows());
        if self.is_open() {
            picker::show_thumbnails();
        }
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
        if let Some(key) = &self.key && let Err(e) = crate::save_key(key) {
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
        let Some(key) = self.key.clone() else { return };
        let Some(window) = picker::selected() else {
            return self.set_error("Pick a window first.");
        };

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
            let (label, kind) =
                if logging_in { (w!("Cancel"), Kind::Secondary) } else { (w!("Log in with Discord"), Kind::Primary) };
            let _ = SetWindowTextW(self.login, label);
            theme::set_button_kind(self.login, kind);
        }
    }

    fn login_ended(&mut self) {
        let Some(logging_in) = self.logging_in.take() else { return };
        let result = logging_in.thread.join().unwrap_or_else(|_| Err("internal error".into()));
        self.set_logging_in(false);
        match result {
            Ok(login) => {
                if let Err(e) = crate::save_key(&login.stream_key) {
                    crate::log_warn!("could not save the stream key: {e}");
                }
                crate::telemetry::set_key(Some(&login.stream_key));
                self.key = Some(login.stream_key);
                self.show_view();
                self.open();
                self.set_status(&format!("Logged in as {} on {}. {PICK_A_WINDOW}", login.user, login.server));
            }
            Err(e) => {
                crate::log_warn!("login failed: {e}");
                self.set_error(&format!("Login failed: {e}."));
            }
        }
        self.restart_if_idle();
    }

    fn set_streaming(&self, streaming: bool) {
        unsafe {
            for control in [self.refresh, self.list] {
                let _ = EnableWindow(control, !streaming);
            }
            let _ = EnableWindow(self.start, true);
            let (label, kind) = if streaming {
                (w!("Stop streaming"), Kind::Danger)
            } else {
                (w!("Start streaming"), Kind::Primary)
            };
            let _ = SetWindowTextW(self.start, label);
            theme::set_button_kind(self.start, kind);
            // Only ticks during a session, so the idle app never wakes up
            if streaming {
                SetTimer(Some(self.window), 1, 1000, None);
            } else {
                let _ = KillTimer(Some(self.window), 1);
            }
        }
        self.focus();
    }

    fn show_progress(&mut self) {
        let Some(running) = &mut self.running else { return };
        let stats = &running.session.stats;
        if running.session.stop.load(Ordering::Relaxed) {
            return;
        }
        if !stats.connected.load(Ordering::Relaxed) {
            if running.live_since.is_some() {
                self.set_status("Connection lost, reconnecting...");
            }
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
            running.session.title.lock().unwrap().as_ref().unwrap_or(&running.title),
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
        let status = match &result {
            Ok(reason) => format!("Stream ended: {reason}."),
            Err(e) => format!("Stream failed: {e}"),
        };
        if result.as_ref().is_err_and(|e| e == KEY_REFUSED) {
            self.log_out();
        }
        match result {
            Ok(_) => self.set_status(&status),
            Err(_) => self.set_error(&status),
        }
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
