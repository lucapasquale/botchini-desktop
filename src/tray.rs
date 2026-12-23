use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromRect, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::update::HIDDEN_ARG;
use crate::BoxErr;

pub const WINDOW_CLASS: PCWSTR = w!("BotchiniDesktop");
pub const WM_TRAY: u32 = WM_APP + 10;
pub const WM_OPEN: u32 = WM_APP + 11;
const ICON_ID: u32 = 1;
const RUN_KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const RUN_VALUE: PCWSTR = w!("BotchiniDesktop");
const ICON_VERSION: u32 = 0x0003_0000;

pub struct Tray {
    window: HWND,
    idle: HICON,
    live: HICON,
    title: Option<String>,
}

impl Tray {
    pub fn new(window: HWND) -> Result<Self, BoxErr> {
        let tray = Self { window, idle: idle_icon()?, live: icon(include_bytes!("../assets/live.png"))?, title: None };
        tray.add();
        Ok(tray)
    }

    pub fn add(&self) {
        let mut data = self.data();
        data.uFlags |= NIF_MESSAGE;
        data.uCallbackMessage = WM_TRAY;
        data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        unsafe {
            if !Shell_NotifyIconW(NIM_ADD, &data).as_bool() {
                return crate::log_warn!("could not add the tray icon");
            }
            let _ = Shell_NotifyIconW(NIM_SETVERSION, &data);
        }
    }

    pub fn set_live(&mut self, title: Option<String>) {
        self.title = title;
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &self.data()) };
    }

    pub fn notify(&self, title: &str, text: &str) {
        let mut data = self.data();
        data.uFlags |= NIF_INFO;
        data.dwInfoFlags = NIIF_USER | NIIF_RESPECT_QUIET_TIME;
        copy(title, &mut data.szInfoTitle);
        copy(text, &mut data.szInfo);
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    }

    pub fn remove(&self) {
        let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &self.data()) };
    }

    pub fn popup_position(&self) -> Option<POINT> {
        let id = NOTIFYICONIDENTIFIER {
            cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
            hWnd: self.window,
            uID: ICON_ID,
            ..Default::default()
        };
        unsafe {
            let icon = Shell_NotifyIconGetRect(&id).unwrap_or_else(|_| {
                let (x, y) = (GetSystemMetrics(SM_CXSCREEN) - 1, GetSystemMetrics(SM_CYSCREEN) - 1);
                RECT { left: x, top: y, right: x + 1, bottom: y + 1 }
            });
            let mut window = RECT::default();
            GetWindowRect(self.window, &mut window).ok()?;
            let mut monitor = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            GetMonitorInfoW(MonitorFromRect(&icon, MONITOR_DEFAULTTONEAREST), &mut monitor).ok().ok()?;
            let (width, height) = (window.right - window.left, window.bottom - window.top);
            let work = monitor.rcWork;
            Some(POINT {
                x: ((icon.left + icon.right - width) / 2).min(work.right - width).max(work.left),
                y: (icon.top - height).min(work.bottom - height).max(work.top),
            })
        }
    }

    fn data(&self) -> NOTIFYICONDATAW {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.window,
            uID: ICON_ID,
            uFlags: NIF_ICON | NIF_TIP | NIF_SHOWTIP,
            hIcon: if self.title.is_some() { self.live } else { self.idle },
            ..Default::default()
        };
        match &self.title {
            Some(title) => copy(&format!("Streaming {title}"), &mut data.szTip),
            None => copy("Botchini Desktop", &mut data.szTip),
        }
        data
    }
}

pub struct MenuIds {
    pub open: usize,
    pub stop: usize,
    pub startup: usize,
    pub update: usize,
    pub logout: usize,
    pub quit: usize,
}

#[derive(Default)]
pub struct MenuState {
    pub streaming: bool,
    pub logged_in: bool,
    pub updates: bool,
    pub checking: bool,
}

pub fn show_menu(window: HWND, ids: &MenuIds, state: &MenuState) -> windows::core::Result<()> {
    unsafe {
        let menu = CreatePopupMenu()?;
        let checked = if starts_with_windows() { MF_CHECKED } else { MF_UNCHECKED };
        AppendMenuW(menu, MF_STRING, ids.open, w!("Open"))?;
        if state.streaming {
            AppendMenuW(menu, MF_STRING, ids.stop, w!("Stop streaming"))?;
        }
        AppendMenuW(menu, MF_STRING | checked, ids.startup, w!("Start with Windows"))?;
        if state.updates {
            let (enabled, label) = if state.checking {
                (MF_GRAYED, w!("Checking for updates…"))
            } else {
                (MF_ENABLED, w!("Check for updates"))
            };
            AppendMenuW(menu, MF_STRING | enabled, ids.update, label)?;
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, None)?;
        if state.logged_in {
            let enabled = if state.streaming { MF_GRAYED } else { MF_ENABLED };
            AppendMenuW(menu, MF_STRING | enabled, ids.logout, w!("Log out"))?;
        }
        AppendMenuW(menu, MF_STRING, ids.quit, w!("Quit"))?;
        SetMenuDefaultItem(menu, ids.open as u32, 0)?;

        let mut cursor = POINT::default();
        GetCursorPos(&mut cursor)?;
        let _ = SetForegroundWindow(window);
        let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, cursor.x, cursor.y, None, window, None);
        PostMessageW(Some(window), WM_NULL, WPARAM(0), LPARAM(0))?;
        DestroyMenu(menu)
    }
}

pub struct Instance(HANDLE);

impl Instance {
    pub fn acquire() -> windows::core::Result<Option<Self>> {
        unsafe {
            let handle = CreateMutexW(None, false, w!(r"Local\BotchiniDesktop"))?;
            let exists = GetLastError() == ERROR_ALREADY_EXISTS;
            let instance = Self(handle);
            Ok((!exists).then_some(instance))
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

pub fn open_running_instance() {
    for _ in 0..20 {
        unsafe {
            if let Ok(window) = FindWindowW(WINDOW_CLASS, None) {
                let mut pid = 0;
                GetWindowThreadProcessId(window, Some(&mut pid));
                let _ = AllowSetForegroundWindow(pid);
                let _ = PostMessageW(Some(window), WM_OPEN, WPARAM(0), LPARAM(0));
                return;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

fn startup_command() -> Option<HSTRING> {
    let exe = std::env::current_exe().ok()?;
    Some(HSTRING::from(format!("\"{}\" {HIDDEN_ARG}", exe.display())))
}

pub fn starts_with_windows() -> bool {
    let mut value = [0u16; 1024];
    let mut size = size_of_val(&value) as u32;
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE, RRF_RT_REG_SZ, None, Some(value.as_mut_ptr().cast()), Some(&mut size),
        )
    };
    let len = value.iter().position(|&c| c == 0).unwrap_or(value.len());
    read.is_ok() && startup_command().is_some_and(|command| command[..] == value[..len])
}

pub fn set_starts_with_windows(on: bool) -> windows::core::Result<()> {
    unsafe {
        if !on {
            return RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE).ok();
        }
        let mut command = startup_command().unwrap_or_default().to_vec();
        command.push(0);
        let size = size_of_val(&command[..]) as u32;
        RegSetKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE, REG_SZ.0, Some(command.as_ptr().cast()), size).ok()
    }
}

pub fn idle_icon() -> windows::core::Result<HICON> {
    icon(include_bytes!("../assets/idle.png"))
}

pub fn logo(size: i32) -> windows::core::Result<HICON> {
    unsafe { CreateIconFromResourceEx(include_bytes!("../assets/idle.png"), true, ICON_VERSION, size, size, LR_DEFAULTCOLOR) }
}

fn icon(png: &[u8]) -> windows::core::Result<HICON> {
    unsafe {
        let (width, height) = (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON));
        CreateIconFromResourceEx(png, true, ICON_VERSION, width, height, LR_DEFAULTCOLOR)
    }
}

fn copy(text: &str, to: &mut [u16]) {
    let end = to.len() - 1;
    let mut at = 0;
    for c in text.chars() {
        let mut units = [0u16; 2];
        let units = c.encode_utf16(&mut units);
        if at + units.len() > end {
            break;
        }
        to[at..at + units.len()].copy_from_slice(units);
        at += units.len();
    }
}
