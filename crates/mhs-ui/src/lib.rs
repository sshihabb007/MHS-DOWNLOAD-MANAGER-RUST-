//! Layer 3 native Win32 + Direct2D 1.1 + DirectWrite + taffy flexbox desktop UI with automatic WARP fallback.

pub mod chrome_window;
pub mod d2d_device;
pub mod font_cache;
pub mod theme_runtime;
pub mod widgets;
pub mod windows;

pub use chrome_window::{
    CaptionButton, CaptionButtonConfig, CaptionLayout, ChromeAction, ChromeHitZone, ChromeWindow,
    ChromeWindowConfig, DEFAULT_CAPTION_BUTTON_WIDTH_DIP, DEFAULT_CAPTION_HEIGHT_DIP,
    DEFAULT_RESIZE_BORDER_DIP, PointPx, RectPx, WindowMessageHook, classify_nc_hit_test,
    classify_nc_hit_test_with_buttons, compute_caption_layout, compute_caption_layout_with_buttons,
    is_background_minimize_hotkey, maximized_work_rect_inset, scale_dip_to_px_for_dpi,
};
pub use d2d_device::{
    BrushCache, D2dDeviceManager, DEFAULT_DPI, HwndRenderTarget, color_from_rgba_u32,
    color_to_rgba_u32, decoded_author_avatar_bgra, load_shared_app_hicon,
};
pub use font_cache::{
    FONT_FAMILY_SEGOE_UI, FONT_FAMILY_SEGOE_UI_VARIABLE, FontCache, TextAlignment, TextMetrics,
    TextStyle, contains_rtl_script,
};
pub use mhs_app::{DownloadRowView, QueueSummaryView, UiSnapshot};
pub use theme_runtime::{
    ColorToken, MAX_UI_SCALE_PERCENT, MIN_UI_SCALE_PERCENT, RibbonIconGradient, RibbonIconKind,
    ThemePaletteRuntime, blend_rgb,
};
pub use widgets::{
    Button, ButtonVariant, Checkbox, CheckedListBox, ClipboardBackend, DrawCommand, DrawList,
    Dropdown, DroppedTarget, GridColumn, GridColumnId, GridHitTarget, GridKeyModifiers, GridNavKey,
    Hitbox, LinearGradientSpec, LocalStorageCard, MemoryClipboard, ModalDialogFrame, PieceState,
    PointF, PointRange, RectF, RibbonActionId, RibbonBar, RibbonDropdownAction, RibbonHit,
    SegmentMapBar, SegmentRect, SegmentVisualState, SidebarFilterId, SidebarHit, Slider,
    SpeedSparkline, SpeedUnit, TabItem, TabNavKey, TabStrip, TaffyLayoutEngine, TextDrawStyle,
    TextInput, TextInputKey, TextRange, ThemeColor, TransfersSidebar, UiaControlType, UiaNodeInfo,
    UiaNodeProvider, UiaToggleState, UiaTreeSnapshot, VirtualGrid, Win32Clipboard,
    classify_http_segment_state, create_hdrop_data_object, draw_group_box, draw_section_banner,
    render_draw_list,
};
