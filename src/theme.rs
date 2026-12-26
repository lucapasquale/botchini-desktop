use std::cell::OnceCell;

use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWINDOWATTRIBUTE,
};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::GdiPlus::*;
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::WindowsAndMessaging::*;

pub const BACKGROUND: u32 = 0x101828;
pub const CARD: u32 = 0x1e2939;
pub const CARD_HOVER: u32 = 0x364153;
pub const THUMBNAIL: u32 = 0x030712;
pub const TEXT: u32 = 0xe5e7eb;
pub const MUTED: u32 = 0x99a1af;
pub const DISABLED: u32 = 0x6a7282;
pub const BRAND: u32 = 0xc27aff;
pub const RING: u32 = 0x7c86ff;
pub const ERROR: u32 = 0xff6467;
const WHITE: u32 = 0xffffff;

#[derive(Clone, Copy)]
pub enum Kind {
    Primary = 1,
    Secondary,
    Danger,
    Choice,
    Tab,
}

pub struct Theme {
    pub background: HBRUSH,
    pub text: HFONT,
    pub strong: HFONT,
    pub title: HFONT,
    pub small: HFONT,
}

thread_local! {
    static THEME: OnceCell<Theme> = const { OnceCell::new() };
}

pub fn px(value: i32) -> i32 {
    value * unsafe { GetDpiForSystem() } as i32 / 96
}

pub fn with<T>(run: impl FnOnce(&Theme) -> T) -> T {
    THEME.with(|theme| run(theme.get_or_init(load)))
}

fn load() -> Theme {
    let mut token = 0;
    let input = GdiplusStartupInput { GdiplusVersion: 1, ..Default::default() };
    unsafe { GdiplusStartup(&mut token, &input, std::ptr::null_mut()) };
    Theme {
        background: unsafe { CreateSolidBrush(color(BACKGROUND)) },
        text: font(14, FW_NORMAL),
        strong: font(14, FW_SEMIBOLD),
        title: font(20, FW_BOLD),
        small: font(12, FW_NORMAL),
    }
}

fn font(size: i32, weight: FONT_WEIGHT) -> HFONT {
    unsafe {
        CreateFontW(
            -px(size), 0, 0, 0, weight.0 as i32, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY, 0, w!("Segoe UI"),
        )
    }
}

fn color(rgb: u32) -> COLORREF {
    COLORREF(rgb.swap_bytes() >> 8)
}

pub fn style_frame(window: HWND) {
    let set = |attribute: DWMWINDOWATTRIBUTE, value: u32| {
        let _ = unsafe { DwmSetWindowAttribute(window, attribute, (&raw const value).cast(), 4) };
    };
    set(DWMWA_USE_IMMERSIVE_DARK_MODE, 1);
    set(DWMWA_CAPTION_COLOR, color(BACKGROUND).0);
    set(DWMWA_BORDER_COLOR, color(CARD_HOVER).0);
}

pub fn set_text_color(label: HWND, rgb: u32) {
    unsafe {
        SetWindowLongPtrW(label, GWLP_USERDATA, rgb as isize);
        let _ = InvalidateRect(Some(label), None, true);
    }
}

pub fn set_button_kind(button: HWND, kind: Kind) {
    unsafe {
        SetWindowLongPtrW(button, GWLP_USERDATA, kind as isize);
        let _ = InvalidateRect(Some(button), None, true);
    }
}

pub fn control_color(wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let dc = HDC(wparam.0 as *mut _);
    unsafe {
        let rgb = GetWindowLongPtrW(HWND(lparam.0 as *mut _), GWLP_USERDATA) as u32;
        SetTextColor(dc, color(if rgb == 0 { TEXT } else { rgb }));
        SetBkColor(dc, color(BACKGROUND));
    }
    LRESULT(with(|theme| theme.background.0 as isize))
}

pub fn draw_button(lparam: LPARAM) -> Option<LRESULT> {
    let draw = unsafe { &*(lparam.0 as *const NMCUSTOMDRAW) };
    let button = draw.hdr.hwndFrom;
    let kind = unsafe { GetWindowLongPtrW(button, GWLP_USERDATA) };
    if draw.hdr.code != NM_CUSTOMDRAW || kind == 0 {
        return None;
    }
    if draw.dwDrawStage != CDDS_PREPAINT {
        return Some(LRESULT(CDRF_DODEFAULT as isize));
    }
    let is = |state: NMCUSTOMDRAW_DRAW_STATE_FLAGS| draw.uItemState.0 & state.0 != 0;
    let tab = kind == Kind::Tab as isize;
    let choice = tab || kind == Kind::Choice as isize;
    let checked = choice && unsafe { SendMessageW(button, BM_GETCHECK, None, None) }.0 == BST_CHECKED.0 as isize;
    let (normal, hover) = match kind {
        k if k == Kind::Primary as isize => (0x4f39f6, 0x615fff),
        k if k == Kind::Danger as isize => (0xe7000b, 0xfb2c36),
        _ => (CARD_HOVER, 0x4a5565),
    };
    let (fill, text) = match () {
        _ if checked && is(CDIS_DISABLED) => (CARD_HOVER, MUTED),
        _ if is(CDIS_DISABLED) => (CARD, DISABLED),
        _ if checked => (CARD_HOVER, WHITE),
        _ if choice => (if is(CDIS_HOT) { CARD_HOVER } else { CARD }, MUTED),
        _ if is(CDIS_HOT) && !is(CDIS_SELECTED) => (hover, WHITE),
        _ => (normal, WHITE),
    };
    let focused = is(CDIS_FOCUS) && is(CDIS_SHOWKEYBOARDCUES);
    let ring = match () {
        _ if focused && choice => Some(WHITE),
        _ if focused || (checked && !is(CDIS_DISABLED)) => Some(RING),
        _ => None,
    };
    let mut label = [0u16; 128];
    let len = unsafe { GetWindowTextW(button, &mut label) } as usize;
    fill_rect(draw.hdc, &draw.rc, BACKGROUND);
    if tab {
        let line = RECT { top: draw.rc.bottom - px(2), ..draw.rc };
        fill_rect(draw.hdc, &line, if checked { BRAND } else { fill });
        if focused {
            round_rect(draw.hdc, &draw.rc, px(6), BACKGROUND, ring);
        }
    } else {
        round_rect(draw.hdc, &draw.rc, px(6), fill, ring);
    }
    let label = String::from_utf16_lossy(&label[..len]);
    draw_text(draw.hdc, &label, &draw.rc, with(|theme| theme.strong), text, DT_CENTER);
    Some(LRESULT(CDRF_SKIPDEFAULT as isize))
}

pub fn fill_rect(dc: HDC, rect: &RECT, rgb: u32) {
    unsafe {
        SetDCBrushColor(dc, color(rgb));
        FillRect(dc, rect, HBRUSH(GetStockObject(DC_BRUSH).0));
    }
}

pub fn draw_text(dc: HDC, text: &str, rect: &RECT, font: HFONT, rgb: u32, align: DRAW_TEXT_FORMAT) {
    let mut text = HSTRING::from(text).to_vec();
    let mut rect = *rect;
    unsafe {
        let previous = SelectObject(dc, font.into());
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, color(rgb));
        DrawTextW(dc, &mut text, &mut rect, align | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS);
        SelectObject(dc, previous);
    }
}

pub fn round_rect(dc: HDC, rect: &RECT, radius: i32, fill: u32, stroke: Option<u32>) {
    let argb = |rgb: u32| 0xff00_0000 | rgb;
    let width = if stroke.is_some() { px(2) as f32 } else { 0.0 };
    let inset = width / 2.0;
    let (left, top) = (rect.left as f32 + inset, rect.top as f32 + inset);
    let (right, bottom) = (rect.right as f32 - inset, rect.bottom as f32 - inset);
    let size = radius as f32 * 2.0;
    unsafe {
        let mut graphics = std::ptr::null_mut();
        GdipCreateFromHDC(dc, &mut graphics);
        GdipSetSmoothingMode(graphics, SmoothingModeAntiAlias);
        GdipSetPixelOffsetMode(graphics, PixelOffsetModeHalf);
        let mut path = std::ptr::null_mut();
        GdipCreatePath(FillModeAlternate, &mut path);
        GdipAddPathArc(path, left, top, size, size, 180.0, 90.0);
        GdipAddPathArc(path, right - size, top, size, size, 270.0, 90.0);
        GdipAddPathArc(path, right - size, bottom - size, size, size, 0.0, 90.0);
        GdipAddPathArc(path, left, bottom - size, size, size, 90.0, 90.0);
        GdipClosePathFigure(path);
        let mut brush = std::ptr::null_mut();
        GdipCreateSolidFill(argb(fill), &mut brush);
        GdipFillPath(graphics, brush.cast(), path);
        GdipDeleteBrush(brush.cast());
        if let Some(stroke) = stroke {
            let mut pen = std::ptr::null_mut();
            GdipCreatePen1(argb(stroke), width, UnitPixel, &mut pen);
            GdipDrawPath(graphics, pen, path);
            GdipDeletePen(pen);
        }
        GdipDeletePath(path);
        GdipDeleteGraphics(graphics);
    }
}
