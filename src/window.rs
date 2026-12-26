#[derive(Clone, Debug)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub title: String,
    /// Executable name, like `chrome.exe`.
    pub process: String,
    pub path: String,
    /// Process that owns the window's content, and so its audio.
    pub pid: u32,
}

#[derive(Clone, Debug)]
pub struct ScreenInfo {
    pub monitor: isize,
    pub name: String,
    pub width: i32,
    pub height: i32,
}

#[cfg(windows)]
#[derive(Clone, Debug)]
pub enum Target {
    Window(WindowInfo),
    Screen(ScreenInfo),
}

#[cfg(windows)]
impl Target {
    pub fn id(&self) -> isize {
        match self {
            Self::Window(window) => window.hwnd,
            Self::Screen(screen) => screen.monitor,
        }
    }

    pub fn title(&self) -> &str {
        match self {
            Self::Window(window) => &window.title,
            Self::Screen(screen) => &screen.name,
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::Window(window) => window.title.clone(),
            Self::Screen(screen) => format!("{} ({}x{})", screen.name, screen.width, screen.height),
        }
    }
}
