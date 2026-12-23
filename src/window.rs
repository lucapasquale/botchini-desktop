#[derive(Clone, Debug)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub title: String,
    /// Executable name, like `chrome.exe`.
    pub process: String,
    /// Process that owns the window's content, and so its audio.
    pub pid: u32,
}
