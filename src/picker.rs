use std::cell::RefCell;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::capture::window_icon;
use crate::screen::Snapshot;
use crate::window::Target;
use crate::grid::Grid;
use crate::theme::{self, px};
use crate::BoxErr;

pub const CLASS: PCWSTR = w!("BotchiniPicker");
const DIMMED: u8 = 90;

struct Item {
    target: Target,
    icon: Option<HICON>,
    preview: Option<Preview>,
}

enum Preview {
    Live(Thumbnail),
    Still(Snapshot),
}

struct Thumbnail {
    id: isize,
    size: SIZE,
}

impl Thumbnail {
    fn new(parent: HWND, source: HWND) -> Option<Self> {
        let id = unsafe { DwmRegisterThumbnail(parent, source) }.ok()?;
        let mut thumbnail = Self { id, size: SIZE::default() };
        thumbnail.size = unsafe { DwmQueryThumbnailSourceSize(id) }.ok()?;
        (thumbnail.size.cx > 0 && thumbnail.size.cy > 0).then_some(thumbnail)
    }
}

impl Drop for Thumbnail {
    fn drop(&mut self) {
        let _ = unsafe { DwmUnregisterThumbnail(self.id) };
    }
}

struct HiddenFromCaptures {
    window: HWND,
    before: u32,
}

impl HiddenFromCaptures {
    fn new(window: HWND) -> Self {
        let mut before = WDA_NONE.0;
        unsafe {
            let _ = GetWindowDisplayAffinity(window, &mut before);
            let _ = SetWindowDisplayAffinity(window, WDA_EXCLUDEFROMCAPTURE);
            let _ = DwmFlush();
        }
        Self { window, before }
    }
}

impl Drop for HiddenFromCaptures {
    fn drop(&mut self) {
        let _ = unsafe { SetWindowDisplayAffinity(self.window, WINDOW_DISPLAY_AFFINITY(self.before)) };
    }
}

#[derive(Default)]
struct Picker {
    window: HWND,
    items: Vec<Item>,
    grid: Grid,
    selected: Option<usize>,
    hovered: Option<usize>,
    dragging: Option<i32>,
    enabled: bool,
}

thread_local! {
    static PICKER: RefCell<Picker> = RefCell::default();
}

pub fn register() -> Result<(), BoxErr> {
    let class = WNDCLASSW {
        style: CS_DBLCLKS,
        lpfnWndProc: Some(window_proc),
        hInstance: unsafe { GetModuleHandleW(None)? }.into(),
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW)? },
        lpszClassName: CLASS,
        ..Default::default()
    };
    if unsafe { RegisterClassW(&class) } == 0 {
        return Err("could not register the picker class".into());
    }
    Ok(())
}

pub fn selected() -> Option<Target> {
    PICKER.with_borrow(|picker| Some(picker.items.get(picker.selected?)?.target.clone()))
}

pub fn set_targets(targets: Vec<Target>) {
    PICKER.with_borrow_mut(|picker| {
        let selected = picker.selected.and_then(|i| picker.items.get(i)).map(|item| item.target.id());
        picker.items = targets
            .into_iter()
            .map(|target| {
                let icon = match &target {
                    Target::Window(window) => window_icon(window),
                    Target::Screen(_) => None,
                };
                Item { target, icon, preview: None }
            })
            .collect();
        picker.selected = picker.items.iter().position(|item| Some(item.target.id()) == selected);
        picker.hovered = None;
        picker.grid.set_count(picker.items.len());
        picker.changed();
    });
}

pub fn show_previews() {
    PICKER.with_borrow_mut(|picker| {
        picker.show_previews();
        picker.changed();
    });
}

pub fn hide_previews() {
    PICKER.with_borrow_mut(|picker| picker.items.iter_mut().for_each(|item| item.preview = None));
}

impl Picker {
    fn show_previews(&mut self) {
        let Ok(parent) = (unsafe { GetParent(self.window) }) else { return };
        let area = self.grid.preview(0);
        let mut hidden = None;
        for item in &mut self.items {
            item.preview = match &item.target {
                Target::Window(window) => Thumbnail::new(parent, HWND(window.hwnd as *mut _)).map(Preview::Live),
                Target::Screen(screen) => {
                    hidden.get_or_insert_with(|| HiddenFromCaptures::new(parent));
                    Snapshot::take(screen, area.right - area.left, area.bottom - area.top).map(Preview::Still)
                }
            };
        }
    }

    fn changed(&self) {
        let Ok(parent) = (unsafe { GetParent(self.window) }) else { return };
        let mut origin = [POINT::default()];
        unsafe { MapWindowPoints(Some(self.window), Some(parent), &mut origin) };
        for (index, item) in self.items.iter().enumerate() {
            let Some(Preview::Live(thumbnail)) = &item.preview else { continue };
            let placed = self.grid.place(index, thumbnail.size.cx, thumbnail.size.cy);
            let mut properties = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: DWM_TNP_VISIBLE | DWM_TNP_OPACITY,
                opacity: self.opacity(index),
                fVisible: placed.is_some().into(),
                ..Default::default()
            };
            if let Some((mut to, from)) = placed {
                to.left += origin[0].x;
                to.right += origin[0].x;
                to.top += origin[0].y;
                to.bottom += origin[0].y;
                properties.dwFlags |= DWM_TNP_RECTDESTINATION | DWM_TNP_RECTSOURCE;
                (properties.rcDestination, properties.rcSource) = (to, from);
            }
            let _ = unsafe { DwmUpdateThumbnailProperties(thumbnail.id, &properties) };
        }
        let _ = unsafe { InvalidateRect(Some(self.window), None, false) };
    }

    fn opacity(&self, index: usize) -> u8 {
        if self.enabled || self.selected == Some(index) { 255 } else { DIMMED }
    }

    fn select(&mut self, index: usize) {
        if index < self.items.len() {
            self.selected = Some(index);
            self.grid.reveal(index);
            self.changed();
        }
    }

    fn key(&mut self, key: VIRTUAL_KEY) {
        let step = match key {
            VK_LEFT => -1,
            VK_RIGHT => 1,
            VK_UP => -(Grid::COLUMNS as isize),
            VK_DOWN => Grid::COLUMNS as isize,
            VK_HOME => return self.select(0),
            VK_END => return self.select(self.items.len().saturating_sub(1)),
            _ => return,
        };
        match self.selected {
            None => self.select(0),
            Some(index) => {
                if let Some(index) = index.checked_add_signed(step) {
                    self.select(index);
                }
            }
        }
    }

    fn hover(&mut self, hovered: Option<usize>) {
        if self.hovered != hovered {
            self.hovered = hovered;
            let _ = unsafe { InvalidateRect(Some(self.window), None, false) };
        }
    }

    fn mouse_down(&mut self, x: i32, y: i32) {
        if let Some(index) = self.grid.hit(x, y) {
            self.select(index);
        } else if let Some(bar) = self.grid.scrollbar().filter(|bar| x >= bar.left - px(4)) {
            let grab = if (bar.top..bar.bottom).contains(&y) { y - bar.top } else { (bar.bottom - bar.top) / 2 };
            self.dragging = Some(grab);
            unsafe { SetCapture(self.window) };
            self.drag(y);
        }
    }

    fn drag(&mut self, y: i32) {
        if let Some(grab) = self.dragging {
            self.grid.drag(y - grab);
            self.changed();
        }
    }

    fn paint(&self, dc: HDC) {
        let area = RECT { left: 0, top: 0, right: self.grid.width, bottom: self.grid.height };
        theme::fill_rect(dc, &area, theme::BACKGROUND);
        let (text, strong) = theme::with(|theme| (theme.text, theme.strong));
        if self.items.is_empty() {
            theme::draw_text(dc, "Nothing to share", &area, text, theme::MUTED, DT_CENTER);
        }
        for (index, item) in self.items.iter().enumerate() {
            let tile = self.grid.tile(index);
            if tile.bottom <= 0 || tile.top >= self.grid.height {
                continue;
            }
            let selected = self.selected == Some(index);
            let hovered = self.enabled && self.hovered == Some(index);
            let fill = if hovered || selected { theme::CARD_HOVER } else { theme::CARD };
            theme::round_rect(dc, &tile, px(8), fill, selected.then_some(theme::RING));
            let preview = self.grid.preview(index);
            theme::fill_rect(dc, &preview, theme::THUMBNAIL);
            if let Some(Preview::Still(snapshot)) = &item.preview
                && let Some((to, from)) = self.grid.place(index, snapshot.width, snapshot.height)
            {
                snapshot.draw(dc, &to, &from, self.opacity(index));
            }

            let mut label = self.grid.label(index);
            if let Some(icon) = item.icon {
                let draw = |x: i32, y: i32, size: i32| unsafe {
                    let _ = DrawIconEx(dc, x, y, icon, size, size, 0, None, DI_NORMAL);
                };
                if item.preview.is_none() {
                    let size = px(48);
                    draw((preview.left + preview.right - size) / 2, (preview.top + preview.bottom - size) / 2, size);
                }
                let size = px(16);
                draw(label.left, (label.top + label.bottom - size) / 2, size);
                label.left += size + px(6);
            }
            let color = if self.enabled || selected { theme::TEXT } else { theme::DISABLED };
            theme::draw_text(dc, &item.target.label(), &label, strong, color, DT_LEFT);
        }
        if let Some(bar) = self.grid.scrollbar() {
            theme::round_rect(dc, &bar, (bar.right - bar.left) / 2, theme::CARD_HOVER, None);
        }
    }
}

fn paint(window: HWND, picker: &Picker) {
    unsafe {
        let mut paint = PAINTSTRUCT::default();
        let dc = BeginPaint(window, &mut paint);
        let (width, height) = (picker.grid.width, picker.grid.height);
        let memory = CreateCompatibleDC(Some(dc));
        let bitmap = CreateCompatibleBitmap(dc, width, height);
        let previous = SelectObject(memory, bitmap.into());
        picker.paint(memory);
        let _ = BitBlt(dc, 0, 0, width, height, Some(memory), 0, 0, SRCCOPY);
        SelectObject(memory, previous);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(memory);
        let _ = EndPaint(window, &paint);
    }
}

unsafe extern "system" fn window_proc(window: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let (x, y) = (lparam.0 as i16 as i32, (lparam.0 >> 16) as i16 as i32);
    let handled = PICKER.with(|cell| {
        let Ok(mut picker) = cell.try_borrow_mut() else { return None };
        match msg {
            WM_CREATE => {
                picker.window = window;
                picker.enabled = true;
            }
            WM_SIZE => {
                picker.grid.resize(x, y, px);
                picker.changed();
            }
            WM_ENABLE => {
                picker.enabled = wparam.0 != 0;
                picker.changed();
            }
            WM_ERASEBKGND => return Some(1),
            WM_PAINT => paint(window, &picker),
            WM_GETDLGCODE => return Some(DLGC_WANTARROWS as isize),
            WM_KEYDOWN => picker.key(VIRTUAL_KEY(wparam.0 as u16)),
            WM_MOUSEWHEEL => {
                let delta = (wparam.0 >> 16) as i16 as i32;
                picker.grid.scroll_by(-delta * px(80) / WHEEL_DELTA as i32);
                picker.changed();
            }
            WM_MOUSEMOVE => {
                let hovered = picker.grid.hit(x, y);
                picker.hover(hovered);
                picker.drag(y);
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: window,
                    dwHoverTime: 0,
                };
                let _ = unsafe { TrackMouseEvent(&mut track) };
            }
            WM_MOUSELEAVE => picker.hover(None),
            WM_LBUTTONDOWN => picker.mouse_down(x, y),
            WM_LBUTTONUP => {
                if picker.dragging.take().is_some() {
                    let _ = unsafe { ReleaseCapture() };
                }
            }
            WM_CAPTURECHANGED => picker.dragging = None,
            WM_LBUTTONDBLCLK if picker.grid.hit(x, y).is_some() => unsafe {
                let id = GetDlgCtrlID(window) as usize;
                let _ = GetParent(window).and_then(|parent| {
                    PostMessageW(
                        Some(parent), WM_COMMAND, WPARAM(id | (LBN_DBLCLK as usize) << 16), LPARAM(window.0 as isize),
                    )
                });
            },
            _ => return None,
        }
        Some(0)
    });
    if msg == WM_LBUTTONDOWN {
        let _ = unsafe { SetFocus(Some(window)) };
    }
    match handled {
        Some(result) => LRESULT(result),
        None => unsafe { DefWindowProcW(window, msg, wparam, lparam) },
    }
}
