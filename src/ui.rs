//! The app's window (plain Win32 controls): Discord login, then window and screen picker and a start button.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::HFONT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{BST_CHECKED, BST_UNCHECKED};
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus};
use windows::Win32::UI::Shell::{ShellExecuteW, NINF_KEY, NIN_BALLOONUSERCLICK, NIN_SELECT};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::capture::{can_hide_border, list_windows};
use crate::login::{self, Login};
use crate::quality::{Quality, Resolution, FRAME_RATES};
use crate::session::{self, Config, Session, Source};
use crate::theme::{self, px, Kind};
use crate::screen::list_screens;
use crate::tray::{self, Instance, MenuIds, MenuState, Tray};
use crate::update::{self, Update};
use crate::whip::KEY_REFUSED;
use crate::window::Target;
use crate::{picker, BoxErr};

const ID_START: usize = IDOK.0 as usize;
const ID_LIST: usize = 5;
const ID_REFRESH: usize = 3;
const ID_LOGIN: usize = 4;
const ID_RESOLUTION: usize = 20;
const ID_FPS: usize = 30;
const ID_TAB: usize = 40;
const TABS: [(Tab, PCWSTR); 2] = [(Tab::Applications, w!("Applications")), (Tab::Screens, w!("Screens"))];
const RESOLUTIONS: [(Resolution, PCWSTR); 3] =
    [(Resolution::P720, w!("720p")), (Resolution::P1080, w!("1080p")), (Resolution::Source, w!("Source"))];
const FPS_LABELS: [PCWSTR; 3] = [w!("15 fps"), w!("30 fps"), w!("60 fps")];
const MENU: MenuIds = MenuIds { open: 10, stop: 11, startup: 12, quit: 13, logout: 14, update: 15 };
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;
const ESCAPE: usize = IDCANCEL.0 as usize;
const REOPEN_DELAY: Duration = Duration::from_millis(300);
/// Posted by the session thread when it ends.
const WM_SESSION_ENDED: u32 = WM_APP + 1;
const WM_LOGIN_ENDED: u32 = WM_APP + 3;
const WM_UPDATE_CHECKED: u32 = WM_APP + 2;
const WM_USER_NAME: u32 = WM_APP + 4;
const NAME_RETRY: Duration = Duration::from_secs(30);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Applications,
    Screens,
}

struct Ui {
    window: HWND,
    login: HWND,
    login_status: HWND,
    refresh: HWND,
    list: HWND,
    start: HWND,
    status: HWND,
    user: HWND,
    choices: Vec<HWND>,
    tab: Tab,
    main_view: Vec<HWND>,
    quality: Quality,
    key: Option<String>,
    config: Box<dyn Fn(String, Quality) -> Config>,
    whip_url: String,
    running: Option<Running>,
    logging_in: Option<LoggingIn>,
    tray: Tray,
    instance: Option<Instance>,
    update: Option<Update>,
    updates: Option<Sender<()>>,
    checking: bool,
    announce: bool,
    hidden_at: Option<Instant>,
    /// Quitting was asked for while streaming: the app exits once the session is over.
    closing: bool,
}

type UpdateCheck = Result<Option<Update>, String>;

struct UserName {
    key: String,
    name: String,
}

struct LoggingIn {
    cancel: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<Result<Login, String>>,
}

struct Running {
    session: Arc<Session>,
    thread: std::thread::JoinHandle<Result<&'static str, String>>,
    title: String,
    whole_screen: bool,
    live_since: Option<Instant>,
    counted: Option<(Instant, u64)>,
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
    quality: Quality,
    config: Box<dyn Fn(String, Quality) -> Config>,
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
        let mut rect = windows::Win32::Foundation::RECT { left: 0, top: 0, right: px(520), bottom: px(608) };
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
        let small = theme::with(|theme| theme.small);
        let tab = WS_TABSTOP.0;
        let (button, label) = (w!("BUTTON"), w!("STATIC"));

        let login = control(button, w!("Log in with Discord"), tab, (150, 262, 220, 44), ID_LOGIN, strong)?;
        let login_status = control(label, w!(""), SS_NOPREFIX_STYLE | SS_CENTER_STYLE, (40, 322, 440, 60), 0, text)?;

        let logo = control(label, w!(""), SS_ICON_STYLE | SS_REALSIZECONTROL_STYLE, (16, 14, 28, 28), 0, text)?;
        SendMessageW(logo, STM_SETICON, Some(WPARAM(tray::logo(px(28))?.0 as usize)), None);
        let brand = control(label, w!("BOTCHINI"), SS_CENTERIMAGE_STYLE, (54, 14, 200, 28), 0, title)?;
        let refresh = control(button, w!("Refresh"), tab, (414, 13, 90, 30), ID_REFRESH, strong)?;
        let mut choices = vec![];
        for (i, (_, label)) in TABS.into_iter().enumerate() {
            let group = if i == 0 { WS_GROUP.0 | tab } else { 0 };
            let style = BS_AUTORADIOBUTTON as u32 | BS_PUSHLIKE as u32 | group;
            let choice = control(button, label, style, (16 + i as i32 * 244, 52, 244, 34), ID_TAB + i, strong)?;
            check(choice, i == 0);
            theme::set_button_kind(choice, Kind::Tab);
            choices.push(choice);
        }
        let list = control(picker::CLASS, w!("Windows and screens"), tab | WS_GROUP.0, (16, 96, 488, 336), ID_LIST, text)?;
        let radio = |label: PCWSTR, column: i32, first: bool, id: usize| {
            let group = if first { WS_GROUP.0 | tab } else { 0 };
            let x = 16 + column * 78 + column / 3 * 24;
            let choice = control(button, label, BS_AUTORADIOBUTTON as u32 | BS_PUSHLIKE as u32 | group, (x, 444, 74, 30), id, strong)?;
            theme::set_button_kind(choice, Kind::Choice);
            windows::core::Result::Ok(choice)
        };
        for (i, (resolution, label)) in RESOLUTIONS.into_iter().enumerate() {
            let choice = radio(label, i as i32, i == 0, ID_RESOLUTION + i)?;
            check(choice, resolution == quality.resolution);
            choices.push(choice);
        }
        for (i, (fps, label)) in FRAME_RATES.into_iter().zip(FPS_LABELS).enumerate() {
            let choice = radio(label, 3 + i as i32, i == 0, ID_FPS + i)?;
            check(choice, fps == quality.fps);
            choices.push(choice);
        }
        let start = control(button, w!("Start streaming"), tab | WS_GROUP.0 | BS_DEFPUSHBUTTON as u32, (16, 486, 488, 42), ID_START, strong)?;
        let status = control(label, w!(""), SS_NOPREFIX_STYLE, (16, 538, 488, 40), 0, text)?;
        let user = control(label, w!(""), SS_NOPREFIX_STYLE | SS_ENDELLIPSIS_STYLE, (16, 584, 380, 16), 0, small)?;
        let version = HSTRING::from(concat!("v", env!("CARGO_PKG_VERSION")));
        let version = control(label, PCWSTR(version.as_ptr()), SS_RIGHT_STYLE, (404, 584, 100, 16), 0, small)?;
        let _ = ShowWindow(version, SW_SHOW);

        theme::set_text_color(brand, theme::BRAND);
        theme::set_button_kind(login, Kind::Primary);
        theme::set_button_kind(refresh, Kind::Secondary);
        theme::set_button_kind(start, Kind::Primary);
        [user, version].into_iter().for_each(|label| theme::set_text_color(label, theme::MUTED));

        let mut ui = Ui {
            window, login, login_status, refresh, list, start, status, whip_url,
            main_view: [&[logo, brand, refresh, list, start, status, user], &choices[..]].concat(), user, choices, quality, tab: Tab::Applications,
            key: saved_key.map(|key| key.trim().to_owned()).filter(|key| !key.is_empty()),
            config, running: None, logging_in: None, tray: Tray::new(window)?,
            instance: Some(single_instance), update: None, hidden_at: None, closing: false,
            updates: watch_updates(window, update_url), checking: false, announce: false,
        };
        let first_run = ui.key.is_none();
        ui.show_view();
        ui.fetch_user_name();
        if !start_hidden {
            ui.open();
        }
        if first_run {
            ui.tray.notify("Botchini Desktop is in the tray", "Click its icon to start streaming. Right-click it to quit.");
        } else if update::should_announce() {
            ui.tray.notify("Botchini Desktop", concat!("Updated to v", env!("CARGO_PKG_VERSION"), "."));
        }
        UI.with(|cell| *cell.borrow_mut() = Some(ui));
        TASKBAR_CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), Ordering::Relaxed);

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
const SS_RIGHT_STYLE: u32 = 0x2;
const SS_ENDELLIPSIS_STYLE: u32 = 0x4000;
const SS_CENTERIMAGE_STYLE: u32 = 0x200;
const SS_ICON_STYLE: u32 = 0x3;
const SS_REALSIZECONTROL_STYLE: u32 = 0x40;

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == tray::WM_TRAY && lparam.0 as u32 & 0xffff == WM_CONTEXTMENU {
        let state = UI.with(|cell| {
            let ui = cell.try_borrow().ok()?;
            let ui = ui.as_ref()?;
            Some(MenuState {
                streaming: ui.running.is_some(),
                logged_in: ui.key.is_some(),
                updates: ui.updates.is_some(),
                checking: ui.checking,
            })
        });
        if let Err(e) = tray::show_menu(hwnd, &MENU, &state.unwrap_or_default()) {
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
                    (id, BN_CLICKED) if id == MENU.update => ui.check_for_updates(),
                    (id, BN_CLICKED) if id == MENU.logout => {
                        ui.log_out();
                        ui.open();
                    }
                    (id, BN_CLICKED) if id == MENU.quit => ui.quit(),
                    (ID_LOGIN, BN_CLICKED) => ui.toggle_login(),
                    (id, BN_CLICKED) if (ID_RESOLUTION..ID_RESOLUTION + RESOLUTIONS.len()).contains(&id) => {
                        ui.set_quality(Quality { resolution: RESOLUTIONS[id - ID_RESOLUTION].0, ..ui.quality });
                    }
                    (id, BN_CLICKED) if (ID_FPS..ID_FPS + FRAME_RATES.len()).contains(&id) => {
                        ui.set_quality(Quality { fps: FRAME_RATES[id - ID_FPS], ..ui.quality });
                    }
                    (id, BN_CLICKED) if (ID_TAB..ID_TAB + TABS.len()).contains(&id) => {
                        ui.show_tab(TABS[id - ID_TAB].0);
                    }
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
            WM_UPDATE_CHECKED => {
                ui.update_checked(unsafe { *Box::from_raw(lparam.0 as *mut UpdateCheck) });
                true
            }
            WM_USER_NAME => {
                let user = unsafe { *Box::from_raw(lparam.0 as *mut UserName) };
                if ui.key.as_deref() == Some(user.key.as_str()) {
                    ui.show_user_name(&user.name);
                }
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

fn check(choice: HWND, on: bool) {
    let state = if on { BST_CHECKED } else { BST_UNCHECKED };
    unsafe { SendMessageW(choice, BM_SETCHECK, Some(WPARAM(state.0 as usize)), None) };
}

fn watch_updates(window: HWND, url: String) -> Option<Sender<()>> {
    if url == "off" {
        return None;
    }
    let (ask, asked) = mpsc::channel();
    let notify = window.0 as isize;
    std::thread::spawn(move || loop {
        let result: UpdateCheck = update::install_latest(&url).map_err(|e| e.to_string());
        if let Err(e) = &result {
            crate::log_warn!("could not update: {e}");
        }
        let updated = matches!(result, Ok(Some(_)));
        let result = LPARAM(Box::into_raw(Box::new(result)) as isize);
        let _ = unsafe { PostMessageW(Some(HWND(notify as *mut _)), WM_UPDATE_CHECKED, WPARAM(0), result) };
        if updated || asked.recv_timeout(update::CHECK_INTERVAL) == Err(RecvTimeoutError::Disconnected) {
            return;
        }
    });
    Some(ask)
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
            picker::set_targets(vec![]);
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
        self.show_user_name("");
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
                    self.list_targets();
                }
                picker::show_previews();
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
            picker::hide_previews();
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
        self.list_targets();
        self.set_status(&match self.tab {
            Tab::Screens => format!("{}\r\nEverything on it will show, notifications included.", self.prompt()),
            Tab::Applications if can_hide_border() => self.prompt().to_owned(),
            Tab::Applications => {
                format!("{}\r\nNotifications and overlays on top of it will show.", self.prompt())
            }
        });
    }

    fn prompt(&self) -> &'static str {
        match self.tab {
            Tab::Applications => "Pick a window and start streaming.",
            Tab::Screens => "Pick a screen and start streaming.",
        }
    }

    fn show_tab(&mut self, tab: Tab) {
        if self.tab != tab {
            self.tab = tab;
            self.refresh();
        }
    }

    fn list_targets(&self) {
        picker::set_targets(match self.tab {
            Tab::Applications => list_windows().into_iter().map(Target::Window).collect(),
            Tab::Screens => list_screens().into_iter().map(Target::Screen).collect(),
        });
        if self.is_open() {
            picker::show_previews();
        }
    }

    fn check_for_updates(&mut self) {
        if self.update.is_some() {
            self.announce = true;
            return self.notify_pending_update();
        }
        let Some(updates) = &self.updates else { return };
        self.checking = updates.send(()).is_ok();
        if !self.checking {
            self.tray.notify("Botchini Desktop", "Reopen the app to finish updating.");
        }
    }

    fn update_checked(&mut self, result: UpdateCheck) {
        let asked = std::mem::take(&mut self.checking);
        match result {
            Ok(Some(update)) => {
                crate::log_info!("updated to {}", update.version);
                self.update = Some(update);
                self.announce = asked;
                self.restart_if_idle();
                if asked {
                    self.notify_pending_update();
                }
            }
            Ok(None) if asked => {
                self.tray.notify("Botchini Desktop", concat!("v", env!("CARGO_PKG_VERSION"), " is the latest version."));
            }
            Err(e) if asked => self.tray.notify("Could not check for updates", &e),
            _ => {}
        }
    }

    fn notify_pending_update(&self) {
        let Some(update) = &self.update else { return };
        let when = if self.running.is_some() { "when the stream ends" } else { "when you close its window" };
        self.tray.notify("Botchini Desktop", &format!("v{} is ready. The app restarts {when}.", update.version));
    }

    fn set_quality(&mut self, quality: Quality) {
        if quality == self.quality {
            return;
        }
        self.quality = quality;
        if let Err(e) = crate::save_quality(quality) {
            crate::log_warn!("could not save the stream quality: {e}");
        }
    }

    fn show_user_name(&self, name: &str) {
        let text = if name.is_empty() { String::new() } else { format!("Logged in as {name}") };
        let _ = unsafe { SetWindowTextW(self.user, &HSTRING::from(text)) };
    }

    fn fetch_user_name(&self) {
        let Some(key) = self.key.clone() else { return };
        let (whip_url, notify) = (self.whip_url.clone(), self.window.0 as isize);
        std::thread::spawn(move || {
            for _ in 0..10 {
                match login::user_name(&whip_url, &key) {
                    Ok(name) => {
                        let user = LPARAM(Box::into_raw(Box::new(UserName { key, name })) as isize);
                        let _ = unsafe { PostMessageW(Some(HWND(notify as *mut _)), WM_USER_NAME, WPARAM(0), user) };
                        return;
                    }
                    Err(ureq::Error::StatusCode(status)) => {
                        return crate::log_warn!("could not get the user name: the server answered {status}");
                    }
                    Err(e) => crate::log_warn!("could not get the user name: {e}"),
                }
                std::thread::sleep(NAME_RETRY);
            }
        });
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
        match update.restart(self.announce) {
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
        let Some(target) = picker::selected() else {
            return self.set_error(match self.tab {
                Tab::Applications => "Pick a window first.",
                Tab::Screens => "Pick a screen first.",
            });
        };
        let whole_screen = matches!(target, Target::Screen(_));

        let session = Arc::new(Session::default());
        let mut config = (self.config)(key, self.quality);
        if config.hide_border || whole_screen {
            config.hide_border &= self.show_in_captures(false) || whole_screen;
        }
        let title = target.title().to_owned();
        let thread = {
            let session = session.clone();
            // Window handles are plain numbers, but the type isn't allowed across threads
            let notify = self.window.0 as isize;
            std::thread::spawn(move || {
                let run = || session::run(config, Source::Share(target), &session).map_err(|e| e.to_string());
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
                    .unwrap_or_else(|_| Err("internal error, see botchini-desktop.log".into()));
                let _ = unsafe {
                    PostMessageW(Some(HWND(notify as *mut _)), WM_SESSION_ENDED, WPARAM(0), LPARAM(0))
                };
                result
            })
        };
        self.tray.set_live(Some(title.clone()));
        self.running = Some(Running { session, thread, title, whole_screen, live_since: None, counted: None });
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
                self.show_user_name(&login.user);
                self.show_view();
                self.open();
                self.set_status(&format!("Logged in as {} on {}. {}", login.user, login.server, self.prompt()));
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
            for &control in [self.refresh, self.list].iter().chain(&self.choices) {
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

    fn show_in_captures(&self, shown: bool) -> bool {
        let affinity = if shown { WDA_NONE } else { WDA_EXCLUDEFROMCAPTURE };
        unsafe { SetWindowDisplayAffinity(self.window, affinity) }
            .inspect_err(|e| crate::log_warn!("could not change if captures show the app: {e}"))
            .is_ok()
    }

    fn show_progress(&mut self) {
        let Some(running) = &mut self.running else { return };
        let stats = &running.session.stats;
        if running.session.stop.load(Ordering::Relaxed) {
            return;
        }
        if !stats.connected.load(Ordering::Relaxed) {
            running.counted = None;
            if running.live_since.is_some() {
                self.set_status("Connection lost, reconnecting...");
            }
            return;
        }
        let live = running.live_since.get_or_insert_with(Instant::now).elapsed().as_secs();
        let audio = match &*running.session.audio.lock().unwrap() {
            None => "Audio is starting".to_string(),
            Some(Ok(())) if running.whole_screen => "With the computer's sound, except the Discord app".to_string(),
            Some(Ok(())) => "With the app's audio".to_string(),
            Some(Err(e)) => format!("NO AUDIO: {e}"),
        };
        let frames = stats.video_frames.load(Ordering::Relaxed);
        let fps = running.counted.replace((Instant::now(), frames)).map_or(String::new(), |(at, before)| {
            format!(" at {:.0} fps", (frames - before) as f64 / at.elapsed().as_secs_f64())
        });
        if running.session.covered.load(Ordering::Relaxed) {
            let text = format!(
                "LIVE {:02}:{:02}, picture paused: the window is minimized or behind another\r\n{audio}",
                live / 60,
                live % 60,
            );
            return self.set_status(&text);
        }
        let text = format!(
            "LIVE {:02}:{:02}, {}x{}{fps} on the {}: {}\r\n{audio}",
            live / 60,
            live % 60,
            stats.width.load(Ordering::Relaxed),
            stats.height.load(Ordering::Relaxed),
            if stats.on_gpu.load(Ordering::Relaxed) { "GPU" } else { "CPU" },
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
        self.show_in_captures(true);
        self.tray.set_live(None);
        self.set_streaming(false);
        self.list_targets();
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
