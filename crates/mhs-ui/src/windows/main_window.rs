use std::cell::RefCell;
use std::collections::HashSet;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use mhs_app::{
    AddDownloadRequest, BatchCaptureRequest, BatchLinkEntry, DownloadRowView, EngineCommand,
    UiSnapshot, UpdateCheckResult,
};
use mhs_core::error::MhsResult;
use mhs_core::format::{
    SPEED_UNIT_BITS_PER_SEC, format_bytes, format_speed_with_suffix, normalize_speed_unit,
};
use mhs_core::models::{AppConfig, DownloadStatus};
use mhs_core::path_safety::is_unc_or_device_path;
use mhs_core::ssrf::validate_external_uri;
use mhs_storage::ThemeRegistry;
use mhs_storage::ef2::{Ef2Entry, MAX_EF2_BYTES, export_ef2, parse_ef2};
use mhs_win32::fs_ops::check_disk_preflight;
use mhs_win32::{open_file_default, reveal_file_in_explorer};
use taffy::{Dimension, FlexDirection, NodeId, Style};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, InvalidateRect, PAINTSTRUCT};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, RemoveClipboardFormatListener,
};
use windows::Win32::System::Ole::{IDropTarget, RegisterDragDrop, RevokeDragDrop};
use windows::Win32::System::ProcessStatus::EmptyWorkingSet;
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
    UnregisterHotKey,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    KillTimer, PostMessageW, PostQuitMessage, SHOW_WINDOW_CMD, SW_HIDE, SW_MINIMIZE, SW_RESTORE,
    SW_SHOW, SW_SHOWNORMAL, SetForegroundWindow, SetTimer, ShowWindow, WM_CHAR, WM_CLIPBOARDUPDATE,
    WM_CLOSE, WM_CONTEXTMENU, WM_HOTKEY, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_RBUTTONUP, WM_SIZE, WM_TIMER,
};
use windows::core::{PCWSTR, w};

use super::drop_target::{
    DropTargetState, FloatingDropTarget, primary_work_area, show_drop_target_unlocked,
};
use super::options_dialog::OptionsTab;
use super::popup_host::{browse_folder_blocking, open_file_dialog, save_file_dialog};
use super::properties_about::{CompletionPopupDialog, QueueCountdownDialog};
use super::tray::{
    NIN_BALLOONUSERCLICK, TrayBalloonAction, TrayIconController, TrayIconSnapshot, TrayIconState,
    TrayMenuCommand, apply_tray_tooltip_unlocked, ensure_tray_added_unlocked,
    show_tray_balloon_unlocked, show_tray_context_menu_unlocked,
};
use super::{
    ActiveDialog, DialogId, ModalInteractionOutcome, UiRouter, WM_APP_SNAPSHOT, WM_APP_TRAY,
};
use crate::chrome_window::{
    ChromeAction, ChromeWindow, ChromeWindowConfig, DEFAULT_CAPTION_HEIGHT_DIP, ImeEvent,
    SysKeyEvent,
};
use crate::d2d_device::{
    BrushCache, D2dDeviceManager, DEFAULT_DPI, HwndRenderTarget, sanitize_dpi,
};
use crate::font_cache::{FontCache, TextAlignment};
use crate::i18n::{extract_iso_code, is_rtl, translate_ui};
use crate::theme_runtime::{
    ColorToken, MAX_UI_SCALE_PERCENT, MIN_UI_SCALE_PERCENT, ThemePaletteRuntime, ThemeRegistryExt,
};
use crate::widgets::sidebar::format_sidebar_speed_cap;
use crate::widgets::{
    ClipboardBackend, DrawList, DroppedTarget, GridColumnId, GridDropTarget, GridHitTarget,
    GridKeyModifiers, GridNavKey, PointF, RectF, RibbonActionId, RibbonBar, RibbonDropdownAction,
    RibbonHit, SidebarFilterId, SidebarHit, SpeedUnit, TaffyLayoutEngine, TextDrawStyle, TextInput,
    TextInputKey, ThemeColor, TransfersSidebar, VirtualGrid, Win32Clipboard, draw_hover_tooltip,
    render_draw_list, row_matches_search_with_meta, start_file_drag_out,
};

pub const COMPLETION_COALESCE_WINDOW: Duration = Duration::from_millis(600);
const REPAINT_TIMER_ID: usize = 1;
const REPAINT_INTERVAL_MS: u32 = 16;
const COMPLETION_COALESCE_TIMER_ID: usize = 2;
const GLOBAL_HOTKEY_ID: i32 = 0x5310;

const MENU_BAR_HEIGHT_DIP: f32 = 24.0;
const WORKSPACE_HEADER_HEIGHT_DIP: f32 = 42.0;
const SIDEBAR_WIDTH_DIP: f32 = 224.0;
const FOOTER_HEIGHT_DIP: f32 = 38.0;
const POPUP_ROW_HEIGHT_DIP: f32 = 26.0;
const POPUP_SEP_HEIGHT_DIP: f32 = 9.0;
const DEFAULT_UPDATE_REPO_SLUG: &str = "sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-";

/// Directive returned by [`MainWindowController`] indicating whether the 60 Hz active repaint timer
/// must start, stop immediately (zero idle wakeups), or stay unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepaintTimerDirective {
    Start60Hz,
    Stop,
    Unchanged,
}

/// Top menu-strip categories matching v1.2.4 `ShihabMainIdmWindow.BuildShihabTopMenuStrip`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum MenuBarId {
    Tasks = 0,
    File = 1,
    Downloads = 2,
    View = 3,
    Help = 4,
    Registration = 5,
}

impl MenuBarId {
    pub const ALL: [Self; 6] = [
        Self::Tasks,
        Self::File,
        Self::Downloads,
        Self::View,
        Self::Help,
        Self::Registration,
    ];

    #[inline]
    pub const fn mnemonic_label(self) -> &'static str {
        match self {
            Self::Tasks => "&Tasks",
            Self::File => "&File",
            Self::Downloads => "&Downloads",
            Self::View => "&View",
            Self::Help => "&Help",
            Self::Registration => "&Registration",
        }
    }

    #[inline]
    pub const fn plain_label(self) -> &'static str {
        match self {
            Self::Tasks => "Tasks",
            Self::File => "File",
            Self::Downloads => "Downloads",
            Self::View => "View",
            Self::Help => "Help",
            Self::Registration => "Registration",
        }
    }

    pub fn localized_mnemonic_label(self, lang: &str) -> std::borrow::Cow<'static, str> {
        translate_ui(lang, self.mnemonic_label())
    }

    pub fn localized_plain_label(self, lang: &str) -> String {
        self.localized_mnemonic_label(lang).replace('&', "")
    }
}

/// Workspace header pill identifiers matching `RepositionShihabHeaderControls`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkspacePillId {
    Torrent,
    MediaYt,
    Rss,
    Folder,
    RemoteQr,
    Update,
    OverflowMenu,
}

impl WorkspacePillId {
    #[inline]
    pub const fn width_dip(self) -> f32 {
        match self {
            Self::Torrent => 62.0,
            Self::MediaYt => 78.0,
            Self::Rss => 48.0,
            Self::Folder => 60.0,
            Self::RemoteQr => 80.0,
            Self::Update => 96.0,
            Self::OverflowMenu => 34.0,
        }
    }

    #[inline]
    pub const fn base_label(self) -> &'static str {
        match self {
            Self::Torrent => "Torrent",
            Self::MediaYt => "Media / YT",
            Self::Rss => "RSS",
            Self::Folder => "Folder",
            Self::RemoteQr => "Remote QR",
            Self::Update => "Update!",
            Self::OverflowMenu => "\u{2261}",
        }
    }
}

/// Shell-launch action deferred outside the UI borrow lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellActionRequest {
    OpenPath(PathBuf),
    OpenWith(PathBuf),
    OpenFolder(PathBuf),
    RevealFileInFolder(PathBuf),
    OpenExternalUrl(String),
    StartDragOut(Vec<PathBuf>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MenuAction {
    OpenDialog(DialogId),
    OpenOptionsTab(usize),
    OpenSafeArchiveExtractor,
    OpenAddUrlEmpty,
    AddBatchFromClipboard,
    OpenTorrent,
    OpenImportExport,
    ExportToFile {
        ef2: bool,
    },
    ImportFromFile,
    ToggleDropTarget,
    ExitApp,
    StopSelected,
    ResumeSelected,
    OpenProgressSelected,
    OpenCompletedFile {
        open_with: bool,
    },
    OpenFolderSelectedOrDefault,
    RefreshAddressSelected,
    RedownloadSelected,
    ForceRecheckTorrent,
    MoveToQueue(String),
    RemoveSelected {
        prompt: bool,
        delete_from_disk: bool,
    },
    OpenPropertiesSelected,
    PauseAllDownloads,
    DeleteAllCompleted,
    FocusSearch,
    StartQueue(String),
    StopQueue(String),
    StopAllQueues,
    SetSpeedLimiterEnabled(bool),
    ToggleCompletionExitApp,
    ToggleCompletionHangUp,
    ToggleCompletionShutdown,
    ToggleSidebar,
    ToggleRibbonVisible,
    SetRibbonCompact(bool),
    SortBy(GridColumnId),
    SelectTheme(String),
    ToggleDarkLightTheme,
    SelectUiScale(i32),
    MinimizeToBackgroundTray,
    OpenExtensionFolder,
    OpenGitHubSuffix(&'static str),
}

#[derive(Debug, Clone)]
enum PopupEntry {
    Action {
        label: String,
        shortcut: Option<&'static str>,
        checked: bool,
        enabled: bool,
        action: MenuAction,
    },
    Submenu {
        label: String,
        enabled: bool,
        children: Vec<PopupEntry>,
    },
    Separator,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PopupOrigin {
    MenuBar(MenuBarId),
    OverflowButton,
    RowContextMenu,
}

#[derive(Debug, Clone)]
struct FloatingPopup {
    origin: PopupOrigin,
    anchor: PointF,
    entries: Vec<PopupEntry>,
    hovered_idx: Option<usize>,
    open_sub_idx: Option<usize>,
    sub_hovered_idx: Option<usize>,
    main_rect: RectF,
    sub_rect: Option<RectF>,
    item_rects: Vec<Option<RectF>>,
    sub_item_rects: Vec<Option<RectF>>,
}

/// Coalesces back-to-back file completions inside a 600 ms quiet window into one summary popup.
#[derive(Debug, Clone, Default)]
pub struct CompletionCoalescer {
    pending_files: Vec<DownloadRowView>,
    last_completed_at: Option<Instant>,
}

impl CompletionCoalescer {
    pub fn push(&mut self, row: DownloadRowView, now: Instant) {
        if !self
            .pending_files
            .iter()
            .any(|existing| existing.id == row.id)
        {
            self.pending_files.push(row);
        }
        self.last_completed_at = Some(now);
    }

    pub fn has_pending(&self) -> bool {
        !self.pending_files.is_empty() && self.last_completed_at.is_some()
    }

    pub fn poll_ready(&mut self, cfg: &AppConfig, now: Instant) -> Option<CompletionPopupDialog> {
        let last = self.last_completed_at?;
        if self.pending_files.is_empty() {
            self.last_completed_at = None;
            return None;
        }
        if now.saturating_duration_since(last) < COMPLETION_COALESCE_WINDOW {
            return None;
        }
        self.last_completed_at = None;
        let files = std::mem::take(&mut self.pending_files);
        if !cfg.show_download_complete_dialog || is_completion_popup_snoozed(cfg) {
            return None;
        }
        Some(CompletionPopupDialog::new(files, cfg))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MainWindowHoverTarget {
    MenuBar(MenuBarId),
    HeaderPill(WorkspacePillId),
    SearchClear,
    FooterSpeedPill,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MainWindowPressTarget {
    HeaderPill(WorkspacePillId),
}

#[derive(Debug, Clone, Default)]
struct MainLayoutRects {
    menubar: RectF,
    menubar_items: [RectF; 6],
    ribbon: RectF,
    sidebar: RectF,
    workspace_header: RectF,
    header_pills: Vec<(WorkspacePillId, RectF)>,
    search_box: RectF,
    search_clear_btn: RectF,
    grid: RectF,
    footer: RectF,
    footer_speed_pill: RectF,
}

#[derive(Debug, Clone, Copy)]
struct MainLayoutNodes {
    root: NodeId,
    menubar: NodeId,
    ribbon: NodeId,
    body: NodeId,
    sidebar: NodeId,
    right_workspace: NodeId,
    workspace_header: NodeId,
    grid: NodeId,
    footer: NodeId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SnapshotQuickSig {
    generation: u64,
    item_count: usize,
    total_count: usize,
    active_count: usize,
    queued_count: usize,
    paused_count: usize,
    completed_count: usize,
    error_count: usize,
    global_speed_bits: u64,
    active_socket_count: usize,
    speed_limit_enabled: bool,
    speed_limit_kbps: i32,
    update_available: bool,
    queue_count: usize,
}

impl SnapshotQuickSig {
    fn from_snapshot(snapshot: &UiSnapshot) -> Self {
        Self {
            generation: snapshot.generation,
            item_count: snapshot.items.len(),
            total_count: snapshot.total_count,
            active_count: snapshot.active_count,
            queued_count: snapshot.queued_count,
            paused_count: snapshot.paused_count,
            completed_count: snapshot.completed_count,
            error_count: snapshot.error_count,
            global_speed_bits: snapshot.global_speed_bps.to_bits(),
            active_socket_count: snapshot.active_socket_count,
            speed_limit_enabled: snapshot.speed_limit_enabled,
            speed_limit_kbps: snapshot.speed_limit_kbps,
            update_available: snapshot.update_status.update_available,
            queue_count: snapshot.queues.len(),
        }
    }
}

#[inline]
fn is_sort_column_progress_immutable(col: Option<GridColumnId>) -> bool {
    matches!(
        col,
        None | Some(GridColumnId::Index | GridColumnId::FileName | GridColumnId::Added)
    )
}

/// Pure testable state controller for the main desktop window (v1.2.4 menu strip, 11-button ribbon,
/// 224 DIP sidebar + Local Storage card, 42 DIP workspace header bar + pills + search clear,
/// O(visible) virtual grid + context menu, 38 DIP 4-pill footer, zero-idle-timer policy, and
/// 600 ms completion coalescing).
#[derive(Debug)]
pub struct MainWindowController {
    pub ribbon: RibbonBar,
    pub sidebar: TransfersSidebar,
    pub grid: VirtualGrid,
    pub router: UiRouter,
    pub search_input: TextInput,
    pub tray_state: TrayIconState,
    pub drop_target_state: DropTargetState,
    pub visible: bool,
    pub minimized: bool,
    pub active_count: usize,
    pub repaint_timer_running: bool,
    pub speed_unit: SpeedUnit,
    pub global_speed_bps: f64,
    pub active_socket_count: usize,
    pub free_disk_bytes: i64,
    pub update_available: bool,
    pub latest_version: Option<String>,
    pub total_count: usize,
    pub total_known_bytes: i64,
    pub total_downloaded_bytes: i64,
    pub speed_limit_enabled: bool,
    pub speed_limit_kbps: i32,
    pub sidebar_visible: bool,
    pub filtered_rows: Vec<DownloadRowView>,
    pub last_clipboard_text: String,
    pub status_message: String,
    pub completion_coalescer: CompletionCoalescer,
    pub standalone_progress_popups: bool,
    pub pending_commands: Vec<EngineCommand>,
    pub last_shell_open_request: Option<PathBuf>,
    pending_shell_open: Option<PathBuf>,
    pending_shell_action: Option<ShellActionRequest>,
    pending_clipboard_set: Option<String>,
    pending_toggle_drop_target: Option<bool>,
    pending_minimize_to_tray: bool,
    pending_exit: bool,
    pending_standalone_options: Option<Option<usize>>,
    pending_standalone_file_info: Vec<AddDownloadRequest>,
    pending_standalone_batch_links: Vec<Vec<String>>,
    pending_standalone_torrent: Vec<String>,
    pending_browse_folder_target: Option<&'static str>,
    pending_browse_file_target: Option<(String, &'static str, &'static [&'static str])>,
    pending_save_file_target: Option<(String, String, &'static str, &'static [&'static str])>,
    pending_export_file: Option<bool>,
    pending_import_file: bool,
    pending_reload_themes: bool,
    pending_resized_client: Option<(f32, f32)>,
    pending_balloon_action: Option<TrayBalloonAction>,
    pending_hotkey_spec_update: Option<String>,
    language_code: String,
    rtl: bool,
    last_mouse_pos: PointF,
    grid_drag_start: Option<(PointF, Vec<PathBuf>)>,
    downloads_root: PathBuf,
    base_dir: Option<PathBuf>,
    cached_all_items: Vec<DownloadRowView>,
    filtered_source_indices: Vec<usize>,
    last_applied_snapshot_generation: Option<u64>,
    last_applied_snapshot_sig: Option<SnapshotQuickSig>,
    last_filter: SidebarFilterId,
    last_search_text: String,
    last_sort_column: Option<GridColumnId>,
    last_sort_ascending: bool,
    full_rebuild_count: u64,
    in_place_update_count: u64,
    cached_cfg: AppConfig,
    last_cfg_show_sidebar: bool,
    last_cfg_speed_unit: String,
    last_snapshot_any_running: bool,
    last_drive_poll: Option<Instant>,
    available_themes: Vec<String>,
    layout_engine: TaffyLayoutEngine,
    layout_nodes: Option<MainLayoutNodes>,
    last_layout_bounds: Option<(RectF, u32, bool, f32)>,
    rects: MainLayoutRects,
    hovered_target: Option<MainWindowHoverTarget>,
    pressed_target: Option<MainWindowPressTarget>,
    floating_popup: Option<FloatingPopup>,
}

impl MainWindowController {
    pub fn new(cfg: &AppConfig) -> Self {
        let speed_unit = parse_speed_unit(&cfg.default_speed_unit);
        let mut grid = VirtualGrid::new();
        grid.set_speed_unit(speed_unit);
        let lang = extract_iso_code(&cfg.language_code).into_owned();
        let rtl = is_rtl(&lang);
        let search_placeholder = translate_ui(&lang, "Filter transfers...");
        let search_input = TextInput::new("main_search").with_placeholder(search_placeholder);
        let downloads_root = default_downloads_root(cfg);
        let mut drop_target_state =
            DropTargetState::new(cfg.drop_target_x, cfg.drop_target_y, primary_work_area());
        drop_target_state.visible = cfg.show_floating_drop_target;
        let available_themes = ThemeRegistry::new(None).list_available_theme_names();

        let mut ribbon = RibbonBar::new();
        ribbon.set_language(&lang);
        ribbon.set_enabled(RibbonActionId::Resume, false);
        ribbon.set_enabled(RibbonActionId::Stop, false);
        ribbon.set_enabled(RibbonActionId::StopAll, false);
        ribbon.set_enabled(RibbonActionId::Delete, false);

        let mut sidebar = TransfersSidebar::new();
        sidebar.set_language(&lang);

        Self {
            ribbon,
            sidebar,
            grid,
            router: UiRouter::new(),
            search_input,
            tray_state: TrayIconState::new(true),
            drop_target_state,
            visible: true,
            minimized: false,
            active_count: 0,
            repaint_timer_running: false,
            speed_unit,
            global_speed_bps: 0.0,
            active_socket_count: 0,
            free_disk_bytes: -1,
            update_available: false,
            latest_version: None,
            total_count: 0,
            total_known_bytes: 0,
            total_downloaded_bytes: 0,
            speed_limit_enabled: cfg.global_speed_limiter_enabled,
            speed_limit_kbps: cfg.global_speed_limit_kb,
            sidebar_visible: cfg.show_categories_panel,
            filtered_rows: Vec::new(),
            last_clipboard_text: String::new(),
            status_message: "Ready".to_string(),
            completion_coalescer: CompletionCoalescer::default(),
            standalone_progress_popups: false,
            pending_commands: Vec::new(),
            last_shell_open_request: None,
            pending_shell_open: None,
            pending_shell_action: None,
            pending_clipboard_set: None,
            pending_toggle_drop_target: None,
            pending_minimize_to_tray: false,
            pending_exit: false,
            pending_standalone_options: None,
            pending_standalone_file_info: Vec::new(),
            pending_standalone_batch_links: Vec::new(),
            pending_standalone_torrent: Vec::new(),
            pending_browse_folder_target: None,
            pending_browse_file_target: None,
            pending_save_file_target: None,
            pending_export_file: None,
            pending_import_file: false,
            pending_reload_themes: false,
            pending_resized_client: None,
            pending_balloon_action: None,
            pending_hotkey_spec_update: None,
            language_code: lang,
            rtl,
            last_mouse_pos: PointF::default(),
            grid_drag_start: None,
            downloads_root,
            base_dir: None,
            cached_all_items: Vec::new(),
            filtered_source_indices: Vec::new(),
            last_applied_snapshot_generation: None,
            last_applied_snapshot_sig: None,
            last_filter: SidebarFilterId::AllDownloads,
            last_search_text: String::new(),
            last_sort_column: None,
            last_sort_ascending: true,
            full_rebuild_count: 0,
            in_place_update_count: 0,
            cached_cfg: cfg.clone(),
            last_cfg_show_sidebar: cfg.show_categories_panel,
            last_cfg_speed_unit: cfg.default_speed_unit.clone(),
            last_snapshot_any_running: false,
            last_drive_poll: None,
            available_themes,
            layout_engine: TaffyLayoutEngine::with_capacity(16),
            layout_nodes: None,
            last_layout_bounds: None,
            rects: MainLayoutRects::default(),
            hovered_target: None,
            pressed_target: None,
            floating_popup: None,
        }
    }

    pub fn set_downloads_root(&mut self, root: PathBuf) {
        self.downloads_root = root.clone();
        self.router.set_paths(root, None);
    }

    pub fn set_paths(&mut self, downloads_root: PathBuf, base_dir: Option<PathBuf>) {
        self.downloads_root = downloads_root.clone();
        self.base_dir = base_dir.clone();
        self.available_themes =
            ThemeRegistry::new(base_dir.as_deref()).list_available_theme_names();
        self.router.set_paths(downloads_root, base_dir);
    }

    pub fn take_pending_shell_open(&mut self) -> Option<PathBuf> {
        self.pending_shell_open.take()
    }

    pub fn take_pending_shell_action(&mut self) -> Option<ShellActionRequest> {
        self.pending_shell_action.take()
    }

    pub fn take_pending_clipboard_text(&mut self) -> Option<String> {
        self.pending_clipboard_set.take()
    }

    pub fn take_pending_toggle_drop_target(&mut self) -> Option<bool> {
        self.pending_toggle_drop_target.take()
    }

    pub fn take_pending_minimize_to_tray(&mut self) -> bool {
        std::mem::take(&mut self.pending_minimize_to_tray)
    }

    pub fn take_pending_exit(&mut self) -> bool {
        std::mem::take(&mut self.pending_exit)
    }

    pub fn set_newest_first_default(&mut self) {
        self.grid.set_default_newest_first();
        self.last_sort_column = self.grid.sort_column();
        self.last_sort_ascending = self.grid.sort_ascending();
    }

    pub fn apply_language(&mut self, lang_code: &str) {
        let iso = extract_iso_code(lang_code);
        let next_rtl = is_rtl(iso.as_ref());
        if self.language_code == iso.as_ref() && self.rtl == next_rtl {
            return;
        }
        self.language_code = iso.into_owned();
        self.rtl = next_rtl;
        self.ribbon.set_language(&self.language_code);
        self.sidebar.set_language(&self.language_code);
        let prev_text = self.search_input.text().to_string();
        let was_focused = self.search_input.focused();
        self.search_input = TextInput::new("main_search")
            .with_placeholder(translate_ui(&self.language_code, "Filter transfers..."));
        if !prev_text.is_empty() {
            self.search_input.set_text(&prev_text);
        }
        self.search_input.set_focused(was_focused);
        self.last_layout_bounds = None;
    }

    #[inline]
    pub fn language_code(&self) -> &str {
        &self.language_code
    }

    #[inline]
    pub const fn is_rtl(&self) -> bool {
        self.rtl
    }

    pub fn reload_available_themes(&mut self, names: Vec<String>) {
        if !names.is_empty() {
            self.available_themes = names;
        }
    }

    fn reload_custom_themes_from_disk(&mut self) {
        let mut reg = ThemeRegistry::new(self.base_dir.as_deref());
        let themes_dir = self
            .base_dir
            .as_deref()
            .map(|d| d.join("themes"))
            .unwrap_or_else(|| PathBuf::from("themes"));
        let _ = reg.reload_custom_themes(&themes_dir);
        self.available_themes = reg.list_available_theme_names();
    }

    pub fn take_standalone_options_request(&mut self) -> Option<Option<usize>> {
        self.pending_standalone_options.take()
    }

    pub fn take_standalone_file_info_requests(&mut self) -> Vec<AddDownloadRequest> {
        std::mem::take(&mut self.pending_standalone_file_info)
    }

    pub fn take_standalone_batch_links_requests(&mut self) -> Vec<Vec<String>> {
        std::mem::take(&mut self.pending_standalone_batch_links)
    }

    pub fn take_standalone_torrent_requests(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_standalone_torrent)
    }

    pub fn take_pending_balloon_action(&mut self) -> Option<TrayBalloonAction> {
        self.pending_balloon_action.take()
    }

    pub fn take_pending_browse_folder_target(&mut self) -> Option<&'static str> {
        self.pending_browse_folder_target.take()
    }

    pub fn take_pending_browse_file_target(
        &mut self,
    ) -> Option<(String, &'static str, &'static [&'static str])> {
        self.pending_browse_file_target.take()
    }

    pub fn take_pending_save_file_target(
        &mut self,
    ) -> Option<(String, String, &'static str, &'static [&'static str])> {
        self.pending_save_file_target.take()
    }

    pub fn take_pending_export_file(&mut self) -> Option<bool> {
        self.pending_export_file.take()
    }

    pub fn take_pending_import_file(&mut self) -> bool {
        std::mem::take(&mut self.pending_import_file)
    }

    pub fn take_pending_reload_themes(&mut self) -> bool {
        std::mem::take(&mut self.pending_reload_themes)
    }

    pub fn take_pending_resized_client(&mut self) -> Option<(f32, f32)> {
        self.pending_resized_client.take()
    }

    pub fn take_pending_hotkey_spec_update(&mut self) -> Option<String> {
        self.pending_hotkey_spec_update.take()
    }

    #[inline]
    pub fn last_applied_snapshot_generation(&self) -> Option<u64> {
        self.last_applied_snapshot_generation
    }

    #[inline]
    pub fn full_rebuild_count(&self) -> u64 {
        self.full_rebuild_count
    }

    #[inline]
    pub fn in_place_update_count(&self) -> u64 {
        self.in_place_update_count
    }

    #[inline]
    pub fn is_menu_or_popup_open(&self) -> bool {
        self.floating_popup.is_some() || self.ribbon.is_queues_dropdown_open()
    }

    #[inline]
    pub fn has_open_floating_popup(&self) -> bool {
        self.floating_popup.is_some()
    }

    #[inline]
    pub fn is_sidebar_visible(&self) -> bool {
        self.sidebar_visible
    }

    pub fn header_pill_rect(&self, pill: WorkspacePillId) -> Option<RectF> {
        self.rects
            .header_pills
            .iter()
            .find(|(id, _)| *id == pill)
            .map(|(_, r)| *r)
    }

    pub fn menubar_item_rect(&self, id: MenuBarId) -> RectF {
        self.rects.menubar_items[id as usize]
    }

    pub fn search_box_rect(&self) -> RectF {
        self.rects.search_box
    }

    pub fn search_clear_rect(&self) -> RectF {
        self.rects.search_clear_btn
    }

    pub fn grid_rect(&self) -> RectF {
        self.rects.grid
    }

    pub fn footer_rect(&self) -> RectF {
        self.rects.footer
    }

    fn apply_modal_outcome(&mut self, out: ModalInteractionOutcome) -> bool {
        if !out.commands.is_empty() {
            for cmd in &out.commands {
                if let EngineCommand::UpdateConfig(updated) = cmd {
                    let prev_hotkey = self.cached_cfg.global_hotkey_spec.clone();
                    self.cached_cfg = (**updated).clone();
                    if updated.show_categories_panel != self.last_cfg_show_sidebar {
                        self.last_cfg_show_sidebar = updated.show_categories_panel;
                        self.sidebar_visible = updated.show_categories_panel;
                        self.last_layout_bounds = None;
                    }
                    if normalize_speed_unit(&updated.default_speed_unit)
                        != normalize_speed_unit(&self.last_cfg_speed_unit)
                    {
                        self.last_cfg_speed_unit = updated.default_speed_unit.clone();
                        self.speed_unit = parse_speed_unit(&updated.default_speed_unit);
                        self.grid.set_speed_unit(self.speed_unit);
                    }
                    if extract_iso_code(&updated.language_code).as_ref() != self.language_code {
                        self.apply_language(&updated.language_code);
                    }
                    if updated.global_hotkey_spec.trim() != prev_hotkey.trim() {
                        self.pending_hotkey_spec_update = Some(updated.global_hotkey_spec.clone());
                    }
                }
            }
            self.pending_commands.extend(out.commands);
        }
        if let Some(target) = out.browse_folder_target {
            self.pending_browse_folder_target = Some(target);
        }
        if let Some(target) = out.browse_file_target {
            self.pending_browse_file_target = Some(target);
        }
        if let Some(target) = out.save_file_target {
            self.pending_save_file_target = Some(target);
        }
        if let Some(size) = out.resized_client {
            self.pending_resized_client = Some(size);
        }
        if out.reload_themes_requested {
            self.reload_custom_themes_from_disk();
            self.pending_reload_themes = true;
        }
        if let Some(url) = out.open_url_request {
            self.pending_shell_action = Some(ShellActionRequest::OpenExternalUrl(url));
        } else if let Some(req) = out.open_with_request {
            self.pending_shell_action = Some(ShellActionRequest::OpenWith(req));
        } else if let Some(req) = out.open_file_request {
            self.last_shell_open_request = Some(req.clone());
            self.pending_shell_open = Some(req.clone());
            self.pending_shell_action = Some(ShellActionRequest::OpenPath(req));
        } else if let Some(req) = out.open_folder_request {
            self.last_shell_open_request = Some(req.clone());
            self.pending_shell_open = Some(req.clone());
            self.pending_shell_action = Some(ShellActionRequest::OpenFolder(req));
        }
        out.needs_render
            || out.closed
            || self.pending_browse_folder_target.is_some()
            || self.pending_browse_file_target.is_some()
            || self.pending_save_file_target.is_some()
            || self.pending_resized_client.is_some()
    }

    #[inline]
    pub const fn should_run_repaint_timer(&self) -> bool {
        self.repaint_timer_running
    }

    fn update_timer_state(&mut self) -> RepaintTimerDirective {
        let should_run = self.visible && !self.minimized && self.active_count > 0;
        if should_run == self.repaint_timer_running {
            RepaintTimerDirective::Unchanged
        } else {
            self.repaint_timer_running = should_run;
            if should_run {
                RepaintTimerDirective::Start60Hz
            } else {
                RepaintTimerDirective::Stop
            }
        }
    }

    pub fn set_window_visibility(
        &mut self,
        visible: bool,
        minimized: bool,
    ) -> RepaintTimerDirective {
        self.visible = visible;
        self.minimized = minimized;
        self.tray_state.main_window_visible = visible && !minimized;
        self.update_timer_state()
    }

    fn refresh_disk_stats_if_due(&mut self, active: bool) {
        let now = Instant::now();
        let interval = Duration::from_secs(if active { 5 } else { 60 });
        if self
            .last_drive_poll
            .is_some_and(|last| now.saturating_duration_since(last) < interval)
        {
            return;
        }
        self.last_drive_poll = Some(now);
        if let Ok(info) = check_disk_preflight(&self.downloads_root, 0)
            && info.total_bytes > 0
        {
            let used = info.total_bytes.saturating_sub(info.free_bytes);
            self.sidebar
                .update_storage_totals(used, info.total_bytes, info.free_bytes);
        }
    }

    pub fn sync_from_snapshot(
        &mut self,
        snapshot: &UiSnapshot,
        cfg: &AppConfig,
    ) -> RepaintTimerDirective {
        self.cached_cfg = cfg.clone();
        if extract_iso_code(&cfg.language_code).as_ref() != self.language_code {
            self.apply_language(&cfg.language_code);
        }
        if cfg.show_categories_panel != self.last_cfg_show_sidebar {
            self.last_cfg_show_sidebar = cfg.show_categories_panel;
            self.sidebar_visible = cfg.show_categories_panel;
            self.last_layout_bounds = None;
        }
        let mut speed_unit_changed = false;
        if normalize_speed_unit(&cfg.default_speed_unit)
            != normalize_speed_unit(&self.last_cfg_speed_unit)
        {
            self.last_cfg_speed_unit = cfg.default_speed_unit.clone();
            self.speed_unit = parse_speed_unit(&cfg.default_speed_unit);
            self.grid.set_speed_unit(self.speed_unit);
            speed_unit_changed = true;
        }

        let sig = SnapshotQuickSig::from_snapshot(snapshot);
        let filter_or_sort_changed = self.filter_or_sort_state_changed();
        let snapshot_unchanged = snapshot.generation > 0
            && self.last_applied_snapshot_generation == Some(snapshot.generation)
            && self.last_applied_snapshot_sig == Some(sig);

        if snapshot_unchanged && !filter_or_sort_changed && !speed_unit_changed {
            if self.visible && !self.minimized {
                self.refresh_disk_stats_if_due(snapshot.active_count > 0);
            }
            self.router.sync_from_snapshot(snapshot, cfg);
            return self.update_timer_state();
        }

        if !snapshot_unchanged || speed_unit_changed {
            self.active_count = snapshot.active_count;
            self.global_speed_bps = snapshot.global_speed_bps;
            self.active_socket_count = snapshot.active_socket_count;
            self.free_disk_bytes = snapshot.free_disk_bytes;
            self.update_available = snapshot.update_status.update_available;
            self.latest_version = snapshot.update_status.latest_version.clone();
            self.total_count = snapshot.total_count;
            self.router.set_about_total_items(snapshot.total_count);
            self.speed_limit_enabled = snapshot.speed_limit_enabled;
            self.speed_limit_kbps = snapshot.speed_limit_kbps;

            let mut known_total = 0i64;
            let mut known_downloaded = 0i64;
            for row in &snapshot.items {
                let row_tot = if row.total_bytes > 0 {
                    row.total_bytes
                } else {
                    row.downloaded_bytes.max(0)
                };
                let row_down = if row.status == DownloadStatus::Completed {
                    row_tot
                } else {
                    row.downloaded_bytes.max(0)
                };
                known_total = known_total.saturating_add(row_tot);
                known_downloaded = known_downloaded.saturating_add(row_down);
            }
            self.total_known_bytes = known_total;
            self.total_downloaded_bytes = known_downloaded;

            self.ribbon.set_queues(&snapshot.queues);
            let use_bits = self.speed_unit == SpeedUnit::MegaBitsPerSec;
            self.sidebar
                .update_from_snapshot_with_unit(snapshot, use_bits);

            let any_queue_running = snapshot.queues.iter().any(|q| q.is_running);
            self.last_snapshot_any_running = snapshot.active_count > 0 || any_queue_running;

            self.tray_state
                .update_from_snapshot(snapshot, self.speed_unit);
            self.drop_target_state
                .update_from_snapshot(snapshot, self.speed_unit);
        }

        if snapshot_unchanged {
            if filter_or_sort_changed {
                self.rebuild_filtered_rows_from_cache();
                self.update_ribbon_action_states();
            }
        } else if self.can_update_filtered_rows_in_place(&snapshot.items, filter_or_sort_changed) {
            self.apply_in_place_snapshot_items(&snapshot.items);
            self.update_ribbon_action_states();
        } else {
            self.cached_all_items.clone_from(&snapshot.items);
            self.rebuild_filtered_rows_from_cache();
            self.update_ribbon_action_states();
        }

        self.last_applied_snapshot_generation = Some(snapshot.generation);
        self.last_applied_snapshot_sig = Some(sig);

        if self.visible && !self.minimized {
            self.refresh_disk_stats_if_due(snapshot.active_count > 0);
        }

        self.router.sync_from_snapshot(snapshot, cfg);

        self.update_timer_state()
    }

    fn filter_or_sort_state_changed(&self) -> bool {
        self.sidebar.active_filter() != self.last_filter
            || self.search_input.text().trim() != self.last_search_text
            || self.grid.sort_column() != self.last_sort_column
            || self.grid.sort_ascending() != self.last_sort_ascending
    }

    fn can_update_filtered_rows_in_place(
        &self,
        incoming: &[DownloadRowView],
        filter_or_sort_changed: bool,
    ) -> bool {
        if filter_or_sort_changed
            || self.last_applied_snapshot_generation.is_none()
            || !is_sort_column_progress_immutable(self.grid.sort_column())
            || self.cached_all_items.len() != incoming.len()
            || self.filtered_source_indices.len() != self.filtered_rows.len()
            || self.grid.sort_order().len() != self.filtered_rows.len()
        {
            return false;
        }
        self.cached_all_items
            .iter()
            .zip(incoming.iter())
            .all(|(old, new)| {
                old.id == new.id
                    && old.status == new.status
                    && old.is_active == new.is_active
                    && old.category_name == new.category_name
                    && old.queue_name == new.queue_name
                    && old.file_name == new.file_name
                    && old.url == new.url
                    && old.date_added == new.date_added
                    && old.last_try_date == new.last_try_date
                    && old.description == new.description
                    && old.referer == new.referer
            })
    }

    fn apply_in_place_snapshot_items(&mut self, incoming: &[DownloadRowView]) {
        for (dst, src) in self.cached_all_items.iter_mut().zip(incoming.iter()) {
            if dst != src {
                dst.clone_from(src);
            }
        }
        for (row_dst, &src_idx) in self
            .filtered_rows
            .iter_mut()
            .zip(self.filtered_source_indices.iter())
        {
            if let Some(src) = incoming.get(src_idx)
                && row_dst != src
            {
                row_dst.clone_from(src);
            }
        }
        self.in_place_update_count = self.in_place_update_count.saturating_add(1);
    }

    fn update_ribbon_action_states(&mut self) {
        let (_, can_resume, can_stop, has_sel, _) = self.selection_capabilities();
        self.ribbon.set_enabled(RibbonActionId::AddUrl, true);
        self.ribbon.set_enabled(RibbonActionId::Resume, can_resume);
        self.ribbon.set_enabled(RibbonActionId::Stop, can_stop);
        self.ribbon
            .set_enabled(RibbonActionId::StopAll, self.last_snapshot_any_running);
        self.ribbon.set_enabled(RibbonActionId::Delete, has_sel);
        self.ribbon
            .set_enabled(RibbonActionId::DeleteCompleted, true);
    }

    fn selection_capabilities(&self) -> (bool, bool, bool, bool, bool) {
        let selected = self.selected_rows();
        let has_sel = !selected.is_empty();
        let mut can_resume = false;
        let mut can_stop = false;
        let mut can_open_completed = false;
        for row in &selected {
            let active = is_row_active(row);
            if active {
                can_stop = true;
            } else if row.status != DownloadStatus::Completed {
                can_resume = true;
            }
            if row.status == DownloadStatus::Completed {
                can_open_completed = true;
            }
        }
        let is_torrent = selected.first().is_some_and(|r| r.is_torrent);
        (has_sel, can_resume, can_stop, has_sel, is_torrent).into_sel_tuple(can_open_completed)
    }

    fn rebuild_filtered_rows_from_cache(&mut self) {
        let active_filter = self.sidebar.active_filter();
        let search_trimmed = self.search_input.text().trim();
        self.filtered_rows.clear();
        self.filtered_source_indices.clear();
        let mut global_indices = Vec::new();
        for (src_idx, row) in self.cached_all_items.iter().enumerate() {
            if !active_filter.matches_row(row) {
                continue;
            }
            if !search_trimmed.is_empty()
                && !row_matches_search_with_meta(
                    row,
                    search_trimmed,
                    &row.description,
                    &row.referer,
                )
            {
                continue;
            }
            self.filtered_rows.push(row.clone());
            self.filtered_source_indices.push(src_idx);
            global_indices.push(src_idx + 1);
        }
        self.grid.set_global_indices(global_indices);
        self.grid.sync_rows(&self.filtered_rows);
        self.last_filter = active_filter;
        if self.last_search_text != search_trimmed {
            self.last_search_text.clear();
            self.last_search_text.push_str(search_trimmed);
        }
        self.last_sort_column = self.grid.sort_column();
        self.last_sort_ascending = self.grid.sort_ascending();
        self.full_rebuild_count = self.full_rebuild_count.saturating_add(1);
    }

    pub fn on_download_completed(&mut self, row: DownloadRowView, _cfg: &AppConfig, now: Instant) {
        self.completion_coalescer.push(row, now);
    }

    pub fn poll_completion_coalesce(
        &mut self,
        cfg: &AppConfig,
        now: Instant,
    ) -> Option<CompletionPopupDialog> {
        let popup = self.completion_coalescer.poll_ready(cfg, now)?;
        if !self.router.is_open() {
            self.router.open_completion_popup(popup.clone());
        }
        Some(popup)
    }

    pub fn selected_rows(&self) -> Vec<DownloadRowView> {
        self.grid
            .selected_data_indices()
            .into_iter()
            .filter_map(|idx| self.filtered_rows.get(idx).cloned())
            .collect()
    }

    pub fn primary_selected_row(&self) -> Option<&DownloadRowView> {
        self.grid
            .selected_data_indices()
            .into_iter()
            .next()
            .and_then(|idx| self.filtered_rows.get(idx))
    }

    pub fn toggle_speed_unit(&mut self) -> SpeedUnit {
        self.speed_unit = self.speed_unit.toggled();
        self.grid.set_speed_unit(self.speed_unit);
        self.sidebar.update_storage_totals(
            self.sidebar.storage_card().used_bytes,
            self.sidebar.storage_card().total_bytes,
            self.sidebar.storage_card().free_bytes,
        );
        self.speed_unit
    }

    pub fn handle_clipboard_text(&mut self, raw: &str, cfg: &AppConfig) -> bool {
        if !cfg.monitor_clipboard {
            return false;
        }
        let candidate = raw.trim();
        let is_magnet = candidate
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("magnet:?"));
        let max_len = if is_magnet { 16_384 } else { 4_096 };
        if candidate.is_empty()
            || candidate == self.last_clipboard_text
            || candidate.len() > max_len
            || candidate.chars().any(char::is_control)
        {
            return false;
        }
        self.last_clipboard_text = candidate.to_string();

        if is_magnet {
            if !candidate.to_ascii_lowercase().contains("xt=urn:btih:")
                || validate_external_uri(candidate, true).is_err()
            {
                return false;
            }
            if !cfg.show_start_download_dialog {
                self.pending_commands
                    .push(EngineCommand::add_download(AddDownloadRequest {
                        url: candidate.to_string(),
                        kind: Some("torrent".to_string()),
                        start_immediately: true,
                        ..Default::default()
                    }));
                self.status_message = "Auto-queued magnet link from clipboard".to_string();
            } else if self.standalone_progress_popups {
                self.pending_standalone_torrent.push(candidate.to_string());
                self.status_message = "Captured magnet link from clipboard".to_string();
            } else {
                self.router.open_torrent_source(candidate);
                self.status_message = "Captured magnet link from clipboard".to_string();
            }
            return true;
        }

        let Ok(parsed) = validate_external_uri(candidate, false) else {
            return false;
        };
        let scheme = parsed.scheme();
        if !matches!(scheme, "http" | "https" | "ftp" | "ftps") {
            return false;
        }
        if let Some(host) = parsed.host_str()
            && (host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1")
            && parsed.port() == Some(cfg.local_bridge_port as u16)
        {
            return false;
        }
        if is_clipboard_url_excluded(candidate, parsed.host_str().unwrap_or(""), cfg) {
            return false;
        }

        if !clipboard_matches_extension_filter(parsed.path(), &cfg.auto_capture_extensions) {
            return false;
        }

        if !cfg.show_start_download_dialog {
            self.pending_commands
                .push(EngineCommand::add_download(AddDownloadRequest {
                    url: candidate.to_string(),
                    start_immediately: true,
                    ..Default::default()
                }));
            self.status_message = "Auto-started download from clipboard".to_string();
        } else if self.standalone_progress_popups {
            self.pending_standalone_file_info.push(AddDownloadRequest {
                url: candidate.to_string(),
                start_immediately: true,
                ..Default::default()
            });
            self.status_message = "Captured URL from clipboard".to_string();
        } else {
            self.router
                .open_add_url_prefilled(cfg, candidate, &self.downloads_root);
            self.status_message = "Captured URL from clipboard".to_string();
        }
        true
    }

    pub fn handle_dropped_targets(&mut self, targets: Vec<DroppedTarget>, cfg: &AppConfig) {
        if targets.is_empty() {
            return;
        }
        let mut torrent_sources: Vec<String> = Vec::new();
        let mut batch_entries: Vec<BatchLinkEntry> = Vec::new();
        let mut list_paths: Vec<PathBuf> = Vec::new();

        for t in targets {
            match t {
                DroppedTarget::Url(u) => {
                    let trimmed = u.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if trimmed
                        .get(..8)
                        .is_some_and(|p| p.eq_ignore_ascii_case("magnet:?"))
                    {
                        torrent_sources.push(trimmed.to_string());
                    } else {
                        batch_entries.push(BatchLinkEntry {
                            url: trimmed.to_string(),
                            ..Default::default()
                        });
                    }
                }
                DroppedTarget::FilePath(p) => {
                    let ext = p
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if ext == "torrent" {
                        torrent_sources.push(p.to_string_lossy().into_owned());
                    } else if ext == "ef2" || ext == "txt" {
                        list_paths.push(p);
                    }
                }
            }
        }

        let mut list_read_errors = 0usize;
        for lp in list_paths {
            match std::fs::metadata(&lp) {
                Ok(meta) if meta.len() <= MAX_EF2_BYTES as u64 => match std::fs::read(&lp) {
                    Ok(bytes) => match parse_ef2(&bytes) {
                        Ok(entries) => {
                            for entry in entries {
                                if entry
                                    .url
                                    .get(..8)
                                    .is_some_and(|p| p.eq_ignore_ascii_case("magnet:?"))
                                {
                                    torrent_sources.push(entry.url);
                                } else {
                                    batch_entries.push(BatchLinkEntry {
                                        url: entry.url,
                                        referer: entry.referer,
                                        ..Default::default()
                                    });
                                }
                            }
                        }
                        Err(_) => {
                            list_read_errors += 1;
                        }
                    },
                    Err(_) => {
                        list_read_errors += 1;
                    }
                },
                _ => {
                    list_read_errors += 1;
                }
            }
        }

        if !torrent_sources.is_empty() {
            let count = torrent_sources.len();
            if self.standalone_progress_popups && cfg.show_start_download_dialog {
                self.pending_standalone_torrent.extend(torrent_sources);
            } else if !cfg.show_start_download_dialog {
                for src in torrent_sources {
                    self.pending_commands
                        .push(EngineCommand::add_download(AddDownloadRequest {
                            url: src,
                            kind: Some("torrent".to_string()),
                            start_immediately: true,
                            ..Default::default()
                        }));
                }
            } else {
                let mut iter = torrent_sources.into_iter();
                if let Some(first) = iter.next() {
                    self.router.open_torrent_source(&first);
                }
                for extra in iter {
                    self.pending_commands
                        .push(EngineCommand::add_download(AddDownloadRequest {
                            url: extra,
                            kind: Some("torrent".to_string()),
                            start_immediately: true,
                            ..Default::default()
                        }));
                }
            }
            self.status_message = if count == 1 {
                "Opened dropped torrent / magnet".to_string()
            } else {
                format!("Opened / queued {count} dropped torrent(s)")
            };
        }

        if batch_entries.len() == 1 {
            let entry = batch_entries.remove(0);
            if !cfg.show_start_download_dialog {
                self.pending_commands
                    .push(EngineCommand::add_download(AddDownloadRequest {
                        url: entry.url,
                        referer: (!entry.referer.is_empty()).then_some(entry.referer),
                        start_immediately: true,
                        ..Default::default()
                    }));
                self.status_message = "Queued dropped URL".to_string();
            } else if self.standalone_progress_popups {
                self.pending_standalone_file_info.push(AddDownloadRequest {
                    url: entry.url,
                    referer: (!entry.referer.is_empty()).then_some(entry.referer),
                    start_immediately: true,
                    ..Default::default()
                });
                self.status_message = "Prepared Add Download from dropped URL".to_string();
            } else {
                self.router
                    .open_add_url_prefilled(cfg, &entry.url, &self.downloads_root);
                self.status_message = "Prepared Add Download from dropped URL".to_string();
            }
        } else if batch_entries.len() > 1 {
            let count = batch_entries.len();
            self.pending_commands
                .push(EngineCommand::add_batch(BatchCaptureRequest {
                    links: batch_entries,
                    start_immediately: true,
                    ..Default::default()
                }));
            self.status_message = format!("Queued {count} dropped URL(s)");
        } else if list_read_errors > 0 && self.status_message == "Ready" {
            self.status_message = "Could not import dropped .ef2 / .txt file".to_string();
        }
    }

    pub fn handle_ribbon_hit(&mut self, hit: RibbonHit, cfg: &AppConfig) {
        self.handle_ribbon_hit_with_modifiers(hit, GridKeyModifiers::default(), cfg);
    }

    pub fn handle_ribbon_hit_with_modifiers(
        &mut self,
        hit: RibbonHit,
        modifiers: GridKeyModifiers,
        cfg: &AppConfig,
    ) {
        self.floating_popup = None;
        match hit {
            RibbonHit::SplitDropdown(action) if action.has_split_dropdown() => {
                self.ribbon.toggle_dropdown(action);
            }
            RibbonHit::DropdownItem(idx) => {
                if let Some(dd_action) = self.ribbon.dropdown_action(idx) {
                    match dd_action {
                        RibbonDropdownAction::StartQueue(queue_name) => {
                            self.pending_commands
                                .push(EngineCommand::StartQueue { queue_name });
                        }
                        RibbonDropdownAction::StopQueue(queue_name) => {
                            self.pending_commands
                                .push(EngineCommand::StopQueue { queue_name });
                        }
                        RibbonDropdownAction::StopAllQueues => {
                            self.pending_commands.push(EngineCommand::StopQueue {
                                queue_name: "all".to_string(),
                            });
                        }
                        RibbonDropdownAction::OpenScheduler => {
                            self.router.open_scheduler(cfg, &self.cached_all_items);
                        }
                    }
                }
                self.ribbon.close_dropdown();
            }
            RibbonHit::Primary(action) | RibbonHit::SplitDropdown(action) => {
                self.ribbon.close_dropdown();
                if self.ribbon.is_enabled(action) {
                    self.dispatch_ribbon_action_with_modifiers(action, modifiers, cfg);
                }
            }
        }
    }

    pub fn dispatch_ribbon_action(&mut self, action: RibbonActionId, cfg: &AppConfig) {
        self.dispatch_ribbon_action_with_modifiers(action, GridKeyModifiers::default(), cfg);
    }

    pub fn dispatch_ribbon_action_with_modifiers(
        &mut self,
        action: RibbonActionId,
        modifiers: GridKeyModifiers,
        cfg: &AppConfig,
    ) {
        match action {
            RibbonActionId::AddUrl => {
                self.router.open(DialogId::AddDownload, cfg, None);
            }
            RibbonActionId::Resume => {
                let selected = self.selected_rows();
                if selected.is_empty() {
                    self.pending_commands.push(EngineCommand::Resume {
                        target: "all".to_string(),
                    });
                } else {
                    for row in selected {
                        if row.status != DownloadStatus::Completed {
                            self.pending_commands
                                .push(EngineCommand::Resume { target: row.id });
                        }
                    }
                }
            }
            RibbonActionId::Stop => {
                let selected = self.selected_rows();
                if selected.is_empty() {
                    self.pending_commands.push(EngineCommand::Pause {
                        target: "all".to_string(),
                    });
                } else {
                    for row in selected {
                        if is_row_active(&row) {
                            self.pending_commands
                                .push(EngineCommand::Pause { target: row.id });
                        }
                    }
                }
            }
            RibbonActionId::StopAll => {
                self.pending_commands.push(EngineCommand::Pause {
                    target: "all".to_string(),
                });
                self.pending_commands.push(EngineCommand::StopQueue {
                    queue_name: "all".to_string(),
                });
            }
            RibbonActionId::Delete => {
                let selected = self.selected_rows();
                if !selected.is_empty() {
                    self.router
                        .open_delete_confirm_with_mode(selected, modifiers.shift);
                }
            }
            RibbonActionId::DeleteCompleted => {
                self.delete_all_completed();
            }
            RibbonActionId::Options => {
                self.open_options_dialog(None, cfg);
            }
            RibbonActionId::Scheduler => {
                self.router.open_scheduler(cfg, &self.cached_all_items);
            }
            RibbonActionId::StartQueue => {
                let q_name = self
                    .ribbon
                    .queue_items()
                    .iter()
                    .find(|q| q.queue_name.eq_ignore_ascii_case("Main Download Queue"))
                    .map(|q| q.queue_name.clone())
                    .unwrap_or_else(|| "Main Download Queue".to_string());
                self.pending_commands
                    .push(EngineCommand::StartQueue { queue_name: q_name });
            }
            RibbonActionId::StopQueue => {
                self.pending_commands.push(EngineCommand::StopQueue {
                    queue_name: "all".to_string(),
                });
            }
            RibbonActionId::TellAFriend => {
                self.router.open(DialogId::TellAFriend, cfg, None);
            }
        }
    }

    fn open_options_dialog(&mut self, initial_tab: Option<usize>, cfg: &AppConfig) {
        if self.standalone_progress_popups {
            self.pending_standalone_options = Some(initial_tab);
        } else {
            self.router.open(DialogId::Options, cfg, None);
            if let Some(tab_idx) = initial_tab
                && let Some(ActiveDialog::Options(dlg)) = self.router.active_dialog_mut()
            {
                let target_tab = OptionsTab::from_index(tab_idx);
                dlg.select_tab(target_tab);
                if target_tab == OptionsTab::UpdatesP2p && dlg.should_auto_fetch_releases() {
                    dlg.mark_catalog_fetch_started();
                    self.pending_commands
                        .push(EngineCommand::FetchReleaseCatalog {
                            include_prereleases: Some(dlg.draft.update_include_prereleases),
                        });
                }
            }
        }
    }

    fn delete_all_completed(&mut self) {
        let mut removed_ids = Vec::new();
        for row in &self.cached_all_items {
            if row.status == DownloadStatus::Completed {
                removed_ids.push(row.id.clone());
            }
        }
        if removed_ids.is_empty() {
            for row in &self.filtered_rows {
                if row.status == DownloadStatus::Completed {
                    removed_ids.push(row.id.clone());
                }
            }
        }
        let count = removed_ids.len();
        for id in removed_ids {
            self.pending_commands.push(EngineCommand::Remove {
                id,
                delete_file: false,
            });
        }
        self.status_message = if count > 0 {
            format!("Cleared {count} completed item(s)")
        } else {
            "No completed items to clear".to_string()
        };
    }

    pub fn layout(&mut self, bounds: RectF, scale: f32) -> MhsResult<()> {
        let scale_key = (scale * 1000.0).round() as u32;
        let ribbon_h = self.ribbon.preferred_height_dip();
        let layout_key = (bounds, scale_key, self.sidebar_visible, ribbon_h);
        if self.last_layout_bounds == Some(layout_key) && self.layout_nodes.is_some() {
            self.recompute_header_controls();
            return Ok(());
        }

        if self.layout_nodes.is_none() {
            let menubar = self.layout_engine.new_leaf(Style {
                size: taffy::Size {
                    width: Dimension::Percent(1.0),
                    height: Dimension::Length(MENU_BAR_HEIGHT_DIP),
                },
                flex_shrink: 0.0,
                ..Default::default()
            })?;
            let ribbon = self.layout_engine.new_leaf(Style {
                size: taffy::Size {
                    width: Dimension::Percent(1.0),
                    height: Dimension::Length(ribbon_h),
                },
                flex_shrink: 0.0,
                ..Default::default()
            })?;
            let sidebar = self.layout_engine.new_leaf(Style {
                size: taffy::Size {
                    width: Dimension::Length(if self.sidebar_visible {
                        SIDEBAR_WIDTH_DIP
                    } else {
                        0.0
                    }),
                    height: Dimension::Percent(1.0),
                },
                flex_shrink: 0.0,
                ..Default::default()
            })?;
            let workspace_header = self.layout_engine.new_leaf(Style {
                size: taffy::Size {
                    width: Dimension::Percent(1.0),
                    height: Dimension::Length(WORKSPACE_HEADER_HEIGHT_DIP),
                },
                flex_shrink: 0.0,
                ..Default::default()
            })?;
            let grid = self.layout_engine.new_leaf(Style {
                flex_grow: 1.0,
                ..Default::default()
            })?;
            let footer = self.layout_engine.new_leaf(Style {
                size: taffy::Size {
                    width: Dimension::Percent(1.0),
                    height: Dimension::Length(FOOTER_HEIGHT_DIP),
                },
                flex_shrink: 0.0,
                ..Default::default()
            })?;
            let right_workspace = self.layout_engine.new_with_children(
                Style {
                    flex_direction: FlexDirection::Column,
                    flex_grow: 1.0,
                    ..Default::default()
                },
                &[workspace_header, grid, footer],
            )?;
            let body = self.layout_engine.new_with_children(
                Style {
                    flex_direction: FlexDirection::Row,
                    flex_grow: 1.0,
                    ..Default::default()
                },
                &[sidebar, right_workspace],
            )?;
            let root = self.layout_engine.new_with_children(
                Style {
                    flex_direction: FlexDirection::Column,
                    padding: taffy::Rect {
                        top: taffy::LengthPercentage::Length(DEFAULT_CAPTION_HEIGHT_DIP),
                        left: taffy::LengthPercentage::Length(0.0),
                        right: taffy::LengthPercentage::Length(0.0),
                        bottom: taffy::LengthPercentage::Length(0.0),
                    },
                    size: taffy::Size {
                        width: Dimension::Length(bounds.width.max(320.0)),
                        height: Dimension::Length(bounds.height.max(240.0)),
                    },
                    ..Default::default()
                },
                &[menubar, ribbon, body],
            )?;
            self.layout_nodes = Some(MainLayoutNodes {
                root,
                menubar,
                ribbon,
                body,
                sidebar,
                right_workspace,
                workspace_header,
                grid,
                footer,
            });
        }

        let nodes = self.layout_nodes.expect("layout nodes initialized");
        let _ = self.layout_engine.set_style(
            nodes.ribbon,
            Style {
                size: taffy::Size {
                    width: Dimension::Percent(1.0),
                    height: Dimension::Length(ribbon_h),
                },
                flex_shrink: 0.0,
                ..Default::default()
            },
        );
        let _ = self.layout_engine.set_style(
            nodes.body,
            Style {
                flex_direction: if self.rtl {
                    FlexDirection::RowReverse
                } else {
                    FlexDirection::Row
                },
                flex_grow: 1.0,
                ..Default::default()
            },
        );
        let _ = self.layout_engine.set_style(
            nodes.sidebar,
            Style {
                size: taffy::Size {
                    width: Dimension::Length(if self.sidebar_visible {
                        SIDEBAR_WIDTH_DIP
                    } else {
                        0.0
                    }),
                    height: Dimension::Percent(1.0),
                },
                flex_shrink: 0.0,
                ..Default::default()
            },
        );
        let _ = self.layout_engine.set_style(
            nodes.root,
            Style {
                flex_direction: FlexDirection::Column,
                padding: taffy::Rect {
                    top: taffy::LengthPercentage::Length(DEFAULT_CAPTION_HEIGHT_DIP),
                    left: taffy::LengthPercentage::Length(0.0),
                    right: taffy::LengthPercentage::Length(0.0),
                    bottom: taffy::LengthPercentage::Length(0.0),
                },
                size: taffy::Size {
                    width: Dimension::Length(bounds.width.max(320.0)),
                    height: Dimension::Length(bounds.height.max(240.0)),
                },
                ..Default::default()
            },
        );

        self.layout_engine.compute_layout(
            nodes.root,
            bounds.width.max(320.0),
            bounds.height.max(240.0),
        )?;

        let root_rect = self
            .layout_engine
            .node_rect_at(nodes.root, bounds.x, bounds.y, scale)?;
        self.rects.menubar =
            self.layout_engine
                .node_rect_at(nodes.menubar, root_rect.x, root_rect.y, scale)?;
        self.rects.ribbon =
            self.layout_engine
                .node_rect_at(nodes.ribbon, root_rect.x, root_rect.y, scale)?;
        let body_rect =
            self.layout_engine
                .node_rect_at(nodes.body, root_rect.x, root_rect.y, scale)?;
        self.rects.sidebar =
            self.layout_engine
                .node_rect_at(nodes.sidebar, body_rect.x, body_rect.y, scale)?;
        let rw_rect = self.layout_engine.node_rect_at(
            nodes.right_workspace,
            body_rect.x,
            body_rect.y,
            scale,
        )?;
        self.rects.workspace_header =
            self.layout_engine
                .node_rect_at(nodes.workspace_header, rw_rect.x, rw_rect.y, scale)?;
        self.rects.grid = self
            .layout_engine
            .node_rect_at(nodes.grid, rw_rect.x, rw_rect.y, scale)?;
        self.rects.footer =
            self.layout_engine
                .node_rect_at(nodes.footer, rw_rect.x, rw_rect.y, scale)?;

        // MenuStrip top-level item rects (LTR or RTL, localized widths)
        let mb = self.rects.menubar;
        let item_y = mb.y + 2.0;
        let item_h = (mb.height - 4.0).max(16.0);
        if self.rtl {
            let mut mx = mb.right() - 6.0;
            for (i, id) in MenuBarId::ALL.into_iter().enumerate() {
                let lbl = id.localized_plain_label(&self.language_code);
                let item_w = measure_approx_segoe_ui_dip(&lbl, 12.0, false) + 16.0;
                mx -= item_w;
                self.rects.menubar_items[i] = RectF::new(mx, item_y, item_w, item_h);
                mx -= 2.0;
            }
        } else {
            let mut mx = mb.x + 6.0;
            for (i, id) in MenuBarId::ALL.into_iter().enumerate() {
                let lbl = id.localized_plain_label(&self.language_code);
                let item_w = measure_approx_segoe_ui_dip(&lbl, 12.0, false) + 16.0;
                self.rects.menubar_items[i] = RectF::new(mx, item_y, item_w, item_h);
                mx += item_w + 2.0;
            }
        }

        self.grid.fit_columns_to_width(self.rects.grid.width);
        self.recompute_header_controls();
        self.last_layout_bounds = Some(layout_key);
        Ok(())
    }

    fn recompute_header_controls(&mut self) {
        let hb = self.rects.workspace_header;
        if hb.width < 100.0 || hb.height < 16.0 {
            self.rects.header_pills.clear();
            self.rects.search_box = RectF::default();
            self.rects.search_clear_btn = RectF::default();
            return;
        }

        let search_w = (hb.width - 280.0).clamp(120.0, 206.0);
        let search_x = (hb.right() - search_w - 12.0)
            .max(hb.x + 280.0)
            .min(hb.right() - search_w.min(hb.width));
        let search_y = hb.y + (hb.height - 28.0) * 0.5;
        self.rects.search_box = RectF::new(search_x, search_y, search_w, 28.0);
        self.rects.search_clear_btn = RectF::new(
            (self.rects.search_box.right() - 23.0).max(self.rects.search_box.x + 2.0),
            self.rects.search_box.y + 4.0,
            20.0,
            20.0,
        );

        let title = self.sidebar.active_filter().label();
        let count = self.filtered_rows.len();
        let badge_text = if count == 1 {
            "1 item".to_string()
        } else {
            format!("{count} items")
        };
        let title_w = measure_approx_segoe_ui_dip(title, 14.0, true) + 4.0;
        let badge_w = measure_approx_segoe_ui_dip(&badge_text, 10.7, true) + 14.0;
        let mut cur_x = hb.x + 14.0 + title_w + 8.0 + badge_w + 14.0;
        let pill_y = hb.y + (hb.height - 28.0) * 0.5;
        let limit_x = self.rects.search_box.x - 8.0;

        self.rects.header_pills.clear();
        let pills = [
            WorkspacePillId::Torrent,
            WorkspacePillId::MediaYt,
            WorkspacePillId::Rss,
            WorkspacePillId::Folder,
            WorkspacePillId::RemoteQr,
            WorkspacePillId::Update,
            WorkspacePillId::OverflowMenu,
        ];
        for pill in pills {
            if pill == WorkspacePillId::Update && !self.update_available {
                continue;
            }
            let pw = if pill == WorkspacePillId::Update {
                let ver = self.latest_version.as_deref().unwrap_or("");
                if ver.is_empty() {
                    pill.width_dip()
                } else {
                    (measure_approx_segoe_ui_dip(&format!("Update v{ver}"), 11.5, true) + 20.0)
                        .clamp(82.0, 124.0)
                }
            } else {
                pill.width_dip()
            };
            let fits = cur_x + pw <= limit_x;
            if fits || pill == WorkspacePillId::OverflowMenu {
                let px = if fits {
                    cur_x
                } else {
                    (limit_x - pw).max(hb.x + 8.0)
                };
                self.rects
                    .header_pills
                    .push((pill, RectF::new(px, pill_y, pw, 28.0)));
                cur_x = px + pw + 6.0;
            }
        }
    }

    pub fn build_draw_list(
        &mut self,
        client_bounds: RectF,
        snapshot: &UiSnapshot,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) -> MhsResult<()> {
        let scale = palette.scale_factor();
        self.layout(client_bounds, scale)?;
        self.recompute_header_controls();

        // 1. Main shell background
        draw_list.fill_rect(client_bounds, ColorToken::BackgroundMain);

        // 2. Left Sidebar (224 DIP, full height below ribbon)
        if self.sidebar_visible && self.rects.sidebar.width >= 16.0 {
            self.sidebar
                .build_draw_list(self.rects.sidebar, palette, draw_list)?;
        }

        // 3. Workspace Header Bar (42 DIP)
        self.build_workspace_header_draw_list(palette, draw_list);

        // 4. O(visible) VirtualGrid
        self.grid
            .build_draw_list(&self.filtered_rows, self.rects.grid, palette, draw_list);

        // 5. Bottom 4-pill Status Footer Bar (38 DIP)
        self.build_footer_draw_list(snapshot, draw_list);

        // 6. Top MenuStrip Bar (24 DIP)
        self.build_menubar_draw_list(draw_list);

        // 7. Top Ribbon Bar (painted after body so Start Queue / Stop Queue dropdowns overlap grid)
        if self.ribbon.is_visible() {
            self.ribbon
                .build_draw_list(self.rects.ribbon, palette, draw_list)?;
            if !self.router.is_open()
                && self.floating_popup.is_none()
                && !self.ribbon.is_queues_dropdown_open()
                && let Some((anchor_rect, tip_text)) = self.ribbon.hovered_tooltip()
            {
                let localized_tip = translate_ui(&self.language_code, tip_text);
                draw_hover_tooltip(draw_list, anchor_rect, client_bounds, &localized_tip);
            }
        }

        // 8. Floating Menu / Overflow / Row Context Menu Overlay (if open)
        if self.floating_popup.is_some() {
            self.layout_floating_popup(client_bounds);
            if let Some(ref popup) = self.floating_popup {
                draw_floating_popup(popup, draw_list);
            }
        }

        // 9. Modal dialog scrim + active modal dialog
        if self.router.is_open() {
            draw_list.fill_rect(
                RectF::from_ltrb(
                    client_bounds.x,
                    DEFAULT_CAPTION_HEIGHT_DIP,
                    client_bounds.right(),
                    client_bounds.bottom(),
                ),
                ThemeColor::with_alpha(ColorToken::BackgroundMain, 0.72),
            );
            let (raw_w, raw_h) = self.router.preferred_size().unwrap_or((820.0, 580.0));
            let pref_w = raw_w.max(120.0);
            let pref_h = raw_h.max(100.0);
            let avail_w = (client_bounds.width - 32.0).max(0.0);
            let avail_h = (client_bounds.height - DEFAULT_CAPTION_HEIGHT_DIP - 24.0).max(0.0);
            let min_w = 360.0_f32.min(client_bounds.width).min(pref_w);
            let min_h = 280.0_f32.min(client_bounds.height).min(pref_h);
            let modal_w = avail_w.clamp(min_w, pref_w.max(min_w));
            let modal_h = avail_h.clamp(min_h, pref_h.max(min_h));
            let modal_rect = RectF::new(
                client_bounds.x + (client_bounds.width - modal_w) * 0.5,
                DEFAULT_CAPTION_HEIGHT_DIP
                    + ((client_bounds.height - DEFAULT_CAPTION_HEIGHT_DIP - modal_h) * 0.5)
                        .max(8.0),
                modal_w,
                modal_h,
            );
            self.router
                .build_draw_list(modal_rect, palette, draw_list)?;
        }

        Ok(())
    }

    fn build_menubar_draw_list(&self, draw_list: &mut DrawList) {
        let mb = self.rects.menubar;
        if mb.height < 4.0 {
            return;
        }
        draw_list.fill_rect(mb, ColorToken::MenuBarBackground);
        draw_list.draw_line(
            PointF::new(mb.x, mb.bottom() - 0.5),
            PointF::new(mb.right(), mb.bottom() - 0.5),
            1.0,
            ColorToken::MenuBarBorder,
        );

        let active_menu_id = match self.floating_popup.as_ref().map(|p| p.origin) {
            Some(PopupOrigin::MenuBar(id)) => Some(id),
            _ => None,
        };

        let style = TextDrawStyle::default()
            .with_size(12.0)
            .with_weight(400)
            .with_alignment(TextAlignment::Center);

        for (i, id) in MenuBarId::ALL.into_iter().enumerate() {
            let rect = self.rects.menubar_items[i];
            if rect.right() > mb.right() {
                break;
            }
            let open = active_menu_id == Some(id);
            let hovered = self.hovered_target == Some(MainWindowHoverTarget::MenuBar(id));
            if open || hovered {
                draw_list.fill_rounded_rect(rect, 4.0, ColorToken::DropdownItemHover);
                draw_list.stroke_rounded_rect(rect, 4.0, 1.0, ColorToken::DropdownItemHoverBorder);
            }
            let mnemonic = id.localized_mnemonic_label(&self.language_code);
            draw_list.draw_text_mnemonic(rect, &mnemonic, style, ColorToken::MenuBarText);
        }
    }

    fn build_workspace_header_draw_list(
        &self,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) {
        let hb = self.rects.workspace_header;
        if hb.height < 12.0 || hb.width < 60.0 {
            return;
        }
        draw_list.push_clip(hb);
        draw_list.fill_rect(hb, ColorToken::BackgroundMain);
        draw_list.draw_line(
            PointF::new(hb.x, hb.bottom() - 0.5),
            PointF::new(hb.right(), hb.bottom() - 0.5),
            1.0,
            ColorToken::SidebarDivider,
        );

        let title = translate_ui(&self.language_code, self.sidebar.active_filter().label());
        let title_w = measure_approx_segoe_ui_dip(&title, 14.0, true) + 4.0;
        let title_rect = RectF::new(hb.x + 14.0, hb.y, title_w, hb.height - 1.0);
        draw_list.draw_text(
            title_rect,
            &title,
            TextDrawStyle::default()
                .with_size(14.0)
                .with_weight(700)
                .with_alignment(TextAlignment::Leading),
            ColorToken::HeaderPillText,
        );

        let count = self.filtered_rows.len();
        let badge_text = if count == 1 {
            "1 item".to_string()
        } else {
            format!("{count} items")
        };
        let badge_w = measure_approx_segoe_ui_dip(&badge_text, 10.7, true) + 14.0;
        let badge_rect = RectF::new(
            title_rect.right() + 8.0,
            hb.y + (hb.height - 22.0) * 0.5,
            badge_w,
            22.0,
        );
        draw_list.fill_rounded_rect(badge_rect, 6.0, ColorToken::HeaderBadgeFill);
        draw_list.stroke_rounded_rect(badge_rect, 6.0, 1.0, ColorToken::HeaderBadgeBorder);
        draw_list.draw_text(
            badge_rect,
            &badge_text,
            TextDrawStyle::default()
                .with_size(10.7)
                .with_weight(600)
                .with_alignment(TextAlignment::Center),
            ColorToken::HeaderBadgeText,
        );

        // Quick action pills
        for &(pill, rect) in &self.rects.header_pills {
            let hovered = self.hovered_target == Some(MainWindowHoverTarget::HeaderPill(pill));
            let pressed = self.pressed_target == Some(MainWindowPressTarget::HeaderPill(pill));
            let overflow_open = pill == WorkspacePillId::OverflowMenu
                && self
                    .floating_popup
                    .as_ref()
                    .is_some_and(|p| p.origin == PopupOrigin::OverflowButton);

            let (fill, border, fg) = if pill == WorkspacePillId::Update {
                (
                    if pressed {
                        ColorToken::HeaderPrimaryPillPressed
                    } else if hovered {
                        ColorToken::HeaderPrimaryPillHover
                    } else {
                        ColorToken::HeaderPrimaryPillFill
                    },
                    ColorToken::HeaderPrimaryPillBorder,
                    ColorToken::CloseTextHot,
                )
            } else {
                (
                    if pressed {
                        ColorToken::HeaderPillPressed
                    } else if hovered || overflow_open {
                        ColorToken::HeaderPillHover
                    } else {
                        ColorToken::HeaderPillFill
                    },
                    if hovered || overflow_open {
                        ColorToken::HeaderPillHoverBorder
                    } else {
                        ColorToken::HeaderPillBorder
                    },
                    ColorToken::HeaderPillText,
                )
            };

            draw_list.fill_rounded_rect(rect, 6.0, fill);
            draw_list.stroke_rounded_rect(rect, 6.0, 1.0, border);
            let label = if pill == WorkspacePillId::Update {
                let ver = self.latest_version.as_deref().unwrap_or("");
                if ver.is_empty() {
                    pill.base_label().to_string()
                } else {
                    format!("Update v{ver}")
                }
            } else {
                pill.base_label().to_string()
            };
            draw_list.draw_text(
                rect,
                &label,
                TextDrawStyle::default()
                    .with_size(if pill == WorkspacePillId::OverflowMenu {
                        12.5
                    } else {
                        11.5
                    })
                    .with_weight(600)
                    .with_alignment(TextAlignment::Center),
                fg,
            );
        }

        // Right-aligned Search box + inline clear button ("×") when non-empty
        if self.rects.search_box.width >= 40.0 {
            self.search_input
                .build_draw_list(self.rects.search_box, palette, draw_list);
            if !self.search_input.text().is_empty() {
                let clr = self.rects.search_clear_btn;
                let clr_bg = if self.hovered_target == Some(MainWindowHoverTarget::SearchClear) {
                    ColorToken::HeaderPillHover
                } else {
                    ColorToken::BackgroundCard
                };
                draw_list.fill_rounded_rect(clr, 4.0, clr_bg);
                draw_list.draw_text(
                    clr,
                    "\u{00D7}",
                    TextDrawStyle::default()
                        .with_size(12.5)
                        .with_weight(600)
                        .with_alignment(TextAlignment::Center),
                    if self.hovered_target == Some(MainWindowHoverTarget::SearchClear) {
                        ColorToken::TextPrimary
                    } else {
                        ColorToken::TextSecondary
                    },
                );
            }
        }

        draw_list.pop_clip();
    }

    fn build_footer_draw_list(&mut self, snapshot: &UiSnapshot, draw_list: &mut DrawList) {
        let fb = self.rects.footer;
        if fb.height < 12.0 || fb.width < 60.0 {
            self.rects.footer_speed_pill = RectF::default();
            return;
        }
        draw_list.push_clip(fb);
        draw_list.fill_rect(fb, ColorToken::FooterBackground);
        draw_list.draw_line(
            PointF::new(fb.x, fb.y + 0.5),
            PointF::new(fb.right(), fb.y + 0.5),
            1.0,
            ColorToken::FooterTopBorder,
        );

        let (sum_total, sum_down) = if !snapshot.items.is_empty() {
            let mut tot = 0i64;
            let mut down = 0i64;
            for row in &snapshot.items {
                let rt = if row.total_bytes > 0 {
                    row.total_bytes
                } else {
                    row.downloaded_bytes.max(0)
                };
                let rd = if row.status == DownloadStatus::Completed {
                    rt
                } else {
                    row.downloaded_bytes.max(0)
                };
                tot = tot.saturating_add(rt);
                down = down.saturating_add(rd);
            }
            (tot, down)
        } else {
            (self.total_known_bytes, self.total_downloaded_bytes)
        };

        let total_lbl = translate_ui(&self.language_code, "Total:");
        let down_lbl = translate_ui(&self.language_code, "Downloaded:");
        let speed_lbl = translate_ui(&self.language_code, "Speed:");
        let sockets_lbl = translate_ui(&self.language_code, "Active Sockets:");
        let total_txt = format!("{total_lbl} {}", format_bytes(sum_total));
        let down_txt = format!("{down_lbl} {}", format_bytes(sum_down));

        let unit_str = self.speed_unit.as_mhs_unit_str();
        let mut speed_txt = if snapshot.global_speed_bps > 5.0 {
            format!(
                "{speed_lbl} {}",
                format_speed_with_suffix(snapshot.global_speed_bps, unit_str, true)
            )
        } else {
            match self.speed_unit {
                SpeedUnit::MegaBytesPerSec => format!("{speed_lbl} 0 KB/s"),
                SpeedUnit::MegaBitsPerSec => format!("{speed_lbl} 0 Kbps"),
            }
        };
        if snapshot.speed_limit_enabled && snapshot.speed_limit_kbps > 0 {
            let cap = if self.speed_unit == SpeedUnit::MegaBitsPerSec {
                let kbps_bits = f64::from(snapshot.speed_limit_kbps) * 8.0;
                if kbps_bits >= 1000.0 {
                    format!("{:.1} Mbps", kbps_bits / 1000.0)
                } else {
                    format!("{:.0} Kbps", kbps_bits)
                }
            } else {
                format!("{} KB/s", snapshot.speed_limit_kbps)
            };
            speed_txt.push_str(" (Lim: ");
            speed_txt.push_str(&cap);
            speed_txt.push(')');
        }
        let sockets_txt = format!("{sockets_lbl} {}", snapshot.active_socket_count);

        let pill_h = 22.0;
        let pill_y = fb.y + (fb.height - pill_h) * 0.5 + 0.5;
        let pill_font = TextDrawStyle::default()
            .with_size(10.8)
            .with_weight(600)
            .with_alignment(TextAlignment::Center);

        let mut left_x = fb.x + 12.0;
        let total_w = (measure_approx_segoe_ui_dip(&total_txt, 10.8, true) + 20.0).max(88.0);
        let total_rect = RectF::new(left_x, pill_y, total_w, pill_h);
        draw_footer_pill(
            draw_list,
            total_rect,
            &total_txt,
            pill_font,
            ColorToken::FooterPillNeutralFill,
            ColorToken::FooterPillNeutralBorder,
            ColorToken::FooterPillNeutralText,
        );
        left_x = total_rect.right() + 8.0;

        let down_w = (measure_approx_segoe_ui_dip(&down_txt, 10.8, true) + 20.0).max(108.0);
        let down_rect = RectF::new(left_x, pill_y, down_w, pill_h);
        draw_footer_pill(
            draw_list,
            down_rect,
            &down_txt,
            pill_font,
            ColorToken::FooterPillGreenFill,
            ColorToken::FooterPillGreenBorder,
            ColorToken::FooterPillGreenText,
        );

        let mut right_x = fb.right() - 12.0;
        let sock_w = (measure_approx_segoe_ui_dip(&sockets_txt, 10.8, true) + 20.0).max(104.0);
        let sock_rect = RectF::new(right_x - sock_w, pill_y, sock_w, pill_h);
        if sock_rect.x > down_rect.right() + 6.0 {
            draw_footer_pill(
                draw_list,
                sock_rect,
                &sockets_txt,
                pill_font,
                ColorToken::FooterPillNeutralFill,
                ColorToken::FooterPillNeutralBorder,
                ColorToken::FooterPillNeutralText,
            );
            right_x = sock_rect.x - 8.0;
        }

        let spd_w = (measure_approx_segoe_ui_dip(&speed_txt, 10.8, true) + 20.0).max(96.0);
        let spd_rect = RectF::new(right_x - spd_w, pill_y, spd_w, pill_h);
        let center_right = if spd_rect.x > down_rect.right() + 6.0 {
            draw_footer_pill(
                draw_list,
                spd_rect,
                &speed_txt,
                pill_font,
                ColorToken::FooterPillBlueFill,
                ColorToken::FooterPillBlueBorder,
                ColorToken::FooterPillBlueText,
            );
            self.rects.footer_speed_pill = spd_rect;
            spd_rect.x - 10.0
        } else {
            self.rects.footer_speed_pill = RectF::default();
            right_x - 10.0
        };

        let status_trimmed = self.status_message.trim();
        let center_left = down_rect.right() + 10.0;
        let center_w = center_right - center_left;
        if center_w >= 80.0
            && !status_trimmed.is_empty()
            && !status_trimmed.eq_ignore_ascii_case("Ready")
        {
            let lower = status_trimmed.to_ascii_lowercase();
            let is_warn_or_err = lower.contains("error")
                || lower.contains("failed")
                || lower.contains("could not")
                || lower.contains("no http")
                || lower.contains("no completed");
            let status_rect = RectF::new(center_left, pill_y, center_w, pill_h);
            draw_list.push_clip(status_rect);
            draw_list.draw_text(
                status_rect,
                status_trimmed,
                TextDrawStyle::default()
                    .with_size(11.0)
                    .with_weight(500)
                    .with_alignment(TextAlignment::Leading),
                if is_warn_or_err {
                    ColorToken::AccentAmber
                } else {
                    ColorToken::TextSecondary
                },
            );
            draw_list.pop_clip();
        }

        draw_list.pop_clip();
    }

    pub fn handle_mouse_move(&mut self, x: f32, y: f32) -> bool {
        self.last_mouse_pos = PointF::new(x, y);
        if self.router.is_open() {
            return self.router.handle_mouse_move(x, y);
        }

        if self.grid.is_dragging() {
            return self
                .grid
                .handle_pointer_move(x, y, self.rects.grid, self.filtered_rows.len());
        }

        if self
            .search_input
            .handle_pointer_move(self.rects.search_box, x, y)
        {
            return true;
        }

        if let Some((start_pt, _)) = self.grid_drag_start.as_ref()
            && (x - start_pt.x).hypot(y - start_pt.y) >= 6.0
            && let Some((_, paths)) = self.grid_drag_start.take()
            && !paths.is_empty()
        {
            self.pending_shell_action = Some(ShellActionRequest::StartDragOut(paths));
            return true;
        }

        // Hover over open floating popup / submenu first
        if let Some(ref mut popup) = self.floating_popup {
            // Switch top-level menu bar dropdown if user hovers another menu title while one is open
            if matches!(popup.origin, PopupOrigin::MenuBar(_)) {
                for (i, id) in MenuBarId::ALL.into_iter().enumerate() {
                    if self.rects.menubar_items[i].contains(x, y) {
                        self.hovered_target = Some(MainWindowHoverTarget::MenuBar(id));
                        if popup.origin != PopupOrigin::MenuBar(id) {
                            let cfg_clone = self.cached_cfg.clone();
                            self.open_menubar_popup(id, &cfg_clone);
                        }
                        return true;
                    }
                }
            }

            if let Some(sub_rect) = popup.sub_rect
                && sub_rect.contains(x, y)
            {
                popup.sub_hovered_idx = popup
                    .sub_item_rects
                    .iter()
                    .position(|r| r.is_some_and(|rect| rect.contains(x, y)));
                return true;
            }
            if popup.main_rect.contains(x, y) {
                let hit_idx = popup
                    .item_rects
                    .iter()
                    .position(|r| r.is_some_and(|rect| rect.contains(x, y)));
                popup.hovered_idx = hit_idx;
                if let Some(idx) = hit_idx {
                    if matches!(
                        popup.entries.get(idx),
                        Some(PopupEntry::Submenu { enabled: true, .. })
                    ) {
                        popup.open_sub_idx = Some(idx);
                        popup.sub_hovered_idx = None;
                    } else {
                        popup.open_sub_idx = None;
                        popup.sub_hovered_idx = None;
                        popup.sub_rect = None;
                    }
                }
                return true;
            }
        }

        let rib_hit = self.ribbon.hit_test(x, y);
        self.ribbon.set_hovered(rib_hit);
        let side_hit = if self.sidebar_visible {
            let h = self.sidebar.hit_test(x, y);
            self.sidebar.set_hovered(h);
            h
        } else {
            self.sidebar.set_hovered(None);
            None
        };

        let mut hover_target = None;
        for (i, id) in MenuBarId::ALL.into_iter().enumerate() {
            if self.rects.menubar_items[i].contains(x, y) {
                hover_target = Some(MainWindowHoverTarget::MenuBar(id));
                break;
            }
        }
        if hover_target.is_none() {
            if !self.search_input.text().is_empty() && self.rects.search_clear_btn.contains(x, y) {
                hover_target = Some(MainWindowHoverTarget::SearchClear);
            } else if let Some(&(pill, _)) = self
                .rects
                .header_pills
                .iter()
                .find(|(_, r)| r.contains(x, y))
            {
                hover_target = Some(MainWindowHoverTarget::HeaderPill(pill));
            } else if self.rects.footer_speed_pill.contains(x, y) {
                hover_target = Some(MainWindowHoverTarget::FooterSpeedPill);
            }
        }
        let target_changed = self.hovered_target != hover_target;
        self.hovered_target = hover_target;

        let grid_hit = self
            .grid
            .hit_test(x, y, self.rects.grid, self.filtered_rows.len());
        let hover_row = match grid_hit {
            Some(GridHitTarget::Row(r)) => Some(r),
            _ => None,
        };
        self.grid.set_hovered_row(hover_row);

        rib_hit.is_some()
            || side_hit.is_some()
            || target_changed
            || hover_target.is_some()
            || grid_hit.is_some()
    }

    pub fn handle_left_up(&mut self, x: f32, y: f32) -> bool {
        self.pressed_target = None;
        self.ribbon.set_pressed(None);
        self.grid_drag_start = None;
        let grid_ended = self.grid.handle_pointer_up();
        let search_ended = self.search_input.handle_pointer_up();
        if self.router.is_open() {
            return self.router.handle_left_up(x, y) || grid_ended || search_ended;
        }
        grid_ended || search_ended
    }

    pub fn handle_left_click(
        &mut self,
        x: f32,
        y: f32,
        modifiers: GridKeyModifiers,
        cfg: &AppConfig,
    ) -> bool {
        let mut clip = Win32Clipboard;
        self.handle_left_click_with_clipboard(x, y, modifiers, cfg, &mut clip)
    }

    pub fn handle_left_click_with_clipboard(
        &mut self,
        x: f32,
        y: f32,
        modifiers: GridKeyModifiers,
        cfg: &AppConfig,
        clipboard: &mut dyn ClipboardBackend,
    ) -> bool {
        self.cached_cfg = cfg.clone();

        if self.router.is_open() {
            let out = self.router.handle_left_click(x, y, cfg, clipboard);
            return self.apply_modal_outcome(out);
        }

        // 1. Handle clicks inside or outside currently open floating menu / context menu popup
        if self.floating_popup.is_some() {
            if let Some(action) = self.hit_test_floating_popup_click(x, y) {
                self.floating_popup = None;
                self.execute_menu_action(action, cfg, clipboard);
                return true;
            }
            let clicked_inside_menu_chrome = self.floating_popup.as_ref().is_some_and(|p| {
                p.main_rect.contains(x, y) || p.sub_rect.is_some_and(|s| s.contains(x, y))
            });
            if clicked_inside_menu_chrome {
                return true;
            }

            // If user clicked the menu bar title that owns the open popup, toggle it closed;
            // if another menu bar title, switch directly to it.
            for (i, id) in MenuBarId::ALL.into_iter().enumerate() {
                if self.rects.menubar_items[i].contains(x, y) {
                    let was_same = self
                        .floating_popup
                        .as_ref()
                        .is_some_and(|p| p.origin == PopupOrigin::MenuBar(id));
                    self.floating_popup = None;
                    if !was_same {
                        self.open_menubar_popup(id, cfg);
                    }
                    return true;
                }
            }
            let was_overflow = self
                .floating_popup
                .as_ref()
                .is_some_and(|p| p.origin == PopupOrigin::OverflowButton)
                && self
                    .header_pill_rect(WorkspacePillId::OverflowMenu)
                    .is_some_and(|r| r.contains(x, y));
            self.floating_popup = None;
            if was_overflow {
                return true;
            }
        }

        // 2. Menu Bar top items
        for (i, id) in MenuBarId::ALL.into_iter().enumerate() {
            if self.rects.menubar_items[i].contains(x, y) {
                self.ribbon.close_dropdown();
                self.search_input.set_focused(false);
                self.open_menubar_popup(id, cfg);
                return true;
            }
        }

        // 3. Top Ribbon (including open queue dropdown)
        if self.ribbon.is_visible()
            && let Some(hit) = self.ribbon.hit_test(x, y)
        {
            self.search_input.set_focused(false);
            self.handle_ribbon_hit_with_modifiers(hit, modifiers, cfg);
            return true;
        }
        let had_ribbon_dd = self.ribbon.is_queues_dropdown_open();
        self.ribbon.close_dropdown();

        // 4. Workspace Header: inline search clear ("×") or search input
        if !self.search_input.text().is_empty() && self.rects.search_clear_btn.contains(x, y) {
            self.search_input.set_text("");
            self.search_input.set_focused(true);
            self.rebuild_filtered_rows_from_cache();
            self.update_ribbon_action_states();
            return true;
        }
        if self.rects.search_box.contains(x, y) {
            self.search_input.set_focused(true);
            let _ =
                self.search_input
                    .handle_pointer_down(self.rects.search_box, x, y, modifiers.shift);
            return true;
        }
        let search_was_focused = self.search_input.focused();
        self.search_input.set_focused(false);

        // 5. Workspace Header quick pills
        if let Some(&(pill, rect)) = self
            .rects
            .header_pills
            .iter()
            .find(|(_, r)| r.contains(x, y))
        {
            self.pressed_target = Some(MainWindowPressTarget::HeaderPill(pill));
            self.handle_header_pill_click(pill, rect, cfg);
            return true;
        }

        // 6. Left Sidebar
        if self.sidebar_visible
            && let Some(side_hit) = self.sidebar.hit_test(x, y)
        {
            match side_hit {
                SidebarHit::Filter(filter) => {
                    self.sidebar.set_active_filter(filter);
                    self.rebuild_filtered_rows_from_cache();
                    self.update_ribbon_action_states();
                    self.recompute_header_controls();
                }
                SidebarHit::StorageSpeedToggle => {
                    let next_enabled = !self.speed_limit_enabled;
                    self.speed_limit_enabled = next_enabled;
                    self.cached_cfg.global_speed_limiter_enabled = next_enabled;
                    let limit_kbps = self.speed_limit_kbps.max(cfg.global_speed_limit_kb).max(1);
                    self.pending_commands
                        .push(EngineCommand::SetGlobalSpeedLimit {
                            enabled: next_enabled,
                            limit_kbps,
                        });
                    self.sidebar.update_storage_totals(
                        self.sidebar.storage_card().used_bytes,
                        self.sidebar.storage_card().total_bytes,
                        self.sidebar.storage_card().free_bytes,
                    );
                    let lbl = format_sidebar_speed_cap(
                        next_enabled,
                        limit_kbps,
                        self.speed_unit == SpeedUnit::MegaBitsPerSec,
                    );
                    let c = self.sidebar.storage_card().clone();
                    self.sidebar
                        .set_storage_stats(c.used_bytes, c.total_bytes, c.free_bytes, lbl);
                }
            }
            return true;
        }

        // 7. VirtualGrid (column divider resize, V/H scrollbars, header sort, row select + drag-out)
        if self.rects.grid.contains(x, y)
            && self
                .grid
                .handle_pointer_down(x, y, self.rects.grid, self.filtered_rows.len())
        {
            return true;
        }
        if let Some(grid_hit) = self
            .grid
            .hit_test(x, y, self.rects.grid, self.filtered_rows.len())
        {
            match grid_hit {
                GridHitTarget::Header(col) => {
                    self.grid.toggle_sort(&self.filtered_rows, col);
                    self.last_sort_column = self.grid.sort_column();
                    self.last_sort_ascending = self.grid.sort_ascending();
                }
                GridHitTarget::Row(vis_row) => {
                    self.grid
                        .click_row(vis_row, modifiers, self.filtered_rows.len());
                    self.update_ribbon_action_states();
                    let drag_paths: Vec<PathBuf> = self
                        .selected_rows()
                        .into_iter()
                        .filter(|r| r.status == DownloadStatus::Completed)
                        .filter_map(|r| resolve_row_file_path(&r, &self.downloads_root))
                        .filter(|p| p.is_file())
                        .collect();
                    if !drag_paths.is_empty() {
                        self.grid_drag_start = Some((PointF::new(x, y), drag_paths));
                    }
                }
                GridHitTarget::ColumnDivider(col) => {
                    self.grid.begin_column_resize(col, x);
                }
            }
            return true;
        }

        // 8. Footer Speed Pill click toggles MBps / Mbps
        if self.rects.footer_speed_pill.contains(x, y) {
            self.toggle_speed_unit();
            return true;
        }

        search_was_focused || had_ribbon_dd
    }

    pub fn handle_right_click(&mut self, x: f32, y: f32, cfg: &AppConfig) -> bool {
        self.cached_cfg = cfg.clone();
        if self.router.is_open() {
            return false;
        }
        self.ribbon.close_dropdown();
        self.floating_popup = None;

        if let Some(GridHitTarget::Row(vis_row)) =
            self.grid
                .hit_test(x, y, self.rects.grid, self.filtered_rows.len())
        {
            if let Some(data_idx) = self.grid.visual_to_data_index(vis_row)
                && !self.grid.is_data_row_selected(data_idx)
            {
                self.grid.click_row(
                    vis_row,
                    GridKeyModifiers::default(),
                    self.filtered_rows.len(),
                );
                self.update_ribbon_action_states();
            }
            self.open_row_context_menu(PointF::new(x, y), cfg);
            return true;
        }
        false
    }

    pub fn handle_context_menu_key(&mut self, cfg: &AppConfig) -> bool {
        self.cached_cfg = cfg.clone();
        if self.router.is_open() || self.primary_selected_row().is_none() {
            return false;
        }
        self.ribbon.close_dropdown();
        let anchor = PointF::new(self.rects.grid.x + 80.0, self.rects.grid.y + 42.0);
        self.open_row_context_menu(anchor, cfg);
        true
    }

    pub fn handle_double_click(&mut self, x: f32, y: f32, cfg: &AppConfig) -> bool {
        if self.router.is_open() {
            return self.router.handle_double_click(x, y);
        }
        if self.rects.search_box.contains(x, y) {
            self.search_input.set_focused(true);
            return self
                .search_input
                .handle_double_click(self.rects.search_box, x, y);
        }
        if let Some(GridHitTarget::Row(vis_row)) =
            self.grid
                .hit_test(x, y, self.rects.grid, self.filtered_rows.len())
            && let Some(data_idx) = self.grid.visual_to_data_index(vis_row)
            && let Some(row) = self.filtered_rows.get(data_idx).cloned()
        {
            if row.status == DownloadStatus::Completed {
                self.queue_open_completed_row(&row, false);
            } else if self.standalone_progress_popups {
                self.pending_commands
                    .push(EngineCommand::RequestShowProgressPopup { id: row.id });
            } else {
                self.router.open(DialogId::Progress, cfg, Some(&row));
            }
            return true;
        }
        false
    }

    pub fn handle_wheel(&mut self, delta_lines: f32) -> bool {
        if self.router.is_open() {
            return self.router.handle_wheel(delta_lines);
        }
        let pos = self.last_mouse_pos;
        self.handle_wheel_at(delta_lines, pos.x, pos.y)
    }

    pub fn handle_wheel_at(&mut self, delta_lines: f32, x: f32, y: f32) -> bool {
        if self.router.is_open() {
            return self.router.handle_wheel_at(delta_lines, x, y);
        }
        self.floating_popup = None;
        if self.sidebar_visible && self.rects.sidebar.contains(x, y) {
            return self.sidebar.handle_wheel(delta_lines);
        }
        if self.rects.search_box.contains(x, y) {
            return self
                .search_input
                .handle_wheel(self.rects.search_box, delta_lines);
        }
        self.grid.scroll_by(
            -delta_lines * self.grid.row_height() * 3.0,
            self.filtered_rows.len(),
            self.rects.grid,
        );
        true
    }

    pub fn handle_sys_key_down(&mut self, ev: SysKeyEvent, cfg: &AppConfig) -> bool {
        const VK_RETURN: u16 = 0x0D;
        const VK_D: u16 = 0x44;
        const VK_F: u16 = 0x46;
        const VK_H: u16 = 0x48;
        const VK_R: u16 = 0x52;
        const VK_T: u16 = 0x54;
        const VK_V: u16 = 0x56;

        self.cached_cfg = cfg.clone();
        if self.router.is_open() || !ev.alt_down || ev.ctrl_down {
            return false;
        }
        match ev.vk {
            VK_RETURN => {
                if let Some(row) = self.primary_selected_row().cloned() {
                    self.floating_popup = None;
                    self.router.open(DialogId::Properties, cfg, Some(&row));
                    return true;
                }
                false
            }
            VK_T => {
                self.open_menubar_popup_keyboard(MenuBarId::Tasks, cfg);
                true
            }
            VK_F => {
                self.open_menubar_popup_keyboard(MenuBarId::File, cfg);
                true
            }
            VK_D => {
                self.open_menubar_popup_keyboard(MenuBarId::Downloads, cfg);
                true
            }
            VK_V => {
                self.open_menubar_popup_keyboard(MenuBarId::View, cfg);
                true
            }
            VK_H => {
                self.open_menubar_popup_keyboard(MenuBarId::Help, cfg);
                true
            }
            VK_R => {
                self.open_menubar_popup_keyboard(MenuBarId::Registration, cfg);
                true
            }
            _ => false,
        }
    }

    pub fn handle_ime_event(&mut self, event: &ImeEvent) -> bool {
        if self.router.is_open() {
            return self.router.handle_ime_event(event);
        }
        if !self.search_input.focused() {
            return false;
        }
        match event {
            ImeEvent::StartComposition => true,
            ImeEvent::Composition(preedit) => {
                self.search_input.set_ime_composition(Some(preedit.clone()));
                true
            }
            ImeEvent::Result(committed) => {
                self.search_input.set_ime_composition(None);
                let mut clip = Win32Clipboard;
                let mut changed = false;
                for ch in committed.chars() {
                    if !ch.is_control()
                        && self
                            .search_input
                            .handle_key(TextInputKey::Char(ch), false, &mut clip)
                    {
                        changed = true;
                    }
                }
                if changed {
                    self.rebuild_filtered_rows_from_cache();
                    self.update_ribbon_action_states();
                }
                true
            }
            ImeEvent::EndComposition => {
                self.search_input.set_ime_composition(None);
                true
            }
        }
    }

    pub fn handle_key_down(
        &mut self,
        vk: u16,
        modifiers: GridKeyModifiers,
        shift_down: bool,
        cfg: &AppConfig,
    ) -> bool {
        let mut clip = Win32Clipboard;
        self.handle_key_down_with_clipboard(vk, modifiers, shift_down, cfg, &mut clip)
    }

    pub fn handle_key_down_with_clipboard(
        &mut self,
        vk: u16,
        modifiers: GridKeyModifiers,
        shift_down: bool,
        cfg: &AppConfig,
        clipboard: &mut dyn ClipboardBackend,
    ) -> bool {
        const VK_RETURN: u16 = 0x0D;
        const VK_ESCAPE: u16 = 0x1B;
        const VK_SPACE: u16 = 0x20;
        const VK_PRIOR: u16 = 0x21;
        const VK_NEXT: u16 = 0x22;
        const VK_END: u16 = 0x23;
        const VK_HOME: u16 = 0x24;
        const VK_LEFT: u16 = 0x25;
        const VK_UP: u16 = 0x26;
        const VK_RIGHT: u16 = 0x27;
        const VK_DOWN: u16 = 0x28;
        const VK_DELETE: u16 = 0x2E;
        const VK_BACK: u16 = 0x08;
        const VK_F: u16 = 0x46;
        const VK_N: u16 = 0x4E;
        const VK_U: u16 = 0x55;
        const VK_B: u16 = 0x42;
        const VK_A: u16 = 0x41;
        const VK_C: u16 = 0x43;
        const VK_V: u16 = 0x56;
        const VK_X: u16 = 0x58;
        const VK_F2: u16 = 0x71;
        const VK_F3: u16 = 0x72;

        self.cached_cfg = cfg.clone();

        if self.router.is_open() {
            let out = self
                .router
                .handle_key_down(vk, modifiers.ctrl, shift_down, cfg, clipboard);
            return self.apply_modal_outcome(out);
        }

        if vk == VK_ESCAPE {
            if self.floating_popup.take().is_some() {
                return true;
            }
            if self.ribbon.is_queues_dropdown_open() {
                self.ribbon.close_dropdown();
                return true;
            }
        }

        if self.floating_popup.is_some()
            && matches!(
                vk,
                VK_UP | VK_DOWN | VK_LEFT | VK_RIGHT | VK_RETURN | VK_SPACE
            )
        {
            return self.handle_floating_popup_key(vk, cfg, clipboard);
        }

        if (modifiers.ctrl && vk == VK_F) || vk == VK_F3 {
            self.floating_popup = None;
            self.search_input.set_focused(true);
            self.search_input.select_all();
            return true;
        }
        if modifiers.ctrl && vk == VK_N {
            self.floating_popup = None;
            self.router.open(DialogId::AddDownload, cfg, None);
            return true;
        }
        if modifiers.ctrl && vk == VK_U {
            self.floating_popup = None;
            self.pending_commands
                .push(EngineCommand::CheckForUpdates { force: true });
            self.router.open(DialogId::AutoUpdater, cfg, None);
            return true;
        }
        if modifiers.ctrl && shift_down && vk == VK_B {
            self.floating_popup = None;
            self.pending_minimize_to_tray = true;
            return true;
        }

        if self.search_input.focused() {
            let key = match vk {
                VK_LEFT => Some(TextInputKey::Left),
                VK_RIGHT => Some(TextInputKey::Right),
                VK_HOME => Some(TextInputKey::Home),
                VK_END => Some(TextInputKey::End),
                VK_BACK => Some(TextInputKey::Backspace),
                VK_DELETE => Some(TextInputKey::Delete),
                VK_A if modifiers.ctrl => Some(TextInputKey::SelectAll),
                VK_C if modifiers.ctrl => Some(TextInputKey::Copy),
                VK_V if modifiers.ctrl => Some(TextInputKey::Paste),
                VK_X if modifiers.ctrl => Some(TextInputKey::Cut),
                VK_ESCAPE => {
                    self.search_input.set_focused(false);
                    return true;
                }
                _ => None,
            };
            if let Some(k) = key {
                let changed = self.search_input.handle_key(k, shift_down, clipboard);
                if matches!(
                    k,
                    TextInputKey::Backspace
                        | TextInputKey::Delete
                        | TextInputKey::Paste
                        | TextInputKey::Cut
                ) {
                    self.rebuild_filtered_rows_from_cache();
                    self.update_ribbon_action_states();
                }
                return changed;
            }
        }

        match vk {
            VK_UP => {
                let r = self.grid.handle_key(
                    GridNavKey::Up,
                    modifiers,
                    self.filtered_rows.len(),
                    self.rects.grid,
                );
                if r {
                    self.update_ribbon_action_states();
                }
                r
            }
            VK_DOWN => {
                let r = self.grid.handle_key(
                    GridNavKey::Down,
                    modifiers,
                    self.filtered_rows.len(),
                    self.rects.grid,
                );
                if r {
                    self.update_ribbon_action_states();
                }
                r
            }
            VK_PRIOR => {
                let r = self.grid.handle_key(
                    GridNavKey::PageUp,
                    modifiers,
                    self.filtered_rows.len(),
                    self.rects.grid,
                );
                if r {
                    self.update_ribbon_action_states();
                }
                r
            }
            VK_NEXT => {
                let r = self.grid.handle_key(
                    GridNavKey::PageDown,
                    modifiers,
                    self.filtered_rows.len(),
                    self.rects.grid,
                );
                if r {
                    self.update_ribbon_action_states();
                }
                r
            }
            VK_HOME => {
                let r = self.grid.handle_key(
                    GridNavKey::Home,
                    modifiers,
                    self.filtered_rows.len(),
                    self.rects.grid,
                );
                if r {
                    self.update_ribbon_action_states();
                }
                r
            }
            VK_END => {
                let r = self.grid.handle_key(
                    GridNavKey::End,
                    modifiers,
                    self.filtered_rows.len(),
                    self.rects.grid,
                );
                if r {
                    self.update_ribbon_action_states();
                }
                r
            }
            VK_A if modifiers.ctrl => {
                self.grid.select_all(self.filtered_rows.len());
                self.update_ribbon_action_states();
                true
            }
            VK_DELETE => {
                let selected = self.selected_rows();
                if !selected.is_empty() {
                    self.router
                        .open_delete_confirm_with_mode(selected, shift_down);
                    true
                } else {
                    false
                }
            }
            VK_F2 => {
                if let Some(row) = self.primary_selected_row().cloned() {
                    self.router.open(DialogId::Properties, cfg, Some(&row));
                    true
                } else {
                    false
                }
            }
            VK_SPACE => {
                for row in self.selected_rows() {
                    if is_row_active(&row) {
                        self.pending_commands
                            .push(EngineCommand::Pause { target: row.id });
                    } else if row.status != DownloadStatus::Completed {
                        self.pending_commands
                            .push(EngineCommand::Resume { target: row.id });
                    }
                }
                true
            }
            VK_RETURN => {
                if let Some(row) = self.primary_selected_row().cloned() {
                    if row.status == DownloadStatus::Completed {
                        self.queue_open_completed_row(&row, false);
                    } else if self.standalone_progress_popups {
                        self.pending_commands
                            .push(EngineCommand::RequestShowProgressPopup { id: row.id });
                    } else {
                        self.router.open(DialogId::Progress, cfg, Some(&row));
                    }
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    pub fn handle_char(&mut self, ch: char) -> bool {
        let mut clip = Win32Clipboard;
        self.handle_char_with_clipboard(ch, &mut clip)
    }

    pub fn handle_char_with_clipboard(
        &mut self,
        ch: char,
        clipboard: &mut dyn ClipboardBackend,
    ) -> bool {
        if self.router.is_open() {
            let out = self.router.handle_char(ch, clipboard);
            return out.needs_render;
        }
        if self.search_input.focused() && !ch.is_control() {
            let changed = self
                .search_input
                .handle_key(TextInputKey::Char(ch), false, clipboard);
            if changed {
                self.rebuild_filtered_rows_from_cache();
                self.update_ribbon_action_states();
            }
            return changed;
        }
        false
    }

    fn handle_header_pill_click(&mut self, pill: WorkspacePillId, rect: RectF, cfg: &AppConfig) {
        match pill {
            WorkspacePillId::Torrent => {
                let selected = self.primary_selected_row().cloned();
                self.router
                    .open(DialogId::TorrentInspector, cfg, selected.as_ref());
            }
            WorkspacePillId::MediaYt => {
                self.router.open(DialogId::MediaHelpers, cfg, None);
            }
            WorkspacePillId::Rss => {
                self.router.open(DialogId::RssFeedManager, cfg, None);
            }
            WorkspacePillId::Folder => {
                self.queue_open_selected_or_default_folder();
            }
            WorkspacePillId::RemoteQr => {
                self.router.open(DialogId::LanRemotePairing, cfg, None);
                self.pending_commands
                    .extend(self.router.take_pending_commands());
            }
            WorkspacePillId::Update => {
                self.router.open(DialogId::AutoUpdater, cfg, None);
            }
            WorkspacePillId::OverflowMenu => {
                self.open_overflow_popup(PointF::new(rect.x, rect.bottom() + 2.0), cfg);
            }
        }
    }

    fn open_menubar_popup(&mut self, id: MenuBarId, cfg: &AppConfig) {
        if id == MenuBarId::View {
            self.reload_custom_themes_from_disk();
        }
        let rect = self.rects.menubar_items[id as usize];
        let entries = match id {
            MenuBarId::Tasks => build_tasks_menu(cfg, self.drop_target_state.visible),
            MenuBarId::File => self.build_file_menu(),
            MenuBarId::Downloads => self.build_downloads_menu(cfg),
            MenuBarId::View => self.build_view_menu(cfg),
            MenuBarId::Help => build_help_menu(),
            MenuBarId::Registration => build_registration_menu(),
        };
        self.floating_popup = Some(FloatingPopup::new(
            PopupOrigin::MenuBar(id),
            PointF::new(rect.x, self.rects.menubar.bottom()),
            entries,
        ));
    }

    fn open_menubar_popup_keyboard(&mut self, id: MenuBarId, cfg: &AppConfig) {
        self.ribbon.close_dropdown();
        self.search_input.set_focused(false);
        self.open_menubar_popup(id, cfg);
        if let Some(ref mut popup) = self.floating_popup {
            popup.hovered_idx = first_navigable_entry(&popup.entries);
        }
    }

    fn handle_floating_popup_key(
        &mut self,
        vk: u16,
        cfg: &AppConfig,
        clipboard: &mut dyn ClipboardBackend,
    ) -> bool {
        const VK_RETURN: u16 = 0x0D;
        const VK_SPACE: u16 = 0x20;
        const VK_LEFT: u16 = 0x25;
        const VK_UP: u16 = 0x26;
        const VK_RIGHT: u16 = 0x27;
        const VK_DOWN: u16 = 0x28;

        let Some(ref mut popup) = self.floating_popup else {
            return false;
        };
        let origin = popup.origin;

        match vk {
            VK_DOWN | VK_UP => {
                let forward = vk == VK_DOWN;
                if let Some(sub_idx) = popup.open_sub_idx
                    && let Some(PopupEntry::Submenu { children, .. }) = popup.entries.get(sub_idx)
                {
                    popup.sub_hovered_idx =
                        step_navigable_entry(children, popup.sub_hovered_idx, forward);
                } else {
                    popup.hovered_idx =
                        step_navigable_entry(&popup.entries, popup.hovered_idx, forward);
                }
                true
            }
            VK_RIGHT => {
                if let Some(idx) = popup.hovered_idx
                    && matches!(
                        popup.entries.get(idx),
                        Some(PopupEntry::Submenu { enabled: true, .. })
                    )
                {
                    popup.open_sub_idx = Some(idx);
                    if let Some(PopupEntry::Submenu { children, .. }) = popup.entries.get(idx) {
                        popup.sub_hovered_idx = first_navigable_entry(children);
                    }
                    return true;
                }
                if let PopupOrigin::MenuBar(id) = origin {
                    let next_idx = (id as usize + 1) % MenuBarId::ALL.len();
                    self.open_menubar_popup_keyboard(MenuBarId::ALL[next_idx], cfg);
                    return true;
                }
                false
            }
            VK_LEFT => {
                if popup.open_sub_idx.is_some() {
                    popup.open_sub_idx = None;
                    popup.sub_hovered_idx = None;
                    popup.sub_rect = None;
                    return true;
                }
                if let PopupOrigin::MenuBar(id) = origin {
                    let prev_idx = (id as usize + MenuBarId::ALL.len() - 1) % MenuBarId::ALL.len();
                    self.open_menubar_popup_keyboard(MenuBarId::ALL[prev_idx], cfg);
                    return true;
                }
                false
            }
            VK_RETURN | VK_SPACE => {
                let mut selected_action: Option<MenuAction> = None;
                let mut open_submenu_idx: Option<usize> = None;
                if let Some(sub_idx) = popup.open_sub_idx
                    && let Some(PopupEntry::Submenu { children, .. }) = popup.entries.get(sub_idx)
                    && let Some(ci) = popup.sub_hovered_idx
                {
                    if let Some(PopupEntry::Action {
                        enabled: true,
                        action,
                        ..
                    }) = children.get(ci)
                    {
                        selected_action = Some(action.clone());
                    }
                } else if let Some(idx) = popup.hovered_idx {
                    match popup.entries.get(idx) {
                        Some(PopupEntry::Action {
                            enabled: true,
                            action,
                            ..
                        }) => {
                            selected_action = Some(action.clone());
                        }
                        Some(PopupEntry::Submenu { enabled: true, .. }) => {
                            open_submenu_idx = Some(idx);
                        }
                        _ => {}
                    }
                }
                if let Some(idx) = open_submenu_idx {
                    popup.open_sub_idx = Some(idx);
                    if let Some(PopupEntry::Submenu { children, .. }) = popup.entries.get(idx) {
                        popup.sub_hovered_idx = first_navigable_entry(children);
                    }
                    return true;
                }
                if let Some(action) = selected_action {
                    self.floating_popup = None;
                    self.execute_menu_action(action, cfg, clipboard);
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    fn open_overflow_popup(&mut self, anchor: PointF, cfg: &AppConfig) {
        let entries = self.build_overflow_menu(cfg);
        self.floating_popup = Some(FloatingPopup::new(
            PopupOrigin::OverflowButton,
            anchor,
            entries,
        ));
    }

    fn open_row_context_menu(&mut self, anchor: PointF, cfg: &AppConfig) {
        let entries = self.build_row_context_menu(cfg);
        self.floating_popup = Some(FloatingPopup::new(
            PopupOrigin::RowContextMenu,
            anchor,
            entries,
        ));
    }

    fn layout_floating_popup(&mut self, client_bounds: RectF) {
        if let Some(ref mut popup) = self.floating_popup {
            popup.compute_layout(client_bounds);
        }
    }

    fn hit_test_floating_popup_click(&self, x: f32, y: f32) -> Option<MenuAction> {
        let popup = self.floating_popup.as_ref()?;
        if let Some(sub_rect) = popup.sub_rect
            && sub_rect.contains(x, y)
            && let Some(open_sub_idx) = popup.open_sub_idx
            && let Some(PopupEntry::Submenu { children, .. }) = popup.entries.get(open_sub_idx)
        {
            for (ci, rect_opt) in popup.sub_item_rects.iter().enumerate() {
                if rect_opt.is_some_and(|r| r.contains(x, y))
                    && let Some(PopupEntry::Action {
                        enabled: true,
                        action,
                        ..
                    }) = children.get(ci)
                {
                    return Some(action.clone());
                }
            }
        }
        if popup.main_rect.contains(x, y) {
            for (idx, rect_opt) in popup.item_rects.iter().enumerate() {
                if rect_opt.is_some_and(|r| r.contains(x, y))
                    && let Some(PopupEntry::Action {
                        enabled: true,
                        action,
                        ..
                    }) = popup.entries.get(idx)
                {
                    return Some(action.clone());
                }
            }
        }
        None
    }

    fn build_file_menu(&self) -> Vec<PopupEntry> {
        let (has_sel, can_resume, can_stop, _, _) = self.selection_capabilities();
        let can_open_completed = self
            .selected_rows()
            .iter()
            .any(|r| r.status == DownloadStatus::Completed);
        vec![
            act(
                "Stop download",
                None,
                false,
                can_stop,
                MenuAction::StopSelected,
            ),
            act(
                "Resume download",
                None,
                false,
                can_resume,
                MenuAction::ResumeSelected,
            ),
            act(
                "Show live progress window",
                None,
                false,
                has_sel,
                MenuAction::OpenProgressSelected,
            ),
            PopupEntry::Separator,
            act(
                "Open",
                Some("Enter"),
                false,
                can_open_completed,
                MenuAction::OpenCompletedFile { open_with: false },
            ),
            act(
                "Open With...",
                None,
                false,
                can_open_completed,
                MenuAction::OpenCompletedFile { open_with: true },
            ),
            act(
                "Open folder",
                None,
                false,
                true,
                MenuAction::OpenFolderSelectedOrDefault,
            ),
            PopupEntry::Separator,
            act(
                "Redownload",
                None,
                false,
                has_sel,
                MenuAction::RedownloadSelected,
            ),
            act(
                "Refresh download address...",
                None,
                false,
                has_sel,
                MenuAction::RefreshAddressSelected,
            ),
            act(
                "Remove",
                Some("Del"),
                false,
                has_sel,
                MenuAction::RemoveSelected {
                    prompt: true,
                    delete_from_disk: false,
                },
            ),
            act(
                "Remove + delete file from disk...",
                Some("Shift+Del"),
                false,
                has_sel,
                MenuAction::RemoveSelected {
                    prompt: true,
                    delete_from_disk: true,
                },
            ),
            PopupEntry::Separator,
            act(
                "Properties...",
                Some("Alt+Enter"),
                false,
                has_sel,
                MenuAction::OpenPropertiesSelected,
            ),
        ]
    }

    fn build_downloads_menu(&self, cfg: &AppConfig) -> Vec<PopupEntry> {
        let start_children =
            build_start_queue_entries(&self.cached_all_items, self.ribbon.queue_items());
        let stop_children = build_stop_queue_entries(self.ribbon.queue_items());
        let mq = cfg
            .queues
            .iter()
            .find(|q| q.queue_name.eq_ignore_ascii_case("Main Download Queue"))
            .or_else(|| cfg.queues.first());
        let exit_done = mq.is_some_and(|q| q.exit_app_when_done);
        let shutdown_done = mq.is_some_and(|q| {
            q.system_power_action_when_done
                .eq_ignore_ascii_case("Shutdown")
        });

        vec![
            act(
                "Pause all",
                None,
                false,
                self.last_snapshot_any_running,
                MenuAction::PauseAllDownloads,
            ),
            act(
                "Delete all completed",
                None,
                false,
                true,
                MenuAction::DeleteAllCompleted,
            ),
            act(
                "Find...",
                Some("Ctrl+F"),
                false,
                true,
                MenuAction::FocusSearch,
            ),
            PopupEntry::Separator,
            act(
                "Scheduler...",
                None,
                false,
                true,
                MenuAction::OpenDialog(DialogId::Scheduler),
            ),
            PopupEntry::Submenu {
                label: "Start Now".to_string(),
                enabled: true,
                children: start_children,
            },
            PopupEntry::Submenu {
                label: "Stop".to_string(),
                enabled: true,
                children: stop_children,
            },
            PopupEntry::Separator,
            PopupEntry::Submenu {
                label: "Speed Limiter".to_string(),
                enabled: true,
                children: vec![
                    act(
                        "Turn On",
                        None,
                        self.speed_limit_enabled,
                        true,
                        MenuAction::SetSpeedLimiterEnabled(true),
                    ),
                    act(
                        "Turn Off",
                        None,
                        !self.speed_limit_enabled,
                        true,
                        MenuAction::SetSpeedLimiterEnabled(false),
                    ),
                    PopupEntry::Separator,
                    act(
                        "Quick Speed Limit...",
                        None,
                        false,
                        true,
                        MenuAction::OpenDialog(DialogId::SpeedLimiter),
                    ),
                    act(
                        "Settings...",
                        None,
                        false,
                        true,
                        MenuAction::OpenOptionsTab(4),
                    ),
                ],
            },
            PopupEntry::Submenu {
                label: "Options on completion".to_string(),
                enabled: true,
                children: vec![
                    act(
                        "Exit MHS Download Manager when done",
                        None,
                        exit_done,
                        true,
                        MenuAction::ToggleCompletionExitApp,
                    ),
                    act(
                        "Hang up modem / VPN when done",
                        None,
                        cfg.hang_up_when_done,
                        true,
                        MenuAction::ToggleCompletionHangUp,
                    ),
                    act(
                        "Shut down computer when done",
                        None,
                        shutdown_done,
                        true,
                        MenuAction::ToggleCompletionShutdown,
                    ),
                ],
            },
            PopupEntry::Separator,
            act(
                "Safe Archive Extractor...",
                None,
                false,
                true,
                MenuAction::OpenSafeArchiveExtractor,
            ),
            act(
                "Options...",
                None,
                false,
                true,
                MenuAction::OpenDialog(DialogId::Options),
            ),
        ]
    }

    fn build_view_menu(&self, cfg: &AppConfig) -> Vec<PopupEntry> {
        let scales = [90, 100, 115, 125, 150, 175, 200];
        let scale_children = scales
            .into_iter()
            .map(|pct| {
                let label = if pct == 100 {
                    "100% (Default)".to_string()
                } else {
                    format!("{pct}%")
                };
                act(
                    &label,
                    None,
                    cfg.ui_scale_percent == pct,
                    true,
                    MenuAction::SelectUiScale(pct),
                )
            })
            .collect();

        let theme_children = self
            .available_themes
            .iter()
            .map(|t| {
                act(
                    t,
                    None,
                    cfg.theme_name.eq_ignore_ascii_case(t),
                    true,
                    MenuAction::SelectTheme(t.clone()),
                )
            })
            .collect();

        vec![
            act(
                "Show Categories / Transfers Sidebar",
                None,
                self.sidebar_visible,
                true,
                MenuAction::ToggleSidebar,
            ),
            PopupEntry::Submenu {
                label: "Toolbar".to_string(),
                enabled: true,
                children: vec![
                    act(
                        "Show Top Icon Toolbar",
                        None,
                        self.ribbon.is_visible(),
                        true,
                        MenuAction::ToggleRibbonVisible,
                    ),
                    PopupEntry::Separator,
                    act(
                        "Large Gradient Icons",
                        None,
                        self.ribbon.is_visible() && !self.ribbon.is_compact_mode(),
                        true,
                        MenuAction::SetRibbonCompact(false),
                    ),
                    act(
                        "Compact Icons",
                        None,
                        self.ribbon.is_visible() && self.ribbon.is_compact_mode(),
                        true,
                        MenuAction::SetRibbonCompact(true),
                    ),
                ],
            },
            act(
                "Show Floating Drop Target",
                None,
                self.drop_target_state.visible,
                true,
                MenuAction::ToggleDropTarget,
            ),
            PopupEntry::Separator,
            PopupEntry::Submenu {
                label: "Arrange Files".to_string(),
                enabled: true,
                children: vec![
                    act(
                        "By Order Added",
                        None,
                        self.grid.sort_column() == Some(GridColumnId::Index),
                        true,
                        MenuAction::SortBy(GridColumnId::Index),
                    ),
                    act(
                        "By File Name",
                        None,
                        self.grid.sort_column() == Some(GridColumnId::FileName),
                        true,
                        MenuAction::SortBy(GridColumnId::FileName),
                    ),
                    act(
                        "By Size",
                        None,
                        self.grid.sort_column() == Some(GridColumnId::Size),
                        true,
                        MenuAction::SortBy(GridColumnId::Size),
                    ),
                    act(
                        "By Progress",
                        None,
                        self.grid.sort_column() == Some(GridColumnId::Progress),
                        true,
                        MenuAction::SortBy(GridColumnId::Progress),
                    ),
                    act(
                        "By Speed",
                        None,
                        self.grid.sort_column() == Some(GridColumnId::Speed),
                        true,
                        MenuAction::SortBy(GridColumnId::Speed),
                    ),
                    act(
                        "By Status",
                        None,
                        self.grid.sort_column() == Some(GridColumnId::Status),
                        true,
                        MenuAction::SortBy(GridColumnId::Status),
                    ),
                ],
            },
            PopupEntry::Submenu {
                label: "Theme".to_string(),
                enabled: true,
                children: theme_children,
            },
            PopupEntry::Submenu {
                label: "UI Scale".to_string(),
                enabled: true,
                children: scale_children,
            },
            PopupEntry::Separator,
            act(
                "Minimize to Background (System Tray)",
                Some("Ctrl+Shift+B"),
                false,
                true,
                MenuAction::MinimizeToBackgroundTray,
            ),
        ]
    }

    fn build_overflow_menu(&self, cfg: &AppConfig) -> Vec<PopupEntry> {
        vec![
            act(
                "Add New Download (Ctrl+N)...",
                None,
                false,
                true,
                MenuAction::OpenAddUrlEmpty,
            ),
            act(
                "Add BitTorrent / Magnet (.torrent)...",
                None,
                false,
                true,
                MenuAction::OpenTorrent,
            ),
            act(
                "Video / Playlist, Subtitles & Gallery Downloader...",
                None,
                false,
                true,
                MenuAction::OpenDialog(DialogId::MediaHelpers),
            ),
            act(
                "RSS / Atom Feed Reader & Auto-Downloader...",
                None,
                false,
                true,
                MenuAction::OpenDialog(DialogId::RssFeedManager),
            ),
            act(
                "Add Batch Download (Wildcard *)...",
                None,
                false,
                true,
                MenuAction::OpenDialog(DialogId::BatchDownload),
            ),
            act(
                "Add Batch from Clipboard",
                None,
                false,
                true,
                MenuAction::AddBatchFromClipboard,
            ),
            act(
                "Run Site Grabber...",
                None,
                false,
                true,
                MenuAction::OpenDialog(DialogId::SiteGrabber),
            ),
            PopupEntry::Separator,
            act(
                "LAN Remote Web UI & Mobile Pairing (QR)...",
                None,
                false,
                true,
                MenuAction::OpenDialog(DialogId::LanRemotePairing),
            ),
            act(
                "Checksum Verifier & Safe Archive Extractor...",
                None,
                false,
                true,
                MenuAction::OpenDialog(DialogId::ChecksumTool),
            ),
            act(
                "Create Torrent (.torrent)...",
                None,
                false,
                true,
                MenuAction::OpenDialog(DialogId::CreateTorrent),
            ),
            act(
                "Network Diagnostics...",
                None,
                false,
                true,
                MenuAction::OpenDialog(DialogId::NetworkDiagnostics),
            ),
            act(
                "Speed Test...",
                None,
                false,
                true,
                MenuAction::OpenDialog(DialogId::SpeedTest),
            ),
            PopupEntry::Separator,
            act(
                "Start Main Queue",
                None,
                false,
                true,
                MenuAction::StartQueue("Main Download Queue".to_string()),
            ),
            act(
                "Stop Main Queue",
                None,
                false,
                true,
                MenuAction::StopQueue("Main Download Queue".to_string()),
            ),
            act(
                "Scheduler & Queues...",
                None,
                false,
                true,
                MenuAction::OpenDialog(DialogId::Scheduler),
            ),
            act(
                "Delete All Completed",
                None,
                false,
                true,
                MenuAction::DeleteAllCompleted,
            ),
            PopupEntry::Separator,
            PopupEntry::Submenu {
                label: "Import / Export".to_string(),
                enabled: true,
                children: vec![
                    act(
                        "Export to IDM (.ef2)...",
                        None,
                        false,
                        true,
                        MenuAction::ExportToFile { ef2: true },
                    ),
                    act(
                        "Export to Text (.txt)...",
                        None,
                        false,
                        true,
                        MenuAction::ExportToFile { ef2: false },
                    ),
                    PopupEntry::Separator,
                    act(
                        "Import (.ef2 / .txt)...",
                        None,
                        false,
                        true,
                        MenuAction::ImportFromFile,
                    ),
                    act(
                        "Import / Export Preview...",
                        None,
                        false,
                        true,
                        MenuAction::OpenImportExport,
                    ),
                ],
            },
            PopupEntry::Submenu {
                label: "View & Theme".to_string(),
                enabled: true,
                children: vec![
                    act(
                        "Toggle Transfers Sidebar",
                        None,
                        self.sidebar_visible,
                        true,
                        MenuAction::ToggleSidebar,
                    ),
                    act(
                        if cfg.dark_mode {
                            "Switch to Classic Light Theme"
                        } else {
                            "Switch to Obsidian Dark Theme"
                        },
                        None,
                        false,
                        true,
                        MenuAction::ToggleDarkLightTheme,
                    ),
                    act(
                        "Show Floating Drop Target",
                        None,
                        self.drop_target_state.visible,
                        true,
                        MenuAction::ToggleDropTarget,
                    ),
                ],
            },
            act(
                "Options & Settings...",
                None,
                false,
                true,
                MenuAction::OpenDialog(DialogId::Options),
            ),
            act(
                "Check for Updates (GitHub Releases)... (Ctrl+U)",
                None,
                false,
                true,
                MenuAction::OpenDialog(DialogId::AutoUpdater),
            ),
            PopupEntry::Separator,
            act(
                "Open Browser Extension Folder...",
                None,
                false,
                true,
                MenuAction::OpenExtensionFolder,
            ),
            act(
                "Browser Extension Setup Guide",
                None,
                false,
                true,
                MenuAction::OpenDialog(DialogId::BrowserExtensionGuide),
            ),
            act(
                "About Mehedi Hasan Shihab...",
                None,
                false,
                true,
                MenuAction::OpenDialog(DialogId::About),
            ),
            PopupEntry::Separator,
            act("Exit Application", None, false, true, MenuAction::ExitApp),
        ]
    }

    fn build_row_context_menu(&self, cfg: &AppConfig) -> Vec<PopupEntry> {
        let (has_sel, can_resume, can_stop, _, is_torrent) = self.selection_capabilities();
        let can_open_completed = self
            .selected_rows()
            .iter()
            .any(|r| r.status == DownloadStatus::Completed);

        let mut move_children = vec![act(
            "(None \u{2014} Direct)",
            None,
            false,
            has_sel,
            MenuAction::MoveToQueue(String::new()),
        )];
        for q in &cfg.queues {
            move_children.push(act(
                &q.queue_name,
                None,
                false,
                has_sel,
                MenuAction::MoveToQueue(q.queue_name.clone()),
            ));
        }

        let mut items = vec![
            act(
                "Resume Download",
                None,
                false,
                can_resume,
                MenuAction::ResumeSelected,
            ),
            act(
                "Stop Download",
                None,
                false,
                can_stop,
                MenuAction::StopSelected,
            ),
            act(
                "Show Live Progress Window",
                None,
                false,
                has_sel,
                MenuAction::OpenProgressSelected,
            ),
            PopupEntry::Separator,
            act(
                "Open",
                None,
                false,
                can_open_completed,
                MenuAction::OpenCompletedFile { open_with: false },
            ),
            act(
                "Open With...",
                None,
                false,
                can_open_completed,
                MenuAction::OpenCompletedFile { open_with: true },
            ),
            act(
                "Open Folder",
                None,
                false,
                has_sel,
                MenuAction::OpenFolderSelectedOrDefault,
            ),
            PopupEntry::Separator,
            act(
                "Refresh Download Address...",
                None,
                false,
                has_sel,
                MenuAction::RefreshAddressSelected,
            ),
            act(
                "Redownload from Beginning",
                None,
                false,
                has_sel,
                MenuAction::RedownloadSelected,
            ),
        ];
        if is_torrent {
            items.push(act(
                "Force Recheck Torrent (SHA-1)",
                None,
                false,
                true,
                MenuAction::ForceRecheckTorrent,
            ));
        }
        items.push(PopupEntry::Submenu {
            label: "Move to Queue".to_string(),
            enabled: has_sel,
            children: move_children,
        });
        items.extend([
            PopupEntry::Separator,
            act(
                "Remove from List",
                None,
                false,
                has_sel,
                MenuAction::RemoveSelected {
                    prompt: true,
                    delete_from_disk: false,
                },
            ),
            act(
                "Remove + Delete File from Disk...",
                None,
                false,
                has_sel,
                MenuAction::RemoveSelected {
                    prompt: true,
                    delete_from_disk: true,
                },
            ),
            PopupEntry::Separator,
            act(
                "Properties...",
                None,
                false,
                has_sel,
                MenuAction::OpenPropertiesSelected,
            ),
        ]);
        items
    }

    fn execute_menu_action(
        &mut self,
        action: MenuAction,
        cfg: &AppConfig,
        clipboard: &mut dyn ClipboardBackend,
    ) {
        match action {
            MenuAction::OpenDialog(id) => {
                if id == DialogId::Options {
                    self.open_options_dialog(None, cfg);
                } else if id == DialogId::Scheduler {
                    self.router.open_scheduler(cfg, &self.cached_all_items);
                } else {
                    let row = self.primary_selected_row().cloned();
                    self.router.open(id, cfg, row.as_ref());
                    self.pending_commands
                        .extend(self.router.take_pending_commands());
                }
            }
            MenuAction::OpenOptionsTab(tab_idx) => {
                self.open_options_dialog(Some(tab_idx), cfg);
            }
            MenuAction::OpenSafeArchiveExtractor => {
                self.router.open(DialogId::ChecksumTool, cfg, None);
                if let Some(ActiveDialog::ChecksumTool(dlg)) = self.router.active_dialog_mut() {
                    dlg.open_extractor_mode();
                }
            }
            MenuAction::OpenAddUrlEmpty => {
                self.router.open(DialogId::AddDownload, cfg, None);
            }
            MenuAction::AddBatchFromClipboard => {
                let urls = clipboard
                    .get_text()
                    .map(|raw| extract_batch_urls_from_text(&raw))
                    .unwrap_or_default();
                if urls.is_empty() {
                    self.status_message = "No HTTP/FTP/Magnet URLs found in clipboard".to_string();
                } else {
                    let count = urls.len();
                    self.pending_standalone_batch_links.push(urls);
                    if !self.standalone_progress_popups {
                        self.router.open(DialogId::BatchDownload, cfg, None);
                    }
                    self.status_message = format!("Loaded {count} URL(s) from clipboard");
                }
            }
            MenuAction::OpenTorrent => {
                let row = self.primary_selected_row().cloned();
                self.router
                    .open(DialogId::TorrentInspector, cfg, row.as_ref());
            }
            MenuAction::OpenImportExport => {
                self.router.open_import_export(&self.cached_all_items);
            }
            MenuAction::ExportToFile { ef2 } => {
                self.pending_export_file = Some(ef2);
            }
            MenuAction::ImportFromFile => {
                self.pending_import_file = true;
            }
            MenuAction::ToggleDropTarget => {
                let next_vis = !self.drop_target_state.visible;
                self.drop_target_state.visible = next_vis;
                self.pending_toggle_drop_target = Some(next_vis);
                let mut updated = cfg.clone();
                updated.show_floating_drop_target = next_vis;
                self.cached_cfg = updated.clone();
                self.pending_commands
                    .push(EngineCommand::update_config(updated));
            }
            MenuAction::ExitApp => {
                self.pending_exit = true;
                self.pending_commands.push(EngineCommand::Shutdown);
            }
            MenuAction::StopSelected => {
                self.dispatch_ribbon_action(RibbonActionId::Stop, cfg);
            }
            MenuAction::ResumeSelected => {
                self.dispatch_ribbon_action(RibbonActionId::Resume, cfg);
            }
            MenuAction::OpenProgressSelected => {
                if let Some(row) = self.primary_selected_row().cloned() {
                    if self.standalone_progress_popups {
                        self.pending_commands
                            .push(EngineCommand::RequestShowProgressPopup { id: row.id });
                    } else {
                        self.router.open(DialogId::Progress, cfg, Some(&row));
                    }
                }
            }
            MenuAction::OpenCompletedFile { open_with } => {
                if let Some(row) = self
                    .selected_rows()
                    .into_iter()
                    .find(|r| r.status == DownloadStatus::Completed)
                {
                    self.queue_open_completed_row(&row, open_with);
                }
            }
            MenuAction::OpenFolderSelectedOrDefault => {
                self.queue_open_selected_or_default_folder();
            }
            MenuAction::RefreshAddressSelected => {
                if let Some(row) = self.primary_selected_row().cloned() {
                    self.router.open(DialogId::AddDownload, cfg, Some(&row));
                }
            }
            MenuAction::RedownloadSelected => {
                let selected = self.selected_rows();
                let count = selected.len();
                for row in selected {
                    self.pending_commands
                        .push(EngineCommand::RedownloadInPlace { id: row.id });
                }
                if count == 1 {
                    self.status_message = "Redownloading selected item from beginning".to_string();
                } else if count > 1 {
                    self.status_message = format!("Redownloading {count} selected item(s)");
                }
            }
            MenuAction::ForceRecheckTorrent => {
                let torrents: Vec<DownloadRowView> = self
                    .selected_rows()
                    .into_iter()
                    .filter(|r| r.is_torrent)
                    .collect();
                let count = torrents.len();
                for row in torrents {
                    self.pending_commands
                        .push(EngineCommand::ForceRecheckTorrent { id: row.id });
                }
                if count > 0 {
                    self.status_message = if count == 1 {
                        "Force rechecking torrent (SHA-1)...".to_string()
                    } else {
                        format!("Force rechecking {count} torrent(s) (SHA-1)...")
                    };
                }
            }
            MenuAction::MoveToQueue(q_name) => {
                let selected = self.selected_rows();
                let count = selected.len();
                for row in selected {
                    self.pending_commands.push(EngineCommand::AssignQueue {
                        id: row.id,
                        queue_name: q_name.clone(),
                    });
                }
                if count > 0 {
                    self.status_message = if q_name.is_empty() {
                        format!("Removed {count} item(s) from queue")
                    } else {
                        format!("Assigned {count} item(s) to {q_name}")
                    };
                }
            }
            MenuAction::RemoveSelected {
                prompt,
                delete_from_disk,
            } => {
                let selected = self.selected_rows();
                if !selected.is_empty() {
                    if prompt {
                        self.router
                            .open_delete_confirm_with_mode(selected, delete_from_disk);
                    } else {
                        for row in selected {
                            self.pending_commands.push(EngineCommand::Remove {
                                id: row.id,
                                delete_file: delete_from_disk,
                            });
                        }
                    }
                }
            }
            MenuAction::OpenPropertiesSelected => {
                if let Some(row) = self.primary_selected_row().cloned() {
                    self.router.open(DialogId::Properties, cfg, Some(&row));
                }
            }
            MenuAction::PauseAllDownloads => {
                self.dispatch_ribbon_action(RibbonActionId::StopAll, cfg);
            }
            MenuAction::DeleteAllCompleted => {
                self.delete_all_completed();
            }
            MenuAction::FocusSearch => {
                self.search_input.set_focused(true);
                self.search_input.select_all();
            }
            MenuAction::StartQueue(q) => {
                self.pending_commands
                    .push(EngineCommand::StartQueue { queue_name: q });
            }
            MenuAction::StopQueue(q) => {
                self.pending_commands
                    .push(EngineCommand::StopQueue { queue_name: q });
            }
            MenuAction::StopAllQueues => {
                self.pending_commands.push(EngineCommand::StopQueue {
                    queue_name: "all".to_string(),
                });
            }
            MenuAction::SetSpeedLimiterEnabled(enabled) => {
                self.speed_limit_enabled = enabled;
                self.cached_cfg.global_speed_limiter_enabled = enabled;
                let limit_kbps = self.speed_limit_kbps.max(cfg.global_speed_limit_kb).max(1);
                self.pending_commands
                    .push(EngineCommand::SetGlobalSpeedLimit {
                        enabled,
                        limit_kbps,
                    });
            }
            MenuAction::ToggleCompletionExitApp => {
                let mut updated = cfg.clone();
                if let Some(mq) = find_main_queue_mut(&mut updated) {
                    mq.exit_app_when_done = !mq.exit_app_when_done;
                    self.cached_cfg = updated.clone();
                    self.pending_commands
                        .push(EngineCommand::update_config(updated));
                }
            }
            MenuAction::ToggleCompletionHangUp => {
                let mut updated = cfg.clone();
                updated.hang_up_when_done = !updated.hang_up_when_done;
                self.cached_cfg = updated.clone();
                self.pending_commands
                    .push(EngineCommand::update_config(updated));
            }
            MenuAction::ToggleCompletionShutdown => {
                let mut updated = cfg.clone();
                if let Some(mq) = find_main_queue_mut(&mut updated) {
                    let is_sd = mq
                        .system_power_action_when_done
                        .eq_ignore_ascii_case("Shutdown");
                    mq.system_power_action_when_done = if is_sd {
                        "None".to_string()
                    } else {
                        "Shutdown".to_string()
                    };
                    self.cached_cfg = updated.clone();
                    self.pending_commands
                        .push(EngineCommand::update_config(updated));
                }
            }
            MenuAction::ToggleSidebar => {
                self.sidebar_visible = !self.sidebar_visible;
                self.last_layout_bounds = None;
                let mut updated = cfg.clone();
                updated.show_categories_panel = self.sidebar_visible;
                self.cached_cfg = updated.clone();
                self.pending_commands
                    .push(EngineCommand::update_config(updated));
            }
            MenuAction::ToggleRibbonVisible => {
                self.ribbon.set_visible(!self.ribbon.is_visible());
                self.last_layout_bounds = None;
            }
            MenuAction::SetRibbonCompact(compact) => {
                self.ribbon.set_visible(true);
                self.ribbon.set_compact_mode(compact);
                self.last_layout_bounds = None;
            }
            MenuAction::SortBy(col) => {
                self.grid.toggle_sort(&self.filtered_rows, col);
                self.last_sort_column = self.grid.sort_column();
                self.last_sort_ascending = self.grid.sort_ascending();
            }
            MenuAction::SelectTheme(name) => {
                let mut updated = cfg.clone();
                let preset = ThemeRegistry::new(self.base_dir.as_deref()).resolve(&name);
                updated.theme_name = preset.name.clone();
                updated.dark_mode = preset.is_dark();
                self.cached_cfg = updated.clone();
                self.pending_commands
                    .push(EngineCommand::update_config(updated));
            }
            MenuAction::ToggleDarkLightTheme => {
                let target = if cfg.dark_mode {
                    "Classic Light"
                } else {
                    "Obsidian Dark"
                };
                let mut updated = cfg.clone();
                let preset = ThemeRegistry::new(self.base_dir.as_deref()).resolve(target);
                updated.theme_name = preset.name.clone();
                updated.dark_mode = preset.is_dark();
                self.cached_cfg = updated.clone();
                self.pending_commands
                    .push(EngineCommand::update_config(updated));
            }
            MenuAction::SelectUiScale(pct) => {
                let clamped = pct.clamp(MIN_UI_SCALE_PERCENT, MAX_UI_SCALE_PERCENT);
                let mut updated = cfg.clone();
                updated.ui_scale_percent = clamped;
                self.cached_cfg = updated.clone();
                self.pending_commands
                    .push(EngineCommand::update_config(updated));
            }
            MenuAction::MinimizeToBackgroundTray => {
                self.pending_minimize_to_tray = true;
            }
            MenuAction::OpenExtensionFolder => {
                if let Some(ext_dir) = resolve_extension_dir() {
                    let ext_str = ext_dir.to_string_lossy().into_owned();
                    clipboard.set_text(&ext_str);
                    self.pending_clipboard_set = Some(ext_str);
                    self.last_shell_open_request = Some(ext_dir.clone());
                    self.pending_shell_open = Some(ext_dir.clone());
                    self.pending_shell_action = Some(ShellActionRequest::OpenFolder(ext_dir));
                } else {
                    self.router.open(DialogId::BrowserExtensionGuide, cfg, None);
                }
            }
            MenuAction::OpenGitHubSuffix(suffix) => {
                let slug = normalize_repo_slug(&cfg.update_repo_slug);
                let url = format!("https://github.com/{slug}{suffix}");
                if validate_external_uri(&url, false).is_ok() {
                    self.pending_shell_action = Some(ShellActionRequest::OpenExternalUrl(url));
                }
            }
        }
    }

    fn queue_open_completed_row(&mut self, row: &DownloadRowView, open_with: bool) {
        let dir = Path::new(row.save_directory.trim());
        let name = row.file_name.trim();
        let target = if !row.save_directory.trim().is_empty() && !name.is_empty() {
            dir.join(name)
        } else {
            self.downloads_root.join(name)
        };
        if target
            .to_str()
            .is_none_or(|s| s.chars().any(char::is_control) || is_unc_or_device_path(s))
        {
            return;
        }
        self.last_shell_open_request = Some(target.clone());
        self.pending_shell_open = Some(target.clone());
        self.pending_shell_action = Some(if open_with {
            ShellActionRequest::OpenWith(target)
        } else {
            ShellActionRequest::OpenPath(target)
        });
    }

    fn queue_open_selected_or_default_folder(&mut self) {
        if let Some(row) = self.primary_selected_row().cloned() {
            if let Some(full_path) = resolve_row_file_path(&row, &self.downloads_root) {
                self.last_shell_open_request = Some(full_path.clone());
                self.pending_shell_open = Some(full_path.clone());
                self.pending_shell_action = Some(ShellActionRequest::RevealFileInFolder(full_path));
                return;
            }
            let trimmed = row.save_directory.trim();
            let folder = if !trimmed.is_empty() && !is_unc_or_device_path(trimmed) {
                PathBuf::from(trimmed)
            } else {
                self.downloads_root.clone()
            };
            if folder
                .to_str()
                .is_some_and(|s| !s.chars().any(char::is_control) && !is_unc_or_device_path(s))
            {
                self.last_shell_open_request = Some(folder.clone());
                self.pending_shell_open = Some(folder.clone());
                self.pending_shell_action = Some(ShellActionRequest::OpenFolder(folder));
            }
            return;
        }
        let folder = category_folder_for_filter(
            self.sidebar.active_filter(),
            &self.cached_cfg,
            &self.downloads_root,
        );
        if folder
            .to_str()
            .is_some_and(|s| !s.chars().any(char::is_control) && !is_unc_or_device_path(s))
        {
            self.last_shell_open_request = Some(folder.clone());
            self.pending_shell_open = Some(folder.clone());
            self.pending_shell_action = Some(ShellActionRequest::OpenFolder(folder));
        }
    }
}

trait SelTupleExt {
    fn into_sel_tuple(self, can_open_completed: bool) -> (bool, bool, bool, bool, bool);
}

impl SelTupleExt for (bool, bool, bool, bool, bool) {
    fn into_sel_tuple(self, _can_open_completed: bool) -> (bool, bool, bool, bool, bool) {
        self
    }
}

impl FloatingPopup {
    fn new(origin: PopupOrigin, anchor: PointF, entries: Vec<PopupEntry>) -> Self {
        let count = entries.len();
        Self {
            origin,
            anchor,
            entries,
            hovered_idx: None,
            open_sub_idx: None,
            sub_hovered_idx: None,
            main_rect: RectF::default(),
            sub_rect: None,
            item_rects: vec![None; count],
            sub_item_rects: Vec::new(),
        }
    }

    fn compute_layout(&mut self, bounds: RectF) {
        let (menu_w, total_h) = measure_menu_box(&self.entries);
        let x = self.anchor.x.clamp(
            bounds.x + 4.0,
            (bounds.right() - menu_w - 4.0).max(bounds.x + 4.0),
        );
        let mut y = self.anchor.y;
        if y + total_h > bounds.bottom() - 4.0 {
            y = (self.anchor.y - total_h).max(DEFAULT_CAPTION_HEIGHT_DIP + 2.0);
        }
        if y + total_h > bounds.bottom() - 4.0 {
            y = (bounds.bottom() - total_h - 4.0).max(DEFAULT_CAPTION_HEIGHT_DIP + 2.0);
        }
        self.main_rect = RectF::new(x, y, menu_w, total_h);

        self.item_rects.resize(self.entries.len(), None);
        let mut cur_y = y + 4.0;
        for (i, entry) in self.entries.iter().enumerate() {
            match entry {
                PopupEntry::Separator => {
                    self.item_rects[i] = None;
                    cur_y += POPUP_SEP_HEIGHT_DIP;
                }
                PopupEntry::Action { .. } | PopupEntry::Submenu { .. } => {
                    self.item_rects[i] = Some(RectF::new(
                        x + 2.0,
                        cur_y,
                        (menu_w - 4.0).max(20.0),
                        POPUP_ROW_HEIGHT_DIP,
                    ));
                    cur_y += POPUP_ROW_HEIGHT_DIP;
                }
            }
        }

        self.sub_rect = None;
        self.sub_item_rects.clear();
        if let Some(sub_idx) = self.open_sub_idx
            && let Some(PopupEntry::Submenu { children, .. }) = self.entries.get(sub_idx)
            && let Some(Some(parent_row)) = self.item_rects.get(sub_idx)
            && !children.is_empty()
        {
            let (sw, sh) = measure_menu_box(children);
            let mut sx = self.main_rect.right() - 2.0;
            if sx + sw > bounds.right() - 4.0 {
                sx = (self.main_rect.x - sw + 2.0).max(bounds.x + 4.0);
            }
            let sy = (parent_row.y - 4.0).clamp(
                DEFAULT_CAPTION_HEIGHT_DIP + 2.0,
                (bounds.bottom() - sh - 4.0).max(DEFAULT_CAPTION_HEIGHT_DIP + 2.0),
            );
            let s_rect = RectF::new(sx, sy, sw, sh);
            self.sub_rect = Some(s_rect);
            self.sub_item_rects.resize(children.len(), None);
            let mut cy = sy + 4.0;
            for (ci, child) in children.iter().enumerate() {
                match child {
                    PopupEntry::Separator => {
                        self.sub_item_rects[ci] = None;
                        cy += POPUP_SEP_HEIGHT_DIP;
                    }
                    PopupEntry::Action { .. } | PopupEntry::Submenu { .. } => {
                        self.sub_item_rects[ci] = Some(RectF::new(
                            sx + 2.0,
                            cy,
                            (sw - 4.0).max(20.0),
                            POPUP_ROW_HEIGHT_DIP,
                        ));
                        cy += POPUP_ROW_HEIGHT_DIP;
                    }
                }
            }
        }
    }
}

fn measure_menu_box(entries: &[PopupEntry]) -> (f32, f32) {
    let mut max_w = 180.0f32;
    let mut total_h = 8.0f32;
    for entry in entries {
        match entry {
            PopupEntry::Separator => total_h += POPUP_SEP_HEIGHT_DIP,
            PopupEntry::Action {
                label, shortcut, ..
            } => {
                total_h += POPUP_ROW_HEIGHT_DIP;
                let lw = measure_approx_segoe_ui_dip(label, 11.8, false);
                let sw = shortcut
                    .map(|s| measure_approx_segoe_ui_dip(s, 10.8, false) + 18.0)
                    .unwrap_or(0.0);
                max_w = max_w.max(lw + sw + 54.0);
            }
            PopupEntry::Submenu { label, .. } => {
                total_h += POPUP_ROW_HEIGHT_DIP;
                let lw = measure_approx_segoe_ui_dip(label, 11.8, false);
                max_w = max_w.max(lw + 64.0);
            }
        }
    }
    (max_w.min(410.0), total_h)
}

fn draw_floating_popup(popup: &FloatingPopup, draw_list: &mut DrawList) {
    draw_menu_pane(
        popup.main_rect,
        &popup.entries,
        &popup.item_rects,
        popup.hovered_idx.or(popup.open_sub_idx),
        draw_list,
    );
    if let (Some(sub_rect), Some(sub_idx)) = (popup.sub_rect, popup.open_sub_idx)
        && let Some(PopupEntry::Submenu { children, .. }) = popup.entries.get(sub_idx)
    {
        draw_menu_pane(
            sub_rect,
            children,
            &popup.sub_item_rects,
            popup.sub_hovered_idx,
            draw_list,
        );
    }
}

fn draw_menu_pane(
    rect: RectF,
    entries: &[PopupEntry],
    item_rects: &[Option<RectF>],
    hovered_idx: Option<usize>,
    draw_list: &mut DrawList,
) {
    draw_list.fill_rounded_rect(rect, 6.0, ColorToken::DropdownSurface);
    draw_list.stroke_rounded_rect(rect, 6.0, 1.0, ColorToken::DropdownBorder);

    let label_style = TextDrawStyle::default()
        .with_size(11.8)
        .with_weight(400)
        .with_alignment(TextAlignment::Leading);
    let shortcut_style = TextDrawStyle::default()
        .with_size(10.8)
        .with_weight(400)
        .with_alignment(TextAlignment::Trailing);

    let mut cur_y = rect.y + 4.0;
    for (idx, entry) in entries.iter().enumerate() {
        match entry {
            PopupEntry::Separator => {
                let sy = cur_y + POPUP_SEP_HEIGHT_DIP * 0.5;
                draw_list.draw_line(
                    PointF::new(rect.x + 8.0, sy),
                    PointF::new(rect.right() - 8.0, sy),
                    1.0,
                    ColorToken::DropdownSeparator,
                );
                cur_y += POPUP_SEP_HEIGHT_DIP;
            }
            PopupEntry::Action {
                label,
                shortcut,
                checked,
                enabled,
                ..
            } => {
                let r = item_rects.get(idx).and_then(|o| *o).unwrap_or_else(|| {
                    RectF::new(rect.x + 2.0, cur_y, rect.width - 4.0, POPUP_ROW_HEIGHT_DIP)
                });
                let hot = hovered_idx == Some(idx) && *enabled;
                if hot {
                    draw_list.fill_rounded_rect(r, 4.0, ColorToken::DropdownItemHover);
                    draw_list.stroke_rounded_rect(r, 4.0, 1.0, ColorToken::DropdownItemHoverBorder);
                }
                let fg = if *enabled {
                    ColorToken::DropdownText
                } else {
                    ColorToken::DropdownDisabledText
                };
                if *checked {
                    let cy = r.y + r.height * 0.5;
                    draw_list.draw_polyline(
                        &[
                            PointF::new(r.x + 8.0, cy),
                            PointF::new(r.x + 11.5, cy + 3.5),
                            PointF::new(r.x + 17.0, cy - 3.5),
                        ],
                        1.7,
                        if *enabled {
                            ColorToken::AccentPrimary
                        } else {
                            ColorToken::DropdownDisabledText
                        },
                    );
                }
                let short_w = shortcut
                    .map(|s| measure_approx_segoe_ui_dip(s, 10.8, false) + 12.0)
                    .unwrap_or(0.0);
                let text_rect = RectF::from_ltrb(
                    r.x + 26.0,
                    r.y,
                    (r.right() - 10.0 - short_w).max(r.x + 36.0),
                    r.bottom(),
                );
                draw_list.draw_text(text_rect, label, label_style, fg);
                if let Some(sc) = shortcut {
                    let sc_rect = RectF::from_ltrb(
                        text_rect.right() + 2.0,
                        r.y,
                        r.right() - 10.0,
                        r.bottom(),
                    );
                    draw_list.draw_text(
                        sc_rect,
                        sc,
                        shortcut_style,
                        ColorToken::DropdownDisabledText,
                    );
                }
                cur_y += POPUP_ROW_HEIGHT_DIP;
            }
            PopupEntry::Submenu { label, enabled, .. } => {
                let r = item_rects.get(idx).and_then(|o| *o).unwrap_or_else(|| {
                    RectF::new(rect.x + 2.0, cur_y, rect.width - 4.0, POPUP_ROW_HEIGHT_DIP)
                });
                let hot = hovered_idx == Some(idx) && *enabled;
                if hot {
                    draw_list.fill_rounded_rect(r, 4.0, ColorToken::DropdownItemHover);
                    draw_list.stroke_rounded_rect(r, 4.0, 1.0, ColorToken::DropdownItemHoverBorder);
                }
                let fg = if *enabled {
                    ColorToken::DropdownText
                } else {
                    ColorToken::DropdownDisabledText
                };
                let text_rect = RectF::from_ltrb(
                    r.x + 26.0,
                    r.y,
                    (r.right() - 22.0).max(r.x + 36.0),
                    r.bottom(),
                );
                draw_list.draw_text(text_rect, label, label_style, fg);
                let chev_y = r.y + r.height * 0.5;
                let chev_x = r.right() - 13.0;
                draw_list.draw_polyline(
                    &[
                        PointF::new(chev_x - 2.5, chev_y - 4.0),
                        PointF::new(chev_x + 2.0, chev_y),
                        PointF::new(chev_x - 2.5, chev_y + 4.0),
                    ],
                    1.5,
                    fg,
                );
                cur_y += POPUP_ROW_HEIGHT_DIP;
            }
        }
    }
}

fn act(
    label: &str,
    shortcut: Option<&'static str>,
    checked: bool,
    enabled: bool,
    action: MenuAction,
) -> PopupEntry {
    PopupEntry::Action {
        label: label.to_string(),
        shortcut,
        checked,
        enabled,
        action,
    }
}

fn build_tasks_menu(_cfg: &AppConfig, drop_target_visible: bool) -> Vec<PopupEntry> {
    vec![
        act(
            "Add new download...",
            Some("Ctrl+N"),
            false,
            true,
            MenuAction::OpenAddUrlEmpty,
        ),
        act(
            "Add batch download...",
            None,
            false,
            true,
            MenuAction::OpenDialog(DialogId::BatchDownload),
        ),
        act(
            "Add batch download from clipboard",
            None,
            false,
            true,
            MenuAction::AddBatchFromClipboard,
        ),
        act(
            "Add BitTorrent / Magnet (.torrent)...",
            None,
            false,
            true,
            MenuAction::OpenTorrent,
        ),
        act(
            "Video / Playlist, Subtitles & Gallery Downloader...",
            None,
            false,
            true,
            MenuAction::OpenDialog(DialogId::MediaHelpers),
        ),
        act(
            "RSS / Atom Feed Reader & Auto-Downloader...",
            None,
            false,
            true,
            MenuAction::OpenDialog(DialogId::RssFeedManager),
        ),
        act(
            "Run site grabber...",
            None,
            false,
            true,
            MenuAction::OpenDialog(DialogId::SiteGrabber),
        ),
        PopupEntry::Separator,
        act(
            "Show drop target",
            None,
            drop_target_visible,
            true,
            MenuAction::ToggleDropTarget,
        ),
        act(
            "LAN Remote Web UI & Mobile Pairing (QR)...",
            None,
            false,
            true,
            MenuAction::OpenDialog(DialogId::LanRemotePairing),
        ),
        act(
            "Checksum Verifier & Safe Archive Extractor...",
            None,
            false,
            true,
            MenuAction::OpenDialog(DialogId::ChecksumTool),
        ),
        act(
            "Create Torrent (.torrent)...",
            None,
            false,
            true,
            MenuAction::OpenDialog(DialogId::CreateTorrent),
        ),
        act(
            "Network Diagnostics...",
            None,
            false,
            true,
            MenuAction::OpenDialog(DialogId::NetworkDiagnostics),
        ),
        act(
            "Speed Test...",
            None,
            false,
            true,
            MenuAction::OpenDialog(DialogId::SpeedTest),
        ),
        PopupEntry::Separator,
        PopupEntry::Submenu {
            label: "Export".to_string(),
            enabled: true,
            children: vec![
                act(
                    "To MHS / IDM export file (.ef2)...",
                    None,
                    false,
                    true,
                    MenuAction::ExportToFile { ef2: true },
                ),
                act(
                    "To text file (.txt)...",
                    None,
                    false,
                    true,
                    MenuAction::ExportToFile { ef2: false },
                ),
                PopupEntry::Separator,
                act(
                    "Import / Export Preview...",
                    None,
                    false,
                    true,
                    MenuAction::OpenImportExport,
                ),
            ],
        },
        PopupEntry::Submenu {
            label: "Import".to_string(),
            enabled: true,
            children: vec![
                act(
                    "From MHS / IDM export or text file (.ef2 / .txt)...",
                    None,
                    false,
                    true,
                    MenuAction::ImportFromFile,
                ),
                act(
                    "Import / Export Preview...",
                    None,
                    false,
                    true,
                    MenuAction::OpenImportExport,
                ),
            ],
        },
        PopupEntry::Separator,
        act("Exit", None, false, true, MenuAction::ExitApp),
    ]
}

fn build_help_menu() -> Vec<PopupEntry> {
    vec![
        act(
            "Browser Extension Setup Guide...",
            None,
            false,
            true,
            MenuAction::OpenDialog(DialogId::BrowserExtensionGuide),
        ),
        act(
            "Open Browser Extension Folder...",
            None,
            false,
            true,
            MenuAction::OpenExtensionFolder,
        ),
        act(
            "Command-Line & MCP Help...",
            None,
            false,
            true,
            MenuAction::OpenDialog(DialogId::CliMcpHelp),
        ),
        PopupEntry::Separator,
        act(
            "Tell a Friend...",
            None,
            false,
            true,
            MenuAction::OpenDialog(DialogId::TellAFriend),
        ),
        act(
            "Check for Updates...",
            Some("Ctrl+U"),
            false,
            true,
            MenuAction::OpenDialog(DialogId::AutoUpdater),
        ),
        act(
            "GitHub Releases Page...",
            None,
            false,
            true,
            MenuAction::OpenGitHubSuffix("/releases"),
        ),
        PopupEntry::Separator,
        act(
            "About MHS Download Manager...",
            None,
            false,
            true,
            MenuAction::OpenDialog(DialogId::About),
        ),
    ]
}

fn build_registration_menu() -> Vec<PopupEntry> {
    vec![
        act(
            "Registration & License Status...",
            None,
            false,
            true,
            MenuAction::OpenDialog(DialogId::Registration),
        ),
        act(
            "View Open-Source MIT License...",
            None,
            false,
            true,
            MenuAction::OpenGitHubSuffix("/blob/main/LICENSE"),
        ),
        act(
            "Star & Support on GitHub...",
            None,
            false,
            true,
            MenuAction::OpenGitHubSuffix(""),
        ),
    ]
}

fn build_start_queue_entries(
    all_items: &[DownloadRowView],
    queues: &[crate::widgets::QueueDropdownItem],
) -> Vec<PopupEntry> {
    let mut out = Vec::new();
    for q in queues {
        let count = count_queue_items(all_items, &q.queue_name);
        let unit = if count == 1 { "file" } else { "files" };
        let run_suffix = if q.is_running {
            " \u{2014} Running"
        } else {
            ""
        };
        out.push(act(
            &format!("Start {} ({count} {unit}){run_suffix}", q.queue_name),
            None,
            q.is_running,
            true,
            MenuAction::StartQueue(q.queue_name.clone()),
        ));
    }
    if !queues.is_empty() {
        out.push(PopupEntry::Separator);
    }
    out.push(act(
        "Edit Queues in Scheduler...",
        None,
        false,
        true,
        MenuAction::OpenDialog(DialogId::Scheduler),
    ));
    out
}

fn build_stop_queue_entries(queues: &[crate::widgets::QueueDropdownItem]) -> Vec<PopupEntry> {
    let mut out = Vec::new();
    for q in queues {
        let suffix = if q.is_running { " (Running)" } else { "" };
        out.push(act(
            &format!("Stop {}{}", q.queue_name, suffix),
            None,
            false,
            true,
            MenuAction::StopQueue(q.queue_name.clone()),
        ));
    }
    if !queues.is_empty() {
        out.push(PopupEntry::Separator);
    }
    out.push(act(
        "Stop All Queues",
        None,
        false,
        true,
        MenuAction::StopAllQueues,
    ));
    out.push(act(
        "Edit Queues in Scheduler...",
        None,
        false,
        true,
        MenuAction::OpenDialog(DialogId::Scheduler),
    ));
    out
}

fn count_queue_items(all_items: &[DownloadRowView], queue_name: &str) -> usize {
    all_items
        .iter()
        .filter(|it| {
            (!it.queue_name.trim().is_empty() && it.queue_name.eq_ignore_ascii_case(queue_name))
                || (it.queue_name.trim().is_empty()
                    && it.status == DownloadStatus::Queued
                    && queue_name.eq_ignore_ascii_case("Main Download Queue"))
        })
        .count()
}

fn draw_footer_pill(
    draw_list: &mut DrawList,
    rect: RectF,
    text: &str,
    style: TextDrawStyle,
    fill: ColorToken,
    border: ColorToken,
    fg: ColorToken,
) {
    draw_list.fill_rounded_rect(rect, 9.0, fill);
    draw_list.stroke_rounded_rect(rect, 9.0, 1.0, border);
    draw_list.draw_text(rect, text, style, fg);
}

#[inline]
fn is_row_active(row: &DownloadRowView) -> bool {
    row.is_active
        || matches!(
            row.status,
            DownloadStatus::Downloading | DownloadStatus::Connecting | DownloadStatus::Rebuilding
        )
}

fn find_main_queue_mut(cfg: &mut AppConfig) -> Option<&mut mhs_core::models::QueueConfig> {
    if let Some(pos) = cfg
        .queues
        .iter()
        .position(|q| q.queue_name.eq_ignore_ascii_case("Main Download Queue"))
    {
        return cfg.queues.get_mut(pos);
    }
    cfg.queues.first_mut()
}

fn measure_approx_segoe_ui_dip(text: &str, font_size: f32, bold: bool) -> f32 {
    let scale = font_size / 12.0;
    let weight_mul = if bold { 1.07 } else { 1.0 };
    let mut sum = 0.0f32;
    for ch in text.chars() {
        let w = match ch {
            ' ' | '.' | ',' | ':' | ';' | '!' | '|' | '\'' | 'i' | 'l' | 'I' => 3.5,
            'j' | 't' | 'f' | 'r' | '(' | ')' | '[' | ']' | '-' | '/' => 4.5,
            'm' | 'w' | 'M' | 'W' => 9.5,
            'A'..='Z' => 7.6,
            '0'..='9' => 6.6,
            _ => 6.4,
        };
        sum += w;
    }
    (sum * scale * weight_mul).ceil()
}

fn extract_batch_urls_from_text(raw: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for token in raw.split_whitespace() {
        let cleaned = token.trim().trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '<' | '>' | '.' | ',' | ';' | '!' | '?' | ')' | ']' | '}'
            )
        });
        if cleaned.is_empty() || cleaned.chars().any(char::is_control) {
            continue;
        }
        let lower = cleaned.to_ascii_lowercase();
        let supported = lower.starts_with("http://")
            || lower.starts_with("https://")
            || lower.starts_with("ftp://")
            || lower.starts_with("ftps://")
            || lower.starts_with("magnet:?");
        if !supported {
            continue;
        }
        if validate_external_uri(cleaned, true).is_ok() && seen.insert(cleaned.to_ascii_lowercase())
        {
            out.push(cleaned.to_string());
        }
    }
    out
}

fn resolve_extension_dir() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let beside = dir.join("extension");
        if beside.is_dir() {
            return Some(beside);
        }
        if let Some(parent) = dir.parent() {
            let up = parent.join("extension");
            if up.is_dir() {
                return Some(up);
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let local = cwd.join("extension");
        if local.is_dir() {
            return Some(local);
        }
    }
    None
}

fn normalize_repo_slug(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("sshihabb007/MHS-DOWNLOAD-MANAGER") {
        return DEFAULT_UPDATE_REPO_SLUG;
    }
    let Some((owner, repo)) = trimmed.split_once('/') else {
        return DEFAULT_UPDATE_REPO_SLUG;
    };
    let valid_part = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    if valid_part(owner) && valid_part(repo) {
        trimmed
    } else {
        DEFAULT_UPDATE_REPO_SLUG
    }
}

/// Creation configuration for a real Win32 + Direct2D [`MainWindow`].
#[derive(Debug, Clone)]
pub struct MainWindowConfig {
    pub title: String,
    pub width_dip: f32,
    pub height_dip: f32,
    pub visible: bool,
    pub start_minimized: bool,
    pub prefer_warp: bool,
    pub enable_tray: bool,
    pub enable_drop_target: bool,
}

impl Default for MainWindowConfig {
    fn default() -> Self {
        Self {
            title: format!(
                "MHS Download Manager {} (Mehedi Hasan Shihab)",
                env!("CARGO_PKG_VERSION")
            ),
            width_dip: 1180.0,
            height_dip: 690.0,
            visible: true,
            start_minimized: false,
            prefer_warp: false,
            enable_tray: true,
            enable_drop_target: true,
        }
    }
}

enum DeferredWin32Op {
    ShowWindow {
        hwnd: HWND,
        cmd: SHOW_WINDOW_CMD,
        foreground: bool,
    },
    DropTargetVisible {
        hwnd: HWND,
        visible: bool,
    },
    TrayEnsureAdded,
    TrayTooltip(TrayIconSnapshot),
    TrayBalloon {
        snap: TrayIconSnapshot,
        title: String,
        body: String,
        is_error: bool,
    },
    TrayContextMenu(TrayIconSnapshot),
    ShellAction(ShellActionRequest),
    SetClipboard(String),
    BrowseFolder {
        hwnd: HWND,
        target_id: &'static str,
        initial_dir: String,
    },
    BrowseFile {
        hwnd: HWND,
        target_id: String,
        title: &'static str,
        extensions: &'static [&'static str],
    },
    SaveFile {
        hwnd: HWND,
        target_id: String,
        default_name: String,
        title: &'static str,
        extensions: &'static [&'static str],
    },
    ExportDownloadsFile {
        hwnd: HWND,
        ef2: bool,
    },
    ImportDownloadsFile {
        hwnd: HWND,
    },
    SyncGlobalHotkey {
        hwnd: HWND,
        spec: String,
    },
    TrimWorkingSet,
    PostQuit,
    Invalidate(HWND),
}

struct MainWindowInner {
    hwnd: HWND,
    live_hwnd: Arc<Mutex<isize>>,
    palette: ThemePaletteRuntime,
    controller: MainWindowController,
    latest_snapshot: Arc<UiSnapshot>,
    latest_config: Arc<AppConfig>,
    draw_list: DrawList,
    tray: Option<TrayIconController>,
    drop_target: Option<FloatingDropTarget>,
    drop_target_enabled: bool,
    prefer_warp: bool,
    last_synced_snapshot_gen: u64,
    last_synced_config_ptr: usize,
    dropped_inbox: Arc<Mutex<Vec<DroppedTarget>>>,
    clipboard_registered: bool,
    hotkey_registered: bool,
    registered_hotkey_spec: String,
    ole_drop_registered: bool,
    timer_running: bool,
    coalesce_timer_running: bool,
    needs_render: bool,
    exit_requested: bool,
    // Strictly ordered BEFORE `device` and `_ole_guard` so D2D/DXGI/DirectWrite COM interfaces
    // release completely before the D3D11/D2D device and `OleUninitialize`.
    brushes: BrushCache,
    fonts: FontCache,
    target: HwndRenderTarget,
    device: D2dDeviceManager,
    _ole_guard: super::OleInitGuard,
}

struct MainWindowCleanupGuard {
    hwnd: HWND,
    clipboard_registered: bool,
    hotkey_registered: bool,
    ole_drop_registered: bool,
    armed: bool,
}

impl Drop for MainWindowCleanupGuard {
    fn drop(&mut self) {
        if !self.armed || self.hwnd.is_invalid() {
            return;
        }
        if self.clipboard_registered {
            unsafe {
                let _ = RemoveClipboardFormatListener(self.hwnd);
            }
        }
        if self.hotkey_registered {
            unsafe {
                let _ = UnregisterHotKey(Some(self.hwnd), GLOBAL_HOTKEY_ID);
            }
        }
        if self.ole_drop_registered {
            unsafe {
                let _ = RevokeDragDrop(self.hwnd);
            }
        }
    }
}

/// Real Win32 borderless DWM + Direct2D 1.1 desktop main window hosting all widgets, tray icon,
/// floating drop target, OLE drag-and-drop, clipboard listener, and global hotkey.
pub struct MainWindow {
    inner: Rc<RefCell<MainWindowInner>>,
    chrome: ChromeWindow,
}

impl MainWindow {
    pub fn new(
        config: MainWindowConfig,
        app_cfg: &AppConfig,
        palette: ThemePaletteRuntime,
    ) -> MhsResult<Self> {
        let ole_guard = super::OleInitGuard::initialize();
        let device = D2dDeviceManager::new(config.prefer_warp)?;
        let actually_visible = config.visible && !config.start_minimized;
        let chrome_cfg = ChromeWindowConfig {
            title: config.title,
            width_dip: config.width_dip,
            height_dip: config.height_dip,
            min_width_dip: 930.0,
            min_height_dip: 540.0,
            visible: actually_visible,
            intercept_close: true,
            intercept_minimize: true,
            ..Default::default()
        };
        let mut chrome = ChromeWindow::new(chrome_cfg, palette.clone())?;
        let hwnd = chrome.hwnd();
        let mut rollback = MainWindowCleanupGuard {
            hwnd,
            clipboard_registered: false,
            hotkey_registered: false,
            ole_drop_registered: false,
            armed: true,
        };

        let (client_w, client_h, dpi) = chrome.client_size_and_dpi();
        let mut target = device.create_hwnd_target(hwnd, client_w, client_h, dpi)?;
        target.set_ui_scale(palette.scale_factor());
        let fonts = FontCache::from_device(&device);
        let brushes = BrushCache::new();
        let draw_list = DrawList::with_capacity(512, 8192, 256);

        let tray = if config.enable_tray {
            Some(TrayIconController::new(hwnd, true, actually_visible)?)
        } else {
            None
        };
        let drop_target = if config.enable_drop_target
            && app_cfg.show_floating_drop_target
            && (config.visible || config.start_minimized)
        {
            let mut dt = FloatingDropTarget::new(
                app_cfg.drop_target_x,
                app_cfg.drop_target_y,
                palette.clone(),
                config.prefer_warp,
            )?;
            dt.set_owner_hwnd(hwnd);
            dt.set_visible(true);
            Some(dt)
        } else {
            None
        };

        let clipboard_registered = unsafe { AddClipboardFormatListener(hwnd).is_ok() };
        rollback.clipboard_registered = clipboard_registered;
        let hotkey_registered = if let Some((mods, vk)) =
            parse_hotkey_spec(&app_cfg.global_hotkey_spec)
        {
            unsafe { RegisterHotKey(Some(hwnd), GLOBAL_HOTKEY_ID, mods | MOD_NOREPEAT, vk).is_ok() }
        } else {
            false
        };
        rollback.hotkey_registered = hotkey_registered;
        let registered_hotkey_spec = app_cfg.global_hotkey_spec.trim().to_string();

        let dropped_inbox = Arc::new(Mutex::new(Vec::new()));
        let inbox_cb = Arc::clone(&dropped_inbox);
        let wake_hwnd_val = hwnd.0 as isize;
        let ole_target: IDropTarget = GridDropTarget::new(Arc::new(move |targets| {
            inbox_cb
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(targets);
            if wake_hwnd_val != 0 {
                unsafe {
                    let h = HWND(wake_hwnd_val as *mut c_void);
                    if !h.is_invalid() {
                        let _ = PostMessageW(Some(h), WM_APP_SNAPSHOT, WPARAM(0), LPARAM(0));
                    }
                }
            }
        }))
        .into();
        let ole_drop_registered = unsafe { RegisterDragDrop(hwnd, &ole_target) }.is_ok();
        rollback.ole_drop_registered = ole_drop_registered;

        let mut controller = MainWindowController::new(app_cfg);
        controller.set_newest_first_default();
        controller.set_window_visibility(actually_visible, config.start_minimized);
        if let Some(existing_clip) = Win32Clipboard.get_text() {
            controller.last_clipboard_text = existing_clip.trim().to_string();
        }

        rollback.armed = false;
        let live_hwnd = Arc::new(Mutex::new(hwnd.0 as isize));

        controller
            .router
            .set_about_runtime_info(device.is_warp(), 0);
        let inner = Rc::new(RefCell::new(MainWindowInner {
            hwnd,
            live_hwnd,
            palette,
            controller,
            latest_snapshot: Arc::new(UiSnapshot::default()),
            latest_config: Arc::new(app_cfg.clone()),
            draw_list,
            tray,
            drop_target,
            drop_target_enabled: config.enable_drop_target,
            prefer_warp: config.prefer_warp,
            last_synced_snapshot_gen: 0,
            last_synced_config_ptr: 0,
            dropped_inbox,
            clipboard_registered,
            hotkey_registered,
            registered_hotkey_spec,
            ole_drop_registered,
            timer_running: false,
            coalesce_timer_running: false,
            needs_render: actually_visible,
            exit_requested: false,
            brushes,
            fonts,
            target,
            device,
            _ole_guard: ole_guard,
        }));

        let weak_inner: Weak<RefCell<MainWindowInner>> = Rc::downgrade(&inner);
        chrome.set_message_hook(Some(Rc::new(move |msg_hwnd, msg, wparam, lparam| {
            let strong = weak_inner.upgrade()?;
            let (result, ops) = {
                let Ok(mut st) = strong.try_borrow_mut() else {
                    return None;
                };
                let mut ops = Vec::new();
                let res = st.handle_win32_message(msg_hwnd, msg, wparam, lparam, &mut ops);
                (res, ops)
            };
            // `RefMut<MainWindowInner>` is completely dropped BEFORE any synchronous/nested Win32 calls.
            if !ops.is_empty() {
                execute_deferred_win32_ops(&strong, ops);
            }
            result
        })));

        Ok(Self { inner, chrome })
    }

    pub fn hwnd(&self) -> HWND {
        self.chrome.hwnd()
    }

    pub fn live_hwnd_handle(&self) -> Arc<Mutex<isize>> {
        Arc::clone(&self.inner.borrow().live_hwnd)
    }

    pub fn is_ole_drop_registered(&self) -> bool {
        self.inner.borrow().ole_drop_registered
    }

    pub fn needs_render(&self) -> bool {
        self.inner.borrow().needs_render
    }

    pub fn should_present_frame(&self) -> bool {
        let st = self.inner.borrow();
        st.needs_render && st.controller.visible && !st.controller.minimized
    }

    pub fn mark_needs_render(&mut self) {
        self.inner.borrow_mut().needs_render = true;
    }

    pub fn is_alive(&self) -> bool {
        self.chrome.is_alive()
    }

    pub fn is_visible(&self) -> bool {
        self.chrome.is_visible()
    }

    pub fn used_warp(&self) -> bool {
        self.inner.borrow().device.is_warp()
    }

    pub fn is_exit_requested(&self) -> bool {
        self.inner.borrow().exit_requested
    }

    pub fn request_exit(&mut self) {
        self.inner.borrow_mut().exit_requested = true;
    }

    pub fn set_standalone_progress_popups(&mut self, enabled: bool) {
        self.inner
            .borrow_mut()
            .controller
            .standalone_progress_popups = enabled;
    }

    pub fn take_standalone_options_request(&mut self) -> Option<Option<usize>> {
        self.inner
            .borrow_mut()
            .controller
            .take_standalone_options_request()
    }

    pub fn take_standalone_file_info_requests(&mut self) -> Vec<AddDownloadRequest> {
        self.inner
            .borrow_mut()
            .controller
            .take_standalone_file_info_requests()
    }

    pub fn take_standalone_batch_links_requests(&mut self) -> Vec<Vec<String>> {
        self.inner
            .borrow_mut()
            .controller
            .take_standalone_batch_links_requests()
    }

    pub fn take_standalone_torrent_requests(&mut self) -> Vec<String> {
        self.inner
            .borrow_mut()
            .controller
            .take_standalone_torrent_requests()
    }

    pub fn take_pending_balloon_action(&mut self) -> Option<TrayBalloonAction> {
        self.inner
            .borrow_mut()
            .controller
            .take_pending_balloon_action()
    }

    pub fn take_pending_reload_themes(&mut self) -> bool {
        self.inner
            .borrow_mut()
            .controller
            .take_pending_reload_themes()
    }

    pub fn show_tray_balloon(
        &mut self,
        title: &str,
        body: &str,
        is_error: bool,
        action: TrayBalloonAction,
    ) {
        let snap_opt = {
            let mut st = self.inner.borrow_mut();
            st.tray
                .as_mut()
                .and_then(|tray| tray.prepare_balloon_with_action(title, body, Some(action)))
        };
        if let Some(snap) = snap_opt {
            show_tray_balloon_unlocked(&snap, title, body, is_error);
        }
    }

    pub fn reload_available_themes(&mut self, names: Vec<String>) {
        self.inner
            .borrow_mut()
            .controller
            .reload_available_themes(names);
    }

    pub fn apply_language_and_theme(&mut self, lang_code: &str, palette: ThemePaletteRuntime) {
        self.inner.borrow_mut().controller.apply_language(lang_code);
        self.apply_theme(palette);
    }

    pub fn handle_ui_event(&mut self, ev: &mhs_app::UiEvent) -> bool {
        let (dirty, hwnd) = {
            let mut st = self.inner.borrow_mut();
            let dirty = st.controller.router.handle_ui_event(ev);
            if dirty {
                st.needs_render = true;
            }
            (dirty, st.hwnd)
        };
        if dirty && !hwnd.is_invalid() {
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        }
        dirty
    }

    pub fn open_crash_recovery(
        &mut self,
        items: Vec<DownloadRowView>,
        dirty_marker_path: String,
        summary: String,
    ) {
        let hwnd = {
            let mut st = self.inner.borrow_mut();
            st.controller.router.open_crash_recovery_with_summary(
                items,
                dirty_marker_path,
                summary,
            );
            st.needs_render = true;
            st.hwnd
        };
        if !hwnd.is_invalid() {
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        }
    }

    pub fn open_queue_countdown(&mut self, dialog: QueueCountdownDialog) {
        let hwnd = {
            let mut st = self.inner.borrow_mut();
            st.controller.router.open_queue_countdown(dialog);
            st.needs_render = true;
            st.hwnd
        };
        if !hwnd.is_invalid() {
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        }
    }

    pub fn apply_theme(&mut self, palette: ThemePaletteRuntime) {
        self.chrome.apply_theme(palette.clone());
        let hwnd = {
            let mut st = self.inner.borrow_mut();
            st.palette = palette.clone();
            st.target.set_ui_scale(palette.scale_factor());
            st.needs_render = true;
            if let Some(ref dt) = st.drop_target {
                let _ = dt.render_frame(&palette);
            }
            st.hwnd
        };
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }

    pub fn open_dialog(&mut self, id: DialogId, cfg: &AppConfig, row: Option<&DownloadRowView>) {
        let hwnd = {
            let mut st = self.inner.borrow_mut();
            st.controller.router.open(id, cfg, row);
            let pending = st.controller.router.take_pending_commands();
            st.controller.pending_commands.extend(pending);
            st.needs_render = true;
            st.hwnd
        };
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }

    pub fn open_updater(&mut self, info: UpdateCheckResult) {
        let hwnd = {
            let mut st = self.inner.borrow_mut();
            st.controller.router.open_updater(info);
            st.needs_render = true;
            st.hwnd
        };
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }

    pub fn open_updater_for_switch(&mut self, tag_name: &str, allow_reinstall: bool) {
        let hwnd = {
            let mut st = self.inner.borrow_mut();
            st.controller
                .router
                .open_updater_for_switch(tag_name, allow_reinstall);
            st.needs_render = true;
            st.hwnd
        };
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }

    pub fn open_add_url(&mut self, url: &str, cfg: &AppConfig) {
        self.open_add_url_with_overrides(url, None, None, cfg, None);
    }

    pub fn set_paths(&mut self, cfg: &AppConfig, base_dir: Option<&Path>) {
        let mut st = self.inner.borrow_mut();
        let root = default_downloads_root(cfg);
        st.controller
            .set_paths(root, base_dir.map(Path::to_path_buf));
    }

    pub fn open_add_url_with_overrides(
        &mut self,
        url: &str,
        save_dir: Option<&str>,
        file_name: Option<&str>,
        cfg: &AppConfig,
        base_dir: Option<&Path>,
    ) {
        let hwnd = {
            let mut st = self.inner.borrow_mut();
            let root = default_downloads_root(cfg);
            if let Some(dir) = base_dir {
                st.controller
                    .set_paths(root.clone(), Some(dir.to_path_buf()));
            }
            st.controller
                .router
                .open_add_url_with_overrides(cfg, url, &root, save_dir, file_name);
            st.needs_render = true;
            st.hwnd
        };
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }

    pub fn set_snapshot_and_config(&mut self, snapshot: Arc<UiSnapshot>, cfg: Arc<AppConfig>) {
        let mut st = self.inner.borrow_mut();
        st.latest_snapshot = snapshot;
        st.latest_config = cfg;
    }

    /// Syncs controller, tray tooltip, floating drop target, and timer policy from shared `Arc`s
    /// without cloning `UiSnapshot` or `AppConfig` and without presenting frames while hidden/minimized.
    pub fn sync_snapshot_arc(&mut self, snapshot: Arc<UiSnapshot>, cfg: Arc<AppConfig>) {
        let mut ops = Vec::new();
        {
            let mut st_guard = self.inner.borrow_mut();
            let st = &mut *st_guard;
            let snap_gen = snapshot.generation;
            let cfg_ptr = Arc::as_ptr(&cfg) as usize;
            st.latest_snapshot = Arc::clone(&snapshot);
            st.latest_config = Arc::clone(&cfg);
            let dir = st.controller.sync_from_snapshot(&snapshot, &cfg);
            st.last_synced_snapshot_gen = snap_gen;
            st.last_synced_config_ptr = cfg_ptr;
            let main_vis = st.controller.visible && !st.controller.minimized;
            if cfg.show_floating_drop_target {
                st.ensure_drop_target();
            }
            let dt_vis = st.drop_target.is_some() && cfg.show_floating_drop_target;
            st.controller.drop_target_state.visible = dt_vis;
            let unit = st.controller.speed_unit;
            if let Some(ref mut tray) = st.tray {
                tray.state.main_window_visible = main_vis;
                tray.state.set_drop_target_visible(dt_vis);
                if let Some(tip) = tray.prepare_tooltip_update(&snapshot, unit) {
                    ops.push(DeferredWin32Op::TrayTooltip(tip));
                }
            }
            let hwnd = st.hwnd;
            st.drain_drop_target_events(hwnd, &mut ops);
            if let Some(ref mut dt) = st.drop_target {
                dt.update_from_snapshot(&snapshot, unit, &st.palette);
            }
            if st.registered_hotkey_spec.trim() != cfg.global_hotkey_spec.trim() {
                ops.push(DeferredWin32Op::SyncGlobalHotkey {
                    hwnd,
                    spec: cfg.global_hotkey_spec.clone(),
                });
            }
            st.apply_timer_directive(dir);
            st.flush_controller_side_effects(hwnd, &mut ops);
            st.needs_render = true;
        };
        if !ops.is_empty() {
            execute_deferred_win32_ops(&self.inner, ops);
        }
    }

    /// Syncs controller, tray tooltip, floating drop target, and timer policy from `snapshot` + `cfg`
    /// without automatically presenting Direct2D frames while hidden or minimized.
    pub fn sync_snapshot_state(&mut self, snapshot: &UiSnapshot, cfg: &AppConfig) {
        self.sync_snapshot_arc(Arc::new(snapshot.clone()), Arc::new(cfg.clone()));
    }

    pub fn drain_engine_commands(&mut self) -> Vec<EngineCommand> {
        let mut ops = Vec::new();
        let cmds = {
            let mut st = self.inner.borrow_mut();
            let hwnd = st.hwnd;
            st.drain_dropped_inbox();
            st.drain_drop_target_events(hwnd, &mut ops);
            st.flush_controller_side_effects(hwnd, &mut ops);
            let mut cmds = st.controller.router.take_pending_commands();
            cmds.extend(std::mem::take(&mut st.controller.pending_commands));
            cmds
        };
        if !ops.is_empty() {
            execute_deferred_win32_ops(&self.inner, ops);
        }
        cmds
    }

    pub fn on_download_completed(&mut self, row: DownloadRowView, now: Instant) {
        let mut st = self.inner.borrow_mut();
        let cfg = Arc::clone(&st.latest_config);
        st.controller.on_download_completed(row, &cfg, now);
        st.sync_coalesce_timer();
    }

    pub fn snapshot_wakeup_hook(&self) -> mhs_app::SnapshotWakeupHook {
        let live_hwnd = Arc::clone(&self.inner.borrow().live_hwnd);
        Arc::new(move |_gen| {
            if let Ok(guard) = live_hwnd.lock()
                && *guard != 0
            {
                unsafe {
                    let hwnd = HWND(*guard as *mut c_void);
                    if !hwnd.is_invalid() {
                        let _ = PostMessageW(Some(hwnd), WM_APP_SNAPSHOT, WPARAM(0), LPARAM(0));
                    }
                }
            }
        })
    }

    pub fn show_and_activate(&mut self) {
        let hwnd = self.hwnd();
        {
            let mut st = self.inner.borrow_mut();
            let directive = st.controller.set_window_visibility(true, false);
            st.apply_timer_directive(directive);
            st.needs_render = true;
        }
        self.chrome.set_visible(true);
        unsafe {
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(hwnd);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }

    pub fn handle_chrome_actions(&mut self) {
        let actions = self.chrome.take_actions();
        let sys_keys = self.chrome.take_sys_key_events();
        let ime_events = self.chrome.take_ime_events();
        let mut ops = Vec::new();
        let mut resize_to: Option<(u32, u32, f32)> = None;
        let mut set_chrome_visible: Option<bool> = None;

        {
            let mut st = self.inner.borrow_mut();
            let hwnd = st.hwnd;
            let cfg = Arc::clone(&st.latest_config);

            for ev in sys_keys {
                if st.controller.handle_sys_key_down(ev, &cfg) {
                    st.needs_render = true;
                    ops.push(DeferredWin32Op::Invalidate(hwnd));
                }
            }
            for ev in &ime_events {
                if st.controller.handle_ime_event(ev) {
                    st.needs_render = true;
                    ops.push(DeferredWin32Op::Invalidate(hwnd));
                }
            }

            st.drain_drop_target_events(hwnd, &mut ops);
            if let Some(ref dt) = st.drop_target {
                let _ = dt.render_if_needed(&st.palette);
            }

            for action in actions {
                match action {
                    ChromeAction::BackgroundMinimize => {
                        set_chrome_visible = Some(false);
                        let dir = st.controller.set_window_visibility(false, false);
                        st.apply_timer_directive(dir);
                        ops.push(DeferredWin32Op::TrimWorkingSet);
                        let show_dt = st.latest_config.show_floating_drop_target;
                        if show_dt {
                            st.ensure_drop_target();
                        }
                        if let Some(ref mut dt) = st.drop_target {
                            let (dt_hwnd, dt_vis) = dt.prepare_visible(show_dt);
                            ops.push(DeferredWin32Op::DropTargetVisible {
                                hwnd: dt_hwnd,
                                visible: dt_vis,
                            });
                        }
                    }
                    ChromeAction::Minimize => {
                        if st.latest_config.minimize_to_tray && st.tray.is_some() {
                            set_chrome_visible = Some(false);
                            let dir = st.controller.set_window_visibility(false, false);
                            st.apply_timer_directive(dir);
                            ops.push(DeferredWin32Op::TrimWorkingSet);
                            let show_dt = st.latest_config.show_floating_drop_target;
                            if show_dt {
                                st.ensure_drop_target();
                            }
                            if let Some(ref mut dt) = st.drop_target {
                                let (dt_hwnd, dt_vis) = dt.prepare_visible(show_dt);
                                ops.push(DeferredWin32Op::DropTargetVisible {
                                    hwnd: dt_hwnd,
                                    visible: dt_vis,
                                });
                            }
                        } else {
                            let dir = st.controller.set_window_visibility(true, true);
                            st.apply_timer_directive(dir);
                            ops.push(DeferredWin32Op::ShowWindow {
                                hwnd: st.hwnd,
                                cmd: SW_MINIMIZE,
                                foreground: false,
                            });
                        }
                    }
                    ChromeAction::MaximizeRestore => {
                        let dir = st.controller.set_window_visibility(true, false);
                        st.apply_timer_directive(dir);
                        st.needs_render = true;
                        ops.push(DeferredWin32Op::Invalidate(st.hwnd));
                    }
                    ChromeAction::Close => {
                        if st.latest_config.close_to_tray && st.tray.is_some() {
                            set_chrome_visible = Some(false);
                            let dir = st.controller.set_window_visibility(false, false);
                            st.apply_timer_directive(dir);
                            ops.push(DeferredWin32Op::TrimWorkingSet);
                            if let Some(ref mut tray) = st.tray
                                && let Some(snap) = tray.prepare_balloon_with_action(
                                    "MHS Download Manager",
                                    "Running in the background system tray.",
                                    Some(TrayBalloonAction::RestoreMainWindow),
                                )
                            {
                                ops.push(DeferredWin32Op::TrayBalloon {
                                    snap,
                                    title: "MHS Download Manager".to_string(),
                                    body: "Running in the background system tray.".to_string(),
                                    is_error: false,
                                });
                            }
                        } else {
                            st.exit_requested = true;
                            ops.push(DeferredWin32Op::PostQuit);
                        }
                    }
                    ChromeAction::DpiChanged { .. } | ChromeAction::Resized { .. } => {
                        let (w, h, dpi) = self.chrome.client_size_and_dpi();
                        resize_to = Some((w, h, dpi));
                        st.needs_render = true;
                    }
                }
            }
            if let Some((w, h, dpi)) = resize_to
                && (st.target.width() != w
                    || st.target.height() != h
                    || (st.target.dpi() - dpi).abs() > 0.5)
            {
                let _ = st.target.resize(w, h, dpi);
            }
            st.flush_controller_side_effects(hwnd, &mut ops);
        }

        if let Some(vis) = set_chrome_visible {
            self.chrome.set_visible(vis);
        }
        if !ops.is_empty() {
            execute_deferred_win32_ops(&self.inner, ops);
        }
    }

    pub fn render_frame(&mut self, snapshot: &UiSnapshot, cfg: &AppConfig) -> MhsResult<()> {
        let (w, h, dpi) = self.chrome.client_size_and_dpi();
        let (res, tray_tip) = {
            let mut st = self.inner.borrow_mut();
            let mut tip = None;
            let res = st.render_snapshot(snapshot, cfg, &self.chrome, w, h, dpi, &mut tip);
            (res, tip)
        };
        if let Some(snap) = tray_tip {
            apply_tray_tooltip_unlocked(&snap);
        }
        res
    }

    pub fn render_latest(&mut self) -> MhsResult<()> {
        let (w, h, dpi) = self.chrome.client_size_and_dpi();
        let (res, tray_tip) = {
            let mut st = self.inner.borrow_mut();
            let snap = Arc::clone(&st.latest_snapshot);
            let cfg = Arc::clone(&st.latest_config);
            let mut tip = None;
            let res = st.render_snapshot(&snap, &cfg, &self.chrome, w, h, dpi, &mut tip);
            (res, tip)
        };
        if let Some(snap) = tray_tip {
            apply_tray_tooltip_unlocked(&snap);
        }
        res
    }
}

impl Drop for MainWindow {
    fn drop(&mut self) {
        self.chrome.set_message_hook(None);
        let cleanup = if let Ok(mut st) = self.inner.try_borrow_mut() {
            if let Ok(mut guard) = st.live_hwnd.lock() {
                *guard = 0;
            }
            let hwnd = st.hwnd;
            let timer_running = std::mem::take(&mut st.timer_running);
            let coalesce_timer_running = std::mem::take(&mut st.coalesce_timer_running);
            let clipboard_registered = std::mem::take(&mut st.clipboard_registered);
            let hotkey_registered = std::mem::take(&mut st.hotkey_registered);
            let ole_drop_registered = std::mem::take(&mut st.ole_drop_registered);
            st.brushes.clear();
            Some((
                hwnd,
                timer_running,
                coalesce_timer_running,
                clipboard_registered,
                hotkey_registered,
                ole_drop_registered,
                st.tray.take(),
                st.drop_target.take(),
            ))
        } else {
            None
        };
        // `RefMut<MainWindowInner>` is dropped BEFORE any Win32/OLE teardown calls that could
        // synchronously re-enter WndProc.
        if let Some((
            hwnd,
            timer_running,
            coalesce_timer_running,
            clipboard_registered,
            hotkey_registered,
            ole_drop_registered,
            old_tray,
            old_drop,
        )) = cleanup
        {
            if !hwnd.is_invalid() {
                if timer_running {
                    unsafe {
                        let _ = KillTimer(Some(hwnd), REPAINT_TIMER_ID);
                    }
                }
                if coalesce_timer_running {
                    unsafe {
                        let _ = KillTimer(Some(hwnd), COMPLETION_COALESCE_TIMER_ID);
                    }
                }
                if clipboard_registered {
                    unsafe {
                        let _ = RemoveClipboardFormatListener(hwnd);
                    }
                }
                if hotkey_registered {
                    unsafe {
                        let _ = UnregisterHotKey(Some(hwnd), GLOBAL_HOTKEY_ID);
                    }
                }
                if ole_drop_registered {
                    unsafe {
                        let _ = RevokeDragDrop(hwnd);
                    }
                }
            }
            drop(old_tray);
            drop(old_drop);
        }
    }
}

impl MainWindowInner {
    fn drain_dropped_inbox(&mut self) {
        let mut incoming =
            std::mem::take(&mut *self.dropped_inbox.lock().unwrap_or_else(|e| e.into_inner()));
        if let Some(ref dt) = self.drop_target {
            incoming.extend(dt.take_dropped_targets());
        }
        if !incoming.is_empty() {
            let cfg = Arc::clone(&self.latest_config);
            self.controller.handle_dropped_targets(incoming, &cfg);
            self.needs_render = true;
        }
    }

    fn drain_drop_target_events(&mut self, hwnd: HWND, ops: &mut Vec<DeferredWin32Op>) {
        let Some(ref mut dt) = self.drop_target else {
            return;
        };
        if let Some((nx, ny)) = dt.take_position_changed() {
            self.controller.drop_target_state.x = nx;
            self.controller.drop_target_state.y = ny;
            let mut updated = (*self.latest_config).clone();
            updated.drop_target_x = nx;
            updated.drop_target_y = ny;
            self.latest_config = Arc::new(updated.clone());
            self.controller.cached_cfg = updated.clone();
            self.controller
                .pending_commands
                .push(EngineCommand::update_config(updated));
        }
        if dt.take_hide_requested() {
            let (dt_hwnd, dt_vis) = dt.prepare_visible(false);
            ops.push(DeferredWin32Op::DropTargetVisible {
                hwnd: dt_hwnd,
                visible: dt_vis,
            });
            self.controller.drop_target_state.visible = false;
            if let Some(ref mut tray) = self.tray {
                tray.state.set_drop_target_visible(false);
            }
            let mut updated = (*self.latest_config).clone();
            updated.show_floating_drop_target = false;
            self.latest_config = Arc::new(updated.clone());
            self.controller.cached_cfg = updated.clone();
            self.controller
                .pending_commands
                .push(EngineCommand::update_config(updated));
            self.needs_render = true;
            ops.push(DeferredWin32Op::Invalidate(hwnd));
        }
        if dt.take_restore_requested() {
            let dir = self.controller.set_window_visibility(true, false);
            self.apply_timer_directive(dir);
            self.needs_render = true;
            ops.push(DeferredWin32Op::ShowWindow {
                hwnd,
                cmd: SW_RESTORE,
                foreground: true,
            });
            ops.push(DeferredWin32Op::Invalidate(hwnd));
        }
    }

    fn apply_timer_directive(&mut self, directive: RepaintTimerDirective) {
        if self.hwnd.is_invalid() {
            return;
        }
        match directive {
            RepaintTimerDirective::Start60Hz => {
                if !self.timer_running {
                    unsafe {
                        let _ =
                            SetTimer(Some(self.hwnd), REPAINT_TIMER_ID, REPAINT_INTERVAL_MS, None);
                    }
                    self.timer_running = true;
                }
            }
            RepaintTimerDirective::Stop => {
                if self.timer_running {
                    unsafe {
                        let _ = KillTimer(Some(self.hwnd), REPAINT_TIMER_ID);
                    }
                    self.timer_running = false;
                }
            }
            RepaintTimerDirective::Unchanged => {}
        }
    }

    fn sync_coalesce_timer(&mut self) {
        if self.hwnd.is_invalid() {
            return;
        }
        let need = self.controller.completion_coalescer.has_pending();
        if need && !self.coalesce_timer_running {
            unsafe {
                let _ = SetTimer(Some(self.hwnd), COMPLETION_COALESCE_TIMER_ID, 620, None);
            }
            self.coalesce_timer_running = true;
        } else if !need && self.coalesce_timer_running {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), COMPLETION_COALESCE_TIMER_ID);
            }
            self.coalesce_timer_running = false;
        }
    }

    fn ensure_drop_target(&mut self) -> Option<&mut FloatingDropTarget> {
        if self.drop_target.is_none() && self.drop_target_enabled {
            let x = self.latest_config.drop_target_x;
            let y = self.latest_config.drop_target_y;
            if let Ok(dt) = FloatingDropTarget::new(x, y, self.palette.clone(), self.prefer_warp) {
                dt.set_owner_hwnd(self.hwnd);
                self.drop_target = Some(dt);
            }
        }
        self.drop_target.as_mut()
    }

    fn flush_controller_side_effects(&mut self, hwnd: HWND, ops: &mut Vec<DeferredWin32Op>) {
        if let Some(txt) = self.controller.take_pending_clipboard_text() {
            ops.push(DeferredWin32Op::SetClipboard(txt));
        }
        if let Some(vis) = self.controller.take_pending_toggle_drop_target() {
            if let Some(ref mut tray) = self.tray {
                tray.state.set_drop_target_visible(vis);
            }
            if vis {
                self.ensure_drop_target();
            }
            if let Some(ref mut dt) = self.drop_target {
                let (dt_hwnd, dt_vis) = dt.prepare_visible(vis);
                ops.push(DeferredWin32Op::DropTargetVisible {
                    hwnd: dt_hwnd,
                    visible: dt_vis,
                });
            }
        }
        if let Some(target_id) = self.controller.take_pending_browse_folder_target() {
            ops.push(DeferredWin32Op::BrowseFolder {
                hwnd,
                target_id,
                initial_dir: self
                    .controller
                    .downloads_root
                    .to_string_lossy()
                    .into_owned(),
            });
        }
        if let Some((target_id, title, extensions)) =
            self.controller.take_pending_browse_file_target()
        {
            ops.push(DeferredWin32Op::BrowseFile {
                hwnd,
                target_id,
                title,
                extensions,
            });
        }
        if let Some((target_id, default_name, title, extensions)) =
            self.controller.take_pending_save_file_target()
        {
            ops.push(DeferredWin32Op::SaveFile {
                hwnd,
                target_id,
                default_name,
                title,
                extensions,
            });
        }
        if let Some(ef2) = self.controller.take_pending_export_file() {
            ops.push(DeferredWin32Op::ExportDownloadsFile { hwnd, ef2 });
        }
        if self.controller.take_pending_import_file() {
            ops.push(DeferredWin32Op::ImportDownloadsFile { hwnd });
        }
        if let Some(new_spec) = self.controller.take_pending_hotkey_spec_update() {
            ops.push(DeferredWin32Op::SyncGlobalHotkey {
                hwnd,
                spec: new_spec,
            });
        }
        if let Some(_size) = self.controller.take_pending_resized_client() {
            self.needs_render = true;
            ops.push(DeferredWin32Op::Invalidate(hwnd));
        }
        if let Some(action) = self.controller.take_pending_shell_action() {
            ops.push(DeferredWin32Op::ShellAction(action));
        } else if let Some(path) = self.controller.take_pending_shell_open() {
            ops.push(DeferredWin32Op::ShellAction(ShellActionRequest::OpenPath(
                path,
            )));
        }
        if self.controller.take_pending_minimize_to_tray() {
            let dir = self.controller.set_window_visibility(false, false);
            self.apply_timer_directive(dir);
            ops.push(DeferredWin32Op::ShowWindow {
                hwnd,
                cmd: SW_HIDE,
                foreground: false,
            });
            ops.push(DeferredWin32Op::TrimWorkingSet);
            let show_dt = self.latest_config.show_floating_drop_target;
            if show_dt {
                self.ensure_drop_target();
            }
            if let Some(ref mut dt) = self.drop_target {
                let (dt_hwnd, dt_vis) = dt.prepare_visible(show_dt);
                ops.push(DeferredWin32Op::DropTargetVisible {
                    hwnd: dt_hwnd,
                    visible: dt_vis,
                });
            }
        }
        if self.controller.take_pending_exit() {
            self.exit_requested = true;
            ops.push(DeferredWin32Op::PostQuit);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_snapshot(
        &mut self,
        snapshot: &UiSnapshot,
        cfg: &AppConfig,
        chrome: &ChromeWindow,
        client_w: u32,
        client_h: u32,
        dpi: f32,
        tray_tip_out: &mut Option<TrayIconSnapshot>,
    ) -> MhsResult<()> {
        let cfg_ptr = cfg as *const AppConfig as usize;
        if snapshot.generation == 0
            || self.last_synced_snapshot_gen != snapshot.generation
            || self.last_synced_config_ptr != cfg_ptr
        {
            let directive = self.controller.sync_from_snapshot(snapshot, cfg);
            self.apply_timer_directive(directive);
            self.last_synced_snapshot_gen = snapshot.generation;
            self.last_synced_config_ptr = cfg_ptr;
        }

        if let Some(ref mut tray) = self.tray {
            tray.state.main_window_visible = self.controller.visible && !self.controller.minimized;
            tray.state.set_drop_target_visible(
                self.drop_target.is_some() && cfg.show_floating_drop_target,
            );
            *tray_tip_out = tray.prepare_tooltip_update(snapshot, self.controller.speed_unit);
        }
        if let Some(ref mut dt) = self.drop_target {
            dt.update_from_snapshot(snapshot, self.controller.speed_unit, &self.palette);
        }

        if self.target.width() != client_w.max(1)
            || self.target.height() != client_h.max(1)
            || (self.target.dpi() - dpi).abs() > 0.5
            || !self.target.is_current(&self.device)
        {
            if !self.target.is_current(&self.device) {
                self.target = self
                    .device
                    .create_hwnd_target(self.hwnd, client_w, client_h, dpi)?;
            } else {
                self.target.resize(client_w, client_h, dpi)?;
            }
        }

        let ui_scale = self.palette.scale_factor();
        self.target.set_ui_scale(ui_scale);
        let scale = (sanitize_dpi(dpi) / DEFAULT_DPI) * ui_scale;
        let dip_bounds = RectF::new(
            0.0,
            0.0,
            (client_w as f32 / scale).max(160.0),
            (client_h as f32 / scale).max(120.0),
        );

        self.draw_list.clear();
        self.controller.build_draw_list(
            dip_bounds,
            snapshot,
            &self.palette,
            &mut self.draw_list,
        )?;

        self.target.begin_draw();
        self.target
            .clear(self.palette.color(ColorToken::BackgroundMain));
        render_draw_list(
            &self.draw_list,
            self.device.device_context(),
            &mut self.brushes,
            &mut self.fonts,
            &self.palette,
        )?;
        chrome.render_chrome(&self.device, &mut self.brushes, &mut self.fonts)?;

        let hr = self.target.end_draw_and_present(0)?;
        if self.device.handle_present_result(hr)? {
            self.brushes.clear();
            self.fonts = FontCache::from_device(&self.device);
            self.target = self
                .device
                .create_hwnd_target(self.hwnd, client_w, client_h, dpi)?;
            self.target.set_ui_scale(ui_scale);
        }
        self.needs_render = false;
        Ok(())
    }

    fn handle_win32_message(
        &mut self,
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        ops: &mut Vec<DeferredWin32Op>,
    ) -> Option<LRESULT> {
        if let Some(ref mut tray) = self.tray
            && tray.handle_taskbar_created(msg)
        {
            ops.push(DeferredWin32Op::TrayEnsureAdded);
            return Some(LRESULT(0));
        }

        match msg {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                unsafe {
                    let _ = BeginPaint(hwnd, &mut ps);
                    let _ = EndPaint(hwnd, &ps);
                }
                self.needs_render = true;
                None
            }
            WM_SIZE => {
                const SIZE_MINIMIZED: usize = 1;
                let minimized = wparam.0 == SIZE_MINIMIZED;
                if minimized && self.latest_config.minimize_to_tray && self.tray.is_some() {
                    let dir = self.controller.set_window_visibility(false, false);
                    self.apply_timer_directive(dir);
                    ops.push(DeferredWin32Op::ShowWindow {
                        hwnd,
                        cmd: SW_HIDE,
                        foreground: false,
                    });
                    ops.push(DeferredWin32Op::TrimWorkingSet);
                    let show_dt = self.latest_config.show_floating_drop_target;
                    if show_dt {
                        self.ensure_drop_target();
                    }
                    if let Some(ref mut dt) = self.drop_target {
                        let (dt_hwnd, dt_vis) = dt.prepare_visible(show_dt);
                        ops.push(DeferredWin32Op::DropTargetVisible {
                            hwnd: dt_hwnd,
                            visible: dt_vis,
                        });
                    }
                    return None;
                }
                let dir = self
                    .controller
                    .set_window_visibility(self.controller.visible, minimized);
                self.apply_timer_directive(dir);
                if !minimized && self.controller.visible {
                    self.needs_render = true;
                }
                None
            }
            WM_TIMER => {
                if wparam.0 == REPAINT_TIMER_ID {
                    if !self.controller.should_run_repaint_timer() {
                        self.apply_timer_directive(RepaintTimerDirective::Stop);
                    } else {
                        self.needs_render = true;
                    }
                    Some(LRESULT(0))
                } else if wparam.0 == COMPLETION_COALESCE_TIMER_ID {
                    let cfg = Arc::clone(&self.latest_config);
                    if self
                        .controller
                        .poll_completion_coalesce(&cfg, Instant::now())
                        .is_some()
                    {
                        self.needs_render = true;
                    }
                    self.sync_coalesce_timer();
                    Some(LRESULT(0))
                } else {
                    None
                }
            }
            WM_APP_SNAPSHOT => {
                self.drain_dropped_inbox();
                self.drain_drop_target_events(hwnd, ops);
                if let Some(ref dt) = self.drop_target {
                    let _ = dt.render_if_needed(&self.palette);
                }
                let cfg = Arc::clone(&self.latest_config);
                let snap = Arc::clone(&self.latest_snapshot);
                let cfg_ptr = Arc::as_ptr(&cfg) as usize;
                if snap.generation == 0
                    || self.last_synced_snapshot_gen != snap.generation
                    || self.last_synced_config_ptr != cfg_ptr
                {
                    let dir = self.controller.sync_from_snapshot(&snap, &cfg);
                    self.apply_timer_directive(dir);
                    self.last_synced_snapshot_gen = snap.generation;
                    self.last_synced_config_ptr = cfg_ptr;
                    if let Some(ref mut tray) = self.tray
                        && let Some(tip) =
                            tray.prepare_tooltip_update(&snap, self.controller.speed_unit)
                    {
                        ops.push(DeferredWin32Op::TrayTooltip(tip));
                    }
                }
                self.flush_controller_side_effects(hwnd, ops);
                self.needs_render = true;
                Some(LRESULT(0))
            }
            WM_APP_TRAY => {
                let event = (lparam.0 as u32) & 0xFFFF;
                if event == WM_LBUTTONDBLCLK {
                    let dir = self.controller.set_window_visibility(true, false);
                    self.apply_timer_directive(dir);
                    self.needs_render = true;
                    ops.push(DeferredWin32Op::ShowWindow {
                        hwnd,
                        cmd: SW_RESTORE,
                        foreground: true,
                    });
                    ops.push(DeferredWin32Op::Invalidate(hwnd));
                    Some(LRESULT(0))
                } else if event == NIN_BALLOONUSERCLICK {
                    let action = self
                        .tray
                        .as_mut()
                        .and_then(TrayIconController::take_last_balloon_action)
                        .unwrap_or(TrayBalloonAction::RestoreMainWindow);
                    match action {
                        TrayBalloonAction::RestoreMainWindow => {
                            let dir = self.controller.set_window_visibility(true, false);
                            self.apply_timer_directive(dir);
                            self.needs_render = true;
                            ops.push(DeferredWin32Op::ShowWindow {
                                hwnd,
                                cmd: SW_RESTORE,
                                foreground: true,
                            });
                            ops.push(DeferredWin32Op::Invalidate(hwnd));
                        }
                        TrayBalloonAction::OpenDownloadFolder(path) => {
                            let shell_req = if path.is_dir() {
                                ShellActionRequest::OpenFolder(path)
                            } else {
                                ShellActionRequest::RevealFileInFolder(path)
                            };
                            ops.push(DeferredWin32Op::ShellAction(shell_req));
                        }
                        other => {
                            self.controller.pending_balloon_action = Some(other);
                            let dir = self.controller.set_window_visibility(true, false);
                            self.apply_timer_directive(dir);
                            self.needs_render = true;
                            ops.push(DeferredWin32Op::ShowWindow {
                                hwnd,
                                cmd: SW_RESTORE,
                                foreground: true,
                            });
                            ops.push(DeferredWin32Op::Invalidate(hwnd));
                        }
                    }
                    Some(LRESULT(0))
                } else if event == WM_RBUTTONUP || event == WM_CONTEXTMENU {
                    if let Some(ref tray) = self.tray {
                        ops.push(DeferredWin32Op::TrayContextMenu(tray.snapshot()));
                    }
                    Some(LRESULT(0))
                } else {
                    None
                }
            }
            WM_CLIPBOARDUPDATE => {
                let mut clip = Win32Clipboard;
                if let Some(text) = clip.get_text() {
                    let cfg = Arc::clone(&self.latest_config);
                    let was_modal_open = self.controller.router.is_open();
                    if self.controller.handle_clipboard_text(&text, &cfg) {
                        let opened_embedded_modal =
                            !was_modal_open && self.controller.router.is_open();
                        self.needs_render = true;
                        if opened_embedded_modal {
                            let dir = self.controller.set_window_visibility(true, false);
                            self.apply_timer_directive(dir);
                            ops.push(DeferredWin32Op::ShowWindow {
                                hwnd,
                                cmd: SW_RESTORE,
                                foreground: true,
                            });
                        }
                        ops.push(DeferredWin32Op::Invalidate(hwnd));
                    }
                }
                Some(LRESULT(0))
            }
            WM_HOTKEY => {
                if wparam.0 as i32 == GLOBAL_HOTKEY_ID {
                    if self.controller.visible && !self.controller.minimized {
                        let dir = self.controller.set_window_visibility(false, false);
                        self.apply_timer_directive(dir);
                        ops.push(DeferredWin32Op::ShowWindow {
                            hwnd,
                            cmd: SW_HIDE,
                            foreground: false,
                        });
                        ops.push(DeferredWin32Op::TrimWorkingSet);
                        let show_dt = self.latest_config.show_floating_drop_target;
                        if let Some(ref mut dt) = self.drop_target {
                            let (dt_hwnd, dt_vis) = dt.prepare_visible(show_dt);
                            ops.push(DeferredWin32Op::DropTargetVisible {
                                hwnd: dt_hwnd,
                                visible: dt_vis,
                            });
                        }
                    } else {
                        let dir = self.controller.set_window_visibility(true, false);
                        self.apply_timer_directive(dir);
                        self.needs_render = true;
                        ops.push(DeferredWin32Op::ShowWindow {
                            hwnd,
                            cmd: SW_RESTORE,
                            foreground: true,
                        });
                        ops.push(DeferredWin32Op::Invalidate(hwnd));
                    }
                }
                Some(LRESULT(0))
            }
            WM_MOUSEMOVE => {
                let (dx, dy) = self.lparam_to_dip(lparam);
                if self.controller.handle_mouse_move(dx, dy) {
                    self.needs_render = true;
                    ops.push(DeferredWin32Op::Invalidate(hwnd));
                }
                self.flush_controller_side_effects(hwnd, ops);
                None
            }
            WM_LBUTTONDOWN => {
                let (dx, dy) = self.lparam_to_dip(lparam);
                let cfg = Arc::clone(&self.latest_config);
                let mods = current_modifiers();
                if self.controller.handle_left_click(dx, dy, mods, &cfg) {
                    self.needs_render = true;
                    ops.push(DeferredWin32Op::Invalidate(hwnd));
                }
                self.flush_controller_side_effects(hwnd, ops);
                Some(LRESULT(0))
            }
            WM_RBUTTONUP => {
                let (dx, dy) = self.lparam_to_dip(lparam);
                let cfg = Arc::clone(&self.latest_config);
                if self.controller.handle_right_click(dx, dy, &cfg) {
                    self.needs_render = true;
                    ops.push(DeferredWin32Op::Invalidate(hwnd));
                }
                Some(LRESULT(0))
            }
            WM_CONTEXTMENU => {
                if lparam.0 == -1 {
                    let cfg = Arc::clone(&self.latest_config);
                    if self.controller.handle_context_menu_key(&cfg) {
                        self.needs_render = true;
                        ops.push(DeferredWin32Op::Invalidate(hwnd));
                        return Some(LRESULT(0));
                    }
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let (dx, dy) = self.lparam_to_dip(lparam);
                if self.controller.handle_left_up(dx, dy) {
                    self.needs_render = true;
                    ops.push(DeferredWin32Op::Invalidate(hwnd));
                }
                None
            }
            WM_LBUTTONDBLCLK => {
                let (dx, dy) = self.lparam_to_dip(lparam);
                let cfg = Arc::clone(&self.latest_config);
                if self.controller.handle_double_click(dx, dy, &cfg) {
                    self.needs_render = true;
                    ops.push(DeferredWin32Op::Invalidate(hwnd));
                }
                self.flush_controller_side_effects(hwnd, ops);
                Some(LRESULT(0))
            }
            WM_MOUSEWHEEL => {
                let delta = (((wparam.0 >> 16) & 0xFFFF) as u16) as i16;
                let pos = self.controller.last_mouse_pos;
                if self
                    .controller
                    .handle_wheel_at(f32::from(delta) / 120.0, pos.x, pos.y)
                {
                    self.needs_render = true;
                    ops.push(DeferredWin32Op::Invalidate(hwnd));
                }
                Some(LRESULT(0))
            }
            WM_KEYDOWN => {
                let vk = (wparam.0 & 0xFFFF) as u16;
                let cfg = Arc::clone(&self.latest_config);
                let mods = current_modifiers();
                let shift = is_shift_down();
                let was_open = self.controller.router.is_open();
                let dirty = self.controller.handle_key_down(vk, mods, shift, &cfg);
                if dirty {
                    self.needs_render = true;
                    ops.push(DeferredWin32Op::Invalidate(hwnd));
                }
                self.flush_controller_side_effects(hwnd, ops);
                if dirty || was_open {
                    Some(LRESULT(0))
                } else {
                    None
                }
            }
            WM_CHAR => {
                if let Some(ch) = char::from_u32((wparam.0 & 0xFFFF) as u32)
                    && self.controller.handle_char(ch)
                {
                    self.needs_render = true;
                    ops.push(DeferredWin32Op::Invalidate(hwnd));
                    return Some(LRESULT(0));
                }
                None
            }
            WM_CLOSE => None,
            _ => None,
        }
    }

    fn dispatch_tray_menu_command(
        &mut self,
        hwnd: HWND,
        cmd: TrayMenuCommand,
        ops: &mut Vec<DeferredWin32Op>,
    ) {
        let cfg = Arc::clone(&self.latest_config);
        match cmd {
            TrayMenuCommand::ShowHide => {
                if self.controller.visible && !self.controller.minimized {
                    let dir = self.controller.set_window_visibility(false, false);
                    self.apply_timer_directive(dir);
                    ops.push(DeferredWin32Op::ShowWindow {
                        hwnd,
                        cmd: SW_HIDE,
                        foreground: false,
                    });
                } else {
                    let dir = self.controller.set_window_visibility(true, false);
                    self.apply_timer_directive(dir);
                    self.needs_render = true;
                    ops.push(DeferredWin32Op::ShowWindow {
                        hwnd,
                        cmd: SW_RESTORE,
                        foreground: true,
                    });
                }
            }
            TrayMenuCommand::AddUrl => {
                self.controller
                    .router
                    .open(DialogId::AddDownload, &cfg, None);
                let dir = self.controller.set_window_visibility(true, false);
                self.apply_timer_directive(dir);
                self.needs_render = true;
                ops.push(DeferredWin32Op::ShowWindow {
                    hwnd,
                    cmd: SW_RESTORE,
                    foreground: true,
                });
            }
            TrayMenuCommand::ToggleDropTarget => {
                let next_vis = !cfg.show_floating_drop_target;
                self.controller.drop_target_state.visible = next_vis;
                if let Some(ref mut tray) = self.tray {
                    tray.state.set_drop_target_visible(next_vis);
                }
                if next_vis {
                    self.ensure_drop_target();
                }
                if let Some(ref mut dt) = self.drop_target {
                    let (dt_hwnd, vis) = dt.prepare_visible(next_vis);
                    ops.push(DeferredWin32Op::DropTargetVisible {
                        hwnd: dt_hwnd,
                        visible: vis,
                    });
                }
                let mut updated = (*cfg).clone();
                updated.show_floating_drop_target = next_vis;
                self.latest_config = Arc::new(updated.clone());
                self.controller.cached_cfg = updated.clone();
                self.controller
                    .pending_commands
                    .push(EngineCommand::update_config(updated));
            }
            TrayMenuCommand::StartMainQueue => {
                self.controller
                    .pending_commands
                    .push(EngineCommand::StartQueue {
                        queue_name: "Main Download Queue".to_string(),
                    });
            }
            TrayMenuCommand::StopAll => {
                self.controller.pending_commands.push(EngineCommand::Pause {
                    target: "all".to_string(),
                });
                self.controller
                    .pending_commands
                    .push(EngineCommand::StopQueue {
                        queue_name: "all".to_string(),
                    });
            }
            TrayMenuCommand::TellAFriend => {
                self.controller
                    .router
                    .open(DialogId::TellAFriend, &cfg, None);
                let dir = self.controller.set_window_visibility(true, false);
                self.apply_timer_directive(dir);
                self.needs_render = true;
                ops.push(DeferredWin32Op::ShowWindow {
                    hwnd,
                    cmd: SW_RESTORE,
                    foreground: true,
                });
            }
            TrayMenuCommand::CheckUpdates => {
                self.controller
                    .pending_commands
                    .push(EngineCommand::CheckForUpdates { force: true });
                self.controller
                    .router
                    .open(DialogId::AutoUpdater, &cfg, None);
                let dir = self.controller.set_window_visibility(true, false);
                self.apply_timer_directive(dir);
                self.needs_render = true;
                ops.push(DeferredWin32Op::ShowWindow {
                    hwnd,
                    cmd: SW_RESTORE,
                    foreground: true,
                });
            }
            TrayMenuCommand::About => {
                self.controller.router.open(DialogId::About, &cfg, None);
                let dir = self.controller.set_window_visibility(true, false);
                self.apply_timer_directive(dir);
                self.needs_render = true;
                ops.push(DeferredWin32Op::ShowWindow {
                    hwnd,
                    cmd: SW_RESTORE,
                    foreground: true,
                });
            }
            TrayMenuCommand::Exit => {
                self.exit_requested = true;
                ops.push(DeferredWin32Op::PostQuit);
            }
        }
        ops.push(DeferredWin32Op::Invalidate(hwnd));
    }

    fn lparam_to_dip(&self, lparam: LPARAM) -> (f32, f32) {
        let px_x = ((lparam.0 as usize & 0xFFFF) as u16) as i16 as f32;
        let px_y = (((lparam.0 as usize >> 16) & 0xFFFF) as u16) as i16 as f32;
        let scale = (sanitize_dpi(self.target.dpi()) / DEFAULT_DPI) * self.palette.scale_factor();
        (px_x / scale.max(0.5), px_y / scale.max(0.5))
    }
}

fn execute_deferred_win32_ops(inner: &Rc<RefCell<MainWindowInner>>, ops: Vec<DeferredWin32Op>) {
    let mut pending = ops;
    let mut idx = 0;
    while idx < pending.len() {
        let op = std::mem::replace(&mut pending[idx], DeferredWin32Op::PostQuit);
        match op {
            DeferredWin32Op::ShowWindow {
                hwnd,
                cmd,
                foreground,
            } => {
                if !hwnd.is_invalid() {
                    unsafe {
                        let _ = ShowWindow(hwnd, cmd);
                        if foreground && cmd != SW_HIDE {
                            let _ = SetForegroundWindow(hwnd);
                        } else if cmd == SW_SHOW {
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        }
                    }
                }
            }
            DeferredWin32Op::DropTargetVisible { hwnd, visible } => {
                show_drop_target_unlocked(hwnd, visible);
            }
            DeferredWin32Op::TrayEnsureAdded => {
                let snap = inner
                    .try_borrow()
                    .ok()
                    .and_then(|st| st.tray.as_ref().map(TrayIconController::snapshot));
                if let Some(s) = snap {
                    let added = ensure_tray_added_unlocked(&s);
                    if let Ok(mut st) = inner.try_borrow_mut()
                        && let Some(ref mut tray) = st.tray
                    {
                        tray.mark_added(added);
                    }
                }
            }
            DeferredWin32Op::TrayTooltip(snap) => {
                apply_tray_tooltip_unlocked(&snap);
            }
            DeferredWin32Op::TrayBalloon {
                snap,
                title,
                body,
                is_error,
            } => {
                show_tray_balloon_unlocked(&snap, &title, &body, is_error);
            }
            DeferredWin32Op::TrayContextMenu(snap) => {
                if let Some(cmd) = show_tray_context_menu_unlocked(snap.hwnd, &snap.entries, None) {
                    let mut followups = Vec::new();
                    if let Ok(mut st) = inner.try_borrow_mut() {
                        st.dispatch_tray_menu_command(snap.hwnd, cmd, &mut followups);
                    }
                    pending.extend(followups);
                }
            }
            DeferredWin32Op::ShellAction(action) => {
                execute_shell_action_unlocked(&action);
            }
            DeferredWin32Op::SetClipboard(txt) => {
                let mut clip = Win32Clipboard;
                let _ = clip.set_text(&txt);
            }
            DeferredWin32Op::BrowseFolder {
                hwnd,
                target_id,
                initial_dir,
            } => {
                if let Some(dir) = browse_folder_blocking(hwnd, &initial_dir)
                    && let Ok(mut st) = inner.try_borrow_mut()
                    && st.controller.router.apply_browse_result(target_id, &dir)
                {
                    st.needs_render = true;
                    pending.push(DeferredWin32Op::Invalidate(hwnd));
                }
            }
            DeferredWin32Op::BrowseFile {
                hwnd,
                target_id,
                title,
                extensions,
            } => {
                if let Some(path) = open_file_dialog(hwnd, title, title, extensions)
                    && let Ok(mut st) = inner.try_borrow_mut()
                    && st
                        .controller
                        .router
                        .apply_browse_file_result(&target_id, &path)
                {
                    st.needs_render = true;
                    pending.push(DeferredWin32Op::Invalidate(hwnd));
                }
            }
            DeferredWin32Op::SaveFile {
                hwnd,
                target_id,
                default_name,
                title,
                extensions,
            } => {
                if let Some(path) = save_file_dialog(hwnd, title, &default_name, title, extensions)
                    && let Ok(mut st) = inner.try_borrow_mut()
                    && st
                        .controller
                        .router
                        .apply_save_file_result(&target_id, &path)
                {
                    st.needs_render = true;
                    pending.push(DeferredWin32Op::Invalidate(hwnd));
                }
            }
            DeferredWin32Op::ExportDownloadsFile { hwnd, ef2 } => {
                let (title, default_name, filter_label, exts): (&str, &str, &str, &[&str]) = if ef2
                {
                    (
                        "Export Downloads to IDM (.ef2)",
                        "mhs_downloads.ef2",
                        "IDM Export Files (*.ef2)",
                        &["*.ef2"],
                    )
                } else {
                    (
                        "Export Downloads to Text (.txt)",
                        "mhs_downloads.txt",
                        "Text Files (*.txt)",
                        &["*.txt"],
                    )
                };
                if let Some(path) = save_file_dialog(hwnd, title, default_name, filter_label, exts)
                {
                    let items: Vec<DownloadRowView> = inner
                        .try_borrow()
                        .map(|st| st.controller.cached_all_items.clone())
                        .unwrap_or_default();
                    let public_rows: Vec<&DownloadRowView> = items
                        .iter()
                        .filter(|r| !r.is_private && !r.url.trim().is_empty())
                        .collect();
                    let payload = if ef2 {
                        let entries: Vec<Ef2Entry> = public_rows
                            .iter()
                            .map(|r| Ef2Entry {
                                url: r.url.clone(),
                                referer: r.referer.clone(),
                                ..Default::default()
                            })
                            .collect();
                        export_ef2(&entries)
                    } else {
                        public_rows
                            .iter()
                            .map(|r| r.url.trim())
                            .collect::<Vec<_>>()
                            .join("\r\n")
                    };
                    let msg = match std::fs::write(&path, payload.as_bytes()) {
                        Ok(()) => format!("Exported {} item(s) to {path}", public_rows.len()),
                        Err(e) => format!("Export failed: {e}"),
                    };
                    if let Ok(mut st) = inner.try_borrow_mut() {
                        st.controller.status_message = msg;
                        st.needs_render = true;
                        pending.push(DeferredWin32Op::Invalidate(hwnd));
                    }
                }
            }
            DeferredWin32Op::ImportDownloadsFile { hwnd } => {
                if let Some(path) = open_file_dialog(
                    hwnd,
                    "Import Downloads (.ef2 / .txt)",
                    "Export / Text Files (*.ef2; *.txt)",
                    &["*.ef2", "*.txt"],
                ) {
                    let parsed_res = match std::fs::metadata(&path) {
                        Ok(meta) if meta.len() <= MAX_EF2_BYTES as u64 => std::fs::read(&path)
                            .map_err(|e| format!("Import failed: {e}"))
                            .and_then(|bytes| {
                                parse_ef2(&bytes).map_err(|e| format!("Import parse failed: {e}"))
                            }),
                        Ok(_) => Err("Import failed: file exceeds 16 MiB limit".to_string()),
                        Err(e) => Err(format!("Import failed: {e}")),
                    };
                    if let Ok(mut st) = inner.try_borrow_mut() {
                        match parsed_res {
                            Ok(entries) if entries.is_empty() => {
                                st.controller.status_message =
                                    "No supported URLs found in import file".to_string();
                            }
                            Ok(entries) => {
                                let count = entries.len();
                                let links: Vec<BatchLinkEntry> = entries
                                    .into_iter()
                                    .map(|e| BatchLinkEntry {
                                        url: e.url,
                                        referer: e.referer,
                                        ..Default::default()
                                    })
                                    .collect();
                                st.controller
                                    .pending_commands
                                    .push(EngineCommand::add_batch(BatchCaptureRequest {
                                        links,
                                        start_immediately: true,
                                        ..Default::default()
                                    }));
                                st.controller.status_message =
                                    format!("Imported {count} URL(s) from {path}");
                            }
                            Err(err_msg) => {
                                st.controller.status_message = err_msg;
                            }
                        }
                        st.needs_render = true;
                        pending.push(DeferredWin32Op::Invalidate(hwnd));
                    }
                }
            }
            DeferredWin32Op::SyncGlobalHotkey { hwnd, spec } => {
                if !hwnd.is_invalid() {
                    let was_registered = inner
                        .try_borrow()
                        .map(|st| st.hotkey_registered)
                        .unwrap_or(false);
                    if was_registered {
                        unsafe {
                            let _ = UnregisterHotKey(Some(hwnd), GLOBAL_HOTKEY_ID);
                        }
                    }
                    let registered = if let Some((mods, vk)) = parse_hotkey_spec(&spec) {
                        unsafe {
                            RegisterHotKey(Some(hwnd), GLOBAL_HOTKEY_ID, mods | MOD_NOREPEAT, vk)
                                .is_ok()
                        }
                    } else {
                        false
                    };
                    if let Ok(mut st) = inner.try_borrow_mut() {
                        st.hotkey_registered = registered;
                        st.registered_hotkey_spec = spec.trim().to_string();
                    }
                }
            }
            DeferredWin32Op::TrimWorkingSet => {
                trim_working_set_unlocked();
            }
            DeferredWin32Op::PostQuit => unsafe {
                PostQuitMessage(0);
            },
            DeferredWin32Op::Invalidate(hwnd) => {
                if !hwnd.is_invalid() {
                    unsafe {
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                }
            }
        }
        idx += 1;
    }
}

pub(crate) fn execute_shell_action_unlocked(action: &ShellActionRequest) {
    match action {
        ShellActionRequest::OpenPath(p) => {
            if open_file_default(p).is_err() {
                open_shell_path_unlocked(p);
            }
        }
        ShellActionRequest::OpenFolder(p) => {
            open_shell_path_unlocked(p);
        }
        ShellActionRequest::RevealFileInFolder(p) => {
            if reveal_file_in_explorer(p).is_err() {
                let fallback = p.parent().unwrap_or(p.as_path());
                open_shell_path_unlocked(fallback);
            }
        }
        ShellActionRequest::StartDragOut(paths) => {
            let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
            if !refs.is_empty() {
                let _ = start_file_drag_out(&refs);
            }
        }
        ShellActionRequest::OpenWith(p) => {
            let Some(s) = p.to_str() else {
                return;
            };
            if s.trim().is_empty()
                || s.chars().any(char::is_control)
                || s.contains('"')
                || is_unc_or_device_path(s)
            {
                return;
            }
            let Some(rundll32_path) = resolve_system32_exe("rundll32.exe") else {
                return;
            };
            let wide_exe = crate::font_cache::to_wide_null(&rundll32_path);
            let args = format!("shell32.dll,OpenAs_RunDLL {s}");
            let wide_args = crate::font_cache::to_wide_null(&args);
            unsafe {
                let _ = ShellExecuteW(
                    None,
                    w!("open"),
                    PCWSTR(wide_exe.as_ptr()),
                    PCWSTR(wide_args.as_ptr()),
                    PCWSTR::null(),
                    SW_SHOWNORMAL,
                );
            }
        }
        ShellActionRequest::OpenExternalUrl(url) => {
            if validate_external_uri(url, false).is_err() {
                return;
            }
            let wide = crate::font_cache::to_wide_null(url);
            unsafe {
                let _ = ShellExecuteW(
                    None,
                    w!("open"),
                    PCWSTR(wide.as_ptr()),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    SW_SHOWNORMAL,
                );
            }
        }
    }
}

fn resolve_system32_exe(exe_name: &str) -> Option<String> {
    let mut buf = vec![0u16; 260];
    loop {
        let len = unsafe {
            windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW(
                buf.as_mut_ptr(),
                u32::try_from(buf.len()).ok()?,
            )
        } as usize;
        if len == 0 {
            return None;
        }
        if len < buf.len() {
            let dir = String::from_utf16(&buf[..len]).ok()?;
            let trimmed = dir.trim_end_matches('\\');
            if trimmed.is_empty() {
                return None;
            }
            return Some(format!("{trimmed}\\{exe_name}"));
        }
        if len > 32_768 {
            return None;
        }
        buf.resize(len, 0);
    }
}

fn open_shell_path_unlocked(path: &Path) {
    let Some(s) = path.to_str() else {
        return;
    };
    if s.trim().is_empty() || s.chars().any(char::is_control) || is_unc_or_device_path(s) {
        return;
    }
    let wide = crate::font_cache::to_wide_null(s);
    unsafe {
        let _ = ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

fn current_modifiers() -> GridKeyModifiers {
    unsafe {
        let ctrl =
            (windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState(0x11) as u16 & 0x8000) != 0;
        let shift =
            (windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState(0x10) as u16 & 0x8000) != 0;
        GridKeyModifiers { ctrl, shift }
    }
}

fn is_shift_down() -> bool {
    unsafe { (windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState(0x10) as u16 & 0x8000) != 0 }
}

fn parse_speed_unit(raw: &str) -> SpeedUnit {
    if normalize_speed_unit(raw) == SPEED_UNIT_BITS_PER_SEC {
        SpeedUnit::MegaBitsPerSec
    } else {
        SpeedUnit::MegaBytesPerSec
    }
}

fn default_downloads_root(cfg: &AppConfig) -> PathBuf {
    if let Some(cat) = cfg
        .categories
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case("General"))
        && !cat.default_folder.trim().is_empty()
    {
        return PathBuf::from(cat.default_folder.trim());
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        return PathBuf::from(profile).join("Downloads");
    }
    PathBuf::from("Downloads")
}

fn is_completion_popup_snoozed(cfg: &AppConfig) -> bool {
    let snooze = cfg.complete_dialog_snooze_until_utc.trim();
    if snooze.is_empty() {
        return false;
    }
    if snooze.eq_ignore_ascii_case("RESTART") {
        return true;
    }
    DateTime::parse_from_rfc3339(snooze).is_ok_and(|dt| dt.with_timezone(&Utc) > Utc::now())
}

fn first_navigable_entry(entries: &[PopupEntry]) -> Option<usize> {
    entries.iter().position(|e| match e {
        PopupEntry::Action { enabled, .. } | PopupEntry::Submenu { enabled, .. } => *enabled,
        PopupEntry::Separator => false,
    })
}

fn step_navigable_entry(
    entries: &[PopupEntry],
    current: Option<usize>,
    forward: bool,
) -> Option<usize> {
    if entries.is_empty() {
        return None;
    }
    let len = entries.len();
    let start = match current {
        Some(idx) if forward => (idx + 1) % len,
        Some(idx) => (idx + len - 1) % len,
        None if forward => 0,
        None => len - 1,
    };
    for offset in 0..len {
        let i = if forward {
            (start + offset) % len
        } else {
            (start + len - offset) % len
        };
        let enabled = match &entries[i] {
            PopupEntry::Action { enabled, .. } | PopupEntry::Submenu { enabled, .. } => *enabled,
            PopupEntry::Separator => false,
        };
        if enabled {
            return Some(i);
        }
    }
    None
}

fn resolve_row_file_path(row: &DownloadRowView, fallback_root: &Path) -> Option<PathBuf> {
    let name = row.file_name.trim();
    if name.is_empty() {
        return None;
    }
    let dir_str = row.save_directory.trim();
    let target = if !dir_str.is_empty() && !is_unc_or_device_path(dir_str) {
        Path::new(dir_str).join(name)
    } else {
        fallback_root.join(name)
    };
    if target
        .to_str()
        .is_some_and(|s| !s.chars().any(char::is_control) && !is_unc_or_device_path(s))
    {
        Some(target)
    } else {
        None
    }
}

fn category_folder_for_filter(
    filter: SidebarFilterId,
    cfg: &AppConfig,
    fallback_root: &Path,
) -> PathBuf {
    let cat_name = match filter {
        SidebarFilterId::Compressed => Some("Compressed"),
        SidebarFilterId::Documents => Some("Documents"),
        SidebarFilterId::Audio => Some("Music"),
        SidebarFilterId::Programs => Some("Programs"),
        SidebarFilterId::Video => Some("Video"),
        SidebarFilterId::Torrents => Some("Torrents"),
        _ => None,
    };
    if let Some(target_name) = cat_name
        && let Some(cat) = cfg
            .categories
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(target_name))
    {
        let trimmed = cat.default_folder.trim();
        if !trimmed.is_empty() && !is_unc_or_device_path(trimmed) {
            return PathBuf::from(trimmed);
        }
    }
    fallback_root.to_path_buf()
}

fn trim_working_set_unlocked() {
    unsafe {
        let proc_handle = GetCurrentProcess();
        let _ = EmptyWorkingSet(proc_handle);
    }
}

fn wildcard_match_ci(pattern: &str, text: &str) -> bool {
    let p: Vec<u8> = pattern.bytes().map(|b| b.to_ascii_lowercase()).collect();
    let t: Vec<u8> = text.bytes().map(|b| b.to_ascii_lowercase()).collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

fn is_clipboard_url_excluded(full_url: &str, host: &str, cfg: &AppConfig) -> bool {
    let host_trimmed = host.trim();
    if !host_trimmed.is_empty() {
        for raw_pat in cfg
            .excluded_sites_space_separated
            .split(|c: char| c.is_ascii_whitespace() || c == ',' || c == ';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if wildcard_match_ci(raw_pat, host_trimmed) {
                return true;
            }
            if let Some(stripped) = raw_pat.strip_prefix("*.")
                && host_trimmed.eq_ignore_ascii_case(stripped)
            {
                return true;
            }
        }
    }
    for raw_pat in cfg
        .excluded_addresses_space_separated
        .split(|c: char| c.is_ascii_whitespace() || c == ',' || c == ';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if raw_pat.contains('*') || raw_pat.contains('?') {
            if wildcard_match_ci(raw_pat, full_url) {
                return true;
            }
        } else if full_url
            .to_ascii_lowercase()
            .contains(&raw_pat.to_ascii_lowercase())
        {
            return true;
        }
    }
    false
}

fn clipboard_matches_extension_filter(path: &str, extensions_csv: &str) -> bool {
    let filter_trimmed = extensions_csv.trim();
    if filter_trimmed.is_empty() {
        return true;
    }
    let last_seg = path.rsplit('/').next().unwrap_or("");
    let Some((_, ext)) = last_seg.rsplit_once('.') else {
        return false;
    };
    let ext_lower = ext.to_ascii_lowercase();
    filter_trimmed
        .split(|c: char| c.is_ascii_whitespace() || c == ',' || c == ';')
        .map(|s| s.trim().trim_start_matches('.'))
        .filter(|s| !s.is_empty())
        .any(|allowed| wildcard_match_ci(allowed, &ext_lower))
}

fn parse_hotkey_spec(spec: &str) -> Option<(HOT_KEY_MODIFIERS, u32)> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut mods = HOT_KEY_MODIFIERS(0);
    let mut vk: Option<u32> = None;
    for part in trimmed
        .split(['+', '-', ' '])
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if part.eq_ignore_ascii_case("ctrl") || part.eq_ignore_ascii_case("control") {
            mods |= MOD_CONTROL;
        } else if part.eq_ignore_ascii_case("alt") {
            mods |= MOD_ALT;
        } else if part.eq_ignore_ascii_case("shift") {
            mods |= MOD_SHIFT;
        } else if part.eq_ignore_ascii_case("win") || part.eq_ignore_ascii_case("super") {
            mods |= MOD_WIN;
        } else if part.len() == 1 {
            let ch = part.chars().next()?.to_ascii_uppercase();
            if ch.is_ascii_alphanumeric() {
                vk = Some(ch as u32);
            }
        } else if let Some(num) = part
            .strip_prefix('F')
            .or_else(|| part.strip_prefix('f'))
            .and_then(|s| s.parse::<u32>().ok())
            && (1..=24).contains(&num)
        {
            vk = Some(0x70 + num - 1);
        } else {
            let named = match part.to_ascii_lowercase().as_str() {
                "ins" | "insert" => Some(0x2Du32),
                "del" | "delete" => Some(0x2Eu32),
                "home" => Some(0x24u32),
                "end" => Some(0x23u32),
                "pgup" | "pageup" => Some(0x21u32),
                "pgdn" | "pagedown" => Some(0x22u32),
                "space" => Some(0x20u32),
                "tab" => Some(0x09u32),
                "esc" | "escape" => Some(0x1Bu32),
                "enter" | "return" => Some(0x0Du32),
                "back" | "backspace" => Some(0x08u32),
                "left" => Some(0x25u32),
                "up" => Some(0x26u32),
                "right" => Some(0x27u32),
                "down" => Some(0x28u32),
                _ => None,
            };
            if let Some(code) = named {
                vk = Some(code);
            }
        }
    }
    if mods.0 == 0 {
        return None;
    }
    vk.map(|k| (mods, k))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_row(
        id: &str,
        file_name: &str,
        percent: f64,
        speed_bps: f64,
        status: DownloadStatus,
    ) -> DownloadRowView {
        DownloadRowView {
            id: id.to_string(),
            url: format!("https://example.org/{file_name}"),
            file_name: file_name.to_string(),
            save_directory: r"C:\Downloads".to_string(),
            category_name: "General".to_string(),
            queue_name: "Main Download Queue".to_string(),
            status,
            status_text: format!("{status:?}"),
            total_bytes: 100_000,
            downloaded_bytes: (percent * 1_000.0) as i64,
            percent,
            speed_bps,
            eta_seconds: 10,
            date_added: "2026-12-06T00:00:00Z".to_string(),
            last_try_date: "2026-12-06T00:00:00Z".to_string(),
            checksum_status: String::new(),
            expected_checksum: String::new(),
            computed_checksum: String::new(),
            sha256_hex: String::new(),
            is_active: status == DownloadStatus::Downloading,
            is_private: false,
            is_hls: false,
            is_torrent: false,
            is_ytdlp: false,
            is_gallery: false,
            resume_supported: true,
            max_connections: 8,
            use_item_speed_limit: false,
            item_speed_limit_kb: 0,
            server_ip: String::new(),
            server_country_code: String::new(),
            torrent_uploaded_bytes: 0,
            torrent_upload_speed_bps: 0.0,
            torrent_active_peers: 0,
            torrent_listen_port: 0,
            active_workers: 4,
            segments: Vec::new(),
            torrent_pieces: Vec::new(),
            referer: String::new(),
            description: String::new(),
            auth_user: String::new(),
            auth_password: String::new(),
            archive_password: String::new(),
            etag: String::new(),
            etag_host: String::new(),
            auto_extract: false,
            bypass_debrid: false,
            show_complete_dialog: true,
            open_when_complete: false,
            exit_app_on_complete: false,
            deferred_rename_target: String::new(),
            speed_limit_kbps: 0,
            torrent_files: Vec::new(),
            torrent_peers: Vec::new(),
            torrent_trackers: Vec::new(),
        }
    }

    #[test]
    fn controller_skips_redundant_rebuilds_and_updates_immutable_sorts_in_place() {
        let cfg = AppConfig::default();
        let mut ctrl = MainWindowController::new(&cfg);

        let snap1 = UiSnapshot {
            generation: 1,
            items: vec![
                make_test_row(
                    "id-b",
                    "bravo.zip",
                    10.0,
                    2_000_000.0,
                    DownloadStatus::Downloading,
                ),
                make_test_row(
                    "id-a",
                    "alpha.zip",
                    20.0,
                    1_000_000.0,
                    DownloadStatus::Downloading,
                ),
            ],
            total_count: 2,
            active_count: 2,
            global_speed_bps: 3_000_000.0,
            ..Default::default()
        };

        // 1. Initial apply builds filtered rows once.
        ctrl.sync_from_snapshot(&snap1, &cfg);
        assert_eq!(ctrl.last_applied_snapshot_generation(), Some(1));
        assert_eq!(ctrl.full_rebuild_count(), 1);
        assert_eq!(ctrl.in_place_update_count(), 0);

        // 2. Identical snapshot generation + unchanged filter/sort skips rebuild completely.
        ctrl.sync_from_snapshot(&snap1, &cfg);
        assert_eq!(ctrl.full_rebuild_count(), 1);
        assert_eq!(ctrl.in_place_update_count(), 0);

        // 3. Sort by immutable FileName ascending: visual row 0 = alpha.zip, row 1 = bravo.zip.
        ctrl.grid
            .sort_by(&ctrl.filtered_rows, GridColumnId::FileName, true);
        ctrl.last_sort_column = ctrl.grid.sort_column();
        ctrl.last_sort_ascending = ctrl.grid.sort_ascending();
        assert_eq!(
            ctrl.filtered_rows[ctrl.grid.visual_to_data_index(0).unwrap()].file_name,
            "alpha.zip"
        );

        // 4. Progress/speed tick updates rows in-place WITHOUT re-sorting.
        let snap2 = UiSnapshot {
            generation: 2,
            items: vec![
                make_test_row(
                    "id-b",
                    "bravo.zip",
                    55.0,
                    9_000_000.0,
                    DownloadStatus::Downloading,
                ),
                make_test_row(
                    "id-a",
                    "alpha.zip",
                    30.0,
                    500_000.0,
                    DownloadStatus::Downloading,
                ),
            ],
            total_count: 2,
            active_count: 2,
            global_speed_bps: 9_500_000.0,
            ..Default::default()
        };
        ctrl.sync_from_snapshot(&snap2, &cfg);
        assert_eq!(ctrl.last_applied_snapshot_generation(), Some(2));
        assert_eq!(ctrl.full_rebuild_count(), 1);
        assert_eq!(ctrl.in_place_update_count(), 1);
        assert_eq!(ctrl.filtered_rows[0].percent, 55.0);
        assert_eq!(ctrl.filtered_rows[1].percent, 30.0);
        assert_eq!(
            ctrl.filtered_rows[ctrl.grid.visual_to_data_index(0).unwrap()].file_name,
            "alpha.zip"
        );

        // 5. Filename rename invalidates the immutable fast path and re-sorts alphabetically.
        let snap3 = UiSnapshot {
            generation: 3,
            items: vec![
                make_test_row(
                    "id-b",
                    "bravo.zip",
                    60.0,
                    9_000_000.0,
                    DownloadStatus::Downloading,
                ),
                make_test_row(
                    "id-a",
                    "zulu.zip",
                    35.0,
                    500_000.0,
                    DownloadStatus::Downloading,
                ),
            ],
            total_count: 2,
            active_count: 2,
            global_speed_bps: 9_500_000.0,
            ..Default::default()
        };
        ctrl.sync_from_snapshot(&snap3, &cfg);
        assert_eq!(ctrl.full_rebuild_count(), 2);
        assert_eq!(
            ctrl.filtered_rows[ctrl.grid.visual_to_data_index(0).unwrap()].file_name,
            "bravo.zip"
        );

        // 6. Dynamic Speed sort ALWAYS re-sorts on progress/speed ticks.
        ctrl.grid
            .sort_by(&ctrl.filtered_rows, GridColumnId::Speed, false);
        ctrl.last_sort_column = ctrl.grid.sort_column();
        ctrl.last_sort_ascending = ctrl.grid.sort_ascending();
        assert_eq!(
            ctrl.filtered_rows[ctrl.grid.visual_to_data_index(0).unwrap()].file_name,
            "bravo.zip"
        );

        let snap4 = UiSnapshot {
            generation: 4,
            items: vec![
                make_test_row(
                    "id-b",
                    "bravo.zip",
                    62.0,
                    1_000_000.0,
                    DownloadStatus::Downloading,
                ),
                make_test_row(
                    "id-a",
                    "zulu.zip",
                    70.0,
                    12_000_000.0,
                    DownloadStatus::Downloading,
                ),
            ],
            total_count: 2,
            active_count: 2,
            global_speed_bps: 13_000_000.0,
            ..Default::default()
        };
        ctrl.sync_from_snapshot(&snap4, &cfg);
        assert_eq!(ctrl.full_rebuild_count(), 3);
        assert_eq!(
            ctrl.filtered_rows[ctrl.grid.visual_to_data_index(0).unwrap()].file_name,
            "zulu.zip"
        );
    }

    #[test]
    fn resolve_system32_rundll32_returns_absolute_system32_path() {
        let resolved =
            resolve_system32_exe("rundll32.exe").expect("GetSystemDirectoryW should resolve");
        let lower = resolved.to_ascii_lowercase();
        assert!(
            lower.ends_with("\\rundll32.exe"),
            "unexpected rundll32 path: {resolved}"
        );
        assert!(
            Path::new(&resolved).is_absolute(),
            "rundll32 path must be absolute: {resolved}"
        );
    }

    #[test]
    fn parse_hotkey_spec_supports_named_keys_and_requires_modifier() {
        assert_eq!(parse_hotkey_spec("F9"), None);
        assert_eq!(parse_hotkey_spec("Ins"), None);
        assert_eq!(
            parse_hotkey_spec("Ctrl+Alt+Ins"),
            Some((MOD_CONTROL | MOD_ALT, 0x2D))
        );
        assert_eq!(
            parse_hotkey_spec("Ctrl+Shift+Delete"),
            Some((MOD_CONTROL | MOD_SHIFT, 0x2E))
        );
        assert_eq!(parse_hotkey_spec("Alt+F12"), Some((MOD_ALT, 0x70 + 11)));
    }

    #[test]
    fn clipboard_watcher_supports_magnet_r0_wildcard_exclusions_and_silent_mode() {
        let mut cfg = AppConfig {
            monitor_clipboard: true,
            show_start_download_dialog: true,
            ..Default::default()
        };
        let mut ctrl = MainWindowController::new(&cfg);

        assert!(clipboard_matches_extension_filter(
            "/archive/part.r01",
            &cfg.auto_capture_extensions
        ));
        assert!(!ctrl.handle_clipboard_text("https://foo.update.microsoft.com/patch.exe", &cfg));
        assert!(ctrl.handle_clipboard_text(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=test",
            &cfg
        ));
        assert!(ctrl.router.is_open());
        ctrl.router.close();

        cfg.show_start_download_dialog = false;
        assert!(ctrl.handle_clipboard_text("https://cdn.example.org/file.r02", &cfg));
        assert!(!ctrl.router.is_open());
        assert!(matches!(
            ctrl.pending_commands.as_slice(),
            [EngineCommand::AddDownload(_)]
        ));
    }

    #[test]
    fn context_actions_emit_assign_queue_recheck_and_redownload_in_place() {
        let cfg = AppConfig::default();
        let mut ctrl = MainWindowController::new(&cfg);
        let mut tor = make_test_row("tor-9", "linux.iso", 50.0, 0.0, DownloadStatus::Paused);
        tor.is_torrent = true;
        let snap = UiSnapshot {
            generation: 1,
            items: vec![tor],
            total_count: 1,
            paused_count: 1,
            ..Default::default()
        };
        ctrl.sync_from_snapshot(&snap, &cfg);
        ctrl.grid.select_all(1);
        let mut clip = crate::widgets::MemoryClipboard::default();

        ctrl.execute_menu_action(
            MenuAction::MoveToQueue("Synchronization Queue".to_string()),
            &cfg,
            &mut clip,
        );
        ctrl.execute_menu_action(MenuAction::ForceRecheckTorrent, &cfg, &mut clip);
        ctrl.execute_menu_action(MenuAction::RedownloadSelected, &cfg, &mut clip);

        assert!(matches!(
            ctrl.pending_commands.as_slice(),
            [
                EngineCommand::AssignQueue { id: id1, queue_name },
                EngineCommand::ForceRecheckTorrent { id: id2 },
                EngineCommand::RedownloadInPlace { id: id3 }
            ] if id1 == "tor-9"
                && queue_name == "Synchronization Queue"
                && id2 == "tor-9"
                && id3 == "tor-9"
        ));
    }

    #[test]
    fn sys_keys_open_properties_and_menubar_with_rtl_localization() {
        let mut cfg = AppConfig::default();
        let mut ctrl = MainWindowController::new(&cfg);
        let snap = UiSnapshot {
            generation: 1,
            items: vec![make_test_row(
                "item-1",
                "demo.zip",
                25.0,
                0.0,
                DownloadStatus::Paused,
            )],
            total_count: 1,
            paused_count: 1,
            ..Default::default()
        };
        ctrl.sync_from_snapshot(&snap, &cfg);
        ctrl.grid.select_all(1);

        assert!(ctrl.handle_sys_key_down(
            SysKeyEvent {
                vk: 0x54, // 'T'
                alt_down: true,
                ctrl_down: false,
                shift_down: false,
            },
            &cfg
        ));
        assert!(ctrl.has_open_floating_popup());

        assert!(ctrl.handle_sys_key_down(
            SysKeyEvent {
                vk: 0x0D, // Alt+Enter -> Properties
                alt_down: true,
                ctrl_down: false,
                shift_down: false,
            },
            &cfg
        ));
        assert!(ctrl.router.is_open());
        ctrl.router.close();

        cfg.language_code = "ar".to_string();
        ctrl.sync_from_snapshot(&snap, &cfg);
        assert!(ctrl.is_rtl());
        assert_eq!(ctrl.language_code(), "ar");
        assert!(ctrl.sidebar.is_rtl());
        assert!(ctrl.ribbon.is_rtl());
    }

    #[test]
    fn compact_modals_render_without_clamp_panic() {
        let cfg = AppConfig::default();
        let mut ctrl = MainWindowController::new(&cfg);
        let snap = UiSnapshot::default();
        let palette =
            ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
        let mut dl = DrawList::new();
        for id in [DialogId::SpeedLimiter, DialogId::QuickAdd] {
            ctrl.router.open(id, &cfg, None);
            for bounds in [
                RectF::new(0.0, 0.0, 1180.0, 760.0),
                RectF::new(0.0, 0.0, 320.0, 200.0),
            ] {
                dl.clear();
                ctrl.build_draw_list(bounds, &snap, &palette, &mut dl)
                    .expect("compact modal draw list should not panic");
            }
            ctrl.router.close();
        }
    }
}
