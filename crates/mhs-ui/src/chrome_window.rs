use std::cell::RefCell;
use std::rc::Rc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use mhs_core::error::{MhsError, MhsResult};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::D2D1_ROUNDED_RECT;
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DWMWINDOWATTRIBUTE, DwmExtendFrameIntoClientArea,
    DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    MonitorFromWindow,
};
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::UI::Controls::{MARGINS, WM_MOUSELEAVE};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CREATESTRUCTW, CS_DBLCLKS, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW,
    DestroyWindow, GWLP_USERDATA, GetCursorPos, GetWindowLongPtrW, GetWindowRect, HTBOTTOM,
    HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTCLIENT, HTLEFT, HTNOWHERE, HTRIGHT, HTTOP, HTTOPLEFT,
    HTTOPRIGHT, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, ICON_BIG, ICON_SMALL, IDC_ARROW,
    IsWindowVisible, IsZoomed, LoadCursorW, MINMAXINFO, NCCALCSIZE_PARAMS, PostMessageW,
    RegisterClassExW, SW_HIDE, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOW, SW_SHOWNORMAL,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SendMessageW,
    SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_ACTIVATE, WM_CLOSE, WM_DPICHANGED, WM_ERASEBKGND,
    WM_GETMINMAXINFO, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCACTIVATE,
    WM_NCCALCSIZE, WM_NCCREATE, WM_NCDESTROY, WM_NCHITTEST, WM_NCLBUTTONDBLCLK, WM_NCPAINT,
    WM_SETICON, WM_SETTINGCHANGE, WM_SIZE, WM_SYSKEYDOWN, WM_THEMECHANGED, WNDCLASSEXW, WS_CAPTION,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU,
    WS_THICKFRAME, WS_VISIBLE,
};
use windows::core::{PCSTR, PCWSTR, w};

use crate::d2d_device::{
    BrushCache, D2dDeviceManager, DEFAULT_DPI, UiScaleTransformGuard, sanitize_dpi,
};
use crate::font_cache::{FontCache, TextAlignment, TextStyle, to_wide_null};
use crate::theme_runtime::{ColorToken, ThemePaletteRuntime};

const WM_IME_STARTCOMPOSITION_MSG: u32 = 0x010D;
const WM_IME_ENDCOMPOSITION_MSG: u32 = 0x010E;
const WM_IME_COMPOSITION_MSG: u32 = 0x010F;
const GCS_COMPSTR_FLAG: u32 = 0x0008;
const GCS_RESULTSTR_FLAG: u32 = 0x0800;

/// Default custom titlebar height in DIPs (`32 dip`, matching `ShihabChromeTitleBar.cs`).
pub const DEFAULT_CAPTION_HEIGHT_DIP: f32 = 32.0;

/// Default resize border grip thickness in DIPs (`6 dip`, matching `ShihabChromeForm`).
pub const DEFAULT_RESIZE_BORDER_DIP: f32 = 6.0;

/// Default caption button width in DIPs (`44 dip`, matching `ShihabChromeTitleBar.cs`).
pub const DEFAULT_CAPTION_BUTTON_WIDTH_DIP: f32 = 44.0;

const DWMWA_USE_IMMERSIVE_DARK_MODE_PRE_20H1: DWMWINDOWATTRIBUTE = DWMWINDOWATTRIBUTE(19);
const CHROME_CLASS_NAME: PCWSTR = w!("MhsChromeWindowClass");
const VK_B_KEY: u16 = 0x42;

/// 2D physical pixel coordinate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct PointPx {
    pub x: i32,
    pub y: i32,
}

impl PointPx {
    /// Creates a pixel point `(x, y)`.
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }
}

/// Physical pixel rectangle (`[left, right) x [top, bottom)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct RectPx {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl RectPx {
    /// Creates a pixel rectangle from edges.
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    /// Width in pixels (`>= 0`).
    #[inline]
    pub const fn width(self) -> i32 {
        let w = self.right - self.left;
        if w > 0 { w } else { 0 }
    }

    /// Height in pixels (`>= 0`).
    #[inline]
    pub const fn height(self) -> i32 {
        let h = self.bottom - self.top;
        if h > 0 { h } else { 0 }
    }

    /// Returns `true` when `pt` lies inside `[left, right) x [top, bottom)`.
    #[inline]
    pub const fn contains(self, pt: PointPx) -> bool {
        pt.x >= self.left && pt.x < self.right && pt.y >= self.top && pt.y < self.bottom
    }
}

impl From<RECT> for RectPx {
    fn from(r: RECT) -> Self {
        Self::new(r.left, r.top, r.right, r.bottom)
    }
}

impl From<RectPx> for RECT {
    fn from(r: RectPx) -> Self {
        Self {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }
}

/// The 4 custom caption bar buttons matching `ShihabChromeTitleBar.cs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CaptionButton {
    /// Slot 0: Minimize to Background / System Tray (`Ctrl+Shift+B`).
    BackgroundMinimize,
    /// Slot 1: Standard Minimize (`-`).
    Minimize,
    /// Slot 2: Maximize / Restore (`[]`).
    MaximizeRestore,
    /// Slot 3: Close (`X`).
    Close,
}

impl CaptionButton {
    /// Returns the desktop hover tooltip text for this caption button matching `ShihabChromeTitleBar.cs`.
    #[inline]
    pub const fn tooltip_text(self, is_maximized: bool) -> &'static str {
        match self {
            Self::BackgroundMinimize => "Minimize to Background (System Tray) — Ctrl+Shift+B",
            Self::Minimize => "Minimize",
            Self::MaximizeRestore => {
                if is_maximized {
                    "Restore Down"
                } else {
                    "Maximize"
                }
            }
            Self::Close => "Close",
        }
    }
}

/// System-key (`WM_SYSKEYDOWN`) event captured by [`ChromeWindow`] for Alt+mnemonic & `Alt+Enter` handling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SysKeyEvent {
    pub vk: u16,
    pub alt_down: bool,
    pub ctrl_down: bool,
    pub shift_down: bool,
}

/// IME composition lifecycle event captured by [`ChromeWindow`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImeEvent {
    StartComposition,
    Composition(String),
    Result(String),
    EndComposition,
}

/// Semantic result of DPI-aware non-client hit testing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChromeHitZone {
    Client,
    Caption,
    CaptionButton(CaptionButton),
    TopLeft,
    Top,
    TopRight,
    Left,
    Right,
    BottomLeft,
    Bottom,
    BottomRight,
    Nowhere,
}

impl ChromeHitZone {
    /// Converts to Win32 `WM_NCHITTEST` `HT*` return value.
    ///
    /// Custom caption buttons return `HTCLIENT` so the window receives smooth client-area
    /// hover, pressed, leave, and click events for all 4 slots including `BackgroundMinimize`.
    pub const fn to_wm_nchittest(self) -> isize {
        match self {
            Self::Client | Self::CaptionButton(_) => HTCLIENT as isize,
            Self::Caption => HTCAPTION as isize,
            Self::TopLeft => HTTOPLEFT as isize,
            Self::Top => HTTOP as isize,
            Self::TopRight => HTTOPRIGHT as isize,
            Self::Left => HTLEFT as isize,
            Self::Right => HTRIGHT as isize,
            Self::BottomLeft => HTBOTTOMLEFT as isize,
            Self::Bottom => HTBOTTOM as isize,
            Self::BottomRight => HTBOTTOMRIGHT as isize,
            Self::Nowhere => HTNOWHERE as isize,
        }
    }
}

/// Caption slot configuration matching v1.2.4 `ShihabChromeTitleBar`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptionButtonConfig {
    pub show_background_minimize: bool,
    pub show_minimize: bool,
    pub show_maximize: bool,
    pub maximize_enabled: bool,
}

impl Default for CaptionButtonConfig {
    fn default() -> Self {
        Self {
            show_background_minimize: true,
            show_minimize: true,
            show_maximize: true,
            maximize_enabled: true,
        }
    }
}

impl CaptionButtonConfig {
    #[inline]
    pub fn from_window_config(cfg: &ChromeWindowConfig) -> Self {
        Self {
            show_background_minimize: cfg.show_background_minimize,
            show_minimize: cfg.show_minimize_button,
            show_maximize: cfg.resizable || cfg.show_disabled_maximize_slot,
            maximize_enabled: cfg.resizable,
        }
    }
}

/// Physical pixel geometry of the 4-slot caption bar and its drag area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptionLayout {
    pub title_bar: RectPx,
    pub drag_area: RectPx,
    pub background_minimize_btn: RectPx,
    pub minimize_btn: RectPx,
    pub maximize_restore_btn: RectPx,
    pub close_btn: RectPx,
}

/// Computes the exact pixel rects of the caption bar and all 4 button slots for `window_rect_px`
/// at `dpi`. Shared by both hit testing and rendering.
pub fn compute_caption_layout(
    window_rect_px: RectPx,
    dpi: f32,
    caption_height_dip: f32,
) -> CaptionLayout {
    compute_caption_layout_with_buttons(
        window_rect_px,
        dpi,
        caption_height_dip,
        CaptionButtonConfig::default(),
    )
}

/// Computes the exact pixel rects of the caption bar honoring visible/disabled slot flags.
pub fn compute_caption_layout_with_buttons(
    window_rect_px: RectPx,
    dpi: f32,
    caption_height_dip: f32,
    buttons: CaptionButtonConfig,
) -> CaptionLayout {
    compute_caption_layout_scaled(
        window_rect_px,
        sanitize_dpi(dpi) / DEFAULT_DPI,
        caption_height_dip,
        buttons,
    )
}

fn compute_caption_layout_scaled(
    window_rect_px: RectPx,
    scale: f32,
    caption_height_dip: f32,
    buttons: CaptionButtonConfig,
) -> CaptionLayout {
    let safe_scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let cap_h =
        ((caption_height_dip.max(0.0) * safe_scale).round() as i32).min(window_rect_px.height());
    let btn_w = (DEFAULT_CAPTION_BUTTON_WIDTH_DIP * safe_scale).round() as i32;

    let top = window_rect_px.top;
    let bottom = top + cap_h;
    let right = window_rect_px.right;
    let left = window_rect_px.left;

    let close_left = (right - btn_w).max(left);
    let close_btn = RectPx::new(close_left, top, right, bottom);
    let mut cursor_left = close_left;

    let maximize_restore_btn = if buttons.show_maximize {
        let max_left = (cursor_left - btn_w).max(left);
        let r = RectPx::new(max_left, top, cursor_left, bottom);
        cursor_left = max_left;
        r
    } else {
        RectPx::new(0, 0, 0, 0)
    };

    let minimize_btn = if buttons.show_minimize {
        let min_left = (cursor_left - btn_w).max(left);
        let r = RectPx::new(min_left, top, cursor_left, bottom);
        cursor_left = min_left;
        r
    } else {
        RectPx::new(0, 0, 0, 0)
    };

    let background_minimize_btn = if buttons.show_background_minimize {
        let bg_left = (cursor_left - btn_w).max(left);
        let r = RectPx::new(bg_left, top, cursor_left, bottom);
        cursor_left = bg_left;
        r
    } else {
        RectPx::new(0, 0, 0, 0)
    };

    CaptionLayout {
        title_bar: RectPx::new(left, top, right, bottom),
        drag_area: RectPx::new(left, top, cursor_left, bottom),
        background_minimize_btn,
        minimize_btn,
        maximize_restore_btn,
        close_btn,
    }
}

/// Pure DPI-aware hit-test classifier for borderless DWM chrome.
///
/// - When `!is_maximized`, checks all 8 resize borders (`resize_border_dip * dpi / 96.0`) first.
/// - Within `caption_height_dip * dpi / 96.0`, distinguishes the 4 custom caption buttons
///   (`BackgroundMinimize`, `Minimize`, `MaximizeRestore`, `Close`) and the draggable `Caption` bar.
/// - Returns `Client` inside the client body and `Nowhere` outside `window_rect_px`.
pub fn classify_nc_hit_test(
    point_px: PointPx,
    window_rect_px: RectPx,
    dpi: f32,
    is_maximized: bool,
    caption_height_dip: f32,
    resize_border_dip: f32,
) -> ChromeHitZone {
    classify_nc_hit_test_with_buttons(
        point_px,
        window_rect_px,
        dpi,
        is_maximized,
        caption_height_dip,
        resize_border_dip,
        CaptionButtonConfig::default(),
    )
}

/// DPI-aware hit-test classifier honoring configured caption button slots.
pub fn classify_nc_hit_test_with_buttons(
    point_px: PointPx,
    window_rect_px: RectPx,
    dpi: f32,
    is_maximized: bool,
    caption_height_dip: f32,
    resize_border_dip: f32,
    buttons: CaptionButtonConfig,
) -> ChromeHitZone {
    classify_nc_hit_test_scaled(
        point_px,
        window_rect_px,
        sanitize_dpi(dpi) / DEFAULT_DPI,
        is_maximized,
        caption_height_dip,
        resize_border_dip,
        buttons,
    )
}

fn classify_nc_hit_test_scaled(
    point_px: PointPx,
    window_rect_px: RectPx,
    scale: f32,
    is_maximized: bool,
    caption_height_dip: f32,
    resize_border_dip: f32,
    buttons: CaptionButtonConfig,
) -> ChromeHitZone {
    if !window_rect_px.contains(point_px) {
        return ChromeHitZone::Nowhere;
    }

    let safe_scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    if !is_maximized {
        let grip = (resize_border_dip.max(0.0) * safe_scale).round() as i32;
        if grip > 0 {
            let on_left = point_px.x < window_rect_px.left + grip;
            let on_right = point_px.x >= window_rect_px.right - grip;
            let on_top = point_px.y < window_rect_px.top + grip;
            let on_bottom = point_px.y >= window_rect_px.bottom - grip;

            if on_left && on_top {
                return ChromeHitZone::TopLeft;
            }
            if on_right && on_top {
                return ChromeHitZone::TopRight;
            }
            if on_left && on_bottom {
                return ChromeHitZone::BottomLeft;
            }
            if on_right && on_bottom {
                return ChromeHitZone::BottomRight;
            }
            if on_left {
                return ChromeHitZone::Left;
            }
            if on_right {
                return ChromeHitZone::Right;
            }
            if on_top {
                return ChromeHitZone::Top;
            }
            if on_bottom {
                return ChromeHitZone::Bottom;
            }
        }
    }

    let layout =
        compute_caption_layout_scaled(window_rect_px, safe_scale, caption_height_dip, buttons);
    if layout.title_bar.contains(point_px) {
        if layout.close_btn.contains(point_px) {
            return ChromeHitZone::CaptionButton(CaptionButton::Close);
        }
        if layout.maximize_restore_btn.contains(point_px) {
            if buttons.maximize_enabled {
                return ChromeHitZone::CaptionButton(CaptionButton::MaximizeRestore);
            }
            return ChromeHitZone::Client;
        }
        if buttons.show_minimize && layout.minimize_btn.contains(point_px) {
            return ChromeHitZone::CaptionButton(CaptionButton::Minimize);
        }
        if buttons.show_background_minimize && layout.background_minimize_btn.contains(point_px) {
            return ChromeHitZone::CaptionButton(CaptionButton::BackgroundMinimize);
        }
        return ChromeHitZone::Caption;
    }

    ChromeHitZone::Client
}

/// Computes the maximized `WM_NCCALCSIZE` client rectangle inset so borderless `WS_THICKFRAME`
/// windows never spill off-screen or obscure an auto-hide taskbar.
pub fn maximized_work_rect_inset(
    proposed_rect: RectPx,
    monitor_work: RectPx,
    monitor_full: RectPx,
) -> RectPx {
    let mut out = if monitor_work.width() > 0 && monitor_work.height() > 0 {
        monitor_work
    } else {
        proposed_rect
    };

    // If work area equals full monitor (e.g., auto-hide taskbar), shave 1 px off bottom so
    // mouse-to-edge still reveals the taskbar cleanly.
    if monitor_work == monitor_full && out.height() > 2 {
        out.bottom -= 1;
    }
    out
}

/// Returns `true` when keyboard state matches `Ctrl+Shift+B` (Background Minimize shortcut).
#[inline]
pub const fn is_background_minimize_hotkey(
    virtual_key: u16,
    ctrl_down: bool,
    shift_down: bool,
    alt_down: bool,
) -> bool {
    virtual_key == VK_B_KEY && ctrl_down && shift_down && !alt_down
}

/// Actions emitted by [`ChromeWindow`] caption controls or hotkeys for downstream hosts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChromeAction {
    BackgroundMinimize,
    Minimize,
    MaximizeRestore,
    Close,
    DpiChanged { dpi: u32 },
    Resized { width: u32, height: u32 },
}

/// Optional Win32 message filter installed on [`ChromeWindow`].
pub type WindowMessageHook = Rc<dyn Fn(HWND, u32, WPARAM, LPARAM) -> Option<LRESULT>>;

/// Creation parameters for [`ChromeWindow`].
#[derive(Debug, Clone)]
pub struct ChromeWindowConfig {
    pub title: String,
    pub width_dip: f32,
    pub height_dip: f32,
    pub min_width_dip: f32,
    pub min_height_dip: f32,
    pub caption_height_dip: f32,
    pub resize_border_dip: f32,
    pub resizable: bool,
    pub visible: bool,
    pub intercept_close: bool,
    pub intercept_minimize: bool,
    pub top_most: bool,
    pub center_on_screen: bool,
    pub show_background_minimize: bool,
    pub show_minimize_button: bool,
    pub show_disabled_maximize_slot: bool,
    pub show_in_taskbar: bool,
}

impl Default for ChromeWindowConfig {
    fn default() -> Self {
        Self {
            title: concat!(
                "MHS Download Manager ",
                env!("CARGO_PKG_VERSION"),
                " (Mehedi Hasan Shihab)"
            )
            .to_string(),
            width_dip: 1180.0,
            height_dip: 690.0,
            min_width_dip: 930.0,
            min_height_dip: 540.0,
            caption_height_dip: DEFAULT_CAPTION_HEIGHT_DIP,
            resize_border_dip: DEFAULT_RESIZE_BORDER_DIP,
            resizable: true,
            visible: true,
            intercept_close: false,
            intercept_minimize: false,
            top_most: false,
            center_on_screen: false,
            show_background_minimize: true,
            show_minimize_button: true,
            show_disabled_maximize_slot: false,
            show_in_taskbar: true,
        }
    }
}

struct ChromeWindowInner {
    hwnd: HWND,
    config: ChromeWindowConfig,
    palette: ThemePaletteRuntime,
    dpi: f32,
    is_active: bool,
    hover_button: Option<CaptionButton>,
    pressed_button: Option<CaptionButton>,
    tracking_mouse_leave: bool,
    close_action_emitted: bool,
    pending_actions: Vec<ChromeAction>,
    pending_sys_keys: Vec<SysKeyEvent>,
    pending_ime_events: Vec<ImeEvent>,
    message_hook: Option<WindowMessageHook>,
    destroyed: bool,
    attached_to_hwnd: AtomicBool,
}

/// Converts a logical DIP extent into physical pixels for monitor `dpi` (`96.0` = 100%)
/// and user UI scale factor (`0.80..=2.00`).
#[inline]
pub fn scale_dip_to_px_for_dpi(dip: f32, dpi: f32, user_scale_factor: f32) -> i32 {
    let safe_dip = if dip.is_finite() && dip > 0.0 {
        dip
    } else {
        0.0
    };
    let safe_dpi = sanitize_dpi(dpi);
    let safe_scale = if user_scale_factor.is_finite() {
        user_scale_factor.clamp(0.80, 2.00)
    } else {
        1.0
    };
    (safe_dip * (safe_dpi / DEFAULT_DPI) * safe_scale).round() as i32
}

#[derive(Clone, Copy)]
struct DwmPaletteColors {
    is_dark: bool,
    border_bgr: u32,
    caption_bgr: u32,
    text_bgr: u32,
}

impl DwmPaletteColors {
    fn from_palette(palette: &ThemePaletteRuntime) -> Self {
        Self {
            is_dark: palette.is_dark(),
            border_bgr: palette.colorref(ColorToken::Border),
            caption_bgr: palette.colorref(ColorToken::TitleBarBackground),
            text_bgr: palette.colorref(ColorToken::TitleBarText),
        }
    }
}

/// Reusable RAII Win32 borderless DWM chrome window (`DestroyWindow` on [`Drop`]).
pub struct ChromeWindow {
    inner: Rc<RefCell<ChromeWindowInner>>,
}

impl ChromeWindow {
    /// Registers the window class once, creates the Win32 `HWND`, and applies DWM attributes
    /// (`19`/`20`, `33`, `34`, `35`, `36`) from `palette`.
    pub fn new(config: ChromeWindowConfig, palette: ThemePaletteRuntime) -> MhsResult<Self> {
        let hinstance = current_module_hinstance()?;
        register_chrome_window_class(hinstance)?;

        let mut style: WINDOW_STYLE = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU;
        if config.show_minimize_button {
            style |= WS_MINIMIZEBOX;
        }
        if config.resizable {
            style |= WS_MAXIMIZEBOX | WS_THICKFRAME;
        }
        if config.visible {
            style |= WS_VISIBLE;
        }

        let mut ex_style = WINDOW_EX_STYLE(0);
        if config.top_most {
            ex_style |= WS_EX_TOPMOST;
        }
        if !config.show_in_taskbar {
            ex_style |= WS_EX_TOOLWINDOW;
        }

        let scale = palette.scale_factor();
        let initial_w = scale_dip_to_px_for_dpi(config.width_dip.max(240.0), DEFAULT_DPI, scale);
        let initial_h = scale_dip_to_px_for_dpi(config.height_dip.max(160.0), DEFAULT_DPI, scale);
        let title_wide = to_wide_null(&config.title);
        let center_on_screen = config.center_on_screen;
        let top_most = config.top_most;
        let initial_work = if center_on_screen {
            cursor_monitor_work_rect()
        } else {
            None
        };
        let (init_x, init_y) = if let Some(work) = initial_work {
            centered_pos_in_work_rect(work, initial_w, initial_h)
        } else {
            (CW_USEDEFAULT, CW_USEDEFAULT)
        };

        let inner = Rc::new(RefCell::new(ChromeWindowInner {
            hwnd: HWND::default(),
            config,
            palette,
            dpi: DEFAULT_DPI,
            is_active: true,
            hover_button: None,
            pressed_button: None,
            tracking_mouse_leave: false,
            close_action_emitted: false,
            pending_actions: Vec::new(),
            pending_sys_keys: Vec::new(),
            pending_ime_events: Vec::new(),
            message_hook: None,
            destroyed: false,
            attached_to_hwnd: AtomicBool::new(false),
        }));

        let raw_param = Rc::into_raw(Rc::clone(&inner));
        let create_res = unsafe {
            CreateWindowExW(
                ex_style,
                CHROME_CLASS_NAME,
                PCWSTR(title_wide.as_ptr()),
                style,
                init_x,
                init_y,
                initial_w,
                initial_h,
                None,
                None,
                Some(hinstance),
                Some(raw_param as *const core::ffi::c_void),
            )
        };

        let hwnd = match create_res {
            Ok(h) if !h.is_invalid() => h,
            Ok(_) | Err(_) => {
                if !inner.borrow().attached_to_hwnd.load(Ordering::Acquire) {
                    // Reclaim the extra ref only if `WM_NCCREATE` never ran.
                    unsafe {
                        drop(Rc::from_raw(raw_param));
                    }
                }
                return Err(MhsError::Internal("CreateWindowExW failed".into()));
            }
        };

        let real_dpi = unsafe { GetDpiForWindow(hwnd) };
        let effective_dpi = if real_dpi > 0 {
            real_dpi as f32
        } else {
            DEFAULT_DPI
        };
        let (scaled_w, scaled_h, dwm_colors, is_visible) = {
            let mut st = inner.borrow_mut();
            st.dpi = effective_dpi;
            let sf = st.palette.scale_factor();
            let sw = scale_dip_to_px_for_dpi(st.config.width_dip.max(240.0), effective_dpi, sf);
            let sh = scale_dip_to_px_for_dpi(st.config.height_dip.max(160.0), effective_dpi, sf);
            (
                sw,
                sh,
                DwmPaletteColors::from_palette(&st.palette),
                st.config.visible,
            )
        };

        apply_dwm_chrome_attributes(hwnd, dwm_colors);
        apply_window_icons(hwnd);

        let mut swp_flags = SWP_NOACTIVATE | SWP_FRAMECHANGED;
        let (final_x, final_y) = if center_on_screen {
            let work = initial_work
                .or_else(|| monitor_rects_for_hwnd(hwnd).map(|(w, _)| w))
                .unwrap_or_else(|| RectPx::new(0, 0, 1920, 1040));
            centered_pos_in_work_rect(work, scaled_w, scaled_h)
        } else {
            swp_flags |= SWP_NOMOVE;
            (0, 0)
        };
        if real_dpi == 0 || real_dpi == 96 {
            swp_flags |= SWP_NOSIZE;
        }
        let z_insert = if top_most {
            Some(HWND_TOPMOST)
        } else {
            swp_flags |= SWP_NOZORDER;
            None
        };
        unsafe {
            let _ = SetWindowPos(
                hwnd, z_insert, final_x, final_y, scaled_w, scaled_h, swp_flags,
            );
        }

        if is_visible {
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
        }

        Ok(Self { inner })
    }

    /// Returns the owned Win32 `HWND`.
    pub fn hwnd(&self) -> HWND {
        self.inner.borrow().hwnd
    }

    /// Returns the current monitor/window DPI (`96.0` at 100%).
    pub fn dpi(&self) -> f32 {
        self.inner.borrow().dpi
    }

    /// Returns the active [`ThemePaletteRuntime`].
    pub fn palette(&self) -> ThemePaletteRuntime {
        self.inner.borrow().palette.clone()
    }

    /// Returns the combined monitor DPI and user `90..=200%` scale multiplier.
    pub fn effective_scale(&self) -> f32 {
        let st = self.inner.borrow();
        (st.dpi / DEFAULT_DPI) * st.palette.scale_factor()
    }

    /// Updates the active theme palette and re-applies DWM chrome attributes (`19`/`20`/`33`/`34`/`35`/`36`).
    pub fn apply_theme(&mut self, palette: ThemePaletteRuntime) {
        let (hwnd, dwm_colors) = {
            let mut st = self.inner.borrow_mut();
            let colors = DwmPaletteColors::from_palette(&palette);
            st.palette = palette;
            (st.hwnd, colors)
        };
        if !hwnd.is_invalid() {
            apply_dwm_chrome_attributes(hwnd, dwm_colors);
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        }
    }

    /// Updates monitor DPI explicitly (preserving user `palette.scale_percent()`) and invalidates.
    pub fn set_dpi(&mut self, dpi: f32) {
        let safe_dpi = sanitize_dpi(dpi);
        let hwnd = {
            let mut st = self.inner.borrow_mut();
            st.dpi = safe_dpi;
            st.hwnd
        };
        if !hwnd.is_invalid() {
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        }
    }

    /// Returns `true` while the native `HWND` has not been destroyed.
    pub fn is_alive(&self) -> bool {
        let st = self.inner.borrow();
        !st.destroyed && !st.hwnd.is_invalid()
    }

    /// Returns `true` when the window is currently visible.
    pub fn is_visible(&self) -> bool {
        let hwnd = self.inner.borrow().hwnd;
        !hwnd.is_invalid() && unsafe { IsWindowVisible(hwnd).as_bool() }
    }

    /// Drains pending [`ChromeAction`]s emitted by caption buttons, hotkeys, or DPI changes.
    pub fn take_actions(&mut self) -> Vec<ChromeAction> {
        std::mem::take(&mut self.inner.borrow_mut().pending_actions)
    }

    /// Drains pending [`SysKeyEvent`]s captured from `WM_SYSKEYDOWN`.
    pub fn take_sys_key_events(&mut self) -> Vec<SysKeyEvent> {
        std::mem::take(&mut self.inner.borrow_mut().pending_sys_keys)
    }

    /// Drains pending [`ImeEvent`]s captured from `WM_IME_STARTCOMPOSITION` / `WM_IME_COMPOSITION` /
    /// `WM_IME_ENDCOMPOSITION`.
    pub fn take_ime_events(&mut self) -> Vec<ImeEvent> {
        std::mem::take(&mut self.inner.borrow_mut().pending_ime_events)
    }

    /// Returns the currently hovered caption button and its tooltip text, if any.
    pub fn hovered_caption_tooltip(&self) -> Option<(CaptionButton, &'static str)> {
        let st = self.inner.borrow();
        let btn = st.hover_button?;
        let is_max = !st.hwnd.is_invalid() && unsafe { IsZoomed(st.hwnd).as_bool() };
        Some((btn, btn.tooltip_text(is_max)))
    }

    /// Installs or clears an optional message hook invoked after custom chrome hit-testing.
    pub fn set_message_hook(&mut self, hook: Option<WindowMessageHook>) {
        self.inner.borrow_mut().message_hook = hook;
    }

    /// Shows or hides the underlying Win32 window without destroying it.
    pub fn set_visible(&self, visible: bool) {
        let hwnd = self.inner.borrow().hwnd;
        if !hwnd.is_invalid() {
            unsafe {
                let _ = ShowWindow(hwnd, if visible { SW_SHOW } else { SW_HIDE });
            }
        }
    }

    /// Updates the window title both in Win32 (`SetWindowTextW`) and the custom D2D caption bar.
    pub fn set_title(&mut self, title: &str) {
        let hwnd = {
            let mut st = self.inner.borrow_mut();
            if st.config.title == title {
                return;
            }
            st.config.title = title.to_string();
            st.hwnd
        };
        if !hwnd.is_invalid() {
            let wide = to_wide_null(title);
            unsafe {
                let _ = SetWindowTextW(hwnd, PCWSTR(wide.as_ptr()));
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        }
    }

    /// Resizes the window to `(width_dip, height_dip)` keeping its top-left corner inside the
    /// active monitor work area.
    pub fn resize_client_dip(&mut self, width_dip: f32, height_dip: f32) {
        let (hwnd, w_px, h_px) = {
            let mut st = self.inner.borrow_mut();
            let safe_w = width_dip.max(st.config.min_width_dip.max(240.0));
            let safe_h = height_dip.max(st.config.min_height_dip.max(160.0));
            st.config.width_dip = safe_w;
            st.config.height_dip = safe_h;
            let sf = st.palette.scale_factor();
            (
                st.hwnd,
                scale_dip_to_px_for_dpi(safe_w, st.dpi, sf),
                scale_dip_to_px_for_dpi(safe_h, st.dpi, sf),
            )
        };
        if hwnd.is_invalid() {
            return;
        }
        let cur = window_rect_px(hwnd).unwrap_or_else(|| RectPx::new(0, 0, w_px, h_px));
        let (x, y) = if let Some((work, _)) = monitor_rects_for_hwnd(hwnd) {
            (
                cur.left
                    .clamp(work.left, (work.right - w_px).max(work.left)),
                cur.top.clamp(work.top, (work.bottom - h_px).max(work.top)),
            )
        } else {
            (cur.left, cur.top)
        };
        unsafe {
            let _ = SetWindowPos(hwnd, None, x, y, w_px, h_px, SWP_NOZORDER | SWP_NOACTIVATE);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }

    /// Shows, z-orders (`HWND_TOPMOST` when configured), and brings the popup to the foreground.
    pub fn show_and_activate(&self) {
        let (hwnd, top_most) = {
            let st = self.inner.borrow();
            (st.hwnd, st.config.top_most)
        };
        if hwnd.is_invalid() {
            return;
        }
        let z_insert = if top_most { HWND_TOPMOST } else { HWND_TOP };
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            let _ = SetWindowPos(hwnd, Some(z_insert), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
            let _ = SetForegroundWindow(hwnd);
            let _ = BringWindowToTop(hwnd);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }

    /// Returns the physical client pixel dimensions (`width`, `height`) and current DPI.
    pub fn client_size_and_dpi(&self) -> (u32, u32, f32) {
        let st = self.inner.borrow();
        let rect = window_rect_px(st.hwnd).unwrap_or_else(|| {
            let s = (st.dpi / DEFAULT_DPI) * st.palette.scale_factor();
            RectPx::new(
                0,
                0,
                (st.config.width_dip * s).round() as i32,
                (st.config.height_dip * s).round() as i32,
            )
        });
        (
            rect.width().max(1) as u32,
            rect.height().max(1) as u32,
            st.dpi,
        )
    }

    /// Returns the current [`CaptionLayout`] in client-relative pixels (`origin = (0, 0)`).
    pub fn client_caption_layout(&self) -> CaptionLayout {
        let (hwnd, eff_scale, width_dip, height_dip, caption_height_dip, buttons) = {
            let st = self.inner.borrow();
            let eff_scale = (sanitize_dpi(st.dpi) / DEFAULT_DPI) * st.palette.scale_factor();
            (
                st.hwnd,
                eff_scale,
                st.config.width_dip,
                st.config.height_dip,
                st.config.caption_height_dip,
                CaptionButtonConfig::from_window_config(&st.config),
            )
        };
        let rect = window_rect_px(hwnd).unwrap_or_else(|| {
            RectPx::new(
                0,
                0,
                (width_dip * eff_scale).round() as i32,
                (height_dip * eff_scale).round() as i32,
            )
        });
        let local_rect = RectPx::new(0, 0, rect.width(), rect.height());
        compute_caption_layout_scaled(local_rect, eff_scale, caption_height_dip, buttons)
    }

    /// Renders the borderless 1 px frame border and configured caption bar into `device`'s
    /// `ID2D1DeviceContext` using ONLY [`ThemePaletteRuntime`] colors (zero hardcoded RGBs).
    pub fn render_chrome(
        &self,
        device: &D2dDeviceManager,
        brushes: &mut BrushCache,
        fonts: &mut FontCache,
    ) -> MhsResult<()> {
        let (
            hwnd,
            dpi,
            title,
            width_dip,
            height_dip,
            cap_h_dip,
            resizable,
            buttons,
            is_active,
            hover_button,
            pressed_button,
            palette,
        ) = {
            let st = self.inner.borrow();
            (
                st.hwnd,
                st.dpi,
                st.config.title.clone(),
                st.config.width_dip,
                st.config.height_dip,
                st.config.caption_height_dip,
                st.config.resizable,
                CaptionButtonConfig::from_window_config(&st.config),
                st.is_active,
                st.hover_button,
                st.pressed_button,
                st.palette.clone(),
            )
        };

        let _scale_guard = UiScaleTransformGuard::push_if_identity(
            device.device_context(),
            palette.scale_factor(),
        );

        let eff_scale = (sanitize_dpi(dpi) / DEFAULT_DPI) * palette.scale_factor();
        let rect = window_rect_px(hwnd).unwrap_or(RectPx::new(
            0,
            0,
            (width_dip * eff_scale).round() as i32,
            (height_dip * eff_scale).round() as i32,
        ));
        let win_w_dip = rect.width() as f32 / eff_scale;
        let win_h_dip = rect.height() as f32 / eff_scale;
        let btn_w_dip = DEFAULT_CAPTION_BUTTON_WIDTH_DIP;

        let title_bar_rect = D2D_RECT_F {
            left: 0.0,
            top: 0.0,
            right: win_w_dip,
            bottom: cap_h_dip,
        };
        let cap_bg_brush =
            brushes.get_or_create_token(device, &palette, ColorToken::TitleBarBackground)?;
        device.fill_rect(title_bar_rect, cap_bg_brush);

        let div_brush =
            brushes.get_or_create_token(device, &palette, ColorToken::TitleBarDivider)?;
        device.draw_line(
            0.0,
            cap_h_dip - 0.5,
            win_w_dip,
            cap_h_dip - 0.5,
            div_brush,
            1.0,
        );

        // Button slots right-to-left: Close, [MaximizeRestore], [Minimize], [BackgroundMinimize]
        let mut cursor_x = (win_w_dip - btn_w_dip).max(0.0);
        let close_rect = D2D_RECT_F {
            left: cursor_x,
            top: 0.0,
            right: win_w_dip,
            bottom: cap_h_dip,
        };

        let max_rect = if buttons.show_maximize {
            let max_left = (cursor_x - btn_w_dip).max(0.0);
            let r = D2D_RECT_F {
                left: max_left,
                top: 0.0,
                right: cursor_x,
                bottom: cap_h_dip,
            };
            cursor_x = max_left;
            Some(r)
        } else {
            None
        };

        let min_rect = if buttons.show_minimize {
            let min_left = (cursor_x - btn_w_dip).max(0.0);
            let r = D2D_RECT_F {
                left: min_left,
                top: 0.0,
                right: cursor_x,
                bottom: cap_h_dip,
            };
            cursor_x = min_left;
            Some(r)
        } else {
            None
        };

        let bg_rect = if buttons.show_background_minimize {
            let bg_left = (cursor_x - btn_w_dip).max(0.0);
            let r = D2D_RECT_F {
                left: bg_left,
                top: 0.0,
                right: cursor_x,
                bottom: cap_h_dip,
            };
            cursor_x = bg_left;
            Some(r)
        } else {
            None
        };

        // Slot 0: Background Minimize (round-cap tray cradle + minimize arrow)
        if let Some(bg_rect) = bg_rect {
            let bg_hot = hover_button == Some(CaptionButton::BackgroundMinimize);
            let bg_down = pressed_button == Some(CaptionButton::BackgroundMinimize);
            if bg_down {
                let b = brushes.get_or_create_token(
                    device,
                    &palette,
                    ColorToken::CaptionBgMinimizePressed,
                )?;
                device.fill_rect(bg_rect, b);
            } else if bg_hot {
                let b = brushes.get_or_create_token(
                    device,
                    &palette,
                    ColorToken::CaptionBgMinimizeHover,
                )?;
                device.fill_rect(bg_rect, b);
            }
            let cx = (bg_rect.left + bg_rect.right) * 0.5;
            let cy = cap_h_dip * 0.5;
            let arrow_token = if bg_hot || bg_down {
                ColorToken::CaptionBgMinimizeArrowHot
            } else {
                ColorToken::CaptionBgMinimizeArrow
            };
            let arrow_brush = brushes
                .get_or_create_token(device, &palette, arrow_token)?
                .clone();
            let tray_brush = brushes
                .get_or_create_token(device, &palette, ColorToken::TitleBarText)?
                .clone();
            device.draw_line_round(brushes, [cx, cy - 5.2], [cx, cy + 1.4], &arrow_brush, 1.45)?;
            device.draw_line_round(
                brushes,
                [cx - 2.6, cy - 1.2],
                [cx, cy + 1.6],
                &arrow_brush,
                1.45,
            )?;
            device.draw_line_round(
                brushes,
                [cx + 2.6, cy - 1.2],
                [cx, cy + 1.6],
                &arrow_brush,
                1.45,
            )?;
            device.draw_line_round(
                brushes,
                [cx - 5.2, cy + 2.0],
                [cx - 5.2, cy + 4.8],
                &tray_brush,
                1.35,
            )?;
            device.draw_line_round(
                brushes,
                [cx - 5.2, cy + 4.8],
                [cx + 5.2, cy + 4.8],
                &tray_brush,
                1.35,
            )?;
            device.draw_line_round(
                brushes,
                [cx + 5.2, cy + 4.8],
                [cx + 5.2, cy + 2.0],
                &tray_brush,
                1.35,
            )?;
        }

        // Slot 1: Minimize
        if let Some(min_rect) = min_rect {
            paint_standard_btn_bg(
                device,
                brushes,
                &palette,
                min_rect,
                hover_button == Some(CaptionButton::Minimize),
                pressed_button == Some(CaptionButton::Minimize),
            )?;
            let cx = (min_rect.left + min_rect.right) * 0.5;
            let cy = cap_h_dip * 0.5;
            let fg = brushes.get_or_create_token(device, &palette, ColorToken::TitleBarText)?;
            device.draw_line(cx - 5.0, cy, cx + 5.0, cy, fg, 1.2);
        }

        let is_max = !hwnd.is_invalid() && unsafe { IsZoomed(hwnd).as_bool() };

        // Slot 2: Maximize / Restore (or muted disabled slot)
        if let Some(max_rect) = max_rect {
            if resizable {
                paint_standard_btn_bg(
                    device,
                    brushes,
                    &palette,
                    max_rect,
                    hover_button == Some(CaptionButton::MaximizeRestore),
                    pressed_button == Some(CaptionButton::MaximizeRestore),
                )?;
            }
            let cx = (max_rect.left + max_rect.right) * 0.5;
            let cy = cap_h_dip * 0.5;
            let max_token = if resizable {
                ColorToken::TitleBarText
            } else {
                ColorToken::TitleBarMuted
            };
            let fg = brushes.get_or_create_token(device, &palette, max_token)?;
            if is_max && resizable {
                let back_rect = D2D_RECT_F {
                    left: cx - 3.0,
                    top: cy - 5.0,
                    right: cx + 4.0,
                    bottom: cy + 2.0,
                };
                device.draw_rect(back_rect, fg, 1.1);
                let front_rect = D2D_RECT_F {
                    left: cx - 5.0,
                    top: cy - 3.0,
                    right: cx + 2.0,
                    bottom: cy + 4.0,
                };
                let bg_fill = brushes.get_or_create_token(
                    device,
                    &palette,
                    ColorToken::TitleBarBackground,
                )?;
                device.fill_rect(front_rect, bg_fill);
                let fg_front = brushes.get_or_create_token(device, &palette, max_token)?;
                device.draw_rect(front_rect, fg_front, 1.1);
            } else {
                let glyph_rect = D2D_RECT_F {
                    left: cx - 4.5,
                    top: cy - 4.5,
                    right: cx + 4.5,
                    bottom: cy + 4.5,
                };
                device.draw_rect(glyph_rect, fg, 1.1);
            }
        }

        // Slot 3: Close
        let close_hot = hover_button == Some(CaptionButton::Close);
        let close_down = pressed_button == Some(CaptionButton::Close);
        if close_down {
            let b = brushes.get_or_create_token(device, &palette, ColorToken::ClosePressed)?;
            device.fill_rect(close_rect, b);
        } else if close_hot {
            let b = brushes.get_or_create_token(device, &palette, ColorToken::CloseHover)?;
            device.fill_rect(close_rect, b);
        }
        {
            let cx = (close_rect.left + close_rect.right) * 0.5;
            let cy = cap_h_dip * 0.5;
            let fg_token = if close_hot || close_down {
                ColorToken::CloseTextHot
            } else {
                ColorToken::TitleBarText
            };
            let fg = brushes
                .get_or_create_token(device, &palette, fg_token)?
                .clone();
            device.draw_line_round(
                brushes,
                [cx - 4.0, cy - 4.0],
                [cx + 4.0, cy + 4.0],
                &fg,
                1.25,
            )?;
            device.draw_line_round(
                brushes,
                [cx + 4.0, cy - 4.0],
                [cx - 4.0, cy + 4.0],
                &fg,
                1.25,
            )?;
        }

        // App Logo (16x16 at (10, (cap_h - 16)/2)) + Title text (x = 32, Segoe UI 12.0 Regular)
        let logo_top = ((cap_h_dip - 16.0) * 0.5).max(0.0);
        device.draw_app_logo(
            brushes,
            D2D_RECT_F {
                left: 10.0,
                top: logo_top,
                right: 26.0,
                bottom: logo_top + 16.0,
            },
        )?;

        let text_w = (cursor_x - 40.0).max(20.0);
        let font_sz = 12.0;
        let title_style = TextStyle {
            font_size: font_sz,
            weight: 400,
            alignment: TextAlignment::Leading,
            trim_ellipsis: true,
            ..Default::default()
        };
        let layout = fonts.create_text_layout(&title, &title_style, text_w, cap_h_dip)?;
        let title_brush =
            brushes.get_or_create_token(device, &palette, ColorToken::TitleBarText)?;
        let title_y = ((cap_h_dip - font_sz * 1.35) * 0.5).max(0.0);
        device.draw_text_layout(32.0, title_y, &layout, title_brush);

        // Hover tooltip for caption buttons
        if pressed_button.is_none()
            && let Some(hot_btn) = hover_button
        {
            let anchor = match hot_btn {
                CaptionButton::Close => Some(close_rect),
                CaptionButton::MaximizeRestore => max_rect,
                CaptionButton::Minimize => min_rect,
                CaptionButton::BackgroundMinimize => bg_rect,
            };
            if let Some(btn_rect) = anchor {
                let tip_text = hot_btn.tooltip_text(is_max);
                let tip_style = TextStyle {
                    font_size: 11.0,
                    weight: 400,
                    alignment: TextAlignment::Center,
                    trim_ellipsis: true,
                    ..Default::default()
                };
                let est_w = (tip_text.chars().count() as f32 * 6.4 + 18.0)
                    .clamp(52.0, (win_w_dip - 12.0).max(52.0));
                let tip_h = 22.0;
                let tip_x = (btn_rect.right - est_w).clamp(6.0, (win_w_dip - est_w - 6.0).max(6.0));
                let tip_y = cap_h_dip + 3.0;
                if tip_y + tip_h < win_h_dip {
                    let tip_rect = D2D_RECT_F {
                        left: tip_x,
                        top: tip_y,
                        right: tip_x + est_w,
                        bottom: tip_y + tip_h,
                    };
                    let tip_rr = D2D1_ROUNDED_RECT {
                        rect: tip_rect,
                        radiusX: 4.0,
                        radiusY: 4.0,
                    };
                    let bg_b = brushes.get_or_create_token(
                        device,
                        &palette,
                        ColorToken::DropdownSurface,
                    )?;
                    device.fill_rounded_rect(tip_rr, bg_b);
                    let bd_b = brushes.get_or_create_token(
                        device,
                        &palette,
                        ColorToken::DropdownBorder,
                    )?;
                    device.draw_rounded_rect(tip_rr, bd_b, 1.0);
                    if let Ok(tip_layout) =
                        fonts.create_text_layout(tip_text, &tip_style, est_w - 10.0, tip_h)
                    {
                        let fg_b = brushes.get_or_create_token(
                            device,
                            &palette,
                            ColorToken::DropdownText,
                        )?;
                        let ty = tip_y + ((tip_h - 11.0 * 1.35) * 0.5).max(0.0);
                        device.draw_text_layout(tip_x + 5.0, ty, &tip_layout, fg_b);
                    }
                }
            }
        }

        // 1 px border when not maximized
        if !is_max && win_w_dip > 2.0 && win_h_dip > 2.0 {
            let border_token = if is_active {
                ColorToken::Border
            } else {
                ColorToken::BorderInactive
            };
            let border_brush = brushes.get_or_create_token(device, &palette, border_token)?;
            device.draw_rect(
                D2D_RECT_F {
                    left: 0.5,
                    top: 0.5,
                    right: win_w_dip - 0.5,
                    bottom: win_h_dip - 0.5,
                },
                border_brush,
                1.0,
            );
        }

        Ok(())
    }
}

impl Drop for ChromeWindow {
    fn drop(&mut self) {
        let hwnd = self
            .inner
            .try_borrow()
            .ok()
            .filter(|st| !st.destroyed && !st.hwnd.is_invalid())
            .map_or_else(HWND::default, |st| st.hwnd);
        if !hwnd.is_invalid() {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

fn paint_standard_btn_bg(
    device: &D2dDeviceManager,
    brushes: &mut BrushCache,
    palette: &ThemePaletteRuntime,
    rect: D2D_RECT_F,
    hot: bool,
    down: bool,
) -> MhsResult<()> {
    if down {
        let b = brushes.get_or_create_token(device, palette, ColorToken::CaptionButtonPressed)?;
        device.fill_rect(rect, b);
    } else if hot {
        let b = brushes.get_or_create_token(device, palette, ColorToken::CaptionButtonHover)?;
        device.fill_rect(rect, b);
    }
    Ok(())
}

fn current_module_hinstance() -> MhsResult<HINSTANCE> {
    let hmod = unsafe { GetModuleHandleW(None) }
        .map_err(|e| MhsError::Internal(format!("GetModuleHandleW failed: {e}")))?;
    Ok(HINSTANCE::from(hmod))
}

fn register_chrome_window_class(hinstance: HINSTANCE) -> MhsResult<()> {
    static CLASS_ATOM: OnceLock<u16> = OnceLock::new();
    if CLASS_ATOM.get().is_some() {
        return Ok(());
    }

    let cursor = unsafe { LoadCursorW(None, IDC_ARROW) }
        .map_err(|e| MhsError::Internal(format!("LoadCursorW failed: {e}")))?;

    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_DBLCLKS,
        lpfnWndProc: Some(chrome_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: crate::d2d_device::load_shared_app_hicon(false),
        hCursor: cursor,
        // `WM_ERASEBKGND` returns 1 and Direct2D paints the client area; avoid allocating per-class HBRUSH.
        hbrBackground: Default::default(),
        lpszMenuName: PCWSTR::null(),
        lpszClassName: CHROME_CLASS_NAME,
        hIconSm: crate::d2d_device::load_shared_app_hicon(true),
    };

    let atom = unsafe { RegisterClassExW(&wc) };
    if atom == 0 {
        return Err(MhsError::Internal(format!(
            "RegisterClassExW failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    let _ = CLASS_ATOM.set(atom);
    Ok(())
}

fn apply_window_icons(hwnd: HWND) {
    if hwnd.is_invalid() {
        return;
    }
    let big_icon = crate::d2d_device::load_shared_app_hicon(false);
    let small_icon = crate::d2d_device::load_shared_app_hicon(true);
    unsafe {
        if !big_icon.is_invalid() {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_BIG as usize)),
                Some(LPARAM(big_icon.0 as isize)),
            );
        }
        if !small_icon.is_invalid() {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_SMALL as usize)),
                Some(LPARAM(small_icon.0 as isize)),
            );
        }
    }
}

fn apply_dwm_chrome_attributes(hwnd: HWND, colors: DwmPaletteColors) {
    if hwnd.is_invalid() {
        return;
    }
    unsafe {
        let dark_flag: i32 = if colors.is_dark { 1 } else { 0 };
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark_flag).cast(),
            std::mem::size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE_PRE_20H1,
            (&raw const dark_flag).cast(),
            std::mem::size_of::<i32>() as u32,
        );

        let round_pref = DWMWCP_ROUND.0;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const round_pref).cast(),
            std::mem::size_of::<i32>() as u32,
        );

        let border_bgr = COLORREF(colors.border_bgr);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            (&raw const border_bgr).cast(),
            std::mem::size_of::<COLORREF>() as u32,
        );

        let caption_bgr = COLORREF(colors.caption_bgr);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR,
            (&raw const caption_bgr).cast(),
            std::mem::size_of::<COLORREF>() as u32,
        );

        let text_bgr = COLORREF(colors.text_bgr);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_TEXT_COLOR,
            (&raw const text_bgr).cast(),
            std::mem::size_of::<COLORREF>() as u32,
        );

        let margins = MARGINS {
            cxLeftWidth: 1,
            cxRightWidth: 1,
            cyTopHeight: 1,
            cyBottomHeight: 1,
        };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
    }
}

fn window_rect_px(hwnd: HWND) -> Option<RectPx> {
    if hwnd.is_invalid() {
        return None;
    }
    let mut r = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut r) }.ok()?;
    Some(RectPx::from(r))
}

fn cursor_monitor_work_rect() -> Option<RectPx> {
    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&mut pt) }.is_err() {
        return None;
    }
    let mon = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
    if mon.is_invalid() {
        return None;
    }
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(mon, &mut info).as_bool() } {
        Some(RectPx::from(info.rcWork))
    } else {
        None
    }
}

fn centered_pos_in_work_rect(work: RectPx, w_px: i32, h_px: i32) -> (i32, i32) {
    let x = work.left + ((work.width() - w_px) / 2).max(0);
    let y = work.top + ((work.height() - h_px) / 2).max(0);
    (
        x.clamp(work.left, (work.right - w_px).max(work.left)),
        y.clamp(work.top, (work.bottom - h_px).max(work.top)),
    )
}

fn monitor_rects_for_hwnd(hwnd: HWND) -> Option<(RectPx, RectPx)> {
    let mon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    if mon.is_invalid() {
        return None;
    }
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(mon, &mut info).as_bool() } {
        Some((RectPx::from(info.rcWork), RectPx::from(info.rcMonitor)))
    } else {
        None
    }
}

#[inline]
fn signed_loword(val: usize) -> i32 {
    ((val & 0xFFFF) as u16) as i16 as i32
}

#[inline]
fn signed_hiword(val: usize) -> i32 {
    (((val >> 16) & 0xFFFF) as u16) as i16 as i32
}

#[inline]
fn is_vk_down(vk: i32) -> bool {
    (unsafe { GetKeyState(vk) } as u16 & 0x8000) != 0
}

unsafe extern "system" fn chrome_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        chrome_wnd_proc_inner(hwnd, msg, wparam, lparam)
    })) {
        Ok(res) => res,
        Err(_) => {
            if msg == WM_NCDESTROY {
                LRESULT(0)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
    }
}

unsafe fn chrome_wnd_proc_inner(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let cs = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
        let raw_ptr = cs.lpCreateParams as *const RefCell<ChromeWindowInner>;
        if !raw_ptr.is_null() {
            unsafe {
                let inner_ref = &*raw_ptr;
                if let Ok(mut st) = inner_ref.try_borrow_mut() {
                    st.hwnd = hwnd;
                    st.attached_to_hwnd.store(true, Ordering::Release);
                }
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw_ptr as isize);
            }
        }
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }

    let user_data = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
    let inner_ptr = user_data as *const RefCell<ChromeWindowInner>;

    if msg == WM_NCDESTROY {
        if !inner_ptr.is_null() {
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                let rc = Rc::from_raw(inner_ptr);
                if let Ok(mut st) = rc.try_borrow_mut() {
                    st.destroyed = true;
                    st.hwnd = HWND::default();
                }
                drop(rc);
            }
        }
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }

    if inner_ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }

    // SAFETY: `inner_ptr` remains valid until `WM_NCDESTROY` above.
    let inner = unsafe { &*inner_ptr };

    match msg {
        WM_NCCALCSIZE => {
            if wparam.0 != 0 {
                let params = unsafe { &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS) };
                if unsafe { IsZoomed(hwnd).as_bool() }
                    && let Some((work, mon)) = monitor_rects_for_hwnd(hwnd)
                {
                    let inset = maximized_work_rect_inset(RectPx::from(params.rgrc[0]), work, mon);
                    params.rgrc[0] = RECT::from(inset);
                }
            }
            LRESULT(0)
        }
        WM_NCPAINT => LRESULT(0),
        WM_ERASEBKGND => LRESULT(1),
        WM_NCACTIVATE => {
            if let Ok(mut st) = inner.try_borrow_mut() {
                st.is_active = wparam.0 != 0;
            }
            LRESULT(1)
        }
        WM_ACTIVATE => {
            if let Ok(mut st) = inner.try_borrow_mut() {
                st.is_active = (wparam.0 & 0xFFFF) != 0;
            }
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            let res = unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            let mmi = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
            if let Some((work, mon)) = monitor_rects_for_hwnd(hwnd) {
                mmi.ptMaxPosition.x = work.left - mon.left;
                mmi.ptMaxPosition.y = work.top - mon.top;
                mmi.ptMaxSize.x = work.width();
                mmi.ptMaxSize.y = work.height();
            }
            if let Ok(st) = inner.try_borrow() {
                let scale = (sanitize_dpi(st.dpi) / DEFAULT_DPI) * st.palette.scale_factor();
                mmi.ptMinTrackSize.x = (st.config.min_width_dip * scale).round().max(160.0) as i32;
                mmi.ptMinTrackSize.y = (st.config.min_height_dip * scale).round().max(120.0) as i32;
            }
            res
        }
        WM_NCHITTEST => {
            let pt = PointPx::new(
                signed_loword(lparam.0 as usize),
                signed_hiword(lparam.0 as usize),
            );
            let Some(win_rect) = window_rect_px(hwnd) else {
                return LRESULT(HTCLIENT as isize);
            };
            let is_max = unsafe { IsZoomed(hwnd).as_bool() };
            let Ok((eff_scale, caption_height_dip, resize_border_dip, buttons)) =
                inner.try_borrow().map(|st| {
                    (
                        (sanitize_dpi(st.dpi) / DEFAULT_DPI) * st.palette.scale_factor(),
                        st.config.caption_height_dip,
                        st.config.resize_border_dip,
                        CaptionButtonConfig::from_window_config(&st.config),
                    )
                })
            else {
                return LRESULT(HTCLIENT as isize);
            };
            let resize_dip = if buttons.maximize_enabled {
                resize_border_dip
            } else {
                0.0
            };
            let zone = classify_nc_hit_test_scaled(
                pt,
                win_rect,
                eff_scale,
                is_max,
                caption_height_dip,
                resize_dip,
                buttons,
            );
            LRESULT(zone.to_wm_nchittest())
        }
        WM_NCLBUTTONDBLCLK => {
            if inner.try_borrow().is_ok_and(|st| !st.config.resizable) {
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_DPICHANGED => {
            let new_dpi = sanitize_dpi((wparam.0 & 0xFFFF) as f32);
            let suggested = unsafe { &*(lparam.0 as *const RECT) };
            let dwm_colors = inner.try_borrow_mut().ok().map(|mut st| {
                st.dpi = new_dpi;
                st.pending_actions.push(ChromeAction::DpiChanged {
                    dpi: new_dpi.round() as u32,
                });
                DwmPaletteColors::from_palette(&st.palette)
            });
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    suggested.left,
                    suggested.top,
                    suggested.right - suggested.left,
                    suggested.bottom - suggested.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            if let Some(colors) = dwm_colors {
                apply_dwm_chrome_attributes(hwnd, colors);
            }
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            if let Some(res) = invoke_message_hook(inner, hwnd, msg, wparam, lparam) {
                return res;
            }
            LRESULT(0)
        }
        WM_THEMECHANGED | WM_SETTINGCHANGE => {
            let dwm_colors = inner
                .try_borrow()
                .ok()
                .map(|st| DwmPaletteColors::from_palette(&st.palette));
            if let Some(colors) = dwm_colors {
                apply_dwm_chrome_attributes(hwnd, colors);
            }
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            if let Some(res) = invoke_message_hook(inner, hwnd, msg, wparam, lparam) {
                return res;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_SIZE => {
            const SIZE_RESTORED: usize = 0;
            const SIZE_MINIMIZED: usize = 1;
            let w = (lparam.0 as usize & 0xFFFF) as u32;
            let h = ((lparam.0 as usize >> 16) & 0xFFFF) as u32;
            let top_most = inner.try_borrow_mut().ok().is_some_and(|mut st| {
                st.pending_actions.push(ChromeAction::Resized {
                    width: w,
                    height: h,
                });
                if wparam.0 == SIZE_MINIMIZED && st.config.intercept_minimize {
                    st.pending_actions.push(ChromeAction::Minimize);
                }
                st.config.top_most
            });
            if top_most && !hwnd.is_invalid() {
                if wparam.0 == SIZE_MINIMIZED {
                    unsafe {
                        let _ = SetWindowPos(
                            hwnd,
                            Some(HWND_NOTOPMOST),
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                        );
                    }
                } else if wparam.0 == SIZE_RESTORED {
                    unsafe {
                        let _ = SetWindowPos(
                            hwnd,
                            Some(HWND_TOPMOST),
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                        );
                    }
                }
            }
            if let Some(res) = invoke_message_hook(inner, hwnd, msg, wparam, lparam) {
                return res;
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let lx = signed_loword(lparam.0 as usize);
            let ly = signed_hiword(lparam.0 as usize);
            let Ok((eff_scale, cap_h_dip, buttons)) = inner.try_borrow().map(|st| {
                (
                    (sanitize_dpi(st.dpi) / DEFAULT_DPI) * st.palette.scale_factor(),
                    st.config.caption_height_dip,
                    CaptionButtonConfig::from_window_config(&st.config),
                )
            }) else {
                return LRESULT(0);
            };
            let hit = hit_test_client_caption_button_scaled(
                hwnd,
                eff_scale,
                cap_h_dip,
                buttons,
                PointPx::new(lx, ly),
            );
            let mut changed = false;
            let mut need_track = false;
            if let Ok(mut st) = inner.try_borrow_mut() {
                if st.hover_button != hit {
                    st.hover_button = hit;
                    changed = true;
                }
                need_track = !st.tracking_mouse_leave;
                if need_track {
                    st.tracking_mouse_leave = true;
                }
            }
            if need_track {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = unsafe { TrackMouseEvent(&mut tme) };
            }
            if changed {
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            if hit.is_none()
                && let Some(res) = invoke_message_hook(inner, hwnd, msg, wparam, lparam)
            {
                return res;
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let mut changed = false;
            if let Ok(mut st) = inner.try_borrow_mut() {
                st.tracking_mouse_leave = false;
                if st.hover_button.is_some() || st.pressed_button.is_some() {
                    st.hover_button = None;
                    st.pressed_button = None;
                    changed = true;
                }
            }
            if changed {
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            if let Some(res) = invoke_message_hook(inner, hwnd, msg, wparam, lparam) {
                return res;
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let lx = signed_loword(lparam.0 as usize);
            let ly = signed_hiword(lparam.0 as usize);
            let Ok((eff_scale, cap_h_dip, buttons)) = inner.try_borrow().map(|st| {
                (
                    (sanitize_dpi(st.dpi) / DEFAULT_DPI) * st.palette.scale_factor(),
                    st.config.caption_height_dip,
                    CaptionButtonConfig::from_window_config(&st.config),
                )
            }) else {
                return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            };
            let hit = hit_test_client_caption_button_scaled(
                hwnd,
                eff_scale,
                cap_h_dip,
                buttons,
                PointPx::new(lx, ly),
            );
            if hit.is_some() {
                if let Ok(mut st) = inner.try_borrow_mut() {
                    st.pressed_button = hit;
                }
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                return LRESULT(0);
            }
            if let Some(res) = invoke_message_hook(inner, hwnd, msg, wparam, lparam) {
                return res;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_LBUTTONUP => {
            let lx = signed_loword(lparam.0 as usize);
            let ly = signed_hiword(lparam.0 as usize);
            let Ok((eff_scale, cap_h_dip, buttons)) = inner.try_borrow().map(|st| {
                (
                    (sanitize_dpi(st.dpi) / DEFAULT_DPI) * st.palette.scale_factor(),
                    st.config.caption_height_dip,
                    CaptionButtonConfig::from_window_config(&st.config),
                )
            }) else {
                return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            };
            let released_on = hit_test_client_caption_button_scaled(
                hwnd,
                eff_scale,
                cap_h_dip,
                buttons,
                PointPx::new(lx, ly),
            );
            let down_btn = inner
                .try_borrow_mut()
                .ok()
                .and_then(|mut st| st.pressed_button.take());
            if down_btn.is_some() {
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            if let Some(btn) = down_btn
                && Some(btn) == released_on
            {
                dispatch_caption_button_click(hwnd, inner, btn);
                return LRESULT(0);
            }
            if let Some(res) = invoke_message_hook(inner, hwnd, msg, wparam, lparam) {
                return res;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_KEYDOWN => {
            let vk = (wparam.0 & 0xFFFF) as u16;
            const VK_CONTROL: i32 = 0x11;
            const VK_SHIFT: i32 = 0x10;
            const VK_MENU: i32 = 0x12;
            if is_background_minimize_hotkey(
                vk,
                is_vk_down(VK_CONTROL),
                is_vk_down(VK_SHIFT),
                is_vk_down(VK_MENU),
            ) {
                if let Ok(mut st) = inner.try_borrow_mut() {
                    st.pending_actions.push(ChromeAction::BackgroundMinimize);
                }
                if let Some(res) = invoke_message_hook(inner, hwnd, msg, wparam, lparam) {
                    return res;
                }
                return LRESULT(0);
            }
            if let Some(res) = invoke_message_hook(inner, hwnd, msg, wparam, lparam) {
                return res;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_SYSKEYDOWN => {
            const VK_CONTROL: i32 = 0x11;
            const VK_SHIFT: i32 = 0x10;
            const VK_MENU: i32 = 0x12;
            let vk = (wparam.0 & 0xFFFF) as u16;
            let alt_down = ((lparam.0 as usize) & (1 << 29)) != 0 || is_vk_down(VK_MENU);
            if let Ok(mut st) = inner.try_borrow_mut() {
                st.pending_sys_keys.push(SysKeyEvent {
                    vk,
                    alt_down,
                    ctrl_down: is_vk_down(VK_CONTROL),
                    shift_down: is_vk_down(VK_SHIFT),
                });
            }
            if let Some(res) = invoke_message_hook(inner, hwnd, msg, wparam, lparam) {
                return res;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_IME_STARTCOMPOSITION_MSG => {
            if let Ok(mut st) = inner.try_borrow_mut() {
                st.pending_ime_events.push(ImeEvent::StartComposition);
            }
            if let Some(res) = invoke_message_hook(inner, hwnd, msg, wparam, lparam) {
                return res;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_IME_COMPOSITION_MSG => {
            let (comp, result) = read_ime_composition_strings(hwnd, lparam);
            if let Ok(mut st) = inner.try_borrow_mut() {
                if let Some(c) = comp {
                    st.pending_ime_events.push(ImeEvent::Composition(c));
                }
                if let Some(r) = result {
                    st.pending_ime_events.push(ImeEvent::Result(r));
                }
            }
            if let Some(res) = invoke_message_hook(inner, hwnd, msg, wparam, lparam) {
                return res;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_IME_ENDCOMPOSITION_MSG => {
            if let Ok(mut st) = inner.try_borrow_mut() {
                st.pending_ime_events.push(ImeEvent::EndComposition);
            }
            if let Some(res) = invoke_message_hook(inner, hwnd, msg, wparam, lparam) {
                return res;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CLOSE => {
            let intercept = inner.try_borrow().is_ok_and(|st| st.config.intercept_close);
            if let Some(res) = invoke_message_hook(inner, hwnd, msg, wparam, lparam) {
                if let Ok(mut st) = inner.try_borrow_mut() {
                    st.close_action_emitted = false;
                }
                return res;
            }
            if intercept {
                if let Ok(mut st) = inner.try_borrow_mut() {
                    if st.close_action_emitted {
                        st.close_action_emitted = false;
                    } else {
                        st.pending_actions.push(ChromeAction::Close);
                    }
                }
                return LRESULT(0);
            }
            if let Ok(mut st) = inner.try_borrow_mut() {
                st.close_action_emitted = false;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        _ => {
            if let Some(res) = invoke_message_hook(inner, hwnd, msg, wparam, lparam) {
                return res;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

#[inline]
fn invoke_message_hook(
    inner: &RefCell<ChromeWindowInner>,
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> Option<LRESULT> {
    let hook = inner
        .try_borrow()
        .ok()
        .and_then(|st| st.message_hook.clone());
    hook.and_then(|h| h(hwnd, msg, wparam, lparam))
}

fn hit_test_client_caption_button_scaled(
    hwnd: HWND,
    eff_scale: f32,
    caption_height_dip: f32,
    buttons: CaptionButtonConfig,
    local_pt: PointPx,
) -> Option<CaptionButton> {
    let win_rect = window_rect_px(hwnd)?;
    let local_rect = RectPx::new(0, 0, win_rect.width(), win_rect.height());
    let layout = compute_caption_layout_scaled(local_rect, eff_scale, caption_height_dip, buttons);
    if layout.close_btn.contains(local_pt) {
        Some(CaptionButton::Close)
    } else if buttons.maximize_enabled && layout.maximize_restore_btn.contains(local_pt) {
        Some(CaptionButton::MaximizeRestore)
    } else if buttons.show_minimize && layout.minimize_btn.contains(local_pt) {
        Some(CaptionButton::Minimize)
    } else if buttons.show_background_minimize && layout.background_minimize_btn.contains(local_pt)
    {
        Some(CaptionButton::BackgroundMinimize)
    } else {
        None
    }
}

struct Imm32Fns {
    get_context: unsafe extern "system" fn(HWND) -> isize,
    release_context: unsafe extern "system" fn(HWND, isize) -> i32,
    get_comp_str_w: unsafe extern "system" fn(isize, u32, *mut core::ffi::c_void, u32) -> i32,
}

fn imm32_fns() -> Option<&'static Imm32Fns> {
    static FNS: OnceLock<Option<Imm32Fns>> = OnceLock::new();
    FNS.get_or_init(|| unsafe {
        let hmod = LoadLibraryExW(w!("imm32.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        let p_get = GetProcAddress(hmod, PCSTR(c"ImmGetContext".as_ptr().cast()))?;
        let p_rel = GetProcAddress(hmod, PCSTR(c"ImmReleaseContext".as_ptr().cast()))?;
        let p_str = GetProcAddress(hmod, PCSTR(c"ImmGetCompositionStringW".as_ptr().cast()))?;
        Some(Imm32Fns {
            get_context: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                unsafe extern "system" fn(HWND) -> isize,
            >(p_get),
            release_context: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                unsafe extern "system" fn(HWND, isize) -> i32,
            >(p_rel),
            get_comp_str_w: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                unsafe extern "system" fn(isize, u32, *mut core::ffi::c_void, u32) -> i32,
            >(p_str),
        })
    })
    .as_ref()
}

/// Reads the current IME pre-edit (`GCS_COMPSTR`) and committed result (`GCS_RESULTSTR`) strings
/// for a `WM_IME_COMPOSITION` message using `imm32.dll`.
pub fn read_ime_composition_strings(
    hwnd: HWND,
    lparam: LPARAM,
) -> (Option<String>, Option<String>) {
    if hwnd.is_invalid() {
        return (None, None);
    }
    let Some(fns) = imm32_fns() else {
        return (None, None);
    };
    let flags = lparam.0 as u32;
    let himc = unsafe { (fns.get_context)(hwnd) };
    if himc == 0 {
        return (None, None);
    }
    let read_flag = |flag: u32| -> Option<String> {
        if (flags & flag) == 0 {
            return None;
        }
        let byte_len = unsafe { (fns.get_comp_str_w)(himc, flag, std::ptr::null_mut(), 0) };
        if byte_len <= 0 {
            return Some(String::new());
        }
        let u16_len = (byte_len as usize) / 2;
        let mut buf = vec![0u16; u16_len];
        let written =
            unsafe { (fns.get_comp_str_w)(himc, flag, buf.as_mut_ptr().cast(), byte_len as u32) };
        if written <= 0 {
            return Some(String::new());
        }
        let actual = ((written as usize) / 2).min(buf.len());
        Some(String::from_utf16_lossy(&buf[..actual]))
    };
    let comp = read_flag(GCS_COMPSTR_FLAG);
    let result = read_flag(GCS_RESULTSTR_FLAG);
    unsafe {
        let _ = (fns.release_context)(hwnd, himc);
    }
    (comp, result)
}

fn dispatch_caption_button_click(
    hwnd: HWND,
    inner: &RefCell<ChromeWindowInner>,
    btn: CaptionButton,
) {
    match btn {
        CaptionButton::BackgroundMinimize => {
            if let Ok(mut st) = inner.try_borrow_mut() {
                st.pending_actions.push(ChromeAction::BackgroundMinimize);
            }
        }
        CaptionButton::Minimize => {
            let intercept = inner.try_borrow_mut().ok().is_some_and(|mut st| {
                st.pending_actions.push(ChromeAction::Minimize);
                st.config.intercept_minimize
            });
            if !intercept {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_MINIMIZE);
                }
            }
        }
        CaptionButton::MaximizeRestore => {
            let can_resize = inner.try_borrow_mut().ok().is_some_and(|mut st| {
                if st.config.resizable {
                    st.pending_actions.push(ChromeAction::MaximizeRestore);
                    true
                } else {
                    false
                }
            });
            if can_resize {
                let is_max = unsafe { IsZoomed(hwnd).as_bool() };
                unsafe {
                    let _ = ShowWindow(hwnd, if is_max { SW_RESTORE } else { SW_MAXIMIZE });
                }
            }
        }
        CaptionButton::Close => {
            if let Ok(mut st) = inner.try_borrow_mut() {
                st.close_action_emitted = true;
                st.pending_actions.push(ChromeAction::Close);
            }
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caption_tooltips_and_80_percent_scale_clamp() {
        assert!(
            CaptionButton::BackgroundMinimize
                .tooltip_text(false)
                .contains("Ctrl+Shift+B")
        );
        assert_eq!(CaptionButton::Minimize.tooltip_text(false), "Minimize");
        assert_eq!(
            CaptionButton::MaximizeRestore.tooltip_text(false),
            "Maximize"
        );
        assert_eq!(
            CaptionButton::MaximizeRestore.tooltip_text(true),
            "Restore Down"
        );
        assert_eq!(CaptionButton::Close.tooltip_text(false), "Close");
        assert_eq!(scale_dip_to_px_for_dpi(100.0, 96.0, 0.80), 80);
        assert_eq!(scale_dip_to_px_for_dpi(100.0, 96.0, 0.50), 80);
    }
}
