use std::cell::Cell;
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::null_mut;
use std::rc::Rc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows::Win32::Foundation::{COLORREF, HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWM_WINDOW_CORNER_PREFERENCE, DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR,
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    DWMWINDOWATTRIBUTE, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BS_SOLID, BeginPaint, BitBlt, CLEARTYPE_QUALITY,
    CLIP_DEFAULT_PRECIS, CreateBitmap, CreateCompatibleBitmap, CreateCompatibleDC,
    CreateDIBSection, CreateFontW, CreatePen, CreateSolidBrush, DEFAULT_CHARSET, DIB_RGB_COLORS,
    DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC,
    DeleteObject, DrawTextW, Ellipse, EndPaint, ExtCreatePen, FF_SWISS, FW_NORMAL, FW_SEMIBOLD,
    FillRect, GetMonitorInfoW, GetWindowDC, HBITMAP, HBRUSH, HDC, HFONT, HGDIOBJ, InvalidateRect,
    LOGBRUSH, LineTo, MONITOR_DEFAULTTONEAREST, MONITORINFO, MapWindowPoints, MonitorFromPoint,
    MoveToEx, OPAQUE, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PEN_STYLE, PS_ENDCAP_ROUND, PS_GEOMETRIC,
    PS_JOIN_ROUND, PS_SOLID, PtInRect, ReleaseDC, RoundRect, SRCCOPY, SelectObject, SetBkColor,
    SetBkMode, SetTextColor, TRANSPARENT, UpdateWindow,
};
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::UI::Controls::{
    COMBOBOXINFO, DRAWITEMSTRUCT, GetComboBoxInfo, ODS_DISABLED, ODS_FOCUS, ODS_SELECTED,
    TBM_GETCHANNELRECT, TBM_GETRANGEMAX, TBM_GETRANGEMIN, TBM_GETTHUMBRECT, TBM_SETPOS,
};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, IsWindowEnabled, ReleaseCapture, SetCapture, SetFocus, TME_LEAVE, TRACKMOUSEEVENT,
    TrackMouseEvent, VK_SPACE,
};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BM_SETCHECK, BN_CLICKED, CB_GETCURSEL, CB_GETDROPPEDSTATE, CB_GETLBTEXT,
    CB_GETLBTEXTLEN, CB_SETCURSEL, CreateIconIndirect, DestroyIcon, GetClientRect, GetCursorPos,
    GetDlgCtrlID, GetParent, GetWindowLongW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    HICON, ICON_BIG, ICON_SMALL, ICONINFO, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SendMessageW,
    SetWindowPos, WINDOW_EX_STYLE, WINDOW_STYLE, WM_ENABLE, WM_ERASEBKGND, WM_GETFONT, WM_KEYDOWN,
    WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCDESTROY, WM_NCPAINT,
    WM_PAINT, WM_PRINTCLIENT, WM_SETFOCUS, WM_SETFONT, WM_SETICON, WM_SETREDRAW, WM_SETTEXT,
    WM_USER,
};
use windows_core::{PCSTR, PCWSTR, s, w};

// ============================================================================
// Dynamic System32 `uxtheme.dll` Dark Scrollbars & Dark Native Tray Menus
// ============================================================================

type SetWindowThemeFn = unsafe extern "system" fn(HWND, PCWSTR, PCWSTR) -> i32;
type SetPreferredAppModeFn = unsafe extern "system" fn(i32) -> i32;
type FlushMenuThemesFn = unsafe extern "system" fn();
type RtlGetVersionFn = unsafe extern "system" fn(*mut RtlOsVersionInfoW) -> i32;

#[repr(C)]
struct RtlOsVersionInfoW {
    dw_os_version_info_size: u32,
    dw_major_version: u32,
    dw_minor_version: u32,
    dw_build_number: u32,
    dw_platform_id: u32,
    sz_csd_version: [u16; 128],
}

struct UxThemeDarkApi {
    set_window_theme: Option<SetWindowThemeFn>,
    set_preferred_app_mode: Option<SetPreferredAppModeFn>,
    flush_menu_themes: Option<FlushMenuThemesFn>,
}

fn windows_build_supports_preferred_app_mode() -> bool {
    unsafe {
        let Ok(ntdll) = GetModuleHandleW(w!("ntdll.dll")) else {
            return false;
        };
        let Some(proc) = GetProcAddress(ntdll, s!("RtlGetVersion")) else {
            return false;
        };
        let rtl_get_version: RtlGetVersionFn = std::mem::transmute(proc);
        let mut info = RtlOsVersionInfoW {
            dw_os_version_info_size: size_of::<RtlOsVersionInfoW>() as u32,
            dw_major_version: 0,
            dw_minor_version: 0,
            dw_build_number: 0,
            dw_platform_id: 0,
            sz_csd_version: [0u16; 128],
        };
        if rtl_get_version(&mut info) == 0 {
            info.dw_major_version > 10
                || (info.dw_major_version == 10 && info.dw_build_number >= 18362)
        } else {
            false
        }
    }
}

fn uxtheme_dark_api() -> &'static UxThemeDarkApi {
    static API: OnceLock<UxThemeDarkApi> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let hmod: HMODULE = LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
            .unwrap_or_default();
        if hmod.is_invalid() || hmod.0.is_null() {
            return UxThemeDarkApi {
                set_window_theme: None,
                set_preferred_app_mode: None,
                flush_menu_themes: None,
            };
        }

        let set_window_theme = GetProcAddress(hmod, s!("SetWindowTheme"))
            .map(|p| std::mem::transmute::<_, SetWindowThemeFn>(p));

        let (set_preferred_app_mode, flush_menu_themes) =
            if windows_build_supports_preferred_app_mode() {
                let sp = GetProcAddress(hmod, PCSTR(135usize as *const u8))
                    .map(|p| std::mem::transmute::<_, SetPreferredAppModeFn>(p));
                let fl = GetProcAddress(hmod, PCSTR(136usize as *const u8))
                    .map(|p| std::mem::transmute::<_, FlushMenuThemesFn>(p));
                (sp, fl)
            } else {
                (None, None)
            };

        UxThemeDarkApi {
            set_window_theme,
            set_preferred_app_mode,
            flush_menu_themes,
        }
    })
}

/// Opts the process into Windows 11 native dark popup menus (System Tray context menu) and dark scrollbars.
pub fn enable_win11_dark_app_and_menus() {
    let api = uxtheme_dark_api();
    unsafe {
        // PreferredAppMode::ForceDark = 2 ensures cohesive dark tray popup menus & scrollbars:
        if let Some(set_mode) = api.set_preferred_app_mode {
            let _ = set_mode(2);
        }
        if let Some(flush) = api.flush_menu_themes {
            flush();
        }
    }
}

/// Applies the official `DarkMode_Explorer` visual theme to `hwnd` so native scrollbars and popups render dark.
pub(crate) unsafe fn apply_dark_explorer_theme(hwnd: HWND) {
    if hwnd.0.is_null() {
        return;
    }
    if let Some(set_theme) = uxtheme_dark_api().set_window_theme {
        unsafe {
            let _ = set_theme(hwnd, w!("DarkMode_Explorer"), PCWSTR::null());
        }
    }
}

/// Pack RGB bytes into a Win32 `COLORREF` (`0x00BBGGRR`).
#[inline]
pub const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

// ============================================================================
// Cohesive Windows 11 High-Contrast Dark Mode Palette
// ============================================================================

/// Deep matte charcoal window canvas (`#111318`).
pub const CLR_CANVAS: COLORREF = rgb(0x11, 0x13, 0x18);
/// Elevated dark slate section card surface (`#1A1D24`).
pub const CLR_CARD: COLORREF = rgb(0x1A, 0x1D, 0x24);
/// Subtle 1px card & window border (`#2B303B`).
pub const CLR_CARD_BORDER: COLORREF = rgb(0x2B, 0x30, 0x3B);
/// Subtle section header divider (`#242934`).
pub const CLR_CARD_DIVIDER: COLORREF = rgb(0x24, 0x29, 0x34);

/// Input / Combobox / Inset telemetry surface (`#14171D`).
pub const CLR_INPUT_BG: COLORREF = rgb(0x14, 0x17, 0x1D);
/// Hovered input / combobox fill (`#191D26`).
pub const CLR_INPUT_HOVER: COLORREF = rgb(0x19, 0x1D, 0x26);
/// Disabled input / combobox fill (`#161920`).
pub const CLR_INPUT_DISABLED: COLORREF = rgb(0x16, 0x19, 0x20);
/// Crisp input / combobox resting border (`#303643`).
pub const CLR_INPUT_BORDER: COLORREF = rgb(0x30, 0x36, 0x43);
/// Hovered input / combobox border (`#475569`).
pub const CLR_INPUT_BORDER_HOVER: COLORREF = rgb(0x47, 0x55, 0x69);
/// Disabled control border (`#242934`).
pub const CLR_BORDER_DISABLED: COLORREF = rgb(0x24, 0x29, 0x34);
/// Inset telemetry banner border (`#262C38`).
pub const CLR_INSET_BORDER: COLORREF = rgb(0x26, 0x2C, 0x38);

/// Dropdown popup listbox background (`#161922`).
pub const CLR_DROPDOWN_BG: COLORREF = rgb(0x16, 0x19, 0x22);
/// Dropdown hovered/selected row background (`#22314C`).
pub const CLR_DROPDOWN_SEL: COLORREF = rgb(0x22, 0x31, 0x4C);

/// Primary electric-blue accent (`#3B82F6`).
pub const CLR_ACCENT: COLORREF = rgb(0x3B, 0x82, 0xF6);
/// Primary CTA hover (`#2563EB`).
pub const CLR_ACCENT_HOVER: COLORREF = rgb(0x25, 0x63, 0xEB);
/// Primary CTA pressed (`#1D4ED8`).
pub const CLR_ACCENT_ACTIVE: COLORREF = rgb(0x1D, 0x4E, 0xD8);
/// Lighter electric-blue highlight (`#60A5FA`).
pub const CLR_ACCENT_LIGHT: COLORREF = rgb(0x60, 0xA5, 0xFA);

/// Secondary button fill (`#232834`).
pub const CLR_BTN_SEC: COLORREF = rgb(0x23, 0x28, 0x34);
/// Secondary button hover (`#2D3342`).
pub const CLR_BTN_SEC_HOVER: COLORREF = rgb(0x2D, 0x33, 0x42);
/// Secondary button pressed (`#1C202B`).
pub const CLR_BTN_SEC_ACTIVE: COLORREF = rgb(0x1C, 0x20, 0x2B);
/// Secondary button border (`#323948`).
pub const CLR_BTN_SEC_BORDER: COLORREF = rgb(0x32, 0x39, 0x48);

/// Crisp soft white primary text (`#F1F5F9`).
pub const CLR_TEXT_PRIMARY: COLORREF = rgb(0xF1, 0xF5, 0xF9);
/// Pure white CTA text (`#FFFFFF`).
pub const CLR_TEXT_WHITE: COLORREF = rgb(0xFF, 0xFF, 0xFF);
/// Muted slate secondary / field label text (`#94A3B8`).
pub const CLR_TEXT_SECONDARY: COLORREF = rgb(0x94, 0xA3, 0xB8);
/// Disabled control text (`#64748B`).
pub const CLR_TEXT_DISABLED: COLORREF = rgb(0x64, 0x74, 0x8B);

/// Semantic emerald green (`#34D399`).
pub const CLR_STATUS_OK: COLORREF = rgb(0x34, 0xD3, 0x99);
/// Semantic amber warning (`#FBBF24`).
pub const CLR_STATUS_WARN: COLORREF = rgb(0xFB, 0xBF, 0x24);
/// Semantic coral error (`#F87171`).
pub const CLR_STATUS_ERR: COLORREF = rgb(0xF8, 0x71, 0x71);

/// Win32 `WM_MOUSELEAVE` constant (`0x02A3`).
const WM_MOUSELEAVE_MSG: u32 = 0x02A3;
/// Win32 `WM_CAPTURECHANGED` constant (`0x0215`).
const WM_CAPTURECHANGED_MSG: u32 = 0x0215;
/// `<commctrl.h>` `TBM_GETPOS` (`WM_USER`).
const TBM_GETPOS_MSG: u32 = WM_USER;
/// `<winuser.h>` `CB_SETITEMHEIGHT` (`0x0153`).
pub const CB_SETITEMHEIGHT_MSG: u32 = 0x0153;
/// `<commctrl.h>` `CB_SETMINVISIBLE` (`0x1701`).
pub const CB_SETMINVISIBLE_MSG: u32 = 0x1701;
/// `<winuser.h>` `DM_GETDEFID` (`WM_USER + 0`) & `DC_HASDEFID` (`0x534B`).
pub const DM_GETDEFID_MSG: u32 = WM_USER;
pub const DC_HASDEFID_FLAG: usize = 0x534B;
/// `<winuser.h>` `SS_NOPREFIX` (`0x0080`) + `SS_ENDELLIPSIS` (`0x4000`).
pub const STATIC_CLEAN_STYLE: u32 = 0x0000_0080 | 0x0000_4000;

const SUBCLASS_ID_DARK_CTRL: usize = 0xFC11_DA24;
const SUBCLASS_ID_COMBO_LIST: usize = 0xFC11_CB01;

static LIVE_SUBCLASS_STATE_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Returns the number of live per-control `SubclassCtrlState` allocations (must return to `0` when UI windows close).
pub fn live_ui_subclass_state_count() -> usize {
    LIVE_SUBCLASS_STATE_COUNT.load(Ordering::Acquire)
}

#[inline]
pub fn scale_ui_px(px_96: i32, dpi: u32) -> i32 {
    ((px_96 as i64 * (dpi.max(96) as i64) + 48) / 96) as i32
}

// ============================================================================
// Per-Window RAII GDI Brushes, Fonts, and Custom Window Icons
// ============================================================================

pub struct DarkThemeResources {
    pub brush_canvas: HBRUSH,
    pub brush_card: HBRUSH,
    pub brush_input: HBRUSH,
    pub brush_input_disabled: HBRUSH,
    pub brush_dropdown: HBRUSH,
    pub font_section: HFONT,
    pub font_semibold: HFONT,
    pub font_normal: HFONT,
    pub icon_small: HICON,
    pub icon_big: HICON,
}

impl DarkThemeResources {
    pub(crate) unsafe fn new(dpi: u32) -> Self {
        unsafe {
            let (font_section, font_semibold, font_normal) = create_dark_ui_fonts(dpi);
            let small_px = scale_ui_px(16, dpi).clamp(16, 64) as usize;
            let big_px = scale_ui_px(32, dpi).clamp(32, 96) as usize;
            let icon_small = create_flashclip_app_hicon(small_px);
            let icon_big = create_flashclip_app_hicon(big_px);

            Self {
                brush_canvas: CreateSolidBrush(CLR_CANVAS),
                brush_card: CreateSolidBrush(CLR_CARD),
                brush_input: CreateSolidBrush(CLR_INPUT_BG),
                brush_input_disabled: CreateSolidBrush(CLR_INPUT_DISABLED),
                brush_dropdown: CreateSolidBrush(CLR_DROPDOWN_BG),
                font_section,
                font_semibold,
                font_normal,
                icon_small,
                icon_big,
            }
        }
    }

    /// Rebuilds the 3 DPI-scaled ClearType fonts on `WM_DPICHANGED`, returning the old fonts to delete
    /// AFTER `WM_SETFONT` has been broadcast to all child controls.
    pub(crate) unsafe fn replace_fonts_for_dpi(&mut self, dpi: u32) -> [HFONT; 3] {
        unsafe {
            let (new_sec, new_semi, new_norm) = create_dark_ui_fonts(dpi);
            let old_sec = std::mem::replace(&mut self.font_section, new_sec);
            let old_semi = std::mem::replace(&mut self.font_semibold, new_semi);
            let old_norm = std::mem::replace(&mut self.font_normal, new_norm);
            [old_sec, old_semi, old_norm]
        }
    }
}

pub(crate) unsafe fn delete_font_array(fonts: [HFONT; 3]) {
    unsafe {
        for f in fonts {
            if !f.is_invalid() && !f.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(f.0));
            }
        }
    }
}

impl Drop for DarkThemeResources {
    fn drop(&mut self) {
        unsafe {
            for b in [
                self.brush_canvas,
                self.brush_card,
                self.brush_input,
                self.brush_input_disabled,
                self.brush_dropdown,
            ] {
                if !b.is_invalid() && !b.0.is_null() {
                    let _ = DeleteObject(HGDIOBJ(b.0));
                }
            }
            delete_font_array([self.font_section, self.font_semibold, self.font_normal]);
            if !self.icon_small.is_invalid() && !self.icon_small.0.is_null() {
                let _ = DestroyIcon(self.icon_small);
            }
            if !self.icon_big.is_invalid() && !self.icon_big.0.is_null() {
                let _ = DestroyIcon(self.icon_big);
            }
        }
    }
}

unsafe fn create_dark_ui_fonts(dpi: u32) -> (HFONT, HFONT, HFONT) {
    unsafe {
        let h_sec = -scale_ui_px(14, dpi);
        let h_body = -scale_ui_px(13, dpi);
        let pitch_family = FF_SWISS.0 as u32;

        let make = |height: i32, weight: i32| -> HFONT {
            let f = CreateFontW(
                height,
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                pitch_family,
                w!("Segoe UI Variable Text"),
            );
            if !f.is_invalid() && !f.0.is_null() {
                f
            } else {
                CreateFontW(
                    height,
                    0,
                    0,
                    0,
                    weight,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    CLEARTYPE_QUALITY,
                    pitch_family,
                    w!("Segoe UI"),
                )
            }
        };

        (
            make(h_sec, FW_SEMIBOLD.0 as i32),
            make(h_body, FW_SEMIBOLD.0 as i32),
            make(h_body, FW_NORMAL.0 as i32),
        )
    }
}

// ============================================================================
// Windows 11 DWM Dark Title Bar, Rounded Frame, Border & Placement
// ============================================================================

pub(crate) unsafe fn apply_win11_dark_window_chrome(
    hwnd: HWND,
    icon_small: HICON,
    icon_big: HICON,
) {
    enable_win11_dark_app_and_menus();
    unsafe {
        apply_dark_explorer_theme(hwnd);
        let dark_on: i32 = 1;
        // Windows 11 / Win10 20H1+ immersive dark titlebar attribute (20), plus legacy fallback (19):
        if DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark_on as *const i32).cast(),
            size_of::<i32>() as u32,
        )
        .is_err()
        {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWINDOWATTRIBUTE(19),
                (&dark_on as *const i32).cast(),
                size_of::<i32>() as u32,
            );
        }

        let corner_pref: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&corner_pref as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
            size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );

        let caption_clr = CLR_CANVAS;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR,
            (&caption_clr as *const COLORREF).cast(),
            size_of::<COLORREF>() as u32,
        );

        let text_clr = CLR_TEXT_PRIMARY;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_TEXT_COLOR,
            (&text_clr as *const COLORREF).cast(),
            size_of::<COLORREF>() as u32,
        );

        let border_clr = CLR_CARD_BORDER;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            (&border_clr as *const COLORREF).cast(),
            size_of::<COLORREF>() as u32,
        );

        if !icon_small.is_invalid() && !icon_small.0.is_null() {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_SMALL as usize)),
                Some(LPARAM(icon_small.0 as isize)),
            );
        }
        if !icon_big.is_invalid() && !icon_big.0.is_null() {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_BIG as usize)),
                Some(LPARAM(icon_big.0 as isize)),
            );
        }
    }
}

/// Computes the exact outer window size required to achieve `(client_w_96, client_h_96)` at `dpi`,
/// optionally centering the window cleanly inside the active monitor's work area.
pub(crate) unsafe fn resize_window_to_client_area(
    hwnd: HWND,
    style: WINDOW_STYLE,
    ex_style: WINDOW_EX_STYLE,
    client_w_96: i32,
    client_h_96: i32,
    dpi: u32,
    center_on_monitor: bool,
) {
    unsafe {
        let cw = scale_ui_px(client_w_96, dpi);
        let ch = scale_ui_px(client_h_96, dpi);
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: cw,
            bottom: ch,
        };
        let _ = AdjustWindowRectExForDpi(&mut rc, style, false, ex_style, dpi.max(96));
        let outer_w = (rc.right - rc.left).max(cw);
        let outer_h = (rc.bottom - rc.top).max(ch);

        if center_on_monitor {
            let mut cursor = POINT { x: 200, y: 200 };
            let _ = GetCursorPos(&mut cursor);
            let hmon = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let (x, y) = if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                let wa = mi.rcWork;
                let avail_w = (wa.right - wa.left).max(outer_w);
                let avail_h = (wa.bottom - wa.top).max(outer_h);
                let cx = wa.left + (avail_w - outer_w) / 2;
                let cy = wa.top + (avail_h - outer_h) / 2;
                (cx.max(wa.left), cy.max(wa.top))
            } else {
                (120, 90)
            };
            let _ = SetWindowPos(
                hwnd,
                None,
                x,
                y,
                outer_w,
                outer_h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        } else {
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                outer_w,
                outer_h,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

// ============================================================================
// 4x-Supersampled Custom FlashClip Lightning/Clip Glyph (App Icon & Tray)
// ============================================================================

#[inline]
fn point_in_triangle(p: (f32, f32), a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> bool {
    let d1 = (p.0 - b.0) * (a.1 - b.1) - (a.0 - b.0) * (p.1 - b.1);
    let d2 = (p.0 - c.0) * (b.1 - c.1) - (b.0 - c.0) * (p.1 - c.1);
    let d3 = (p.0 - a.0) * (c.1 - a.1) - (c.0 - a.0) * (p.1 - a.1);
    let has_neg = (d1 < 0.0) || (d2 < 0.0) || (d3 < 0.0);
    let has_pos = (d1 > 0.0) || (d2 > 0.0) || (d3 > 0.0);
    !(has_neg && has_pos)
}

#[inline]
fn point_in_lightning_bolt(nx: f32, ny: f32) -> bool {
    let p = (nx, ny);
    // Upper crisp geometric slash of the lightning bolt + lower strike tip:
    let upper_a = point_in_triangle(p, (0.58, 0.17), (0.30, 0.53), (0.51, 0.53));
    let upper_b = point_in_triangle(p, (0.58, 0.17), (0.51, 0.53), (0.64, 0.17));
    let lower_a = point_in_triangle(p, (0.49, 0.46), (0.70, 0.46), (0.42, 0.83));
    let lower_b = point_in_triangle(p, (0.49, 0.46), (0.42, 0.83), (0.36, 0.83));
    upper_a || upper_b || lower_a || lower_b
}

#[inline]
fn sd_rounded_box(px: f32, py: f32, half_ext: f32, radius: f32) -> f32 {
    let qx = px.abs() - (half_ext - radius);
    let qy = py.abs() - (half_ext - radius);
    let out_d = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let in_d = qx.max(qy).min(0.0);
    out_d + in_d - radius
}

/// Generates a crisp 4x4-supersampled RGBA buffer for the FlashClip dark app icon (`dark_obsidian = true`)
/// or status-colored Windows 11 squircle tray badge (`dark_obsidian = false`, `accent_rgb`).
pub fn render_flashclip_squircle_rgba(
    size: usize,
    accent_rgb: [u8; 3],
    dark_obsidian: bool,
) -> Vec<u8> {
    let n = size.max(16);
    let mut rgba = vec![0u8; n * n * 4];
    let inv_n = 1.0 / (n as f32);

    // 4x4 supersampling grid for razor-sharp diagonal edges at 16px, 24px, 32px, and 48px:
    const SUB: usize = 4;
    let inv_sub = 1.0 / (SUB as f32);
    let weight = 1.0 / ((SUB * SUB) as f32);

    for y in 0..n {
        for x in 0..n {
            let mut acc_r = 0.0_f32;
            let mut acc_g = 0.0_f32;
            let mut acc_b = 0.0_f32;
            let mut acc_a = 0.0_f32;

            for sy in 0..SUB {
                for sx in 0..SUB {
                    let nx = ((x as f32) + ((sx as f32) + 0.5) * inv_sub) * inv_n;
                    let ny = ((y as f32) + ((sy as f32) + 0.5) * inv_sub) * inv_n;
                    let cx = nx - 0.5;
                    let cy = ny - 0.5;

                    let sd = sd_rounded_box(cx, cy, 0.445, 0.135);
                    if sd > 0.005 {
                        continue;
                    }

                    let is_rim = sd >= -0.052;
                    let grad = (1.0 - ny * 0.24).clamp(0.76, 1.15);

                    let (mut r, mut g, mut b) = if dark_obsidian {
                        // Deep obsidian-slate squircle with electric accent rim & subtle radial glow:
                        let base_r = 18.0 + (1.0 - ny) * 14.0;
                        let base_g = 23.0 + (1.0 - ny) * 18.0;
                        let base_b = 35.0 + (1.0 - ny) * 26.0;
                        let center_glow = (1.0 - (cx * cx + cy * cy).sqrt() * 2.1).clamp(0.0, 1.0);
                        let mut cr = base_r + (accent_rgb[0] as f32) * 0.22 * center_glow;
                        let mut cg = base_g + (accent_rgb[1] as f32) * 0.22 * center_glow;
                        let mut cb = base_b + (accent_rgb[2] as f32) * 0.25 * center_glow;
                        if is_rim {
                            cr = (accent_rgb[0] as f32) * 0.88 + 24.0;
                            cg = (accent_rgb[1] as f32) * 0.88 + 28.0;
                            cb = (accent_rgb[2] as f32) * 0.92 + 20.0;
                        }
                        (cr, cg, cb)
                    } else {
                        // High-visibility status squircle for Windows 11 system tray:
                        let mut cr = (accent_rgb[0] as f32) * grad;
                        let mut cg = (accent_rgb[1] as f32) * grad;
                        let mut cb = (accent_rgb[2] as f32) * grad;
                        if is_rim {
                            cr = (cr * 1.16 + 24.0).min(255.0);
                            cg = (cg * 1.16 + 24.0).min(255.0);
                            cb = (cb * 1.16 + 24.0).min(255.0);
                        }
                        (cr, cg, cb)
                    };

                    // Subtle clip corner brackets inside the dark app icon:
                    if dark_obsidian {
                        let corner_tick = ((0.16..=0.28).contains(&nx)
                            && (0.16..=0.205).contains(&ny))
                            || ((0.16..=0.205).contains(&nx) && (0.16..=0.28).contains(&ny))
                            || ((0.72..=0.84).contains(&nx) && (0.795..=0.84).contains(&ny))
                            || ((0.795..=0.84).contains(&nx) && (0.72..=0.84).contains(&ny));
                        if corner_tick {
                            r = 96.0;
                            g = 165.0;
                            b = 250.0;
                        }
                    }

                    if point_in_lightning_bolt(nx, ny) {
                        r = 248.0;
                        g = 251.0;
                        b = 255.0;
                    }

                    acc_r += r.clamp(0.0, 255.0);
                    acc_g += g.clamp(0.0, 255.0);
                    acc_b += b.clamp(0.0, 255.0);
                    acc_a += 1.0;
                }
            }

            if acc_a > 0.0 {
                let idx = (y * n + x) * 4;
                rgba[idx] = (acc_r / acc_a).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 1] = (acc_g / acc_a).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 2] = (acc_b / acc_a).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 3] = (acc_a * weight * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    rgba
}

/// Renders a 32×32 (or `size×size`) 4x-supersampled tray icon squircle with an optional
/// high-contrast crimson recording dot badge (`#EF4444` + dark halo + bright inner core) in the top-right corner.
pub fn render_flashclip_tray_badge_rgba(
    size: usize,
    accent_rgb: [u8; 3],
    recording_dot: bool,
) -> Vec<u8> {
    let mut rgba = render_flashclip_squircle_rgba(size, accent_rgb, false);
    if !recording_dot {
        return rgba;
    }

    let n = size.max(16);
    let inv_n = 1.0 / (n as f32);
    const SUB: usize = 4;
    let inv_sub = 1.0 / (SUB as f32);
    let weight = 1.0 / ((SUB * SUB) as f32);

    // Top-right corner badge center & radii in normalized [0, 1] icon coordinates:
    let dot_cx = 0.77_f32;
    let dot_cy = 0.23_f32;
    let halo_r = 0.225_f32;
    let red_r = 0.165_f32;
    let core_r = 0.062_f32;

    for y in 0..n {
        for x in 0..n {
            let idx = (y * n + x) * 4;
            let base_r = rgba[idx] as f32;
            let base_g = rgba[idx + 1] as f32;
            let base_b = rgba[idx + 2] as f32;
            let base_a = (rgba[idx + 3] as f32) / 255.0;

            let mut acc_r = 0.0_f32;
            let mut acc_g = 0.0_f32;
            let mut acc_b = 0.0_f32;
            let mut acc_a = 0.0_f32;
            let mut touched = false;

            for sy in 0..SUB {
                for sx in 0..SUB {
                    let nx = ((x as f32) + ((sx as f32) + 0.5) * inv_sub) * inv_n;
                    let ny = ((y as f32) + ((sy as f32) + 0.5) * inv_sub) * inv_n;
                    let dx = nx - dot_cx;
                    let dy = ny - dot_cy;
                    let d = (dx * dx + dy * dy).sqrt();

                    if d <= core_r {
                        touched = true;
                        acc_r += 255.0;
                        acc_g += 242.0;
                        acc_b += 242.0;
                        acc_a += 1.0;
                    } else if d <= red_r {
                        touched = true;
                        acc_r += 239.0;
                        acc_g += 68.0;
                        acc_b += 68.0;
                        acc_a += 1.0;
                    } else if d <= halo_r {
                        touched = true;
                        acc_r += 17.0;
                        acc_g += 19.0;
                        acc_b += 24.0;
                        acc_a += 1.0;
                    } else {
                        acc_r += base_r * base_a;
                        acc_g += base_g * base_a;
                        acc_b += base_b * base_a;
                        acc_a += base_a;
                    }
                }
            }

            if touched && acc_a > 0.0 {
                let out_a = (acc_a * weight).clamp(0.0, 1.0);
                rgba[idx] = (acc_r / acc_a).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 1] = (acc_g / acc_a).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 2] = (acc_b / acc_a).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    rgba
}

/// Creates a native 32-bit alpha Win32 `HICON` from our procedural FlashClip glyph.
///
/// # Safety
/// The caller owns the returned `HICON` (when non-null) and must release it with `DestroyIcon`.
pub unsafe fn create_flashclip_app_hicon(size: usize) -> HICON {
    unsafe {
        let n = size.max(16);
        let rgba = render_flashclip_squircle_rgba(n, [0x3B, 0x82, 0xF6], true);

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: n as i32,
                biHeight: -(n as i32), // Top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits: *mut c_void = null_mut();
        let Ok(hbm_color) = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            return HICON::default();
        };
        if hbm_color.is_invalid() || hbm_color.0.is_null() || bits.is_null() {
            if !hbm_color.is_invalid() && !hbm_color.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(hbm_color.0));
            }
            return HICON::default();
        }

        let dst = std::slice::from_raw_parts_mut(bits.cast::<u8>(), n * n * 4);
        for i in 0..(n * n) {
            let r = rgba[i * 4];
            let g = rgba[i * 4 + 1];
            let b = rgba[i * 4 + 2];
            let a = rgba[i * 4 + 3];
            // BGRA byte order for 32-bpp DIB:
            dst[i * 4] = b;
            dst[i * 4 + 1] = g;
            dst[i * 4 + 2] = r;
            dst[i * 4 + 3] = a;
        }

        let mask_stride_bytes = (n.div_ceil(16)) * 2;
        let mask_buf = vec![0u8; mask_stride_bytes * n];
        let hbm_mask: HBITMAP =
            CreateBitmap(n as i32, n as i32, 1, 1, Some(mask_buf.as_ptr().cast()));

        let icon_info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let hicon = CreateIconIndirect(&icon_info).unwrap_or_default();

        if !hbm_mask.is_invalid() && !hbm_mask.0.is_null() {
            let _ = DeleteObject(HGDIOBJ(hbm_mask.0));
        }
        let _ = DeleteObject(HGDIOBJ(hbm_color.0));
        hicon
    }
}

// ============================================================================
// Low-Level Double-Buffered GDI Painting Primitives
// ============================================================================

#[derive(Clone, Copy)]
pub struct SectionCardSpec {
    pub rect: RECT,
    pub title: &'static str,
}

#[derive(Clone, Copy)]
pub struct InsetBannerSpec {
    pub rect: RECT,
    pub accent_color: COLORREF,
}

#[derive(Clone, Copy)]
pub struct EditBoxSpec {
    pub hwnd: HWND,
    pub box_rect: RECT,
}

#[inline]
pub(crate) unsafe fn fill_solid_rect(hdc: HDC, rc: &RECT, color: COLORREF) {
    unsafe {
        let br = CreateSolidBrush(color);
        let _ = FillRect(hdc, rc, br);
        let _ = DeleteObject(HGDIOBJ(br.0));
    }
}

pub(crate) unsafe fn draw_rounded_box(
    hdc: HDC,
    rc: &RECT,
    radius: i32,
    fill_color: COLORREF,
    border_color: COLORREF,
) {
    unsafe {
        let br = CreateSolidBrush(fill_color);
        let pen = CreatePen(PS_SOLID, 1, border_color);
        let old_br = SelectObject(hdc, HGDIOBJ(br.0));
        let old_pen = SelectObject(hdc, HGDIOBJ(pen.0));
        let d = (radius.max(2)) * 2;
        let _ = RoundRect(hdc, rc.left, rc.top, rc.right, rc.bottom, d, d);
        let _ = SelectObject(hdc, old_br);
        let _ = SelectObject(hdc, old_pen);
        let _ = DeleteObject(HGDIOBJ(br.0));
        let _ = DeleteObject(HGDIOBJ(pen.0));
    }
}

unsafe fn draw_thick_round_line(
    hdc: HDC,
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
    width: u32,
    color: COLORREF,
) {
    unsafe {
        let lb = LOGBRUSH {
            lbStyle: BS_SOLID,
            lbColor: color,
            lbHatch: 0,
        };
        let style = PEN_STYLE(PS_GEOMETRIC.0 | PS_SOLID.0 | PS_ENDCAP_ROUND.0 | PS_JOIN_ROUND.0);
        let pen = ExtCreatePen(style, width.max(1), &lb, None);
        if !pen.is_invalid() && !pen.0.is_null() {
            let old = SelectObject(hdc, HGDIOBJ(pen.0));
            let _ = MoveToEx(hdc, x1, y1, None);
            let _ = LineTo(hdc, x2, y2);
            let _ = SelectObject(hdc, old);
            let _ = DeleteObject(HGDIOBJ(pen.0));
        }
    }
}

/// Runs `paint_fn(mem_dc, client_rc)` against an off-screen compatible bitmap and blits atomically in `WM_PAINT`.
pub(crate) unsafe fn paint_hwnd_double_buffered<F>(hwnd: HWND, paint_fn: F)
where
    F: FnOnce(HDC, RECT),
{
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        if hdc.is_invalid() || hdc.0.is_null() {
            return;
        }
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let w = (rc.right - rc.left).max(1);
        let h = (rc.bottom - rc.top).max(1);

        let mem_dc = CreateCompatibleDC(Some(hdc));
        let mem_bmp = CreateCompatibleBitmap(hdc, w, h);
        if !mem_dc.is_invalid()
            && !mem_dc.0.is_null()
            && !mem_bmp.is_invalid()
            && !mem_bmp.0.is_null()
        {
            let old_bmp = SelectObject(mem_dc, HGDIOBJ(mem_bmp.0));
            paint_fn(mem_dc, rc);
            let _ = BitBlt(hdc, 0, 0, w, h, Some(mem_dc), 0, 0, SRCCOPY);
            let _ = SelectObject(mem_dc, old_bmp);
            let _ = DeleteObject(HGDIOBJ(mem_bmp.0));
            let _ = DeleteDC(mem_dc);
        } else {
            paint_fn(hdc, rc);
            if !mem_bmp.is_invalid() && !mem_bmp.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(mem_bmp.0));
            }
            if !mem_dc.is_invalid() && !mem_dc.0.is_null() {
                let _ = DeleteDC(mem_dc);
            }
        }
        let _ = EndPaint(hwnd, &ps);
    }
}

/// Paints the dark window canvas (`#111318`), elevated rounded section cards (`#1A1D24` + `DT_NOPREFIX` titles),
/// inset status/telemetry pills (`#14171D`), and padded rounded `EDIT` containers (with `#3B82F6` live focus ring).
pub(crate) unsafe fn paint_dark_dialog_surface(
    hdc: HDC,
    client_rc: &RECT,
    dpi: u32,
    font_section: HFONT,
    cards: &[SectionCardSpec],
    banners: &[InsetBannerSpec],
    edit_boxes: &[EditBoxSpec],
) {
    unsafe {
        fill_solid_rect(hdc, client_rc, CLR_CANVAS);

        let card_r = scale_ui_px(9, dpi);
        let box_r = scale_ui_px(6, dpi);
        let focused = GetFocus();

        let _ = SetBkMode(hdc, TRANSPARENT);
        let old_font = if !font_section.is_invalid() && !font_section.0.is_null() {
            Some(SelectObject(hdc, HGDIOBJ(font_section.0)))
        } else {
            None
        };

        for card in cards {
            draw_rounded_box(hdc, &card.rect, card_r, CLR_CARD, CLR_CARD_BORDER);

            // Crisp electric-blue vertical header pill + `DT_NOPREFIX` title (fixes `&` rendering cleanly!):
            let pill_x = card.rect.left + scale_ui_px(16, dpi);
            let pill_top = card.rect.top + scale_ui_px(10, dpi);
            let pill_rc = RECT {
                left: pill_x,
                top: pill_top,
                right: pill_x + scale_ui_px(3, dpi).max(2),
                bottom: pill_top + scale_ui_px(15, dpi),
            };
            draw_rounded_box(hdc, &pill_rc, scale_ui_px(2, dpi), CLR_ACCENT, CLR_ACCENT);

            let mut title_rc = RECT {
                left: pill_rc.right + scale_ui_px(9, dpi),
                top: card.rect.top + scale_ui_px(6, dpi),
                right: card.rect.right - scale_ui_px(16, dpi),
                bottom: card.rect.top + scale_ui_px(31, dpi),
            };
            let _ = SetTextColor(hdc, CLR_TEXT_PRIMARY);
            let mut utf16: Vec<u16> = card.title.encode_utf16().collect();
            let _ = DrawTextW(
                hdc,
                &mut utf16,
                &mut title_rc,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );

            // Subtle 1px divider separating header from card body:
            let div_y = card.rect.top + scale_ui_px(35, dpi);
            let div_rc = RECT {
                left: card.rect.left + scale_ui_px(16, dpi),
                top: div_y,
                right: card.rect.right - scale_ui_px(16, dpi),
                bottom: div_y + 1,
            };
            fill_solid_rect(hdc, &div_rc, CLR_CARD_DIVIDER);
        }

        if let Some(prev) = old_font {
            let _ = SelectObject(hdc, prev);
        }

        for banner in banners {
            draw_rounded_box(hdc, &banner.rect, box_r, CLR_INPUT_BG, CLR_INSET_BORDER);
            let bar_w = scale_ui_px(3, dpi).max(3);
            let bar_rc = RECT {
                left: banner.rect.left + scale_ui_px(4, dpi),
                top: banner.rect.top + scale_ui_px(6, dpi),
                right: banner.rect.left + scale_ui_px(4, dpi) + bar_w,
                bottom: banner.rect.bottom - scale_ui_px(6, dpi),
            };
            draw_rounded_box(
                hdc,
                &bar_rc,
                scale_ui_px(2, dpi),
                banner.accent_color,
                banner.accent_color,
            );
        }

        for eb in edit_boxes {
            if eb.hwnd.0.is_null() {
                continue;
            }
            let enabled = IsWindowEnabled(eb.hwnd).as_bool();
            let is_focus = enabled && focused == eb.hwnd;
            let fill = if enabled {
                CLR_INPUT_BG
            } else {
                CLR_INPUT_DISABLED
            };
            let border = if is_focus {
                CLR_ACCENT
            } else if enabled {
                CLR_INPUT_BORDER
            } else {
                CLR_BORDER_DISABLED
            };
            draw_rounded_box(hdc, &eb.box_rect, box_r, fill, border);
        }
    }
}

/// Positions a borderless `EDIT` `HWND` cleanly centered inside `box_rect` so text sits vertically centered
/// with modern horizontal padding inside its custom-painted rounded `#14171D` container.
pub(crate) unsafe fn position_padded_edit_control(
    edit_hwnd: HWND,
    box_x: i32,
    box_y: i32,
    box_w: i32,
    box_h: i32,
    dpi: u32,
) -> EditBoxSpec {
    let box_rect = RECT {
        left: box_x,
        top: box_y,
        right: box_x + box_w,
        bottom: box_y + box_h,
    };
    if !edit_hwnd.0.is_null() {
        let pad_x = scale_ui_px(8, dpi);
        let inner_h = scale_ui_px(18, dpi).min((box_h - 4).max(12));
        let pad_y = ((box_h - inner_h) / 2).max(2);
        unsafe {
            let _ = SetWindowPos(
                edit_hwnd,
                None,
                box_x + pad_x,
                box_y + pad_y,
                (box_w - pad_x * 2).max(12),
                inner_h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
    EditBoxSpec {
        hwnd: edit_hwnd,
        box_rect,
    }
}

/// Focuses the inner `EDIT` control when the user clicks anywhere inside its padded rounded container `box_rect`.
pub(crate) unsafe fn focus_padded_edit_on_parent_click(
    edit_boxes: &[EditBoxSpec],
    lparam: LPARAM,
) -> bool {
    let x = (lparam.0 & 0xFFFF) as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
    let pt = POINT { x, y };
    unsafe {
        for eb in edit_boxes {
            if !eb.hwnd.0.is_null()
                && PtInRect(&eb.box_rect, pt).as_bool()
                && IsWindowEnabled(eb.hwnd).as_bool()
            {
                let _ = SetFocus(Some(eb.hwnd));
                return true;
            }
        }
    }
    false
}

// ============================================================================
// Dark Control Subclasses & Owner-Draw Painters (Buttons, Checkboxes, Combos, Edits, Sliders)
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
enum SubclassCtrlKind {
    OwnerButton {
        is_primary_cta: bool,
        parent_bg: COLORREF,
    },
    Checkbox {
        parent_bg: COLORREF,
    },
    ComboBox {
        parent_bg: COLORREF,
    },
    EditBox,
    Trackbar {
        parent_bg: COLORREF,
    },
}

struct SubclassCtrlState {
    kind: SubclassCtrlKind,
    hovered: Cell<bool>,
    pressed: Cell<bool>,
    tracking_leave: Cell<bool>,
    font_raw: Cell<isize>,
    combo_list_subclassed: Cell<bool>,
}

impl SubclassCtrlState {
    fn new(kind: SubclassCtrlKind) -> Rc<Self> {
        LIVE_SUBCLASS_STATE_COUNT.fetch_add(1, Ordering::AcqRel);
        Rc::new(Self {
            kind,
            hovered: Cell::new(false),
            pressed: Cell::new(false),
            tracking_leave: Cell::new(false),
            font_raw: Cell::new(0),
            combo_list_subclassed: Cell::new(false),
        })
    }

    #[inline]
    unsafe fn font(&self, hwnd: HWND) -> HFONT {
        let raw = self.font_raw.get();
        if raw != 0 {
            HFONT(raw as *mut c_void)
        } else {
            let f = unsafe { SendMessageW(hwnd, WM_GETFONT, Some(WPARAM(0)), Some(LPARAM(0))).0 };
            HFONT(f as *mut c_void)
        }
    }
}

impl Drop for SubclassCtrlState {
    fn drop(&mut self) {
        LIVE_SUBCLASS_STATE_COUNT.fetch_sub(1, Ordering::AcqRel);
    }
}

unsafe fn install_ctrl_subclass(hwnd: HWND, kind: SubclassCtrlKind) {
    if hwnd.0.is_null() {
        return;
    }
    let state = SubclassCtrlState::new(kind);
    let raw = Rc::into_raw(state);
    unsafe {
        if !SetWindowSubclass(
            hwnd,
            Some(dark_ctrl_subclass_proc),
            SUBCLASS_ID_DARK_CTRL,
            raw as usize,
        )
        .as_bool()
        {
            drop(Rc::from_raw(raw));
        }
    }
}

pub(crate) unsafe fn install_dark_button_subclass(
    hwnd: HWND,
    is_primary_cta: bool,
    parent_bg: COLORREF,
) {
    unsafe {
        install_ctrl_subclass(
            hwnd,
            SubclassCtrlKind::OwnerButton {
                is_primary_cta,
                parent_bg,
            },
        );
    }
}

pub(crate) unsafe fn install_dark_checkbox_subclass(hwnd: HWND, parent_bg: COLORREF) {
    unsafe {
        install_ctrl_subclass(hwnd, SubclassCtrlKind::Checkbox { parent_bg });
    }
}

pub(crate) unsafe fn install_dark_combobox_subclass(hwnd: HWND, parent_bg: COLORREF) {
    unsafe {
        apply_dark_explorer_theme(hwnd);
        install_ctrl_subclass(hwnd, SubclassCtrlKind::ComboBox { parent_bg });
        ensure_combo_dropdown_list_subclassed(hwnd);
    }
}

pub(crate) unsafe fn install_dark_edit_subclass(hwnd: HWND) {
    unsafe {
        apply_dark_explorer_theme(hwnd);
        install_ctrl_subclass(hwnd, SubclassCtrlKind::EditBox);
    }
}

pub(crate) unsafe fn install_dark_trackbar_subclass(hwnd: HWND, parent_bg: COLORREF) {
    unsafe {
        install_ctrl_subclass(hwnd, SubclassCtrlKind::Trackbar { parent_bg });
    }
}

unsafe fn ensure_combo_dropdown_list_subclassed(combo_hwnd: HWND) {
    unsafe {
        let mut cbi = COMBOBOXINFO {
            cbSize: size_of::<COMBOBOXINFO>() as u32,
            ..Default::default()
        };
        if GetComboBoxInfo(combo_hwnd, &mut cbi).is_ok() && !cbi.hwndList.0.is_null() {
            apply_dark_explorer_theme(cbi.hwndList);
            let _ = SetWindowSubclass(
                cbi.hwndList,
                Some(combo_list_subclass_proc),
                SUBCLASS_ID_COMBO_LIST,
                0,
            );
        }
    }
}

/// Paints a crisp 1px dark border around the popup `ComboLBox` dropdown window instead of classic light gray.
unsafe extern "system" fn combo_list_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    uid_subclass: usize,
    _ref_data: usize,
) -> LRESULT {
    unsafe {
        if msg == WM_NCDESTROY {
            let _ = RemoveWindowSubclass(hwnd, Some(combo_list_subclass_proc), uid_subclass);
            return DefSubclassProc(hwnd, msg, wparam, lparam);
        }
        if msg == WM_NCPAINT {
            let res = DefSubclassProc(hwnd, msg, wparam, lparam);
            let hdc = GetWindowDC(Some(hwnd));
            if !hdc.is_invalid() && !hdc.0.is_null() {
                let mut rc = RECT::default();
                if GetWindowRect(hwnd, &mut rc).is_ok() {
                    let w = rc.right - rc.left;
                    let h = rc.bottom - rc.top;
                    if w > 2 && h > 2 {
                        let top = RECT {
                            left: 0,
                            top: 0,
                            right: w,
                            bottom: 1,
                        };
                        let bot = RECT {
                            left: 0,
                            top: h - 1,
                            right: w,
                            bottom: h,
                        };
                        let lft = RECT {
                            left: 0,
                            top: 0,
                            right: 1,
                            bottom: h,
                        };
                        let rgt = RECT {
                            left: w - 1,
                            top: 0,
                            right: w,
                            bottom: h,
                        };
                        for edge in [&top, &bot, &lft, &rgt] {
                            fill_solid_rect(hdc, edge, CLR_INPUT_BORDER_HOVER);
                        }
                    }
                }
                let _ = ReleaseDC(Some(hwnd), hdc);
            }
            return res;
        }
        DefSubclassProc(hwnd, msg, wparam, lparam)
    }
}

unsafe fn read_window_utf16(hwnd: HWND) -> Vec<u16> {
    unsafe {
        if hwnd.0.is_null() {
            return Vec::new();
        }
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return Vec::new();
        }
        let mut buf = vec![0u16; (len as usize) + 2];
        let copied = GetWindowTextW(hwnd, &mut buf);
        if copied <= 0 {
            Vec::new()
        } else {
            buf.truncate(copied as usize);
            buf
        }
    }
}

unsafe fn read_combo_item_utf16(combo_hwnd: HWND, item_idx: i32) -> Vec<u16> {
    unsafe {
        if combo_hwnd.0.is_null() || item_idx < 0 {
            return Vec::new();
        }
        let len = SendMessageW(
            combo_hwnd,
            CB_GETLBTEXTLEN,
            Some(WPARAM(item_idx as usize)),
            Some(LPARAM(0)),
        )
        .0;
        if len <= 0 {
            return Vec::new();
        }
        let mut buf = vec![0u16; (len as usize) + 2];
        let copied = SendMessageW(
            combo_hwnd,
            CB_GETLBTEXT,
            Some(WPARAM(item_idx as usize)),
            Some(LPARAM(buf.as_mut_ptr() as isize)),
        )
        .0;
        if copied <= 0 {
            Vec::new()
        } else {
            buf.truncate((copied as usize).min(buf.len()));
            buf
        }
    }
}

unsafe fn invalidate_parent_box_around_child(child_hwnd: HWND, logical_expand_96: i32) {
    unsafe {
        let Ok(parent) = GetParent(child_hwnd) else {
            return;
        };
        if parent.0.is_null() {
            return;
        }
        let dpi = GetDpiForWindow(child_hwnd).max(96);
        let expand_px = scale_ui_px(logical_expand_96, dpi);
        let mut rc = RECT::default();
        if GetWindowRect(child_hwnd, &mut rc).is_ok() {
            let pts = std::slice::from_raw_parts_mut((&mut rc as *mut RECT).cast::<POINT>(), 2);
            let _ = MapWindowPoints(None, Some(parent), pts);
            rc.left -= expand_px;
            rc.top -= expand_px;
            rc.right += expand_px;
            rc.bottom += expand_px;
            let _ = InvalidateRect(Some(parent), Some(&rc), false);
        }
    }
}

unsafe extern "system" fn dark_ctrl_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    uid_subclass: usize,
    ref_data: usize,
) -> LRESULT {
    unsafe {
        if msg == WM_NCDESTROY {
            let _ = RemoveWindowSubclass(hwnd, Some(dark_ctrl_subclass_proc), uid_subclass);
            if ref_data != 0 {
                drop(Rc::from_raw(ref_data as *const SubclassCtrlState));
            }
            return DefSubclassProc(hwnd, msg, wparam, lparam);
        }

        if ref_data == 0 {
            return DefSubclassProc(hwnd, msg, wparam, lparam);
        }
        // Hold a strong stack `Rc` for the full duration of this frame so re-entrant `DestroyWindow`
        // inside `WM_COMMAND` or `DefSubclassProc` can NEVER free `SubclassCtrlState` out from under us!
        let ptr = ref_data as *const SubclassCtrlState;
        Rc::increment_strong_count(ptr);
        let st = Rc::from_raw(ptr);

        if msg == WM_SETFONT {
            st.font_raw.set(wparam.0 as isize);
            let res = DefSubclassProc(hwnd, msg, wparam, LPARAM(0));
            let _ = InvalidateRect(Some(hwnd), None, false);
            return res;
        }

        // Hover tracking across all interactive dark controls:
        if msg == WM_MOUSEMOVE {
            if !st.tracking_leave.get() {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                if TrackMouseEvent(&mut tme).is_ok() {
                    st.tracking_leave.set(true);
                }
            }
            if !st.hovered.replace(true) && !matches!(st.kind, SubclassCtrlKind::EditBox) {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        } else if msg == WM_MOUSELEAVE_MSG {
            st.tracking_leave.set(false);
            if st.hovered.replace(false) && !matches!(st.kind, SubclassCtrlKind::EditBox) {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        }

        match st.kind {
            SubclassCtrlKind::EditBox => {
                let res = DefSubclassProc(hwnd, msg, wparam, lparam);
                if matches!(msg, WM_SETFOCUS | WM_KILLFOCUS | WM_ENABLE) {
                    invalidate_parent_box_around_child(hwnd, 14);
                    if msg == WM_ENABLE {
                        let _ = InvalidateRect(Some(hwnd), None, true);
                    }
                }
                res
            }

            SubclassCtrlKind::OwnerButton { .. } => {
                // `BS_OWNERDRAW` buttons paint via `WM_DRAWITEM`.
                if msg == WM_ERASEBKGND {
                    return LRESULT(1);
                }
                let res = DefSubclassProc(hwnd, msg, wparam, lparam);
                if matches!(msg, WM_ENABLE | WM_SETFOCUS | WM_KILLFOCUS | WM_SETTEXT) {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                res
            }

            SubclassCtrlKind::Checkbox { parent_bg } => match msg {
                WM_ERASEBKGND => LRESULT(1),
                WM_PAINT | WM_PRINTCLIENT => {
                    let font = st.font(hwnd);
                    let hovered = st.hovered.get();
                    let pressed = st.pressed.get();
                    paint_hwnd_double_buffered(hwnd, |mem_dc, rc| {
                        paint_dark_checkbox_dc(
                            hwnd, mem_dc, &rc, parent_bg, font, hovered, pressed,
                        );
                    });
                    LRESULT(0)
                }
                WM_LBUTTONDOWN => {
                    if IsWindowEnabled(hwnd).as_bool() {
                        let _ = SetFocus(Some(hwnd));
                        let _ = SetCapture(hwnd);
                        st.pressed.set(true);
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    LRESULT(0)
                }
                WM_LBUTTONUP => {
                    if st.pressed.replace(false) {
                        let _ = ReleaseCapture();
                        let mut rc = RECT::default();
                        let _ = GetClientRect(hwnd, &mut rc);
                        let pt = POINT {
                            x: (lparam.0 & 0xFFFF) as i16 as i32,
                            y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
                        };
                        if PtInRect(&rc, pt).as_bool() && IsWindowEnabled(hwnd).as_bool() {
                            toggle_checkbox_and_notify_parent(hwnd);
                        }
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    LRESULT(0)
                }
                WM_KEYDOWN if wparam.0 == (VK_SPACE.0 as usize) => {
                    if IsWindowEnabled(hwnd).as_bool() && !st.pressed.replace(true) {
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    LRESULT(0)
                }
                WM_KEYUP if wparam.0 == (VK_SPACE.0 as usize) => {
                    if st.pressed.replace(false) && IsWindowEnabled(hwnd).as_bool() {
                        toggle_checkbox_and_notify_parent(hwnd);
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    LRESULT(0)
                }
                WM_CAPTURECHANGED_MSG => {
                    if st.pressed.replace(false) {
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    DefSubclassProc(hwnd, msg, wparam, lparam)
                }
                BM_SETCHECK | WM_SETTEXT | WM_SETFOCUS | WM_KILLFOCUS | WM_ENABLE => {
                    if msg == WM_KILLFOCUS {
                        st.pressed.set(false);
                    }
                    let _ = SendMessageW(hwnd, WM_SETREDRAW, Some(WPARAM(0)), Some(LPARAM(0)));
                    let res = DefSubclassProc(hwnd, msg, wparam, lparam);
                    let _ = SendMessageW(hwnd, WM_SETREDRAW, Some(WPARAM(1)), Some(LPARAM(0)));
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    res
                }
                _ => DefSubclassProc(hwnd, msg, wparam, lparam),
            },

            SubclassCtrlKind::ComboBox { parent_bg } => {
                if !st.combo_list_subclassed.get() {
                    ensure_combo_dropdown_list_subclassed(hwnd);
                    st.combo_list_subclassed.set(true);
                }
                match msg {
                    WM_ERASEBKGND => LRESULT(1),
                    WM_PAINT | WM_PRINTCLIENT => {
                        let font = st.font(hwnd);
                        let hovered = st.hovered.get();
                        paint_hwnd_double_buffered(hwnd, |mem_dc, rc| {
                            paint_dark_combobox_face_dc(
                                hwnd, mem_dc, &rc, parent_bg, font, hovered,
                            );
                        });
                        LRESULT(0)
                    }
                    WM_LBUTTONDOWN | WM_LBUTTONUP | WM_KEYDOWN | WM_KEYUP | WM_SETFOCUS
                    | WM_KILLFOCUS | WM_ENABLE | CB_SETCURSEL => {
                        let res = DefSubclassProc(hwnd, msg, wparam, lparam);
                        let _ = InvalidateRect(Some(hwnd), None, false);
                        let _ = UpdateWindow(hwnd);
                        res
                    }
                    _ => DefSubclassProc(hwnd, msg, wparam, lparam),
                }
            }

            SubclassCtrlKind::Trackbar { parent_bg } => match msg {
                WM_ERASEBKGND => LRESULT(1),
                WM_PAINT | WM_PRINTCLIENT => {
                    let hovered = st.hovered.get();
                    paint_hwnd_double_buffered(hwnd, |mem_dc, rc| {
                        paint_dark_trackbar_dc(hwnd, mem_dc, &rc, parent_bg, hovered);
                    });
                    LRESULT(0)
                }
                WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MOUSEMOVE | WM_KEYDOWN | WM_KEYUP
                | WM_SETFOCUS | WM_KILLFOCUS | WM_ENABLE | TBM_SETPOS => {
                    let res = DefSubclassProc(hwnd, msg, wparam, lparam);
                    if msg != WM_MOUSEMOVE || (wparam.0 & 0x0001) != 0 {
                        let _ = InvalidateRect(Some(hwnd), None, false);
                        let _ = UpdateWindow(hwnd);
                    }
                    res
                }
                _ => DefSubclassProc(hwnd, msg, wparam, lparam),
            },
        }
    }
}

unsafe fn toggle_checkbox_and_notify_parent(hwnd: HWND) {
    unsafe {
        let cur = SendMessageW(hwnd, BM_GETCHECK, Some(WPARAM(0)), Some(LPARAM(0))).0;
        let next = if cur == 1 { 0usize } else { 1usize };
        let _ = SendMessageW(hwnd, BM_SETCHECK, Some(WPARAM(next)), Some(LPARAM(0)));
        if let Ok(parent) = GetParent(hwnd)
            && !parent.0.is_null()
        {
            let ctrl_id = (GetDlgCtrlID(hwnd) & 0xFFFF) as usize;
            let wp = WPARAM(((BN_CLICKED as usize) << 16) | ctrl_id);
            let lp = LPARAM(hwnd.0 as isize);
            let _ = SendMessageW(parent, 0x0111 /* WM_COMMAND */, Some(wp), Some(lp));
        }
    }
}

unsafe fn paint_dark_checkbox_dc(
    hwnd: HWND,
    hdc: HDC,
    rc: &RECT,
    parent_bg: COLORREF,
    font: HFONT,
    hovered: bool,
    pressed: bool,
) {
    unsafe {
        fill_solid_rect(hdc, rc, parent_bg);

        let dpi = GetDpiForWindow(hwnd).max(96);
        let enabled = IsWindowEnabled(hwnd).as_bool();
        let checked = SendMessageW(hwnd, BM_GETCHECK, Some(WPARAM(0)), Some(LPARAM(0))).0 == 1;
        let focused = enabled && GetFocus() == hwnd;

        let box_sz = scale_ui_px(18, dpi);
        let box_top = rc.top + ((rc.bottom - rc.top - box_sz) / 2);
        let box_rc = RECT {
            left: rc.left + scale_ui_px(1, dpi),
            top: box_top,
            right: rc.left + scale_ui_px(1, dpi) + box_sz,
            bottom: box_top + box_sz,
        };

        let (fill, border) = if !enabled {
            if checked {
                (rgb(0x1E, 0x33, 0x54), rgb(0x2A, 0x43, 0x6B))
            } else {
                (CLR_INPUT_DISABLED, CLR_BORDER_DISABLED)
            }
        } else if checked {
            let f = if pressed {
                CLR_ACCENT_ACTIVE
            } else if hovered {
                CLR_ACCENT_HOVER
            } else {
                CLR_ACCENT
            };
            let b = if focused || hovered {
                CLR_ACCENT_LIGHT
            } else {
                f
            };
            (f, b)
        } else {
            let f = if pressed {
                CLR_BTN_SEC_ACTIVE
            } else if hovered {
                CLR_INPUT_HOVER
            } else {
                CLR_INPUT_BG
            };
            let b = if focused {
                CLR_ACCENT
            } else if hovered {
                CLR_ACCENT_LIGHT
            } else {
                CLR_INPUT_BORDER_HOVER
            };
            (f, b)
        };

        draw_rounded_box(hdc, &box_rc, scale_ui_px(4, dpi), fill, border);

        if checked {
            let stroke = (scale_ui_px(2, dpi).max(2)) as u32;
            let ck_clr = if enabled {
                CLR_TEXT_WHITE
            } else {
                CLR_TEXT_DISABLED
            };
            let x0 = box_rc.left + (box_sz * 24) / 100;
            let y0 = box_rc.top + (box_sz * 52) / 100;
            let xm = box_rc.left + (box_sz * 43) / 100;
            let ym = box_rc.top + (box_sz * 72) / 100;
            let x1 = box_rc.left + (box_sz * 77) / 100;
            let y1 = box_rc.top + (box_sz * 30) / 100;
            draw_thick_round_line(hdc, x0, y0, xm, ym, stroke, ck_clr);
            draw_thick_round_line(hdc, xm, ym, x1, y1, stroke, ck_clr);
        }

        let mut txt = read_window_utf16(hwnd);
        if !txt.is_empty() {
            let old_font = if !font.is_invalid() && !font.0.is_null() {
                Some(SelectObject(hdc, HGDIOBJ(font.0)))
            } else {
                None
            };
            let _ = SetBkMode(hdc, TRANSPARENT);
            let _ = SetTextColor(
                hdc,
                if enabled {
                    CLR_TEXT_PRIMARY
                } else {
                    CLR_TEXT_DISABLED
                },
            );
            let mut txt_rc = RECT {
                left: box_rc.right + scale_ui_px(9, dpi),
                top: rc.top,
                right: rc.right,
                bottom: rc.bottom,
            };
            let _ = DrawTextW(
                hdc,
                &mut txt,
                &mut txt_rc,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
            );
            if let Some(prev) = old_font {
                let _ = SelectObject(hdc, prev);
            }
        }
    }
}

unsafe fn paint_dark_combobox_face_dc(
    hwnd: HWND,
    hdc: HDC,
    rc: &RECT,
    parent_bg: COLORREF,
    font: HFONT,
    hovered: bool,
) {
    unsafe {
        fill_solid_rect(hdc, rc, parent_bg);

        let dpi = GetDpiForWindow(hwnd).max(96);
        let enabled = IsWindowEnabled(hwnd).as_bool();
        let dropped =
            SendMessageW(hwnd, CB_GETDROPPEDSTATE, Some(WPARAM(0)), Some(LPARAM(0))).0 != 0;
        let focused = enabled && (GetFocus() == hwnd || dropped);

        let fill = if !enabled {
            CLR_INPUT_DISABLED
        } else if dropped || hovered {
            CLR_INPUT_HOVER
        } else {
            CLR_INPUT_BG
        };
        let border = if !enabled {
            CLR_BORDER_DISABLED
        } else if focused {
            CLR_ACCENT
        } else if hovered {
            CLR_INPUT_BORDER_HOVER
        } else {
            CLR_INPUT_BORDER
        };

        draw_rounded_box(hdc, rc, scale_ui_px(6, dpi), fill, border);

        // Selected item text:
        let sel = SendMessageW(hwnd, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0 as i32;
        let mut txt = if sel >= 0 {
            read_combo_item_utf16(hwnd, sel)
        } else {
            read_window_utf16(hwnd)
        };

        let arrow_zone_w = scale_ui_px(28, dpi);
        if !txt.is_empty() {
            let old_font = if !font.is_invalid() && !font.0.is_null() {
                Some(SelectObject(hdc, HGDIOBJ(font.0)))
            } else {
                None
            };
            let _ = SetBkMode(hdc, TRANSPARENT);
            let _ = SetTextColor(
                hdc,
                if enabled {
                    CLR_TEXT_PRIMARY
                } else {
                    CLR_TEXT_DISABLED
                },
            );
            let mut txt_rc = RECT {
                left: rc.left + scale_ui_px(10, dpi),
                top: rc.top,
                right: (rc.right - arrow_zone_w).max(rc.left + scale_ui_px(12, dpi)),
                bottom: rc.bottom,
            };
            let _ = DrawTextW(
                hdc,
                &mut txt,
                &mut txt_rc,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
            );
            if let Some(prev) = old_font {
                let _ = SelectObject(hdc, prev);
            }
        }

        // Sleek Windows 11 chevron (`▾`):
        let chev_cx = rc.right - arrow_zone_w / 2 - scale_ui_px(2, dpi);
        let chev_cy = rc.top + (rc.bottom - rc.top) / 2;
        let half_w = scale_ui_px(4, dpi).max(3);
        let half_h = scale_ui_px(2, dpi).max(2);
        let chev_clr = if !enabled {
            CLR_TEXT_DISABLED
        } else if focused || hovered {
            CLR_TEXT_PRIMARY
        } else {
            CLR_TEXT_SECONDARY
        };
        let stroke = (scale_ui_px(2, dpi).max(1)) as u32;
        if dropped {
            draw_thick_round_line(
                hdc,
                chev_cx - half_w,
                chev_cy + half_h,
                chev_cx,
                chev_cy - half_h,
                stroke,
                chev_clr,
            );
            draw_thick_round_line(
                hdc,
                chev_cx,
                chev_cy - half_h,
                chev_cx + half_w,
                chev_cy + half_h,
                stroke,
                chev_clr,
            );
        } else {
            draw_thick_round_line(
                hdc,
                chev_cx - half_w,
                chev_cy - half_h,
                chev_cx,
                chev_cy + half_h,
                stroke,
                chev_clr,
            );
            draw_thick_round_line(
                hdc,
                chev_cx,
                chev_cy + half_h,
                chev_cx + half_w,
                chev_cy - half_h,
                stroke,
                chev_clr,
            );
        }
    }
}

unsafe fn paint_dark_trackbar_dc(
    hwnd: HWND,
    hdc: HDC,
    rc: &RECT,
    parent_bg: COLORREF,
    hovered: bool,
) {
    unsafe {
        fill_solid_rect(hdc, rc, parent_bg);

        let dpi = GetDpiForWindow(hwnd).max(96);
        let enabled = IsWindowEnabled(hwnd).as_bool();
        let focused = enabled && GetFocus() == hwnd;

        let mut ch_rc = RECT::default();
        let _ = SendMessageW(
            hwnd,
            TBM_GETCHANNELRECT,
            Some(WPARAM(0)),
            Some(LPARAM((&mut ch_rc as *mut RECT) as isize)),
        );
        let mut th_rc = RECT::default();
        let _ = SendMessageW(
            hwnd,
            TBM_GETTHUMBRECT,
            Some(WPARAM(0)),
            Some(LPARAM((&mut th_rc as *mut RECT) as isize)),
        );

        let cy = rc.top + (rc.bottom - rc.top) / 2;
        let track_left = if ch_rc.right > ch_rc.left {
            ch_rc.left
        } else {
            rc.left + scale_ui_px(10, dpi)
        };
        let track_right = if ch_rc.right > ch_rc.left {
            ch_rc.right
        } else {
            rc.right - scale_ui_px(10, dpi)
        };

        let min_v = SendMessageW(hwnd, TBM_GETRANGEMIN, Some(WPARAM(0)), Some(LPARAM(0))).0 as i64;
        let max_v = SendMessageW(hwnd, TBM_GETRANGEMAX, Some(WPARAM(0)), Some(LPARAM(0))).0 as i64;
        let pos_v = SendMessageW(hwnd, TBM_GETPOS_MSG, Some(WPARAM(0)), Some(LPARAM(0))).0 as i64;

        let thumb_cx = if th_rc.right > th_rc.left {
            (th_rc.left + th_rc.right) / 2
        } else if max_v > min_v {
            track_left
                + (((pos_v - min_v).clamp(0, max_v - min_v) * ((track_right - track_left) as i64))
                    / (max_v - min_v)) as i32
        } else {
            track_left
        };

        let track_half_h = scale_ui_px(3, dpi).max(2);
        let base_track = RECT {
            left: track_left,
            top: cy - track_half_h,
            right: track_right.max(track_left + 4),
            bottom: cy + track_half_h,
        };
        draw_rounded_box(hdc, &base_track, track_half_h, CLR_CANVAS, CLR_INPUT_BORDER);

        if thumb_cx > track_left + 2 {
            let active_fill = if enabled {
                CLR_ACCENT
            } else {
                CLR_TEXT_DISABLED
            };
            let active_rc = RECT {
                left: track_left,
                top: cy - track_half_h,
                right: thumb_cx.min(track_right),
                bottom: cy + track_half_h,
            };
            draw_rounded_box(hdc, &active_rc, track_half_h, active_fill, active_fill);
        }

        // Subtle decile tick markers below the track:
        let tick_y = cy + track_half_h + scale_ui_px(4, dpi);
        let span = (track_right - track_left).max(1);
        for i in 0..=10 {
            let tx = track_left + (span * i) / 10;
            let tick_rc = RECT {
                left: tx,
                top: tick_y,
                right: tx + 1,
                bottom: tick_y + scale_ui_px(3, dpi).max(2),
            };
            fill_solid_rect(hdc, &tick_rc, CLR_INPUT_BORDER);
        }

        // Modern circular Windows 11 slider thumb (accent ring + bright inner core):
        let outer_r = scale_ui_px(8, dpi).max(6);
        let inner_r = scale_ui_px(4, dpi).max(3);
        let ring_clr = if !enabled {
            CLR_TEXT_DISABLED
        } else if hovered || focused {
            CLR_ACCENT_LIGHT
        } else {
            CLR_ACCENT
        };
        let br_outer = CreateSolidBrush(ring_clr);
        let pen_outer = CreatePen(PS_SOLID, 1, if focused { CLR_TEXT_WHITE } else { ring_clr });
        let o_b = SelectObject(hdc, HGDIOBJ(br_outer.0));
        let o_p = SelectObject(hdc, HGDIOBJ(pen_outer.0));
        let _ = Ellipse(
            hdc,
            thumb_cx - outer_r,
            cy - outer_r,
            thumb_cx + outer_r,
            cy + outer_r,
        );
        let _ = SelectObject(hdc, o_b);
        let _ = SelectObject(hdc, o_p);
        let _ = DeleteObject(HGDIOBJ(br_outer.0));
        let _ = DeleteObject(HGDIOBJ(pen_outer.0));

        let core_clr = if enabled { CLR_TEXT_PRIMARY } else { CLR_CARD };
        let br_core = CreateSolidBrush(core_clr);
        let pen_core = CreatePen(PS_SOLID, 1, core_clr);
        let o_b2 = SelectObject(hdc, HGDIOBJ(br_core.0));
        let o_p2 = SelectObject(hdc, HGDIOBJ(pen_core.0));
        let _ = Ellipse(
            hdc,
            thumb_cx - inner_r,
            cy - inner_r,
            thumb_cx + inner_r,
            cy + inner_r,
        );
        let _ = SelectObject(hdc, o_b2);
        let _ = SelectObject(hdc, o_p2);
        let _ = DeleteObject(HGDIOBJ(br_core.0));
        let _ = DeleteObject(HGDIOBJ(pen_core.0));
    }
}

/// Paints an owner-drawn (`BS_OWNERDRAW`) primary CTA or secondary dark button cleanly double-buffered.
pub(crate) unsafe fn draw_dark_owner_button(
    dis: &DRAWITEMSTRUCT,
    dpi: u32,
    font: HFONT,
    is_primary_cta: bool,
    parent_bg: COLORREF,
) {
    unsafe {
        let hwnd = dis.hwndItem;
        let rc = dis.rcItem;
        let w = (rc.right - rc.left).max(1);
        let h = (rc.bottom - rc.top).max(1);

        let mut cursor = POINT::default();
        let hovered = if GetCursorPos(&mut cursor).is_ok() {
            let mut screen_rc = RECT::default();
            GetWindowRect(hwnd, &mut screen_rc).is_ok() && PtInRect(&screen_rc, cursor).as_bool()
        } else {
            false
        };

        let disabled = (dis.itemState.0 & ODS_DISABLED.0) != 0 || !IsWindowEnabled(hwnd).as_bool();
        let pressed = (dis.itemState.0 & ODS_SELECTED.0) != 0;
        let focused = (dis.itemState.0 & ODS_FOCUS.0) != 0 || GetFocus() == hwnd;

        let (fill, border, text_clr) = if is_primary_cta {
            if disabled {
                (rgb(0x1E, 0x26, 0x36), CLR_CARD_BORDER, CLR_TEXT_DISABLED)
            } else if pressed {
                (CLR_ACCENT_ACTIVE, CLR_ACCENT_LIGHT, CLR_TEXT_WHITE)
            } else if hovered {
                (CLR_ACCENT_HOVER, CLR_ACCENT_LIGHT, CLR_TEXT_WHITE)
            } else {
                (
                    CLR_ACCENT,
                    if focused {
                        CLR_TEXT_PRIMARY
                    } else {
                        CLR_ACCENT_LIGHT
                    },
                    CLR_TEXT_WHITE,
                )
            }
        } else if disabled {
            (
                rgb(0x17, 0x1A, 0x21),
                CLR_BORDER_DISABLED,
                CLR_TEXT_DISABLED,
            )
        } else if pressed {
            (CLR_BTN_SEC_ACTIVE, CLR_ACCENT, CLR_TEXT_PRIMARY)
        } else if hovered {
            (CLR_BTN_SEC_HOVER, CLR_INPUT_BORDER_HOVER, CLR_TEXT_WHITE)
        } else {
            (
                CLR_BTN_SEC,
                if focused {
                    CLR_ACCENT
                } else {
                    CLR_BTN_SEC_BORDER
                },
                CLR_TEXT_PRIMARY,
            )
        };

        let local_rc = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };

        let paint_into = |dc: HDC| {
            fill_solid_rect(dc, &local_rc, parent_bg);
            draw_rounded_box(dc, &local_rc, scale_ui_px(6, dpi), fill, border);

            let mut txt = read_window_utf16(hwnd);
            if !txt.is_empty() {
                let old_font = if !font.is_invalid() && !font.0.is_null() {
                    Some(SelectObject(dc, HGDIOBJ(font.0)))
                } else {
                    None
                };
                let _ = SetBkMode(dc, TRANSPARENT);
                let _ = SetTextColor(dc, text_clr);
                let mut trc = local_rc;
                let _ = DrawTextW(
                    dc,
                    &mut txt,
                    &mut trc,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                );
                if let Some(prev) = old_font {
                    let _ = SelectObject(dc, prev);
                }
            }
        };

        let mem_dc = CreateCompatibleDC(Some(dis.hDC));
        let mem_bmp = CreateCompatibleBitmap(dis.hDC, w, h);
        if !mem_dc.is_invalid()
            && !mem_dc.0.is_null()
            && !mem_bmp.is_invalid()
            && !mem_bmp.0.is_null()
        {
            let old_bmp = SelectObject(mem_dc, HGDIOBJ(mem_bmp.0));
            paint_into(mem_dc);
            let _ = BitBlt(dis.hDC, rc.left, rc.top, w, h, Some(mem_dc), 0, 0, SRCCOPY);
            let _ = SelectObject(mem_dc, old_bmp);
            let _ = DeleteObject(HGDIOBJ(mem_bmp.0));
            let _ = DeleteDC(mem_dc);
        } else {
            if !mem_bmp.is_invalid() && !mem_bmp.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(mem_bmp.0));
            }
            if !mem_dc.is_invalid() && !mem_dc.0.is_null() {
                let _ = DeleteDC(mem_dc);
            }
            fill_solid_rect(dis.hDC, &rc, parent_bg);
            draw_rounded_box(dis.hDC, &rc, scale_ui_px(6, dpi), fill, border);
        }
    }
}

/// Paints an owner-drawn (`CBS_OWNERDRAWFIXED | CBS_HASSTRINGS`) dropdown popup list item in dark mode.
pub(crate) unsafe fn draw_dark_combobox_list_item(dis: &DRAWITEMSTRUCT, dpi: u32, font: HFONT) {
    unsafe {
        if dis.itemID == u32::MAX {
            fill_solid_rect(dis.hDC, &dis.rcItem, CLR_DROPDOWN_BG);
            return;
        }
        let selected = (dis.itemState.0 & ODS_SELECTED.0) != 0;
        let bg = if selected {
            CLR_DROPDOWN_SEL
        } else {
            CLR_DROPDOWN_BG
        };
        let fg = if selected {
            CLR_TEXT_WHITE
        } else {
            CLR_TEXT_PRIMARY
        };

        fill_solid_rect(dis.hDC, &dis.rcItem, bg);

        if selected {
            let bar_w = scale_ui_px(3, dpi).max(2);
            let bar = RECT {
                left: dis.rcItem.left + scale_ui_px(2, dpi),
                top: dis.rcItem.top + scale_ui_px(4, dpi),
                right: dis.rcItem.left + scale_ui_px(2, dpi) + bar_w,
                bottom: dis.rcItem.bottom - scale_ui_px(4, dpi),
            };
            draw_rounded_box(dis.hDC, &bar, scale_ui_px(2, dpi), CLR_ACCENT, CLR_ACCENT);
        }

        let mut txt = read_combo_item_utf16(dis.hwndItem, dis.itemID as i32);
        if !txt.is_empty() {
            let old_font = if !font.is_invalid() && !font.0.is_null() {
                Some(SelectObject(dis.hDC, HGDIOBJ(font.0)))
            } else {
                None
            };
            let _ = SetBkMode(dis.hDC, TRANSPARENT);
            let _ = SetTextColor(dis.hDC, fg);
            let mut trc = RECT {
                left: dis.rcItem.left + scale_ui_px(12, dpi),
                top: dis.rcItem.top,
                right: dis.rcItem.right - scale_ui_px(8, dpi),
                bottom: dis.rcItem.bottom,
            };
            let _ = DrawTextW(
                dis.hDC,
                &mut txt,
                &mut trc,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
            );
            if let Some(prev) = old_font {
                let _ = SelectObject(dis.hDC, prev);
            }
        }
    }
}

/// Configures `WM_CTLCOLORSTATIC` / `WM_CTLCOLOREDIT` / `WM_CTLCOLORLISTBOX` cleanly with opaque pixel-exact surface fills.
#[inline]
pub(crate) unsafe fn apply_ctl_color(
    hdc: HDC,
    fg: COLORREF,
    bg: COLORREF,
    brush: HBRUSH,
) -> LRESULT {
    unsafe {
        let _ = SetBkMode(hdc, OPAQUE);
        let _ = SetBkColor(hdc, bg);
        let _ = SetTextColor(hdc, fg);
        LRESULT(brush.0 as isize)
    }
}

/// Returns whether the currently focused child control is itself an active `BS_OWNERDRAW` push button
/// other than `default_btn_hwnd`, so pressing `Enter` on a focused secondary button activates that button
/// instead of forcing `IDOK`.
pub(crate) unsafe fn should_route_enter_to_default_cta(default_btn_hwnd: HWND) -> bool {
    unsafe {
        if default_btn_hwnd.0.is_null() || !IsWindowEnabled(default_btn_hwnd).as_bool() {
            return false;
        }
        let focused = GetFocus();
        if focused.0.is_null() || focused == default_btn_hwnd {
            return true;
        }
        // Check if `focused` has `BS_OWNERDRAW` (`0x0000_000B` in low 4 style bits):
        let style =
            GetWindowLongW(focused, windows::Win32::UI::WindowsAndMessaging::GWL_STYLE) as u32;
        (style & 0x0F) != 0x0B
    }
}
