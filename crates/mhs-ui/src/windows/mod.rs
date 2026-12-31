pub mod add_download;
pub mod batch_grabber;
pub mod drop_target;
pub mod main_window;
pub mod options_dialog;
pub mod popup_host;
pub mod progress_dialog;
pub mod properties_about;
pub mod rss_pairing_utils;
pub mod scheduler_dialog;
pub mod torrent_media;
pub mod tray;
pub mod updater_dialog;

pub use add_download::*;
pub use batch_grabber::*;
pub use drop_target::*;
pub use main_window::*;
pub use options_dialog::*;
pub use popup_host::*;
pub use progress_dialog::*;
pub use properties_about::*;
pub use rss_pairing_utils::*;
pub use scheduler_dialog::*;
pub use torrent_media::*;
pub use tray::*;
pub use updater_dialog::*;

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use mhs_app::{
    AddDownloadRequest, AppKernel, DownloadRowView, EngineCommand, UiEvent, UiSnapshot,
    UpdateCheckResult, UpdateStatusView, VersionSwitchDirection, classify_version_switch,
    normalize_version_string,
};
use mhs_core::error::MhsResult;
use mhs_core::models::AppConfig;
use mhs_core::ssrf::validate_external_uri;
use mhs_storage::ThemeRegistry;
use mhs_win32::{SoundKind, open_file_default, play_wav_or_system_sound};
use tokio::sync::broadcast::error::TryRecvError;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, KillTimer, MSG, PM_REMOVE, PeekMessageW, PostMessageW,
    PostQuitMessage, SetTimer, TranslateMessage, WM_APP, WM_QUIT, WM_TIMER,
};

use crate::chrome_window::ImeEvent;
use crate::font_cache::TextAlignment;
use crate::theme_runtime::{ColorToken, ThemePaletteRuntime, reload_custom_themes};
use crate::widgets::{
    Button, ButtonVariant, Checkbox, ClipboardBackend, DrawList, Dropdown, ModalDialogFrame,
    PieceState, PointF, RectF, Slider, SpeedUnit, TabNavKey, TabStrip, TextDrawStyle, TextInput,
    TextInputKey,
};

pub const WM_APP_SNAPSHOT: u32 = WM_APP + 0x0101;
pub const WM_APP_TRAY: u32 = WM_APP + 0x0102;
pub const WM_APP_EVENT: u32 = WM_APP + 0x0103;

const POPUP_COALESCE_TIMER_ID: usize = 98;
const AUTO_CLOSE_TIMER_ID: usize = 99;

static NEXT_DIALOG_REQ_ID: AtomicU64 = AtomicU64::new(100_000);

pub(crate) fn next_dialog_request_id() -> u64 {
    NEXT_DIALOG_REQ_ID.fetch_add(1, Ordering::Relaxed)
}

fn is_shift_key_down() -> bool {
    unsafe { (GetKeyState(0x10) as u16 & 0x8000) != 0 }
}

/// Identifiers for all native dialog families in `mhs-ui::windows`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DialogId {
    AddDownload,
    Progress,
    Properties,
    About,
    QuickAdd,
    SpeedLimiter,
    CompletionPopup,
    DeleteConfirm,
    Registration,
    TellAFriend,
    Options,
    Scheduler,
    BatchDownload,
    SiteGrabber,
    ImportExport,
    TorrentInspector,
    CreateTorrent,
    MediaHelpers,
    RssFeedManager,
    LanRemotePairing,
    NetworkDiagnostics,
    SpeedTest,
    ChecksumTool,
    CrashRecovery,
    AutoUpdater,
    BrowserExtensionGuide,
    CliMcpHelp,
    QueueCountdown,
}

/// Modal dialog outcome returned to callers.
#[derive(Debug, Clone)]
pub enum DialogResult {
    Open,
    Cancelled,
    Confirmed(Vec<EngineCommand>),
}

#[derive(Debug)]
pub(crate) enum ActiveDialog {
    AddDownload(Box<AddDownloadDialog>),
    Progress(Box<ProgressDialog>),
    Properties(Box<PropertiesDialog>),
    About(Box<AboutDialog>),
    QuickAdd(Box<QuickAddDialog>),
    SpeedLimiter(Box<SpeedLimiterDialog>),
    CompletionPopup(Box<CompletionPopupDialog>),
    DeleteConfirm(Box<DeleteConfirmDialog>),
    Registration(Box<RegistrationDialog>),
    TellAFriend(Box<TellAFriendDialog>),
    Options(Box<OptionsDialog>),
    Scheduler(Box<SchedulerDialog>),
    BatchDownload(Box<BatchDownloadDialog>),
    BrowserBatchLinks(Box<BrowserBatchLinksDialog>),
    SiteGrabber(Box<SiteGrabberDialog>),
    ImportExport(Box<ImportExportDialog>),
    TorrentInspector(Box<TorrentInspectorDialog>),
    CreateTorrent(Box<CreateTorrentDialog>),
    MediaHelpers(Box<MediaHelpersDialog>),
    RssFeedManager(Box<RssFeedManagerDialog>),
    LanRemotePairing(Box<LanRemotePairingDialog>),
    NetworkDiagnostics(Box<NetworkDiagnosticsDialog>),
    SpeedTest(Box<SpeedTestDialog>),
    ChecksumTool(Box<ChecksumToolDialog>),
    CrashRecovery(Box<CrashRecoveryDialog>),
    AutoUpdater(Box<AutoUpdaterDialog>),
    BrowserExtensionGuide(Box<BrowserExtensionGuideDialog>),
    CliMcpHelp(Box<CliMcpHelpDialog>),
    QueueCountdown(Box<QueueCountdownDialog>),
}

#[derive(Debug, Default)]
struct ActiveActionOutcome {
    browse_folder_target: Option<&'static str>,
    browse_file_target: Option<(String, &'static str, &'static [&'static str])>,
    save_file_target: Option<(String, String, &'static str, &'static [&'static str])>,
    reload_themes_requested: bool,
    resized_client: Option<(f32, f32)>,
    open_url_request: Option<String>,
    open_folder_request: Option<PathBuf>,
    commands: Vec<EngineCommand>,
    closed: bool,
}

/// Centralized modal dialog router owning the currently visible dialog state and rendering pass.
#[derive(Debug)]
pub struct UiRouter {
    active_id: Option<DialogId>,
    active: Option<ActiveDialog>,
    last_bounds: RectF,
    last_palette: ThemePaletteRuntime,
    last_hits: Vec<DialogHit>,
    focused_id: Option<String>,
    active_slider_drag: Option<(String, RectF)>,
    active_text_drag: Option<(String, RectF)>,
    active_clb_drag: Option<RectF>,
    downloads_root: PathBuf,
    base_dir: Option<PathBuf>,
    latest_update_status: UpdateStatusView,
    cached_items: Vec<DownloadRowView>,
    pending_commands: Vec<EngineCommand>,
    about_is_warp: bool,
    about_total_items: usize,
    pub(crate) standalone_mode: bool,
}

impl Default for UiRouter {
    fn default() -> Self {
        Self::new()
    }
}

impl UiRouter {
    pub fn new() -> Self {
        let palette =
            ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
        Self {
            active_id: None,
            active: None,
            last_bounds: RectF::new(180.0, 90.0, 820.0, 580.0),
            last_palette: palette,
            last_hits: Vec::new(),
            focused_id: None,
            active_slider_drag: None,
            active_text_drag: None,
            active_clb_drag: None,
            downloads_root: PathBuf::from("Downloads"),
            base_dir: None,
            latest_update_status: UpdateStatusView::default(),
            cached_items: Vec::new(),
            pending_commands: Vec::new(),
            about_is_warp: false,
            about_total_items: 0,
            standalone_mode: false,
        }
    }

    pub(crate) fn from_standalone_dialog(
        dialog: ActiveDialog,
        downloads_root: PathBuf,
        base_dir: Option<PathBuf>,
        palette: ThemePaletteRuntime,
    ) -> Self {
        let (pref_w, pref_h) = match &dialog {
            ActiveDialog::AddDownload(_) => {
                (FILE_INFO_WINDOW_WIDTH_DIP, FILE_INFO_WINDOW_HEIGHT_DIP)
            }
            ActiveDialog::TorrentInspector(_) => {
                (TORRENT_ADD_WINDOW_WIDTH_DIP, TORRENT_ADD_WINDOW_HEIGHT_DIP)
            }
            ActiveDialog::Progress(d) => d.target_window_size_dip(),
            ActiveDialog::CompletionPopup(d) => d.preferred_window_size_dip(),
            ActiveDialog::BrowserBatchLinks(_) => {
                (BATCH_LINKS_WINDOW_WIDTH_DIP, BATCH_LINKS_WINDOW_HEIGHT_DIP)
            }
            ActiveDialog::Options(_) => (OPTIONS_DIALOG_WIDTH_DIP, OPTIONS_DIALOG_HEIGHT_DIP),
            _ => (640.0, 440.0),
        };
        let mut router = Self {
            active_id: None,
            active: Some(dialog),
            last_bounds: RectF::new(0.0, 0.0, pref_w, pref_h),
            last_palette: palette,
            last_hits: Vec::new(),
            focused_id: None,
            active_slider_drag: None,
            active_text_drag: None,
            active_clb_drag: None,
            downloads_root,
            base_dir,
            latest_update_status: UpdateStatusView::default(),
            cached_items: Vec::new(),
            pending_commands: Vec::new(),
            about_is_warp: false,
            about_total_items: 0,
            standalone_mode: true,
        };
        router.after_dialog_opened();
        router
    }

    #[cfg(test)]
    pub(crate) fn active_dialog(&self) -> Option<&ActiveDialog> {
        self.active.as_ref()
    }

    pub fn active_options(&self) -> Option<&OptionsDialog> {
        match self.active.as_ref() {
            Some(ActiveDialog::Options(d)) => Some(d),
            _ => None,
        }
    }

    pub fn active_options_mut(&mut self) -> Option<&mut OptionsDialog> {
        match self.active.as_mut() {
            Some(ActiveDialog::Options(d)) => Some(d),
            _ => None,
        }
    }

    pub(crate) fn active_dialog_mut(&mut self) -> Option<&mut ActiveDialog> {
        self.active.as_mut()
    }

    pub(crate) fn set_palette(&mut self, palette: ThemePaletteRuntime) {
        self.last_palette = palette;
    }

    pub(crate) fn current_browse_dir(&self, target_id: &str) -> String {
        match (self.active.as_ref(), target_id) {
            (Some(ActiveDialog::AddDownload(d)), "add_savedir") => {
                d.save_dir_input.text().trim().to_string()
            }
            (Some(ActiveDialog::TorrentInspector(d)), "tor_save") => {
                d.save_dir_input.text().trim().to_string()
            }
            (Some(ActiveDialog::Options(d)), target) => match target {
                BROWSE_FOLDER_CAT_DEFAULT => d.cat_dir_input.text().trim().to_string(),
                BROWSE_FOLDER_CAT_MODAL => d.category_modal.folder_input.text().trim().to_string(),
                BROWSE_FOLDER_TEMP_DIR => d.tmp_dir_input.text().trim().to_string(),
                _ => String::new(),
            },
            (Some(ActiveDialog::BatchDownload(d)), "batch_folder") => {
                d.save_folder_input.text().trim().to_string()
            }
            (Some(ActiveDialog::BrowserBatchLinks(d)), "blinks_savedir") => {
                d.save_dir_input.text().trim().to_string()
            }
            (Some(ActiveDialog::CreateTorrent(d)), "ctor_src") => {
                d.source_path_input.text().trim().to_string()
            }
            (Some(ActiveDialog::ChecksumTool(d)), "ck_arch_dest") => {
                d.extract_dest_input.text().trim().to_string()
            }
            _ => String::new(),
        }
    }

    pub(crate) fn on_standalone_close_commands(&mut self, cfg: &AppConfig) -> Vec<EngineCommand> {
        let mut cmds = Vec::new();
        match self.active.as_mut() {
            Some(ActiveDialog::CompletionPopup(d)) => {
                if let Some(cmd) = d.build_snooze_config_if_changed(cfg) {
                    cmds.push(cmd);
                }
            }
            Some(ActiveDialog::Scheduler(d)) => {
                let mut updated = cfg.clone();
                if let Some(cmd) = d.close_autosave_command(&mut updated) {
                    cmds.push(cmd);
                }
            }
            _ => {}
        }
        cmds
    }

    pub fn apply_browse_result(&mut self, target_id: &str, dir_path: &str) -> bool {
        let store_dir = self.store_base_dir();
        let Some(ref mut active) = self.active else {
            return false;
        };
        let changed = match (active, target_id) {
            (ActiveDialog::AddDownload(d), "add_savedir") => {
                match mhs_app::normalize_safe_capture_save_directory(dir_path, &store_dir) {
                    Some(safe) => {
                        d.save_dir_input.set_text(&safe);
                        d.validation_error = None;
                    }
                    None => {
                        d.validation_error = Some(format!(
                            "Save directory \"{dir_path}\" is invalid, unsafe, or protected"
                        ));
                    }
                }
                true
            }
            (ActiveDialog::TorrentInspector(d), "tor_save") => {
                match mhs_app::normalize_safe_capture_save_directory(dir_path, &store_dir) {
                    Some(safe) => {
                        d.save_dir_input.set_text(&safe);
                        d.error = None;
                    }
                    None => {
                        d.error = Some(format!(
                            "Save directory \"{dir_path}\" is invalid, unsafe, or protected"
                        ));
                    }
                }
                true
            }
            (ActiveDialog::Options(d), target) => {
                d.apply_browse_folder_result(target, dir_path.to_string())
            }
            (ActiveDialog::BatchDownload(d), "batch_folder") => {
                d.save_folder_input.set_text(dir_path);
                d.validation_error = None;
                true
            }
            (ActiveDialog::BrowserBatchLinks(d), "blinks_savedir") => {
                d.save_dir_input.set_text(dir_path);
                d.validation_error = None;
                true
            }
            (ActiveDialog::CreateTorrent(d), "ctor_src") => {
                d.source_path_input.set_text(dir_path);
                d.error = None;
                true
            }
            (ActiveDialog::ChecksumTool(d), "ck_arch_dest") => {
                d.extract_dest_input.set_text(dir_path);
                true
            }
            _ => false,
        };
        if changed {
            self.refresh_hits();
        }
        changed
    }

    pub fn apply_browse_file_result(&mut self, target_id: &str, file_path: &str) -> bool {
        let Some(ref mut active) = self.active else {
            return false;
        };
        let changed = match (active, target_id) {
            (ActiveDialog::Options(d), target) => {
                d.apply_browse_file_result(target, file_path.to_string())
            }
            (ActiveDialog::BrowserBatchLinks(d), "blinks_import") => {
                let _ = d.import_from_file_path(Path::new(file_path));
                true
            }
            (ActiveDialog::ImportExport(d), "ie_open_file") => {
                let _ = d.load_file(Path::new(file_path));
                true
            }
            (ActiveDialog::TorrentInspector(d), "tor_src") => {
                d.source_input.set_text(file_path);
                d.error = None;
                true
            }
            (ActiveDialog::CreateTorrent(d), "ctor_src") => {
                d.source_path_input.set_text(file_path);
                d.error = None;
                true
            }
            (ActiveDialog::ChecksumTool(d), "ck_file") => {
                d.file_path_input.set_text(file_path);
                true
            }
            (ActiveDialog::ChecksumTool(d), "ck_arch_file") => {
                d.archive_path_input.set_text(file_path);
                true
            }
            _ => false,
        };
        if changed {
            self.refresh_hits();
        }
        changed
    }

    pub fn apply_save_file_result(&mut self, target_id: &str, file_path: &str) -> bool {
        let Some(ref mut active) = self.active else {
            return false;
        };
        let changed = match (active, target_id) {
            (ActiveDialog::ImportExport(d), "ie_export_ef2") => {
                let _ = d.save_ef2_file(Path::new(file_path));
                true
            }
            (ActiveDialog::ImportExport(d), "ie_export_txt") => {
                let _ = d.save_txt_file(Path::new(file_path));
                true
            }
            (ActiveDialog::CreateTorrent(d), "ctor_out") => {
                d.output_path_input.set_text(file_path);
                d.error = None;
                true
            }
            _ => false,
        };
        if changed {
            self.refresh_hits();
        }
        changed
    }

    pub fn set_paths(&mut self, downloads_root: PathBuf, base_dir: Option<PathBuf>) {
        self.downloads_root = downloads_root;
        self.base_dir = base_dir;
    }

    pub fn take_pending_commands(&mut self) -> Vec<EngineCommand> {
        std::mem::take(&mut self.pending_commands)
    }

    fn store_base_dir(&self) -> PathBuf {
        self.base_dir.clone().unwrap_or_else(default_store_base_dir)
    }

    #[inline]
    pub fn is_open(&self) -> bool {
        self.active.is_some()
    }

    #[inline]
    pub fn active_id(&self) -> Option<DialogId> {
        self.active_id
    }

    #[inline]
    pub fn last_bounds(&self) -> RectF {
        self.last_bounds
    }

    pub fn set_about_runtime_info(&mut self, is_warp: bool, total_items: usize) {
        self.about_is_warp = is_warp;
        self.about_total_items = total_items;
    }

    pub fn set_about_total_items(&mut self, total_items: usize) {
        self.about_total_items = total_items;
    }

    #[inline]
    pub fn preferred_size(&self) -> Option<(f32, f32)> {
        match self.active.as_ref()? {
            ActiveDialog::Options(_) => Some((OPTIONS_DIALOG_WIDTH_DIP, OPTIONS_DIALOG_HEIGHT_DIP)),
            ActiveDialog::About(_) => Some((ABOUT_DIALOG_WIDTH_DIP, ABOUT_DIALOG_HEIGHT_DIP)),
            ActiveDialog::DeleteConfirm(_) => {
                Some((DELETE_CONFIRM_WIDTH_DIP, DELETE_CONFIRM_HEIGHT_DIP))
            }
            ActiveDialog::QuickAdd(_) => Some((QUICK_ADD_WIDTH_DIP, QUICK_ADD_HEIGHT_DIP)),
            ActiveDialog::SpeedLimiter(_) => {
                Some((SPEED_LIMITER_WIDTH_DIP, SPEED_LIMITER_HEIGHT_DIP))
            }
            ActiveDialog::Registration(_) => {
                Some((REGISTRATION_WIDTH_DIP, REGISTRATION_HEIGHT_DIP))
            }
            ActiveDialog::TellAFriend(_) => {
                Some((TELL_A_FRIEND_WIDTH_DIP, TELL_A_FRIEND_HEIGHT_DIP))
            }
            ActiveDialog::BrowserExtensionGuide(_) => {
                Some((BROWSER_EXT_GUIDE_WIDTH_DIP, BROWSER_EXT_GUIDE_HEIGHT_DIP))
            }
            ActiveDialog::CliMcpHelp(_) => Some((CLI_MCP_HELP_WIDTH_DIP, CLI_MCP_HELP_HEIGHT_DIP)),
            ActiveDialog::QueueCountdown(_) => {
                Some((QUEUE_COUNTDOWN_WIDTH_DIP, QUEUE_COUNTDOWN_HEIGHT_DIP))
            }
            ActiveDialog::CompletionPopup(d) => Some(d.preferred_window_size_dip()),
            ActiveDialog::Progress(d) => Some(d.target_window_size_dip()),
            ActiveDialog::AutoUpdater(_) => Some((560.0, 440.0)),
            ActiveDialog::AddDownload(_) => {
                Some((FILE_INFO_WINDOW_WIDTH_DIP, FILE_INFO_WINDOW_HEIGHT_DIP))
            }
            ActiveDialog::TorrentInspector(_) => {
                Some((TORRENT_ADD_WINDOW_WIDTH_DIP, TORRENT_ADD_WINDOW_HEIGHT_DIP))
            }
            ActiveDialog::BrowserBatchLinks(_) => {
                Some((BATCH_LINKS_WINDOW_WIDTH_DIP, BATCH_LINKS_WINDOW_HEIGHT_DIP))
            }
            ActiveDialog::Scheduler(_) => Some((760.0, 560.0)),
            ActiveDialog::Properties(_) => Some((680.0, 540.0)),
            ActiveDialog::SiteGrabber(_) => Some((760.0, 540.0)),
            ActiveDialog::MediaHelpers(_) => Some((740.0, 540.0)),
            ActiveDialog::RssFeedManager(_) => Some((760.0, 540.0)),
            ActiveDialog::LanRemotePairing(_) => Some((680.0, 520.0)),
            ActiveDialog::ChecksumTool(_) => Some((660.0, 460.0)),
            ActiveDialog::NetworkDiagnostics(_) => Some((680.0, 500.0)),
            ActiveDialog::SpeedTest(_) => Some((560.0, 380.0)),
            ActiveDialog::CrashRecovery(_) => Some((640.0, 440.0)),
            _ => None,
        }
    }

    #[inline]
    pub fn focused_control_id(&self) -> Option<&str> {
        self.focused_id.as_deref()
    }

    pub fn close(&mut self) {
        self.active_id = None;
        self.active = None;
        self.last_hits.clear();
        self.focused_id = None;
        self.active_slider_drag = None;
        self.active_text_drag = None;
        self.active_clb_drag = None;
    }

    fn after_dialog_opened(&mut self) {
        self.active_slider_drag = None;
        self.active_text_drag = None;
        self.active_clb_drag = None;
        self.focused_id = None;
        self.select_default_focus();
        self.refresh_hits();
    }

    fn select_default_focus(&mut self) {
        if matches!(
            self.active,
            Some(ActiveDialog::Options(ref d)) if d.active_sub_modal.is_none()
        ) {
            self.focused_id = None;
            self.sync_focus_flags();
            self.refresh_hits();
            return;
        }
        let mut already_focused: Option<String> = None;
        let mut first_input: Option<String> = None;
        if let Some(ref mut active) = self.active {
            active.visit_text_inputs_mut(|id, inp| {
                if already_focused.is_none() && inp.focused() {
                    already_focused = Some(id.to_string());
                }
                if first_input.is_none() {
                    first_input = Some(id.to_string());
                }
            });
        }
        let chosen = already_focused.or(first_input);
        if chosen.is_some() {
            self.focused_id = chosen;
            self.sync_focus_flags();
            return;
        }
        self.refresh_hits();
        self.focused_id = self.first_focusable_id_from_hits();
        self.sync_focus_flags();
    }

    fn first_focusable_id_from_hits(&self) -> Option<String> {
        self.last_hits.iter().find_map(|h| match &h.target {
            DialogHitTarget::TextInput(id)
            | DialogHitTarget::Checkbox(id)
            | DialogHitTarget::Dropdown(id)
            | DialogHitTarget::CheckedListBox(id)
            | DialogHitTarget::Slider(id) => Some((*id).to_string()),
            DialogHitTarget::FooterButton(id) | DialogHitTarget::Action(id) => Some(id.clone()),
            DialogHitTarget::TabStrip | DialogHitTarget::ModalClose => None,
        })
    }

    fn sync_focus_flags(&mut self) {
        let focused = self.focused_id.as_deref().map(str::to_string);
        if let Some(ref mut active) = self.active {
            active.sync_focus(focused.as_deref());
        }
    }

    fn refresh_hits(&mut self) {
        self.last_hits.clear();
        let Some(ref mut active) = self.active else {
            return;
        };
        if self.last_bounds.width < 100.0 || self.last_bounds.height < 100.0 {
            self.last_bounds = RectF::new(180.0, 90.0, 820.0, 580.0);
        }
        let mut scratch = DrawList::new();
        let _ = active.render_into(
            self.last_bounds,
            &self.last_palette,
            &mut scratch,
            Some(&mut self.last_hits),
        );
    }

    pub fn open(&mut self, id: DialogId, cfg: &AppConfig, selected_row: Option<&DownloadRowView>) {
        let root = effective_downloads_root(cfg, &self.downloads_root);
        let store_dir = self.store_base_dir();
        self.active_id = Some(id);
        self.active = Some(match id {
            DialogId::AddDownload => ActiveDialog::AddDownload(Box::new(match selected_row {
                Some(row) => {
                    let mut dlg = AddDownloadDialog::new_edit(row, cfg);
                    dlg.set_store_base_dir(store_dir);
                    dlg
                }
                None => {
                    let mut dlg = AddDownloadDialog::new_add(cfg, None, &root);
                    dlg.set_store_base_dir(store_dir);
                    dlg
                }
            })),
            DialogId::Progress => {
                let fallback = placeholder_row();
                let row = selected_row.unwrap_or(&fallback);
                let unit = if mhs_core::format::normalize_speed_unit(&cfg.default_speed_unit)
                    == mhs_core::format::SPEED_UNIT_BITS_PER_SEC
                {
                    SpeedUnit::MegaBitsPerSec
                } else {
                    SpeedUnit::MegaBytesPerSec
                };
                ActiveDialog::Progress(Box::new(ProgressDialog::new(row, unit)))
            }
            DialogId::Properties => {
                let fallback = placeholder_row();
                let row = selected_row.unwrap_or(&fallback);
                ActiveDialog::Properties(Box::new(PropertiesDialog::new(row, cfg)))
            }
            DialogId::About => ActiveDialog::About(Box::new(AboutDialog::new(
                cfg,
                self.about_is_warp,
                self.about_total_items,
            ))),
            DialogId::QuickAdd => ActiveDialog::QuickAdd(Box::default()),
            DialogId::SpeedLimiter => {
                ActiveDialog::SpeedLimiter(Box::new(SpeedLimiterDialog::new(
                    cfg.global_speed_limiter_enabled,
                    cfg.global_speed_limit_kb,
                )))
            }
            DialogId::CompletionPopup => ActiveDialog::CompletionPopup(Box::new(
                CompletionPopupDialog::new(selected_row.into_iter().cloned().collect(), cfg),
            )),
            DialogId::DeleteConfirm => ActiveDialog::DeleteConfirm(Box::new(
                DeleteConfirmDialog::new(selected_row.into_iter().cloned().collect(), false),
            )),
            DialogId::Registration => {
                ActiveDialog::Registration(Box::new(RegistrationDialog::new(cfg)))
            }
            DialogId::TellAFriend => {
                ActiveDialog::TellAFriend(Box::new(TellAFriendDialog::new(cfg)))
            }
            DialogId::Options => {
                let mut dlg = OptionsDialog::new(cfg, self.base_dir.as_deref());
                dlg.set_available_adapters(enumerate_live_adapter_names());
                dlg.sync_update_status(&self.latest_update_status);
                ActiveDialog::Options(Box::new(dlg))
            }
            DialogId::Scheduler => {
                let items: Vec<DownloadRowView> = selected_row.into_iter().cloned().collect();
                ActiveDialog::Scheduler(Box::new(SchedulerDialog::new(cfg, &items)))
            }
            DialogId::BatchDownload => ActiveDialog::BatchDownload(Box::default()),
            DialogId::SiteGrabber => {
                let url = selected_row.map_or("", |r| r.url.as_str());
                ActiveDialog::SiteGrabber(Box::new(SiteGrabberDialog::new(url)))
            }
            DialogId::ImportExport => {
                let items: Vec<DownloadRowView> = selected_row.into_iter().cloned().collect();
                ActiveDialog::ImportExport(Box::new(ImportExportDialog::new(&items)))
            }
            DialogId::TorrentInspector => {
                let src = selected_row
                    .filter(|r| r.is_torrent)
                    .map_or("", |r| r.url.as_str());
                let mut dlg = TorrentInspectorDialog::new_with_config(cfg, src, &root);
                dlg.set_store_base_dir(store_dir);
                if let Some(row) = selected_row.filter(|r| r.is_torrent) {
                    dlg.sync_from_row(row);
                }
                ActiveDialog::TorrentInspector(Box::new(dlg))
            }
            DialogId::CreateTorrent => ActiveDialog::CreateTorrent(Box::default()),
            DialogId::MediaHelpers => {
                ActiveDialog::MediaHelpers(Box::new(MediaHelpersDialog::new(&store_dir)))
            }
            DialogId::RssFeedManager => {
                ActiveDialog::RssFeedManager(Box::new(RssFeedManagerDialog::new(cfg)))
            }
            DialogId::LanRemotePairing => {
                let mut tmp = cfg.clone();
                let dlg = LanRemotePairingDialog::new(&mut tmp);
                if tmp.remote_pairing_code != cfg.remote_pairing_code
                    || tmp.remote_pairing_expires_utc != cfg.remote_pairing_expires_utc
                {
                    self.pending_commands
                        .push(EngineCommand::update_config(tmp));
                }
                ActiveDialog::LanRemotePairing(Box::new(dlg))
            }
            DialogId::NetworkDiagnostics => {
                ActiveDialog::NetworkDiagnostics(Box::new(NetworkDiagnosticsDialog::new(cfg, true)))
            }
            DialogId::SpeedTest => ActiveDialog::SpeedTest(Box::default()),
            DialogId::ChecksumTool => ActiveDialog::ChecksumTool(Box::default()),
            DialogId::CrashRecovery => ActiveDialog::CrashRecovery(Box::new(
                CrashRecoveryDialog::new(selected_row.into_iter().cloned().collect()),
            )),
            DialogId::AutoUpdater => {
                let mut dlg = if let Some(ref info) = self.latest_update_status.latest_result {
                    AutoUpdaterDialog::new(info.clone())
                } else {
                    if !self.latest_update_status.checking {
                        self.pending_commands
                            .push(EngineCommand::CheckForUpdates { force: true });
                    }
                    AutoUpdaterDialog::checking()
                };
                dlg.apply_update_status(&self.latest_update_status);
                ActiveDialog::AutoUpdater(Box::new(dlg))
            }
            DialogId::BrowserExtensionGuide => ActiveDialog::BrowserExtensionGuide(Box::new(
                BrowserExtensionGuideDialog::new(self.base_dir.as_deref()),
            )),
            DialogId::CliMcpHelp => ActiveDialog::CliMcpHelp(Box::default()),
            DialogId::QueueCountdown => {
                ActiveDialog::QueueCountdown(Box::new(QueueCountdownDialog::new(
                    "Main Download Queue".to_string(),
                    "None".to_string(),
                    None,
                    false,
                    false,
                    30,
                    None,
                )))
            }
        });
        self.after_dialog_opened();
    }

    pub fn open_crash_recovery_with_summary(
        &mut self,
        items: Vec<DownloadRowView>,
        dirty_marker_path: String,
        summary: String,
    ) {
        self.active_id = Some(DialogId::CrashRecovery);
        self.active = Some(ActiveDialog::CrashRecovery(Box::new(
            CrashRecoveryDialog::with_summary(items, dirty_marker_path, summary),
        )));
        self.after_dialog_opened();
    }

    pub fn open_queue_countdown(&mut self, dialog: QueueCountdownDialog) {
        self.active_id = Some(DialogId::QueueCountdown);
        self.active = Some(ActiveDialog::QueueCountdown(Box::new(dialog)));
        self.after_dialog_opened();
    }

    pub fn open_archive_extractor(&mut self) {
        let mut dlg = ChecksumToolDialog::default();
        dlg.open_extractor_mode();
        self.active_id = Some(DialogId::ChecksumTool);
        self.active = Some(ActiveDialog::ChecksumTool(Box::new(dlg)));
        self.after_dialog_opened();
    }

    pub fn open_add_url_prefilled(&mut self, cfg: &AppConfig, url: &str, root: &Path) {
        self.open_add_url_with_overrides(cfg, url, root, None, None);
    }

    pub fn open_add_url_with_overrides(
        &mut self,
        cfg: &AppConfig,
        url: &str,
        root: &Path,
        save_dir: Option<&str>,
        file_name: Option<&str>,
    ) {
        let mut dlg = AddDownloadDialog::new_add(cfg, Some(url), root);
        dlg.set_store_base_dir(self.store_base_dir());
        dlg.apply_cli_overrides(save_dir, file_name);
        self.active_id = Some(DialogId::AddDownload);
        self.active = Some(ActiveDialog::AddDownload(Box::new(dlg)));
        self.after_dialog_opened();
    }

    pub fn open_delete_confirm(&mut self, items: Vec<DownloadRowView>) {
        self.open_delete_confirm_with_mode(items, false);
    }

    pub fn open_delete_confirm_with_mode(
        &mut self,
        items: Vec<DownloadRowView>,
        initial_delete_from_disk: bool,
    ) {
        self.active_id = Some(DialogId::DeleteConfirm);
        self.active = Some(ActiveDialog::DeleteConfirm(Box::new(
            DeleteConfirmDialog::new(items, initial_delete_from_disk),
        )));
        self.after_dialog_opened();
    }

    pub fn open_import_export(&mut self, rows: &[DownloadRowView]) {
        self.active_id = Some(DialogId::ImportExport);
        self.active = Some(ActiveDialog::ImportExport(Box::new(
            ImportExportDialog::new(rows),
        )));
        self.after_dialog_opened();
    }

    pub fn open_completion_popup(&mut self, popup: CompletionPopupDialog) {
        self.active_id = Some(DialogId::CompletionPopup);
        self.active = Some(ActiveDialog::CompletionPopup(Box::new(popup)));
        self.after_dialog_opened();
    }

    pub fn open_scheduler(&mut self, cfg: &AppConfig, all_rows: &[DownloadRowView]) {
        self.active_id = Some(DialogId::Scheduler);
        self.active = Some(ActiveDialog::Scheduler(Box::new(SchedulerDialog::new(
            cfg, all_rows,
        ))));
        self.after_dialog_opened();
    }

    pub fn open_torrent_source(&mut self, source: &str) {
        let mut dlg = TorrentInspectorDialog::new(source);
        dlg.set_store_base_dir(self.store_base_dir());
        self.active_id = Some(DialogId::TorrentInspector);
        self.active = Some(ActiveDialog::TorrentInspector(Box::new(dlg)));
        self.after_dialog_opened();
    }

    pub fn open_updater(&mut self, info: UpdateCheckResult) {
        self.latest_update_status.latest_result = Some(info.clone());
        self.latest_update_status.update_available = info.update_available;
        self.latest_update_status.current_version = info.current_version.clone();
        self.latest_update_status.latest_version =
            (!info.latest_version.is_empty()).then(|| info.latest_version.clone());
        self.latest_update_status.latest_html_url =
            (!info.html_url.is_empty()).then(|| info.html_url.clone());
        self.latest_update_status.checking = false;
        self.latest_update_status.last_error =
            (!info.error_message.is_empty()).then(|| info.error_message.clone());

        let mut dlg = AutoUpdaterDialog::new(info);
        dlg.apply_update_status(&self.latest_update_status);
        self.active_id = Some(DialogId::AutoUpdater);
        self.active = Some(ActiveDialog::AutoUpdater(Box::new(dlg)));
        self.after_dialog_opened();
    }

    pub fn open_updater_for_switch(&mut self, tag_name: &str, allow_reinstall: bool) {
        let cur_ver = if self.latest_update_status.current_version.trim().is_empty() {
            env!("CARGO_PKG_VERSION").to_string()
        } else {
            self.latest_update_status.current_version.clone()
        };
        let norm_target = normalize_version_string(tag_name);
        let matched = self
            .latest_update_status
            .available_releases
            .iter()
            .find(|r| {
                r.tag_name.eq_ignore_ascii_case(tag_name.trim())
                    || normalize_version_string(&r.version).eq_ignore_ascii_case(&norm_target)
                    || normalize_version_string(&r.tag_name).eq_ignore_ascii_case(&norm_target)
            })
            .cloned();
        let direction = matched
            .as_ref()
            .and_then(|r| r.direction)
            .unwrap_or_else(|| {
                let d = classify_version_switch(&norm_target, &cur_ver);
                if allow_reinstall && d == VersionSwitchDirection::Reinstall {
                    VersionSwitchDirection::Reinstall
                } else {
                    d
                }
            });
        let mode = matched
            .as_ref()
            .map(|r| r.install_mode)
            .unwrap_or(self.latest_update_status.install_mode);

        self.latest_update_status.target_version = Some(norm_target);
        self.latest_update_status.target_direction = Some(direction);
        self.latest_update_status.last_error = None;

        let dlg = AutoUpdaterDialog::for_version_switch(
            tag_name,
            &cur_ver,
            direction,
            mode,
            matched.as_ref(),
        );
        self.active_id = Some(DialogId::AutoUpdater);
        self.active = Some(ActiveDialog::AutoUpdater(Box::new(dlg)));
        self.after_dialog_opened();
    }

    pub fn sync_from_snapshot(&mut self, snapshot: &UiSnapshot, cfg: &AppConfig) {
        self.latest_update_status = snapshot.update_status.clone();
        self.cached_items = snapshot.items.clone();
        let mut close_expired_countdown = false;
        match self.active.as_mut() {
            Some(ActiveDialog::Progress(dlg)) => {
                if let Some(row) = snapshot.items.iter().find(|r| r.id == dlg.download_id) {
                    let pieces: Vec<PieceState> = row
                        .torrent_pieces
                        .iter()
                        .copied()
                        .map(PieceState::from)
                        .collect();
                    dlg.update_from_row(row, (!pieces.is_empty()).then_some(pieces.as_slice()));
                }
            }
            Some(ActiveDialog::Options(dlg)) => {
                dlg.sync_update_status(&snapshot.update_status);
            }
            Some(ActiveDialog::AutoUpdater(dlg)) => {
                dlg.apply_update_status(&snapshot.update_status);
            }
            Some(ActiveDialog::Scheduler(dlg)) => {
                dlg.sync_from_snapshot(&snapshot.items, &snapshot.queues);
            }
            Some(ActiveDialog::TorrentInspector(dlg)) => {
                let src = dlg.source_input.text().trim().to_string();
                if !src.is_empty()
                    && let Some(row) = snapshot
                        .items
                        .iter()
                        .find(|r| r.is_torrent && r.url.eq_ignore_ascii_case(&src))
                {
                    dlg.sync_from_row(row);
                }
            }
            Some(ActiveDialog::Properties(dlg)) => {
                let _ = dlg.poll_checksum_result();
            }
            Some(ActiveDialog::ChecksumTool(dlg)) => {
                let _ = dlg.poll_verify_result();
            }
            Some(ActiveDialog::QueueCountdown(dlg)) => {
                let _ = dlg.tick_now(Instant::now());
                if dlg.is_expired() {
                    if let Some(cmd) = dlg.take_execute_command() {
                        self.pending_commands.push(cmd);
                    }
                    close_expired_countdown = true;
                }
            }
            _ => {}
        }
        if close_expired_countdown {
            self.close();
        }
        let _ = cfg;
    }

    pub fn handle_ui_event(&mut self, ev: &UiEvent) -> bool {
        let Some(ref mut active) = self.active else {
            return false;
        };
        let changed = match (active, ev) {
            (
                ActiveDialog::Options(d),
                UiEvent::DebridVerified {
                    provider,
                    ok,
                    username,
                    account_status,
                    error,
                    ..
                },
            ) => {
                let msg = if *ok {
                    if username.trim().is_empty() {
                        format!("{provider}: {account_status}")
                    } else {
                        format!("{provider}: {username} ({account_status})")
                    }
                } else {
                    error
                        .clone()
                        .unwrap_or_else(|| format!("{provider}: verification failed"))
                };
                d.apply_debrid_verify_result(provider, msg, *ok);
                true
            }
            (
                ActiveDialog::Options(d),
                UiEvent::BridgeRestarted {
                    success, message, ..
                },
            ) => {
                d.apply_side_effect_status(message.clone(), !*success);
                true
            }
            (ActiveDialog::Options(d), UiEvent::NativeHostRegistered { ok, message, .. }) => {
                d.apply_side_effect_status(message.clone(), !*ok);
                true
            }
            (ActiveDialog::Options(d), UiEvent::NetworkDiagnosticsCompleted { report, .. }) => {
                let mut adapters: Vec<String> = report
                    .adapters
                    .iter()
                    .map(|a| a.name.clone())
                    .filter(|n| !n.trim().is_empty())
                    .collect();
                if !adapters.is_empty() {
                    adapters.insert(0, "Any / System Default".to_string());
                    d.set_available_adapters(adapters);
                    true
                } else {
                    false
                }
            }
            (
                ActiveDialog::AddDownload(d),
                UiEvent::ProbeUrlResult {
                    request_id,
                    total_bytes,
                    resume_supported,
                    suggested_file_name,
                    error,
                },
            ) => d.apply_probe_result(
                *request_id,
                *total_bytes,
                *resume_supported,
                suggested_file_name.as_deref(),
                error.as_deref(),
            ),
            (
                ActiveDialog::BrowserBatchLinks(d),
                UiEvent::BatchSizesProbed { request_id, sizes },
            ) => d.apply_probed_sizes(*request_id, sizes),
            (
                ActiveDialog::SiteGrabber(d),
                UiEvent::SiteCrawlCompleted {
                    request_id,
                    pages_visited,
                    items,
                    cancelled,
                    error,
                    ..
                },
            ) => d.apply_crawl_completed(
                *request_id,
                *pages_visited,
                items,
                *cancelled,
                error.as_deref(),
            ),
            (
                ActiveDialog::RssFeedManager(d),
                UiEvent::RssFeedFetched {
                    request_id,
                    feed_title,
                    entries,
                    error,
                    ..
                },
            ) => d.apply_feed_fetched(*request_id, feed_title, entries, error.as_deref()),
            (
                ActiveDialog::MediaHelpers(d),
                UiEvent::MediaProbeCompleted {
                    request_id,
                    json_payload,
                    error,
                    ..
                },
            ) => d.apply_probe_completed(*request_id, json_payload.as_deref(), error.as_deref()),
            (
                ActiveDialog::MediaHelpers(d),
                UiEvent::MediaHelperInstallProgress {
                    request_id,
                    tool,
                    status,
                    done,
                    ok,
                    installed_path,
                    error,
                },
            ) => d.apply_helper_install_progress(
                *request_id,
                tool,
                status,
                *done,
                *ok,
                installed_path.as_deref(),
                error.as_deref(),
            ),
            (
                ActiveDialog::Properties(d),
                UiEvent::ArchiveExtractCompleted {
                    request_id,
                    output_root,
                    error,
                    ..
                },
            ) => d.apply_extract_completed(*request_id, output_root.as_deref(), error.as_deref()),
            (
                ActiveDialog::ChecksumTool(d),
                UiEvent::ArchiveExtractCompleted {
                    request_id,
                    output_root,
                    extracted_files,
                    total_bytes,
                    error,
                    ..
                },
            ) => d.apply_extract_completed(
                *request_id,
                output_root.as_deref(),
                *extracted_files,
                *total_bytes,
                error.as_deref(),
            ),
            (
                ActiveDialog::CreateTorrent(d),
                UiEvent::TorrentCreated {
                    request_id,
                    output_path,
                    info_hash_hex,
                    error,
                },
            ) => d.apply_torrent_created(
                *request_id,
                output_path.as_deref(),
                info_hash_hex.as_deref(),
                error.as_deref(),
            ),
            (
                ActiveDialog::NetworkDiagnostics(d),
                UiEvent::NetworkDiagnosticsCompleted { request_id, report },
            ) => d.apply_report(*request_id, report.clone()),
            (
                ActiveDialog::SpeedTest(d),
                UiEvent::SpeedTestCompleted {
                    request_id,
                    ok,
                    download_mbps,
                    latency_ms,
                    server_label,
                    error,
                },
            ) => d.apply_test_completed(
                *request_id,
                *ok,
                *download_mbps,
                *latency_ms,
                server_label,
                error.as_deref(),
            ),
            (
                ActiveDialog::AutoUpdater(d),
                UiEvent::UpdateDownloadProgress {
                    bytes_received,
                    total_bytes,
                    stage,
                },
            ) => {
                d.apply_download_progress(*bytes_received, *total_bytes, stage);
                true
            }
            _ => false,
        };
        if changed {
            self.refresh_hits();
        }
        changed
    }

    pub fn try_accept_default(&mut self, cfg: &AppConfig) -> Option<Vec<EngineCommand>> {
        let store_dir = self.store_base_dir();
        match self.active.as_mut()? {
            ActiveDialog::AddDownload(dlg) => dlg
                .to_engine_command(true, cfg, &store_dir)
                .ok()
                .map(|c| vec![c]),
            ActiveDialog::QuickAdd(dlg) => {
                dlg.to_engine_command(cfg, &store_dir).ok().map(|c| vec![c])
            }
            ActiveDialog::SpeedLimiter(dlg) => dlg.to_engine_command().ok().map(|c| vec![c]),
            ActiveDialog::DeleteConfirm(dlg) => Some(dlg.to_engine_commands()),
            ActiveDialog::Options(dlg) => dlg.apply().ok().map(|c| vec![c]),
            ActiveDialog::Scheduler(dlg) => {
                let mut updated = cfg.clone();
                dlg.apply_to_config(&mut updated).ok().map(|c| vec![c])
            }
            ActiveDialog::BatchDownload(dlg) => dlg.to_engine_command().ok().map(|c| vec![c]),
            ActiveDialog::SiteGrabber(dlg) => dlg.to_engine_command(true).ok().map(|c| vec![c]),
            ActiveDialog::ImportExport(dlg) => dlg.to_engine_command(true).ok().map(|c| vec![c]),
            ActiveDialog::TorrentInspector(dlg) => {
                dlg.to_engine_command(true, cfg).ok().map(|c| vec![c])
            }
            ActiveDialog::MediaHelpers(dlg) => dlg.to_engine_command().ok().map(|c| vec![c]),
            ActiveDialog::RssFeedManager(dlg) => Some(vec![dlg.apply_config(cfg)]),
            ActiveDialog::CrashRecovery(dlg) => Some(dlg.resume_all_commands()),
            _ => Some(Vec::new()),
        }
    }

    /// Returns recorded button / control hit bounds by ID for deterministic testing & automation.
    pub fn find_hit_rect(&self, control_id: &str) -> Option<RectF> {
        self.last_hits
            .iter()
            .rfind(|h| match &h.target {
                DialogHitTarget::ModalClose => control_id == "modal_close",
                DialogHitTarget::FooterButton(id) | DialogHitTarget::Action(id) => id == control_id,
                DialogHitTarget::TextInput(id)
                | DialogHitTarget::Checkbox(id)
                | DialogHitTarget::Dropdown(id)
                | DialogHitTarget::CheckedListBox(id)
                | DialogHitTarget::Slider(id) => *id == control_id,
                DialogHitTarget::TabStrip => control_id == "tab_strip",
            })
            .map(|h| h.rect)
    }

    pub fn handle_mouse_move(&mut self, x: f32, y: f32) -> bool {
        if let Some((ref id, rect)) = self.active_slider_drag {
            let Some(ref mut active) = self.active else {
                return false;
            };
            let (changed, cmd) = active.update_slider_from_x(id, rect, x);
            if let Some(c) = cmd {
                self.pending_commands.push(c);
            }
            if changed {
                self.refresh_hits();
            }
            return changed;
        }
        if let Some((ref id, rect)) = self.active_text_drag {
            let Some(ref mut active) = self.active else {
                return false;
            };
            let mut changed = false;
            active.visit_text_inputs_mut(|inp_id, inp| {
                if inp_id == id {
                    changed = inp.handle_pointer_move(rect, x, y);
                }
            });
            return changed;
        }
        if let Some(rect) = self.active_clb_drag {
            if let Some(ActiveDialog::Options(ref mut d)) = self.active
                && d.active_sub_modal.is_none()
            {
                return d.browsers_clb.handle_pointer_move(rect, x, y);
            }
            return false;
        }
        if !self.is_open() {
            return false;
        }
        if self.last_hits.is_empty() {
            self.refresh_hits();
        }
        let tab_rect = self
            .last_hits
            .iter()
            .rfind(|h| matches!(h.target, DialogHitTarget::TabStrip))
            .map(|h| h.rect);
        let clb_rect = self
            .last_hits
            .iter()
            .rfind(|h| {
                matches!(
                    h.target,
                    DialogHitTarget::CheckedListBox("opt_gen_browsers")
                )
            })
            .map(|h| h.rect);
        let needs_hits_snapshot = matches!(self.active, Some(ActiveDialog::Options(_)))
            || self
                .active
                .as_ref()
                .is_some_and(ActiveDialog::has_open_dropdown);
        let hits_snapshot = if needs_hits_snapshot {
            self.last_hits.clone()
        } else {
            Vec::new()
        };

        let Some(ref mut active) = self.active else {
            return false;
        };
        let mut changed = false;
        if let Some(rect) = tab_rect
            && active.update_tab_hover(x, y, rect)
        {
            changed = true;
        }
        if let Some(rect) = clb_rect
            && let ActiveDialog::Options(d) = active
            && d.active_sub_modal.is_none()
            && d.browsers_clb.handle_pointer_move(rect, x, y)
        {
            changed = true;
        }
        if let ActiveDialog::Options(d) = active
            && d.update_hover(&hits_snapshot, x, y)
        {
            changed = true;
        }
        if !hits_snapshot.is_empty() && active.update_dropdown_hover(&hits_snapshot, x, y) {
            changed = true;
        }
        changed
    }

    pub fn handle_left_up(&mut self, _x: f32, _y: f32) -> bool {
        let mut changed = self.active_slider_drag.take().is_some();
        if self.active_text_drag.take().is_some()
            && let Some(ref mut active) = self.active
        {
            active.visit_text_inputs_mut(|_, inp| {
                if inp.handle_pointer_up() {
                    changed = true;
                }
            });
        }
        if self.active_clb_drag.take().is_some()
            && let Some(ActiveDialog::Options(ref mut d)) = self.active
            && d.browsers_clb.handle_pointer_up()
        {
            changed = true;
        }
        if let Some(ActiveDialog::Options(ref mut d)) = self.active
            && d.clear_pressed()
        {
            changed = true;
        }
        changed
    }

    pub fn handle_double_click(&mut self, x: f32, y: f32) -> bool {
        if !self.is_open() {
            return false;
        }
        if self.last_hits.is_empty() {
            self.refresh_hits();
        }
        let hit = self
            .last_hits
            .iter()
            .rfind(|h| h.rect.contains(x, y))
            .cloned();
        if let Some(DialogHit {
            rect,
            target: DialogHitTarget::TextInput(id),
        }) = hit
        {
            self.focused_id = Some(id.to_string());
            self.sync_focus_flags();
            let mut changed = false;
            if let Some(ref mut active) = self.active {
                active.visit_text_inputs_mut(|inp_id, inp| {
                    if inp_id == id {
                        changed = inp.handle_double_click(rect, x, y);
                    }
                });
            }
            return changed;
        }
        false
    }

    pub fn handle_ime_event(&mut self, event: &ImeEvent) -> bool {
        if !self.is_open() {
            return false;
        }
        let Some(fid) = self.focused_id.clone() else {
            return false;
        };
        let Some(ref mut active) = self.active else {
            return false;
        };
        let mut changed = false;
        let mut committed = false;
        active.visit_text_inputs_mut(|id, inp| {
            if id != fid {
                return;
            }
            match event {
                ImeEvent::StartComposition => {}
                ImeEvent::Composition(preedit) => {
                    inp.set_ime_composition(Some(preedit.clone()));
                    changed = true;
                }
                ImeEvent::Result(text) => {
                    inp.set_ime_composition(None);
                    inp.insert_str(text);
                    changed = true;
                    committed = true;
                }
                ImeEvent::EndComposition => {
                    if inp.ime_composition().is_some() {
                        inp.set_ime_composition(None);
                        changed = true;
                    }
                }
            }
        });
        if committed {
            match active {
                ActiveDialog::BatchDownload(d)
                    if matches!(fid.as_str(), "batch_pat" | "batch_from" | "batch_to") =>
                {
                    d.refresh_preview();
                }
                ActiveDialog::SpeedLimiter(d) if fid == "spd_limit_kbps" => {
                    d.sync_slider_from_input();
                }
                ActiveDialog::Options(d) if d.active_sub_modal.is_none() => {
                    d.sync_input_to_draft(&fid);
                }
                _ => {}
            }
        }
        if changed {
            self.refresh_hits();
        }
        changed
    }

    pub fn handle_wheel(&mut self, delta_lines: f32) -> bool {
        let c = self.last_bounds.center();
        self.handle_wheel_at_inner(delta_lines, None, c.x, c.y)
    }

    pub fn handle_wheel_at(&mut self, delta_lines: f32, x: f32, y: f32) -> bool {
        self.handle_wheel_at_inner(delta_lines, Some((x, y)), x, y)
    }

    fn handle_wheel_at_inner(
        &mut self,
        delta_lines: f32,
        cursor_pos: Option<(f32, f32)>,
        x: f32,
        y: f32,
    ) -> bool {
        if !self.is_open() || delta_lines.abs() < f32::EPSILON {
            return self.is_open();
        }
        if self.last_hits.is_empty() {
            self.refresh_hits();
        }

        let delta_rows = {
            let scaled = (-delta_lines * 3.0).round() as isize;
            if scaled == 0 {
                if delta_lines > 0.0 { -1 } else { 1 }
            } else {
                scaled
            }
        };

        // 1. Open dropdown popup consumes wheel first.
        let hits_snapshot = self.last_hits.clone();
        if let Some(ref mut active) = self.active
            && active.has_open_dropdown()
        {
            let mut dd_scrolled = false;
            active.visit_dropdowns_mut(|dd_id, dd| {
                if !dd.open {
                    return;
                }
                if let Some(h) = hits_snapshot
                    .iter()
                    .rfind(|h| matches!(h.target, DialogHitTarget::Dropdown(id) if id == dd_id))
                    && dd.handle_wheel(h.rect, x, y, delta_rows)
                {
                    dd_scrolled = true;
                }
            });
            if dd_scrolled {
                return true;
            }
        }

        // 2. Hovered or focused multiline TextInput consumes wheel.
        if let Some(ref mut active) = self.active {
            let focused_id = self.focused_id.clone();
            let mut ti_scrolled = false;
            active.visit_text_inputs_mut(|inp_id, inp| {
                if ti_scrolled || !inp.is_multiline() {
                    return;
                }
                if let Some(h) = hits_snapshot
                    .iter()
                    .rfind(|h| matches!(h.target, DialogHitTarget::TextInput(id) if id == inp_id))
                {
                    let hovered = cursor_pos.is_some_and(|(cx, cy)| h.rect.contains(cx, cy));
                    if (hovered || focused_id.as_deref() == Some(inp_id))
                        && inp.handle_wheel(h.rect, -delta_lines)
                    {
                        ti_scrolled = true;
                    }
                }
            });
            if ti_scrolled {
                return true;
            }
        }

        // 3. Per-dialog scroll containers.
        let scrolled = match self.active.as_mut() {
            Some(ActiveDialog::Options(d)) => d.handle_wheel(delta_lines, cursor_pos),
            Some(ActiveDialog::BrowserBatchLinks(d)) => {
                d.scroll_by(delta_rows);
                true
            }
            Some(ActiveDialog::Progress(d)) => d.scroll_active_list(delta_rows),
            Some(ActiveDialog::CompletionPopup(d)) => d.scroll_by(delta_rows),
            Some(ActiveDialog::CliMcpHelp(d)) => d.scroll_by(delta_rows),
            Some(ActiveDialog::Scheduler(d)) => d.scroll_items(delta_rows),
            Some(ActiveDialog::SiteGrabber(d)) => d.scroll_by(delta_rows),
            Some(ActiveDialog::ImportExport(d)) => d.scroll_by(delta_rows),
            Some(ActiveDialog::TorrentInspector(d)) => d.scroll_active_tab(delta_rows),
            Some(ActiveDialog::MediaHelpers(d)) => d.scroll_by(delta_rows),
            Some(ActiveDialog::RssFeedManager(d)) => d.scroll_by(delta_rows),
            Some(ActiveDialog::LanRemotePairing(d)) => d.scroll_devices(delta_rows),
            Some(ActiveDialog::NetworkDiagnostics(d)) => d.scroll_by(delta_rows),
            Some(ActiveDialog::CrashRecovery(d)) => d.scroll_by(delta_rows),
            Some(ActiveDialog::AutoUpdater(d)) => d.scroll_notes(delta_rows),
            _ => false,
        };
        if scrolled {
            self.refresh_hits();
        }
        self.is_open()
    }

    pub fn handle_left_click(
        &mut self,
        x: f32,
        y: f32,
        cfg: &AppConfig,
        clipboard: &mut dyn ClipboardBackend,
    ) -> ModalInteractionOutcome {
        if !self.is_open() {
            return ModalInteractionOutcome::default();
        }
        if self.last_hits.is_empty() {
            self.refresh_hits();
        }

        // Priority 1: any currently open Dropdown (including its floating option list).
        let open_dd_result = self.try_open_dropdown_click(x, y, cfg);
        if let Some(outcome) = open_dd_result {
            self.refresh_hits();
            return outcome;
        }

        // Priority 2: clicks outside lightweight modal boxes dismiss cleanly; form/data dialogs
        // ignore stray outside clicks so unsaved user input is never accidentally discarded.
        if !self.standalone_mode && !self.last_bounds.contains(x, y) {
            if self
                .active
                .as_ref()
                .is_some_and(ActiveDialog::allows_backdrop_dismiss)
            {
                let cmds = self.on_standalone_close_commands(cfg);
                self.close();
                return ModalInteractionOutcome {
                    handled: true,
                    needs_render: true,
                    closed: true,
                    commands: cmds,
                    ..Default::default()
                };
            }
            return ModalInteractionOutcome {
                handled: true,
                needs_render: false,
                ..Default::default()
            };
        }

        self.active_slider_drag = None;
        self.active_text_drag = None;
        self.active_clb_drag = None;
        let hit = self
            .last_hits
            .iter()
            .rfind(|h| h.rect.contains(x, y))
            .cloned();
        let Some(hit) = hit else {
            return ModalInteractionOutcome {
                handled: true,
                needs_render: false,
                ..Default::default()
            };
        };

        let mut outcome = ModalInteractionOutcome {
            handled: true,
            needs_render: true,
            ..Default::default()
        };

        match hit.target {
            DialogHitTarget::ModalClose => {
                if let Some(ActiveDialog::Options(ref mut d)) = self.active
                    && d.is_purge_confirm_open()
                {
                    d.dismiss_purge_confirm();
                    self.refresh_hits();
                } else if let Some(ref mut active) = self.active
                    && active.close_active_sub_modal()
                {
                    self.focused_id = None;
                    self.select_default_focus();
                    self.refresh_hits();
                } else if let Some(ActiveDialog::AddDownload(ref mut d)) = self.active
                    && d.has_pending_duplicate()
                {
                    d.cancel_duplicate_prompt();
                    self.refresh_hits();
                } else {
                    outcome
                        .commands
                        .extend(self.on_standalone_close_commands(cfg));
                    self.close();
                    outcome.closed = true;
                }
            }
            DialogHitTarget::TextInput(id) => {
                self.focused_id = Some(id.to_string());
                self.sync_focus_flags();
                let shift = is_shift_key_down();
                if let Some(ref mut active) = self.active {
                    active.visit_text_inputs_mut(|inp_id, inp| {
                        if inp_id == id {
                            let _ = inp.handle_pointer_down(hit.rect, x, y, shift);
                        }
                    });
                }
                self.active_text_drag = Some((id.to_string(), hit.rect));
            }
            DialogHitTarget::Checkbox(id) => {
                self.focused_id = Some(id.to_string());
                if let Some(ref mut active) = self.active {
                    active.toggle_checkbox(id);
                    match active {
                        ActiveDialog::Progress(d) => {
                            if id == "prog_limit_enable" {
                                outcome.commands.push(d.speed_limit_command());
                            } else if matches!(
                                id,
                                "prog_show_done"
                                    | "prog_open_done"
                                    | "prog_exit_done"
                                    | "prog_auto_extract"
                            ) {
                                outcome.commands.push(d.completion_options_command());
                            }
                        }
                        ActiveDialog::LanRemotePairing(d) if id == "rem_enabled" => {
                            if let Ok(cmd) = d.apply_to_config(cfg) {
                                outcome.commands.push(cmd);
                            }
                        }
                        ActiveDialog::BatchDownload(d) if id == "batch_wild_num" => {
                            d.refresh_preview();
                        }
                        _ => {}
                    }
                }
                self.sync_focus_flags();
                self.refresh_hits();
            }
            DialogHitTarget::Dropdown(id) => {
                self.focused_id = Some(id.to_string());
                if let Some(ref mut active) = self.active {
                    active.toggle_dropdown(id);
                }
                self.sync_focus_flags();
                self.refresh_hits();
            }
            DialogHitTarget::CheckedListBox(id) => {
                self.focused_id = Some(id.to_string());
                if let Some(ActiveDialog::Options(ref mut d)) = self.active
                    && id == "opt_gen_browsers"
                    && d.browsers_clb.handle_pointer_down(hit.rect, x, y)
                {
                    d.sync_browsers_clb_to_draft();
                    if d.browsers_clb.is_dragging_scrollbar() {
                        self.active_clb_drag = Some(hit.rect);
                    }
                }
                self.sync_focus_flags();
                self.refresh_hits();
            }
            DialogHitTarget::Slider(id) => {
                self.focused_id = Some(id.to_string());
                if let Some(ref mut active) = self.active {
                    let (_, cmd) = active.update_slider_from_x(id, hit.rect, x);
                    if let Some(c) = cmd {
                        outcome.commands.push(c);
                    }
                }
                self.active_slider_drag = Some((id.to_string(), hit.rect));
                self.sync_focus_flags();
                self.refresh_hits();
            }
            DialogHitTarget::TabStrip => {
                if let Some(ref mut active) = self.active
                    && active.handle_tab_click(x, y, hit.rect)
                {
                    if let ActiveDialog::Options(d) = active
                        && d.active_tab() == OptionsTab::UpdatesP2p
                        && d.should_auto_fetch_releases()
                    {
                        d.mark_catalog_fetch_started();
                        outcome.commands.push(EngineCommand::FetchReleaseCatalog {
                            include_prereleases: Some(d.draft.update_include_prereleases),
                        });
                    }
                    self.focused_id = None;
                    self.select_default_focus();
                }
                self.refresh_hits();
            }
            DialogHitTarget::Action(action_id) => {
                let was_sub = matches!(
                    self.active,
                    Some(ActiveDialog::Options(ref d)) if d.active_sub_modal.is_some()
                );
                let reopened_submodal = action_id.starts_with("opt_sub:");
                if let Some(ActiveDialog::Options(ref mut d)) = self.active {
                    let _ = d.set_pressed(Some(action_id.clone()));
                }
                if let Some(ref mut active) = self.active {
                    let act_out = active.handle_action(&action_id, cfg, clipboard);
                    outcome.browse_folder_target = act_out.browse_folder_target;
                    outcome.browse_file_target = act_out.browse_file_target;
                    outcome.save_file_target = act_out.save_file_target;
                    outcome.reload_themes_requested = act_out.reload_themes_requested;
                    outcome.resized_client = act_out.resized_client;
                    outcome.open_url_request = act_out.open_url_request;
                    outcome.open_folder_request = act_out.open_folder_request;
                    outcome.commands.extend(act_out.commands);
                    if act_out.closed {
                        self.close();
                        outcome.closed = true;
                        return outcome;
                    }
                }
                let is_sub = matches!(
                    self.active,
                    Some(ActiveDialog::Options(ref d)) if d.active_sub_modal.is_some()
                );
                if reopened_submodal || was_sub != is_sub {
                    self.focused_id = None;
                    self.select_default_focus();
                } else {
                    self.refresh_hits();
                }
            }
            DialogHitTarget::FooterButton(btn_id) => {
                if let Some(ActiveDialog::Options(ref mut d)) = self.active {
                    let _ = d.set_pressed(Some(btn_id.clone()));
                }
                outcome = self.activate_footer_button(&btn_id, cfg, clipboard);
            }
        }
        outcome
    }

    pub fn handle_key_down(
        &mut self,
        vk: u16,
        ctrl: bool,
        shift: bool,
        cfg: &AppConfig,
        clipboard: &mut dyn ClipboardBackend,
    ) -> ModalInteractionOutcome {
        const VK_BACK: u16 = 0x08;
        const VK_TAB: u16 = 0x09;
        const VK_RETURN: u16 = 0x0D;
        const VK_ESCAPE: u16 = 0x1B;
        const VK_SPACE: u16 = 0x20;
        const VK_END: u16 = 0x23;
        const VK_HOME: u16 = 0x24;
        const VK_LEFT: u16 = 0x25;
        const VK_UP: u16 = 0x26;
        const VK_RIGHT: u16 = 0x27;
        const VK_DOWN: u16 = 0x28;
        const VK_DELETE: u16 = 0x2E;
        const VK_A: u16 = 0x41;
        const VK_C: u16 = 0x43;
        const VK_V: u16 = 0x56;
        const VK_X: u16 = 0x58;

        if !self.is_open() {
            return ModalInteractionOutcome::default();
        }
        if self.last_hits.is_empty() {
            self.refresh_hits();
        }

        if vk == VK_ESCAPE {
            if let Some(ref mut active) = self.active {
                if active.close_open_dropdown() {
                    self.refresh_hits();
                    return ModalInteractionOutcome {
                        handled: true,
                        needs_render: true,
                        ..Default::default()
                    };
                }
                if let ActiveDialog::Options(d) = active
                    && d.is_purge_confirm_open()
                {
                    d.dismiss_purge_confirm();
                    self.refresh_hits();
                    return ModalInteractionOutcome {
                        handled: true,
                        needs_render: true,
                        ..Default::default()
                    };
                }
                if active.close_active_sub_modal() {
                    self.focused_id = None;
                    self.select_default_focus();
                    return ModalInteractionOutcome {
                        handled: true,
                        needs_render: true,
                        ..Default::default()
                    };
                }
                if let ActiveDialog::AddDownload(d) = active
                    && d.has_pending_duplicate()
                {
                    d.cancel_duplicate_prompt();
                    self.refresh_hits();
                    return ModalInteractionOutcome {
                        handled: true,
                        needs_render: true,
                        ..Default::default()
                    };
                }
            }
            let cmds = self.on_standalone_close_commands(cfg);
            self.close();
            return ModalInteractionOutcome {
                handled: true,
                needs_render: true,
                closed: true,
                commands: cmds,
                ..Default::default()
            };
        }

        // Open Dropdown or focused Dropdown keyboard navigation takes priority over Enter/Space/Arrows.
        let store_dir = self.store_base_dir();
        let root = effective_downloads_root(cfg, &self.downloads_root);
        let focused_snapshot = self.focused_id.clone();
        if let Some(ref mut active) = self.active {
            let mut dd_consumed = false;
            let mut dd_changed_id: Option<String> = None;
            let has_open_dd = active.has_open_dropdown();
            active.visit_dropdowns_mut(|dd_id, dd| {
                if dd_consumed {
                    return;
                }
                let target = if has_open_dd {
                    dd.open
                } else {
                    focused_snapshot.as_deref() == Some(dd_id)
                };
                if target {
                    let (consumed, changed) = dd.handle_key(vk);
                    if consumed {
                        dd_consumed = true;
                        if changed {
                            dd_changed_id = Some(dd_id.to_string());
                        }
                    }
                }
            });
            if dd_consumed {
                if let Some(ref dd_id) = dd_changed_id {
                    active.apply_dropdown_change_side_effects(dd_id, cfg, &root, &store_dir);
                }
                self.refresh_hits();
                return ModalInteractionOutcome {
                    handled: true,
                    needs_render: true,
                    ..Default::default()
                };
            }
        }

        // Focused CheckedListBox keyboard navigation (Up/Down/Home/End/Space).
        if focused_snapshot.as_deref() == Some("opt_gen_browsers")
            && let Some(ActiveDialog::Options(ref mut d)) = self.active
            && d.active_sub_modal.is_none()
            && d.browsers_clb.handle_key(vk)
        {
            d.sync_browsers_clb_to_draft();
            self.refresh_hits();
            return ModalInteractionOutcome {
                handled: true,
                needs_render: true,
                ..Default::default()
            };
        }

        if vk == VK_TAB {
            let mut order: Vec<String> = Vec::new();
            for h in &self.last_hits {
                let id_opt = match &h.target {
                    DialogHitTarget::TextInput(id)
                    | DialogHitTarget::Checkbox(id)
                    | DialogHitTarget::Dropdown(id)
                    | DialogHitTarget::CheckedListBox(id)
                    | DialogHitTarget::Slider(id) => Some((*id).to_string()),
                    DialogHitTarget::FooterButton(id) | DialogHitTarget::Action(id) => {
                        Some(id.clone())
                    }
                    DialogHitTarget::TabStrip | DialogHitTarget::ModalClose => None,
                };
                if let Some(id) = id_opt
                    && !order.iter().any(|existing| existing == &id)
                {
                    order.push(id);
                }
            }
            if !order.is_empty() {
                let cur_idx = self
                    .focused_id
                    .as_deref()
                    .and_then(|cur| order.iter().position(|x| x == cur));
                let next_idx = match cur_idx {
                    Some(i) if shift => (i + order.len() - 1) % order.len(),
                    Some(i) => (i + 1) % order.len(),
                    None if shift => order.len() - 1,
                    None => 0,
                };
                self.focused_id = Some(order[next_idx].clone());
                self.sync_focus_flags();
            }
            return ModalInteractionOutcome {
                handled: true,
                needs_render: true,
                ..Default::default()
            };
        }

        // Multiline TextInput consumes Enter/Up/Down BEFORE default accept button triggers.
        if matches!(vk, VK_RETURN | VK_UP | VK_DOWN)
            && let Some(ref fid) = focused_snapshot
            && let Some(ref mut active) = self.active
        {
            let ti_key = match vk {
                VK_RETURN => TextInputKey::Enter,
                VK_UP => TextInputKey::Up,
                _ => TextInputKey::Down,
            };
            if active.handle_focused_input_key(fid, ti_key, shift, clipboard, cfg, &root) {
                self.refresh_hits();
                return ModalInteractionOutcome {
                    handled: true,
                    needs_render: true,
                    ..Default::default()
                };
            }
        }

        if vk == VK_RETURN {
            let focused_footer = self.focused_id.as_deref().and_then(|fid| {
                self.last_hits.iter().find_map(|h| match &h.target {
                    DialogHitTarget::FooterButton(id) if id == fid => Some(id.clone()),
                    _ => None,
                })
            });
            let btn_id = focused_footer.or_else(|| {
                self.active
                    .as_ref()
                    .and_then(|a| a.default_accept_button().map(str::to_string))
            });
            if let Some(id) = btn_id {
                return self.activate_footer_button(&id, cfg, clipboard);
            }
            return ModalInteractionOutcome {
                handled: true,
                ..Default::default()
            };
        }

        let input_key = match vk {
            VK_LEFT => Some(TextInputKey::Left),
            VK_RIGHT => Some(TextInputKey::Right),
            VK_HOME => Some(TextInputKey::Home),
            VK_END => Some(TextInputKey::End),
            VK_BACK => Some(TextInputKey::Backspace),
            VK_DELETE => Some(TextInputKey::Delete),
            VK_A if ctrl => Some(TextInputKey::SelectAll),
            VK_C if ctrl => Some(TextInputKey::Copy),
            VK_V if ctrl => Some(TextInputKey::Paste),
            VK_X if ctrl => Some(TextInputKey::Cut),
            _ => None,
        };
        if let Some(key) = input_key
            && let Some(ref mut active) = self.active
            && let Some(ref fid) = self.focused_id
            && active.handle_focused_input_key(fid, key, shift, clipboard, cfg, &root)
        {
            self.refresh_hits();
            return ModalInteractionOutcome {
                handled: true,
                needs_render: true,
                ..Default::default()
            };
        }

        if vk == VK_SPACE
            && let Some(ref fid) = self.focused_id.clone()
        {
            let target_kind = self.last_hits.iter().find_map(|h| match &h.target {
                DialogHitTarget::Checkbox(id) if *id == fid => Some(1u8),
                DialogHitTarget::Dropdown(id) if *id == fid => Some(2u8),
                DialogHitTarget::FooterButton(id) if id == fid => Some(3u8),
                DialogHitTarget::Action(id) if id == fid => Some(4u8),
                _ => None,
            });
            match target_kind {
                Some(1) => {
                    let mut cmds = Vec::new();
                    if let Some(ref mut active) = self.active {
                        active.toggle_checkbox(fid);
                        match active {
                            ActiveDialog::Progress(d) => {
                                if fid == "prog_limit_enable" {
                                    cmds.push(d.speed_limit_command());
                                } else if matches!(
                                    fid.as_str(),
                                    "prog_show_done"
                                        | "prog_open_done"
                                        | "prog_exit_done"
                                        | "prog_auto_extract"
                                ) {
                                    cmds.push(d.completion_options_command());
                                }
                            }
                            ActiveDialog::LanRemotePairing(d) if fid == "rem_enabled" => {
                                if let Ok(cmd) = d.apply_to_config(cfg) {
                                    cmds.push(cmd);
                                }
                            }
                            ActiveDialog::BatchDownload(d) if fid == "batch_wild_num" => {
                                d.refresh_preview();
                            }
                            _ => {}
                        }
                    }
                    self.refresh_hits();
                    return ModalInteractionOutcome {
                        handled: true,
                        needs_render: true,
                        commands: cmds,
                        ..Default::default()
                    };
                }
                Some(2) => {
                    if let Some(ref mut active) = self.active {
                        active.toggle_dropdown(fid);
                    }
                    self.refresh_hits();
                    return ModalInteractionOutcome {
                        handled: true,
                        needs_render: true,
                        ..Default::default()
                    };
                }
                Some(3) => {
                    return self.activate_footer_button(fid, cfg, clipboard);
                }
                Some(4) => {
                    let mut out = ModalInteractionOutcome {
                        handled: true,
                        needs_render: true,
                        ..Default::default()
                    };
                    if let Some(ref mut active) = self.active {
                        let act_out = active.handle_action(fid, cfg, clipboard);
                        out.browse_folder_target = act_out.browse_folder_target;
                        out.browse_file_target = act_out.browse_file_target;
                        out.save_file_target = act_out.save_file_target;
                        out.reload_themes_requested = act_out.reload_themes_requested;
                        out.resized_client = act_out.resized_client;
                        out.open_url_request = act_out.open_url_request;
                        out.open_folder_request = act_out.open_folder_request;
                        out.commands.extend(act_out.commands);
                        if act_out.closed {
                            self.close();
                            out.closed = true;
                            return out;
                        }
                    }
                    self.refresh_hits();
                    return out;
                }
                _ => {}
            }
        }

        // Only allow Left/Right to switch tabs when no inner form control holds focus.
        let inner_control_focused = self.focused_id.as_deref().is_some_and(|fid| {
            self.last_hits.iter().any(|h| match &h.target {
                DialogHitTarget::TextInput(id)
                | DialogHitTarget::Checkbox(id)
                | DialogHitTarget::Dropdown(id)
                | DialogHitTarget::CheckedListBox(id)
                | DialogHitTarget::Slider(id) => *id == fid,
                DialogHitTarget::FooterButton(id) | DialogHitTarget::Action(id) => id == fid,
                DialogHitTarget::TabStrip | DialogHitTarget::ModalClose => false,
            })
        });
        if !inner_control_focused
            && matches!(vk, VK_LEFT | VK_RIGHT)
            && let Some(ref mut active) = self.active
            && active.handle_tab_nav(if vk == VK_LEFT {
                TabNavKey::Left
            } else {
                TabNavKey::Right
            })
        {
            let mut cmds = Vec::new();
            if let ActiveDialog::Options(d) = active
                && d.active_tab() == OptionsTab::UpdatesP2p
                && d.should_auto_fetch_releases()
            {
                d.mark_catalog_fetch_started();
                cmds.push(EngineCommand::FetchReleaseCatalog {
                    include_prereleases: Some(d.draft.update_include_prereleases),
                });
            }
            self.focused_id = None;
            self.select_default_focus();
            self.refresh_hits();
            return ModalInteractionOutcome {
                handled: true,
                needs_render: true,
                commands: cmds,
                ..Default::default()
            };
        }

        ModalInteractionOutcome {
            handled: true,
            ..Default::default()
        }
    }

    pub fn handle_char(
        &mut self,
        ch: char,
        clipboard: &mut dyn ClipboardBackend,
    ) -> ModalInteractionOutcome {
        if !self.is_open() || ch.is_control() {
            return ModalInteractionOutcome::default();
        }
        if self.focused_id.is_none() {
            self.select_default_focus();
        }
        let default_cfg = AppConfig::default();
        let root = self.downloads_root.clone();
        let changed =
            if let (Some(active), Some(fid)) = (self.active.as_mut(), self.focused_id.as_deref()) {
                active.handle_focused_input_key(
                    fid,
                    TextInputKey::Char(ch),
                    false,
                    clipboard,
                    &default_cfg,
                    &root,
                )
            } else {
                false
            };
        if changed {
            self.refresh_hits();
        }
        ModalInteractionOutcome {
            handled: true,
            needs_render: changed,
            ..Default::default()
        }
    }

    fn try_open_dropdown_click(
        &mut self,
        x: f32,
        y: f32,
        cfg: &AppConfig,
    ) -> Option<ModalInteractionOutcome> {
        let store_dir = self.store_base_dir();
        let root = effective_downloads_root(cfg, &self.downloads_root);
        let hits_snapshot = self.last_hits.clone();
        let active = self.active.as_mut()?;
        let consumed =
            active.handle_open_dropdown_click(&hits_snapshot, x, y, cfg, &root, &store_dir);
        consumed.then_some(ModalInteractionOutcome {
            handled: true,
            needs_render: true,
            ..Default::default()
        })
    }

    fn activate_footer_button(
        &mut self,
        btn_id: &str,
        cfg: &AppConfig,
        clipboard: &mut dyn ClipboardBackend,
    ) -> ModalInteractionOutcome {
        let mut outcome = ModalInteractionOutcome {
            handled: true,
            needs_render: true,
            ..Default::default()
        };
        let store_dir = self.store_base_dir();

        if btn_id == "sch_close" {
            outcome
                .commands
                .extend(self.on_standalone_close_commands(cfg));
            self.close();
            outcome.closed = true;
            return outcome;
        }
        if btn_id == "upd_later" {
            if let Some(ActiveDialog::AutoUpdater(ref mut d)) = self.active
                && let Some(cmd) = d.cancel_or_close_command()
            {
                outcome.commands.push(cmd);
                self.refresh_hits();
                return outcome;
            }
            self.close();
            outcome.closed = true;
            return outcome;
        }

        if matches!(
            btn_id,
            "add_cancel"
                | "prog_close"
                | "props_close"
                | "about_close"
                | "quick_cancel"
                | "lim_cancel"
                | "del_cancel"
                | "reg_close"
                | "tell_close"
                | "opt_cancel"
                | "batch_cancel"
                | "blinks_cancel"
                | "grab_close"
                | "ie_cancel"
                | "tor_cancel"
                | "ctor_cancel"
                | "med_close"
                | "rss_close"
                | "rem_close"
                | "diag_close"
                | "spdt_close"
                | "ck_close"
                | "rec_dismiss"
                | "ext_close"
                | "cli_close"
                | "qcd_cancel"
        ) {
            self.close();
            outcome.closed = true;
            return outcome;
        }

        let cached_items = self.cached_items.clone();
        let Some(ref mut active) = self.active else {
            return outcome;
        };

        let mut close_now = false;
        let mut reopen_focus = false;
        let mut open_switch_updater: Option<(String, bool, UpdateStatusView)> = None;

        match active {
            ActiveDialog::AddDownload(d) => {
                if matches!(btn_id, "add_queue" | "add_later" | "add_start")
                    && d.prepare_submit_with_duplicate_check(&cached_items, cfg)
                        .is_none()
                {
                    let will_start = btn_id == "add_start";
                    if let Ok(cmd) = d.to_engine_command(will_start, cfg, &store_dir) {
                        if d.standalone
                            && let Some(updated_cfg) =
                                d.maybe_updated_category_config(cfg, &store_dir)
                        {
                            outcome
                                .commands
                                .push(EngineCommand::update_config(updated_cfg));
                        }
                        outcome.commands.push(cmd);
                        close_now = true;
                    }
                }
            }
            ActiveDialog::Progress(d) => match btn_id {
                "prog_stop_live" => {
                    if d.is_ytdlp {
                        outcome.commands.push(d.stop_live_recording_command());
                        d.status = mhs_core::models::DownloadStatus::Paused;
                        d.status_text = "Saving MP4...".to_string();
                    }
                }
                "prog_pause" => {
                    outcome.commands.push(d.pause_command());
                    d.status = mhs_core::models::DownloadStatus::Paused;
                    d.status_text = "Paused".to_string();
                }
                "prog_resume" => {
                    outcome.commands.push(d.resume_command());
                    d.status = mhs_core::models::DownloadStatus::Downloading;
                    d.status_text = "Downloading".to_string();
                }
                "prog_cancel" => {
                    if let Some(cmd) = d.standalone_cancel_command() {
                        outcome.commands.push(cmd);
                    }
                    close_now = true;
                }
                _ => {}
            },
            ActiveDialog::Properties(d) => match btn_id {
                "props_verify" => {
                    d.start_verify_checksum_async();
                }
                "props_copy_hash" => {
                    if d.copy_hash_to_clipboard(clipboard) {
                        d.checksum_status = "Hash copied to clipboard".to_string();
                        d.validation_error = None;
                    }
                }
                "props_save" => {
                    if let Ok(cmd) = d.to_update_command(cfg) {
                        outcome.commands.push(cmd);
                        close_now = true;
                    }
                }
                _ => {}
            },
            ActiveDialog::QuickAdd(d) => {
                if btn_id == "quick_ok"
                    && let Ok(cmd) = d.to_engine_command(cfg, &store_dir)
                {
                    outcome.commands.push(cmd);
                    close_now = true;
                }
            }
            ActiveDialog::SpeedLimiter(d) => {
                if btn_id == "lim_apply"
                    && let Ok(cmd) = d.to_engine_command()
                {
                    outcome.commands.push(cmd);
                    close_now = true;
                }
            }
            ActiveDialog::CompletionPopup(d) => {
                if let Some(cmd) = d.build_snooze_config_if_changed(cfg) {
                    outcome.commands.push(cmd);
                }
                if let Some(full_path) = d.primary_file_path() {
                    if btn_id == "comp_open" {
                        outcome.open_file_request = Some(full_path);
                    } else if btn_id == "comp_open_with" {
                        outcome.open_with_request = Some(full_path);
                    } else if btn_id == "comp_open_folder"
                        && let Some(parent) = full_path.parent()
                    {
                        outcome.open_folder_request = Some(parent.to_path_buf());
                    }
                }
                close_now = true;
            }
            ActiveDialog::DeleteConfirm(d) => {
                if btn_id == "del_ok" {
                    outcome.commands.extend(d.to_engine_commands());
                    close_now = true;
                }
            }
            ActiveDialog::Registration(d) => match btn_id {
                "reg_upd" => {
                    outcome.commands.push(d.force_check_updates_command());
                    outcome.commands.push(EngineCommand::OpenUpdater);
                    close_now = true;
                }
                _ => {
                    if let Some(url) = d.external_url_for_action(btn_id) {
                        outcome.open_url_request = Some(url.to_string());
                    }
                }
            },
            ActiveDialog::TellAFriend(d) => match btn_id {
                "tell_copy" => {
                    d.copy_link(clipboard);
                }
                "tell_copy_msg" => {
                    d.copy_message(clipboard);
                }
                _ => {
                    if let Some(url) = d.external_url_for_action(btn_id) {
                        outcome.open_url_request = Some(url);
                    }
                }
            },
            ActiveDialog::BrowserExtensionGuide(d) => match btn_id {
                "ext_open_folder" => {
                    outcome.open_folder_request = Some(d.extension_dir_path());
                }
                "ext_copy_path" => {
                    let _ = d.copy_path(clipboard);
                }
                _ => {}
            },
            ActiveDialog::CliMcpHelp(d) => {
                if btn_id == "cli_copy" {
                    let _ = d.copy_all(clipboard);
                }
            }
            ActiveDialog::QueueCountdown(d) => {
                if btn_id == "qcd_now" {
                    if let Some(cmd) = d.take_execute_command() {
                        outcome.commands.push(cmd);
                    }
                    close_now = true;
                }
            }
            ActiveDialog::Options(d) => {
                if let Some(sub) = d.active_sub_modal {
                    let is_cancel = matches!(
                        btn_id,
                        "login_cancel"
                            | "cat_cancel"
                            | "prx_cancel"
                            | "ft_cancel"
                            | "deb_cancel"
                            | "br_cancel"
                            | "thm_cancel"
                            | "addbr_cancel"
                            | "keys_cancel"
                            | "ctx_cancel"
                            | "dp_cancel"
                            | "arch_close"
                            | "vsw_cancel"
                            | "help_ok"
                    );
                    if is_cancel {
                        d.close_sub_modal();
                        reopen_focus = true;
                    } else {
                        let mut saved_custom_theme = false;
                        let apply_res = match (sub, btn_id) {
                            (OptionsSubModalKind::SiteLogin, "login_ok") => {
                                Some(d.site_login_modal.apply_to_draft(&mut d.draft))
                            }
                            (OptionsSubModalKind::CategoryEditor, "cat_ok") => {
                                let was_new = d.category_modal.edit_index.is_none();
                                let res = d.category_modal.apply_to_draft(&mut d.draft);
                                if res.is_ok() && was_new && !d.draft.categories.is_empty() {
                                    d.selected_category_index = d.draft.categories.len() - 1;
                                }
                                Some(res)
                            }
                            (OptionsSubModalKind::ProxyBypass, "prx_ok") => {
                                Some(d.proxy_bypass_modal.apply_to_draft(&mut d.draft))
                            }
                            (OptionsSubModalKind::FileTypesExclusions, "ft_ok") => {
                                Some(d.filetypes_modal.apply_to_draft(&mut d.draft))
                            }
                            (OptionsSubModalKind::DebridAccount, "deb_ok") => {
                                Some(d.debrid_modal.apply_to_draft(&mut d.draft))
                            }
                            (OptionsSubModalKind::BrowserIntegration, "br_ok") => {
                                Some(d.browser_modal.apply_to_draft(&mut d.draft))
                            }
                            (OptionsSubModalKind::CustomThemeWcag, "thm_ok") => {
                                let res = d.custom_theme_modal.apply_to_draft(&mut d.draft);
                                if res.is_ok() {
                                    saved_custom_theme = true;
                                }
                                Some(res)
                            }
                            (OptionsSubModalKind::AddBrowser, "addbr_ok") => {
                                Some(d.add_browser_modal.apply_to_draft(&mut d.draft))
                            }
                            (OptionsSubModalKind::Keys, "keys_ok") => {
                                d.keys_modal.apply_to_draft(&mut d.draft);
                                Some(Ok(()))
                            }
                            (OptionsSubModalKind::ContextMenu, "ctx_ok") => {
                                d.context_menu_modal.apply_to_draft(&mut d.draft);
                                Some(Ok(()))
                            }
                            (OptionsSubModalKind::DownloadPanels, "dp_ok") => {
                                Some(d.download_panels_modal.apply_to_draft(&mut d.draft))
                            }
                            (OptionsSubModalKind::HostLimits, "hl_done") => Some(Ok(())),
                            (OptionsSubModalKind::VersionSwitchConfirm, "vsw_confirm") => {
                                Some(d.confirm_version_switch())
                            }
                            _ => None,
                        };
                        if let Some(Ok(())) = apply_res {
                            if saved_custom_theme {
                                d.refresh_themes_from_disk();
                                outcome.reload_themes_requested = true;
                            }
                            d.sync_widgets_from_draft();
                            d.close_sub_modal();
                            reopen_focus = true;
                        }
                    }
                } else if btn_id == "opt_ok" {
                    if let Ok(cmd) = d.apply() {
                        outcome.commands.push(cmd);
                        close_now = true;
                    }
                } else if btn_id == "opt_help" {
                    d.validation_error = None;
                    d.open_sub_modal(OptionsSubModalKind::OptionsHelp);
                    reopen_focus = true;
                }
                drain_options_side_effects_into_outcome(d, &mut outcome);
                if let Some((tag, allow_reinstall)) =
                    outcome.commands.iter().find_map(|c| match c {
                        EngineCommand::SwitchToVersion {
                            tag_name,
                            allow_reinstall,
                        } => Some((tag_name.clone(), *allow_reinstall)),
                        _ => None,
                    })
                {
                    if self.standalone_mode {
                        close_now = true;
                    } else {
                        open_switch_updater = Some((tag, allow_reinstall, d.update_status.clone()));
                    }
                }
            }
            ActiveDialog::Scheduler(d) => match btn_id {
                "sch_start" => {
                    let mut updated = cfg.clone();
                    if let Ok(cmds) = d.start_with_autosave(&mut updated) {
                        outcome.commands.extend(cmds);
                    }
                }
                "sch_stop" => {
                    let mut updated = cfg.clone();
                    if let Ok(cmds) = d.stop_with_autosave(&mut updated) {
                        outcome.commands.extend(cmds);
                    }
                }
                "sch_apply" => {
                    let mut updated = cfg.clone();
                    if let Ok(cmd) = d.apply_to_config(&mut updated) {
                        outcome.commands.push(cmd);
                        close_now = true;
                    }
                }
                _ => {}
            },
            ActiveDialog::BatchDownload(d) => {
                if matches!(btn_id, "batch_queue" | "batch_start_btn") {
                    let override_start = if btn_id == "batch_queue" {
                        Some(false)
                    } else {
                        None
                    };
                    if let Ok(cmd) = d.to_engine_command_with_mode(override_start) {
                        outcome.commands.push(cmd);
                        close_now = true;
                    }
                }
            }
            ActiveDialog::BrowserBatchLinks(d) => {
                if btn_id == "blinks_start"
                    && let Ok(cmd) = d.to_engine_command()
                {
                    outcome.commands.push(cmd);
                    close_now = true;
                }
            }
            ActiveDialog::SiteGrabber(d) => match btn_id {
                "grab_explore" => {
                    if d.crawling {
                        if let Some(cmd) = d.cancel_crawl_command() {
                            outcome.commands.push(cmd);
                        }
                    } else if let Ok(cmd) = d.start_crawl_command(next_dialog_request_id()) {
                        outcome.commands.push(cmd);
                    }
                }
                "grab_add_queue" => {
                    if let Ok(cmd) = d.to_engine_command(false) {
                        outcome.commands.push(cmd);
                        close_now = true;
                    }
                }
                "grab_download" => {
                    if let Ok(cmd) = d.to_engine_command(true) {
                        outcome.commands.push(cmd);
                        close_now = true;
                    }
                }
                _ => {}
            },
            ActiveDialog::ImportExport(d) => match btn_id {
                "ie_open_file" => {
                    outcome.browse_file_target = Some((
                        "ie_open_file".to_string(),
                        "EF2 / Text Link Lists (*.ef2;*.txt)",
                        &["*.ef2", "*.txt"],
                    ));
                }
                "ie_export_ef2" => {
                    outcome.save_file_target = Some((
                        "ie_export_ef2".to_string(),
                        "downloads.ef2".to_string(),
                        "IDM / MHS Export File (*.ef2)",
                        &["*.ef2"],
                    ));
                }
                "ie_export_txt" => {
                    outcome.save_file_target = Some((
                        "ie_export_txt".to_string(),
                        "downloads.txt".to_string(),
                        "Text Link List (*.txt)",
                        &["*.txt"],
                    ));
                }
                "ie_export" => {
                    let text = d.export_ef2_text();
                    clipboard.set_text(&text);
                }
                "ie_import" => {
                    if let Ok(cmd) = d.to_engine_command(true) {
                        outcome.commands.push(cmd);
                        close_now = true;
                    }
                }
                _ => {}
            },
            ActiveDialog::TorrentInspector(d) => {
                if matches!(btn_id, "tor_queue" | "tor_start")
                    && let Ok(cmd) = d.to_engine_command(btn_id == "tor_start", cfg)
                {
                    outcome.commands.push(cmd);
                    close_now = true;
                }
            }
            ActiveDialog::CreateTorrent(d) => {
                if btn_id == "ctor_ok"
                    && let Ok(cmd) = d.to_engine_command(next_dialog_request_id())
                {
                    outcome.commands.push(cmd);
                }
            }
            ActiveDialog::MediaHelpers(d) => match btn_id {
                "med_fetch" => {
                    if let Ok(cmd) = d.probe_command(next_dialog_request_id()) {
                        outcome.commands.push(cmd);
                    }
                }
                "med_dl" => {
                    if let Ok(cmd) = d.to_engine_command() {
                        outcome.commands.push(cmd);
                        close_now = true;
                    }
                }
                _ => {}
            },
            ActiveDialog::RssFeedManager(d) => match btn_id {
                "rss_save" => {
                    let u = d.feed_url_input.text().to_string();
                    let inc = d.include_filter_input.text().to_string();
                    let exc = d.exclude_filter_input.text().to_string();
                    let iv = d.check_interval_minutes;
                    let _ = d.add_feed(&u, &inc, &exc, iv);
                }
                "rss_fetch" => {
                    if let Ok(cmd) = d.fetch_feed_command(next_dialog_request_id()) {
                        outcome.commands.push(cmd);
                    }
                }
                "rss_dl_enc" => {
                    if let Ok(cmd) = d.download_selected_enclosures_command() {
                        outcome.commands.push(cmd);
                    }
                }
                "rss_apply" => {
                    outcome.commands.push(d.apply_config(cfg));
                    close_now = true;
                }
                _ => {}
            },
            ActiveDialog::LanRemotePairing(d) => match btn_id {
                "rem_regen" => {
                    let mut updated = cfg.clone();
                    d.regenerate_code(&mut updated);
                    outcome.commands.push(EngineCommand::update_config(updated));
                }
                "rem_save" => {
                    if d.sync_port_from_input().is_ok()
                        && let Ok(cmd) = d.apply_to_config(cfg)
                    {
                        outcome.commands.push(cmd);
                        close_now = true;
                    }
                }
                _ => {}
            },
            ActiveDialog::NetworkDiagnostics(d) => {
                if btn_id == "diag_run" {
                    outcome
                        .commands
                        .push(d.run_diagnostics_command(next_dialog_request_id()));
                }
            }
            ActiveDialog::SpeedTest(d) => {
                if btn_id == "spdt_start"
                    && let Ok(cmd) = d.start_test_command(next_dialog_request_id())
                {
                    outcome.commands.push(cmd);
                }
            }
            ActiveDialog::ChecksumTool(d) => match btn_id {
                "ck_run" => {
                    d.start_verify_async();
                }
                "ck_extract" => {
                    if let Ok(cmd) = d.extract_archive_command(next_dialog_request_id()) {
                        outcome.commands.push(cmd);
                    }
                }
                _ => {}
            },
            ActiveDialog::CrashRecovery(d) => {
                if btn_id == "rec_resume" {
                    outcome.commands.extend(d.resume_all_commands());
                    close_now = true;
                }
            }
            ActiveDialog::About(d) => {
                if let Some(url) = d.external_url_for_action(btn_id) {
                    outcome.open_url_request = Some(url.to_string());
                }
            }
            ActiveDialog::AutoUpdater(d) => match btn_id {
                "upd_open_github" => {
                    if let Some(url) = d.github_release_url() {
                        outcome.open_url_request = Some(url.to_string());
                    }
                }
                "upd_recheck" => {
                    outcome.commands.push(d.recheck_command());
                }
                "upd_skip" => {
                    let mut updated = cfg.clone();
                    outcome.commands.push(d.skip_this_version(&mut updated));
                    close_now = true;
                }
                "upd_now"
                    if !matches!(
                        d.stage,
                        AutoUpdaterStage::Downloading { .. }
                            | AutoUpdaterStage::VerifyingSha256
                            | AutoUpdaterStage::Swapping
                            | AutoUpdaterStage::ReadyToRestart
                    ) =>
                {
                    d.start_install_and_restart();
                    if d.explicit_switch_tag.is_some()
                        || d.direction != VersionSwitchDirection::Upgrade
                    {
                        let tag = d
                            .explicit_switch_tag
                            .clone()
                            .filter(|t| !t.trim().is_empty())
                            .or_else(|| {
                                let t = d.update_info.tag_name.trim();
                                (!t.is_empty()).then(|| t.to_string())
                            })
                            .unwrap_or_else(|| {
                                format!(
                                    "v{}",
                                    normalize_version_string(&d.update_info.latest_version)
                                )
                            });
                        outcome.commands.push(EngineCommand::SwitchToVersion {
                            tag_name: tag,
                            allow_reinstall: d.direction == VersionSwitchDirection::Reinstall,
                        });
                    } else {
                        outcome.commands.push(EngineCommand::ApplyVerifiedUpdate);
                    }
                }
                _ => {}
            },
        }

        if let Some((tag, allow_reinstall, dlg_status)) = open_switch_updater {
            if self.latest_update_status.available_releases.is_empty()
                && !dlg_status.available_releases.is_empty()
            {
                self.latest_update_status = dlg_status;
            }
            self.open_updater_for_switch(&tag, allow_reinstall);
        } else if close_now {
            self.close();
            outcome.closed = true;
        } else if reopen_focus {
            self.focused_id = None;
            self.select_default_focus();
        } else {
            self.refresh_hits();
        }
        outcome
    }

    pub fn build_draw_list(
        &mut self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) -> MhsResult<()> {
        self.last_bounds = bounds;
        self.last_palette = palette.clone();
        self.last_hits.clear();
        let Some(ref mut active) = self.active else {
            return Ok(());
        };
        active.render_into(bounds, palette, draw_list, Some(&mut self.last_hits))
    }
}

impl ActiveDialog {
    fn allows_backdrop_dismiss(&self) -> bool {
        matches!(
            self,
            ActiveDialog::About(_)
                | ActiveDialog::QuickAdd(_)
                | ActiveDialog::SpeedLimiter(_)
                | ActiveDialog::CompletionPopup(_)
                | ActiveDialog::DeleteConfirm(_)
                | ActiveDialog::Registration(_)
                | ActiveDialog::TellAFriend(_)
                | ActiveDialog::BrowserExtensionGuide(_)
                | ActiveDialog::CliMcpHelp(_)
                | ActiveDialog::NetworkDiagnostics(_)
                | ActiveDialog::SpeedTest(_)
        )
    }

    fn render_into(
        &mut self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        hits: Option<&mut Vec<DialogHit>>,
    ) -> MhsResult<()> {
        match self {
            ActiveDialog::AddDownload(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::Progress(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::Properties(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::About(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::QuickAdd(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::SpeedLimiter(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::CompletionPopup(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::DeleteConfirm(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::Registration(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::TellAFriend(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::Options(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::Scheduler(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::BatchDownload(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::BrowserBatchLinks(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::SiteGrabber(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::ImportExport(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::TorrentInspector(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::CreateTorrent(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::MediaHelpers(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::RssFeedManager(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::LanRemotePairing(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::NetworkDiagnostics(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::SpeedTest(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::ChecksumTool(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::CrashRecovery(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::AutoUpdater(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::BrowserExtensionGuide(d) => {
                d.render_into(bounds, palette, draw_list, hits)
            }
            ActiveDialog::CliMcpHelp(d) => d.render_into(bounds, palette, draw_list, hits),
            ActiveDialog::QueueCountdown(d) => d.render_into(bounds, palette, draw_list, hits),
        }
    }

    fn default_accept_button(&self) -> Option<&'static str> {
        match self {
            ActiveDialog::AddDownload(_) => Some("add_start"),
            ActiveDialog::Progress(_) => Some("prog_close"),
            ActiveDialog::Properties(_) => Some("props_save"),
            ActiveDialog::About(_) => Some("about_close"),
            ActiveDialog::QuickAdd(_) => Some("quick_ok"),
            ActiveDialog::SpeedLimiter(_) => Some("lim_apply"),
            ActiveDialog::CompletionPopup(_) => Some("comp_close"),
            ActiveDialog::DeleteConfirm(_) => Some("del_ok"),
            ActiveDialog::Registration(_) => Some("reg_upd"),
            ActiveDialog::TellAFriend(_) => Some("tell_close"),
            ActiveDialog::BrowserExtensionGuide(_) => Some("ext_close"),
            ActiveDialog::CliMcpHelp(_) => Some("cli_close"),
            ActiveDialog::QueueCountdown(_) => Some("qcd_cancel"),
            ActiveDialog::Options(d) => match d.active_sub_modal {
                Some(OptionsSubModalKind::SiteLogin) => Some("login_ok"),
                Some(OptionsSubModalKind::CategoryEditor) => Some("cat_ok"),
                Some(OptionsSubModalKind::ProxyBypass) => Some("prx_ok"),
                Some(OptionsSubModalKind::FileTypesExclusions) => Some("ft_ok"),
                Some(OptionsSubModalKind::DebridAccount) => Some("deb_ok"),
                Some(OptionsSubModalKind::BrowserIntegration) => Some("br_ok"),
                Some(OptionsSubModalKind::CustomThemeWcag) => Some("thm_ok"),
                Some(OptionsSubModalKind::AddBrowser) => Some("addbr_ok"),
                Some(OptionsSubModalKind::Keys) => Some("keys_ok"),
                Some(OptionsSubModalKind::ContextMenu) => Some("ctx_ok"),
                Some(OptionsSubModalKind::DownloadPanels) => Some("dp_ok"),
                Some(OptionsSubModalKind::ArchivePasswords) => Some("arch_close"),
                Some(OptionsSubModalKind::HostLimits) => Some("hl_done"),
                Some(OptionsSubModalKind::VersionSwitchConfirm) => Some("vsw_confirm"),
                Some(OptionsSubModalKind::OptionsHelp) => Some("help_ok"),
                None => Some("opt_ok"),
            },
            ActiveDialog::Scheduler(_) => Some("sch_apply"),
            ActiveDialog::BatchDownload(_) => Some("batch_start_btn"),
            ActiveDialog::BrowserBatchLinks(_) => Some("blinks_start"),
            ActiveDialog::SiteGrabber(_) => Some("grab_download"),
            ActiveDialog::ImportExport(_) => Some("ie_import"),
            ActiveDialog::TorrentInspector(_) => Some("tor_start"),
            ActiveDialog::CreateTorrent(_) => Some("ctor_ok"),
            ActiveDialog::MediaHelpers(_) => Some("med_dl"),
            ActiveDialog::RssFeedManager(_) => Some("rss_apply"),
            ActiveDialog::LanRemotePairing(_) => Some("rem_save"),
            ActiveDialog::NetworkDiagnostics(_) => Some("diag_close"),
            ActiveDialog::SpeedTest(_) => Some("spdt_start"),
            ActiveDialog::ChecksumTool(d) => match d.active_tab {
                ChecksumToolTab::ChecksumVerifier => Some("ck_run"),
                ChecksumToolTab::SafeArchiveExtractor => Some("ck_extract"),
            },
            ActiveDialog::CrashRecovery(_) => Some("rec_resume"),
            ActiveDialog::AutoUpdater(_) => Some("upd_now"),
        }
    }

    fn visit_text_inputs_mut(&mut self, mut f: impl FnMut(&str, &mut TextInput)) {
        match self {
            ActiveDialog::AddDownload(d) => {
                f("add_url", &mut d.url_input);
                f("add_savedir", &mut d.save_dir_input);
                f("add_filename", &mut d.file_name_input);
                f("add_rename", &mut d.deferred_rename_input);
                f("add_desc", &mut d.description_input);
                f("add_referer", &mut d.referer_input);
                f("add_proxy", &mut d.proxy_override_input);
                f("add_cookies", &mut d.cookies_input);
                f("add_checksum", &mut d.expected_checksum_input);
                if d.use_auth.checked {
                    f("add_auth_user", &mut d.auth_user_input);
                    f("add_auth_pass", &mut d.auth_pass_input);
                }
            }
            ActiveDialog::Progress(d) => {
                f("prog_limit_kbps", &mut d.speed_limit_input);
                f("prog_deferred_rename", &mut d.deferred_rename_input);
                f("prog_checksum", &mut d.item_checksum_input);
            }
            ActiveDialog::Properties(d) => {
                f("props_url", &mut d.url_input);
                f("props_referer", &mut d.referer_input);
                f("props_desc", &mut d.description_input);
                f("props_user", &mut d.auth_user_input);
                f("props_pass", &mut d.auth_pass_input);
                f("props_arch_pass", &mut d.archive_pass_input);
                f("props_expected", &mut d.expected_checksum_input);
            }
            ActiveDialog::TellAFriend(d) => {
                f("tell_url", &mut d.release_url_input);
                f("tell_msg", &mut d.invite_message_input);
            }
            ActiveDialog::QuickAdd(d) => f("quick_url", &mut d.url_input),
            ActiveDialog::SpeedLimiter(d) => f("spd_limit_kbps", &mut d.limit_input),
            ActiveDialog::Options(d) => match d.active_sub_modal {
                Some(OptionsSubModalKind::SiteLogin) => {
                    f("login_srv", &mut d.site_login_modal.server_input);
                    f("login_user", &mut d.site_login_modal.user_input);
                    f("login_pass", &mut d.site_login_modal.password_input);
                }
                Some(OptionsSubModalKind::CategoryEditor) => {
                    f("cat_name", &mut d.category_modal.name_input);
                    f("cat_exts", &mut d.category_modal.extensions_input);
                    f("cat_folder", &mut d.category_modal.folder_input);
                }
                Some(OptionsSubModalKind::ProxyBypass) => {
                    f("prx_pac", &mut d.proxy_bypass_modal.pac_script_input);
                    f("prx_bypass", &mut d.proxy_bypass_modal.excluded_sites_input);
                    f("prx_host", &mut d.proxy_bypass_modal.new_host_input);
                }
                Some(OptionsSubModalKind::FileTypesExclusions) => {
                    f("ft_exts", &mut d.filetypes_modal.extensions_input);
                    f("ft_excl_sites", &mut d.filetypes_modal.excluded_sites_input);
                    f(
                        "ft_excl_addrs",
                        &mut d.filetypes_modal.excluded_addresses_input,
                    );
                }
                Some(OptionsSubModalKind::DebridAccount) => {
                    f("deb_user", &mut d.debrid_modal.username_input);
                    f("deb_tok", &mut d.debrid_modal.token_input);
                }
                Some(OptionsSubModalKind::BrowserIntegration) => {
                    f("br_list", &mut d.browser_modal.enabled_browsers_input);
                    f("br_ctx", &mut d.browser_modal.context_menu_csv_input);
                    f("br_ext_id", &mut d.browser_modal.extension_id_input);
                }
                Some(OptionsSubModalKind::CustomThemeWcag) => {
                    f("thm_name", &mut d.custom_theme_modal.theme_name_input);
                    f("thm_bg_main", &mut d.custom_theme_modal.bg_main_input);
                    f("thm_bg_card", &mut d.custom_theme_modal.bg_card_input);
                    f("thm_bg_side", &mut d.custom_theme_modal.bg_sidebar_input);
                    f("thm_accent", &mut d.custom_theme_modal.accent_input);
                    f("thm_fg1", &mut d.custom_theme_modal.text_primary_input);
                    f("thm_fg2", &mut d.custom_theme_modal.text_secondary_input);
                    f("thm_grid", &mut d.custom_theme_modal.grid_alt_input);
                }
                Some(OptionsSubModalKind::AddBrowser) => {
                    f("addbr_path", &mut d.add_browser_modal.exe_path_input);
                }
                Some(OptionsSubModalKind::DownloadPanels) => {
                    f("dp_min_kb", &mut d.download_panels_modal.min_video_kb_input);
                }
                Some(OptionsSubModalKind::ArchivePasswords) => {
                    f("arch_pwd", &mut d.archive_passwords_modal.password_input);
                }
                Some(OptionsSubModalKind::HostLimits) => {
                    f("hl_host", &mut d.host_limits_modal.host_input);
                    f("hl_conns", &mut d.host_limits_modal.conns_input);
                }
                Some(
                    OptionsSubModalKind::Keys
                    | OptionsSubModalKind::ContextMenu
                    | OptionsSubModalKind::VersionSwitchConfirm
                    | OptionsSubModalKind::OptionsHelp,
                ) => {}
                None => match d.active_tab() {
                    OptionsTab::General => {
                        f("opt_gen_hotkey", &mut d.hotkey_input);
                    }
                    OptionsTab::FileTypes => {
                        f("opt_ft_types", &mut d.ft_types_input);
                        f("opt_ft_excl_sites", &mut d.ft_excl_sites_input);
                        f("opt_ft_min_kb", &mut d.ft_min_size_input);
                    }
                    OptionsTab::SaveTo => {
                        if !d.cat_exts_input.read_only() {
                            f("opt_save_cat_exts", &mut d.cat_exts_input);
                        }
                        f("opt_save_cat_dir", &mut d.cat_dir_input);
                        f("opt_save_tmp_dir", &mut d.tmp_dir_input);
                    }
                    OptionsTab::Downloads => {
                        f("opt_dl_av_exe", &mut d.av_exe_input);
                        f("opt_dl_av_args", &mut d.av_args_input);
                        f("opt_dl_native_ext_id", &mut d.native_ext_id_input);
                    }
                    OptionsTab::Connection => {
                        f("opt_conn_max", &mut d.conn_max_input);
                        f("opt_conn_retry_sec", &mut d.retry_sec_input);
                        f("opt_conn_max_ret", &mut d.max_retries_input);
                        f("opt_conn_glob_spd", &mut d.glob_spd_input);
                        f("opt_conn_ua", &mut d.ua_input);
                        f("opt_conn_quota_mb", &mut d.quota_mb_input);
                        f("opt_conn_quota_hrs", &mut d.quota_hrs_input);
                    }
                    OptionsTab::ProxySocks => {
                        f("opt_prx_host", &mut d.proxy_host_input);
                        f("opt_prx_port", &mut d.proxy_port_input);
                        f("opt_prx_user", &mut d.proxy_user_input);
                        f("opt_prx_pass", &mut d.proxy_pass_input);
                        f("opt_prx_socks_host", &mut d.socks_host_input);
                        f("opt_prx_socks_port", &mut d.socks_port_input);
                        f("opt_prx_pac", &mut d.pac_url_input);
                        f("opt_prx_doh_url", &mut d.custom_doh_input);
                        f("opt_prx_plain_dns", &mut d.plain_dns_input);
                        f("opt_prx_nextdns", &mut d.nextdns_input);
                    }
                    OptionsTab::SitesLogins => {
                        f("opt_login_srv", &mut d.login_quick_srv);
                        f("opt_login_user", &mut d.login_quick_user);
                        f("opt_login_pass", &mut d.login_quick_pass);
                    }
                    OptionsTab::DialUpVpn => {
                        f("opt_dial_conn", &mut d.dial_conn_input);
                    }
                    OptionsTab::Sounds => {
                        f("opt_snd_comp", &mut d.sound_complete_input);
                        f("opt_snd_err", &mut d.sound_error_input);
                    }
                    OptionsTab::DebridVault => {
                        f("opt_deb_tok", &mut d.debrid_tok_input);
                    }
                    OptionsTab::UpdatesP2p => {
                        f("opt_p2p_port", &mut d.tor_port_input);
                        f("opt_p2p_blocklist", &mut d.tor_blocklist_input);
                    }
                },
            },
            ActiveDialog::Scheduler(d) => {
                f("sch_new_q_name", &mut d.new_queue_name_input);
                f("sch_start_hhmm", &mut d.start_time_input);
                f("sch_once_date", &mut d.once_date_input);
                f("sch_stop_hhmm", &mut d.stop_time_input);
                f("sch_quota_mb", &mut d.quota_mb_input);
                f("sch_psync_min", &mut d.periodic_sync_min_input);
                f("sch_run_cmd", &mut d.run_command_input);
            }
            ActiveDialog::BatchDownload(d) => {
                f("batch_pat", &mut d.pattern_input);
                f("batch_from", &mut d.from_input);
                f("batch_to", &mut d.to_input);
                f("batch_folder", &mut d.save_folder_input);
            }
            ActiveDialog::BrowserBatchLinks(d) => {
                f("blinks_filter", &mut d.filter_input);
                f("blinks_savedir", &mut d.save_dir_input);
            }
            ActiveDialog::SiteGrabber(d) => {
                f("grab_url", &mut d.start_url_input);
                f("grab_regex", &mut d.custom_regex_input);
            }
            ActiveDialog::ImportExport(d) => f("ie_filter", &mut d.filter_input),
            ActiveDialog::TorrentInspector(d) => {
                f("tor_src", &mut d.source_input);
                f("tor_save", &mut d.save_dir_input);
                f("tor_rename", &mut d.rename_input);
            }
            ActiveDialog::CreateTorrent(d) => {
                f("ctor_src", &mut d.source_path_input);
                f("ctor_out", &mut d.output_path_input);
                f("ctor_trk", &mut d.new_tracker_input);
                f("ctor_comment", &mut d.comment_input);
                f("ctor_webseed", &mut d.webseed_input);
            }
            ActiveDialog::MediaHelpers(d) => match d.active_tab {
                MediaHelpersTab::VideoExtractor => {
                    f("med_vid_url", &mut d.video_url_input);
                    f("med_sub_langs", &mut d.subtitle_langs_input);
                }
                MediaHelpersTab::GalleryExtractor => f("med_gal_url", &mut d.gallery_url_input),
                MediaHelpersTab::ManagedHelpers => {}
            },
            ActiveDialog::RssFeedManager(d) => {
                f("rss_url", &mut d.feed_url_input);
                f("rss_inc", &mut d.include_filter_input);
                f("rss_exc", &mut d.exclude_filter_input);
            }
            ActiveDialog::LanRemotePairing(d) => {
                f("rem_port", &mut d.port_input);
                f("rem_lan_url", &mut d.lan_url_input);
            }
            ActiveDialog::SpeedTest(d) => f("spdtest_url", &mut d.test_url_input),
            ActiveDialog::ChecksumTool(d) => match d.active_tab {
                ChecksumToolTab::ChecksumVerifier => {
                    f("ck_file", &mut d.file_path_input);
                    f("ck_expected", &mut d.expected_digest_input);
                }
                ChecksumToolTab::SafeArchiveExtractor => {
                    f("ck_arch_file", &mut d.archive_path_input);
                    f("ck_arch_dest", &mut d.extract_dest_input);
                    f("ck_arch_pass", &mut d.archive_password_input);
                }
            },
            ActiveDialog::About(_)
            | ActiveDialog::CompletionPopup(_)
            | ActiveDialog::DeleteConfirm(_)
            | ActiveDialog::Registration(_)
            | ActiveDialog::NetworkDiagnostics(_)
            | ActiveDialog::CrashRecovery(_)
            | ActiveDialog::AutoUpdater(_)
            | ActiveDialog::BrowserExtensionGuide(_)
            | ActiveDialog::CliMcpHelp(_)
            | ActiveDialog::QueueCountdown(_) => {}
        }
    }

    fn visit_checkboxes_mut(&mut self, mut f: impl FnMut(&str, &mut Checkbox)) {
        match self {
            ActiveDialog::AddDownload(d) => {
                f("add_use_auth", &mut d.use_auth);
                f("add_queued", &mut d.scheduler_queued);
                f("add_incognito", &mut d.incognito);
                f("add_auto_extract", &mut d.auto_extract);
                f("add_bypass_debrid", &mut d.bypass_debrid);
                if matches!(d.mode, AddDownloadMode::FileInfoCapture) {
                    f("add_remember_cat", &mut d.remember_category_folder);
                }
            }
            ActiveDialog::Progress(d) => {
                f("prog_limit_enable", &mut d.use_item_speed_limit);
                f("prog_show_done", &mut d.show_complete_dialog);
                f("prog_open_done", &mut d.open_when_complete);
                f("prog_exit_done", &mut d.exit_app_on_complete);
                f("prog_auto_extract", &mut d.auto_extract);
            }
            ActiveDialog::Properties(d) => {
                f("props_auto_extract", &mut d.auto_extract);
                f("props_bypass_debrid", &mut d.bypass_debrid);
                f("props_private", &mut d.is_private);
            }
            ActiveDialog::QuickAdd(d) => f("quick_start_now", &mut d.start_immediately),
            ActiveDialog::SpeedLimiter(d) => f("spd_limit_enable", &mut d.enabled),
            ActiveDialog::CompletionPopup(d) => f("comp_dont_show", &mut d.dont_show_again),
            ActiveDialog::DeleteConfirm(d) => f("del_disk", &mut d.also_delete_disk_files),
            ActiveDialog::Options(d) => match d.active_sub_modal {
                Some(OptionsSubModalKind::CategoryEditor) => {
                    f("cat_remember", &mut d.category_modal.remember_last_path);
                }
                Some(OptionsSubModalKind::FileTypesExclusions) => {
                    f("ft_cap_open", &mut d.filetypes_modal.capture_opened_files);
                }
                Some(OptionsSubModalKind::DebridAccount) => {
                    f("deb_enabled", &mut d.debrid_modal.enabled);
                }
                Some(OptionsSubModalKind::BrowserIntegration) => {
                    f("br_vid_panel", &mut d.browser_modal.show_video_panel);
                    f("br_mini", &mut d.browser_modal.panel_mini_mode);
                }
                Some(OptionsSubModalKind::ContextMenu) => {
                    f("ctx_dl_file", &mut d.context_menu_modal.dl_file);
                    f("ctx_dl_video", &mut d.context_menu_modal.dl_video);
                    f("ctx_dl_all", &mut d.context_menu_modal.dl_all);
                }
                Some(OptionsSubModalKind::DownloadPanels) => {
                    f(
                        "dp_show_panel",
                        &mut d.download_panels_modal.show_video_panel,
                    );
                    f("dp_mini_mode", &mut d.download_panels_modal.panel_mini_mode);
                    f(
                        "dp_skip_auto",
                        &mut d.download_panels_modal.panel_skip_auto_start,
                    );
                }
                _ => {}
            },
            ActiveDialog::Scheduler(d) => {
                f("sch_en_start", &mut d.enable_start);
                f("sch_en_stop", &mut d.enable_stop);
                f("sch_startup", &mut d.start_on_startup);
                f("sch_psync", &mut d.periodic_sync);
                f("sch_exit_done", &mut d.exit_when_done);
                f("sch_hangup", &mut d.hang_up_when_done);
            }
            ActiveDialog::BatchDownload(d) => {
                f("batch_start", &mut d.start_immediately);
                f("batch_wild_num", &mut d.wildcard_numeric);
            }
            ActiveDialog::BrowserBatchLinks(d) => {
                f("blinks_hide_html", &mut d.hide_html);
                f("blinks_hide_img", &mut d.hide_images);
                f("blinks_queue_only", &mut d.queue_only);
            }
            ActiveDialog::SiteGrabber(d) => f("grab_same_host", &mut d.same_domain_only),
            ActiveDialog::ImportExport(d) => {
                f("ie_hide_html", &mut d.hide_html);
                f("ie_hide_img", &mut d.hide_images);
            }
            ActiveDialog::TorrentInspector(d) => {
                f("tor_seq", &mut d.sequential);
                f("tor_seed", &mut d.keep_seeding);
                f("tor_sub", &mut d.create_subfolder);
                f("tor_debrid", &mut d.accelerate_via_debrid);
            }
            ActiveDialog::CreateTorrent(d) => f("ctor_priv", &mut d.private_flag),
            ActiveDialog::MediaHelpers(d) => {
                f("med_sub_emb", &mut d.embed_subtitles);
                f("med_chap_emb", &mut d.embed_chapters);
            }
            ActiveDialog::RssFeedManager(d) => f("rss_auto", &mut d.auto_download),
            ActiveDialog::LanRemotePairing(d) => f("rem_enabled", &mut d.enabled),
            ActiveDialog::ChecksumTool(d)
                if d.active_tab == ChecksumToolTab::SafeArchiveExtractor =>
            {
                f("ck_arch_del", &mut d.delete_archive_after);
            }
            _ => {}
        }
    }

    fn visit_dropdowns_mut(&mut self, mut f: impl FnMut(&str, &mut Dropdown)) {
        match self {
            ActiveDialog::AddDownload(d) => {
                f("add_category", &mut d.category_dropdown);
                f("add_queue", &mut d.queue_dropdown);
            }
            ActiveDialog::Options(d) => match d.active_sub_modal {
                Some(OptionsSubModalKind::DebridAccount) => {
                    f("deb_provider", &mut d.debrid_modal.provider_dropdown);
                }
                Some(OptionsSubModalKind::Keys) => {
                    f("keys_prevent", &mut d.keys_modal.prevent_dropdown);
                    f("keys_force", &mut d.keys_modal.force_dropdown);
                }
                Some(_) => {}
                None => match d.active_tab() {
                    OptionsTab::General => {
                        f("opt_gen_lang", &mut d.lang_dropdown);
                        f("opt_gen_scale", &mut d.scale_dropdown);
                        f("opt_gen_speed_unit", &mut d.speed_unit_dropdown);
                    }
                    OptionsTab::SaveTo => {
                        f("opt_save_cat", &mut d.cat_dropdown);
                    }
                    OptionsTab::Downloads => {
                        f("opt_dl_theme", &mut d.theme_dropdown);
                        f("opt_dl_sub", &mut d.extract_subfolder_dropdown);
                        f("opt_dl_dup", &mut d.dup_mode_dropdown);
                    }
                    OptionsTab::Connection => {
                        f("opt_conn_profile", &mut d.conn_profile_dropdown);
                    }
                    OptionsTab::ProxySocks => {
                        f("opt_prx_dns_mode", &mut d.dns_mode_dropdown);
                        f("opt_prx_doh_prov", &mut d.doh_provider_dropdown);
                    }
                    OptionsTab::DialUpVpn => {
                        f("opt_dial_adapter", &mut d.bind_adapter_dropdown);
                    }
                    OptionsTab::DebridVault => {
                        f("opt_deb_prov", &mut d.debrid_prov_dropdown);
                    }
                    OptionsTab::FileTypes
                    | OptionsTab::SitesLogins
                    | OptionsTab::Sounds
                    | OptionsTab::UpdatesP2p => {}
                },
            },
            ActiveDialog::Scheduler(d) => f("sch_power", &mut d.power_action_dropdown),
            ActiveDialog::SiteGrabber(d) => f("grab_filter", &mut d.filter_dropdown),
            ActiveDialog::MediaHelpers(d) => f("med_aud_fmt", &mut d.audio_format_dropdown),
            ActiveDialog::ChecksumTool(d) => match d.active_tab {
                ChecksumToolTab::ChecksumVerifier => f("ck_algo", &mut d.algo_dropdown),
                ChecksumToolTab::SafeArchiveExtractor => {
                    f("ck_arch_sub", &mut d.subfolder_dropdown)
                }
            },
            _ => {}
        }
    }

    fn sync_focus(&mut self, focused_id: Option<&str>) {
        self.visit_text_inputs_mut(|id, inp| inp.set_focused(focused_id == Some(id)));
        self.visit_checkboxes_mut(|id, cb| cb.focused = focused_id == Some(id));
        self.visit_dropdowns_mut(|id, dd| dd.focused = focused_id == Some(id));
        match self {
            ActiveDialog::Progress(d) => {
                d.speed_slider.focused = focused_id == Some("prog_speed_slider")
            }
            ActiveDialog::SpeedLimiter(d) => {
                d.slider.focused = focused_id == Some("spd_limit_slider")
            }
            ActiveDialog::Options(d) => {
                d.browsers_clb.focused =
                    d.active_sub_modal.is_none() && focused_id == Some("opt_gen_browsers");
            }
            _ => {}
        }
    }

    fn toggle_checkbox(&mut self, id: &str) {
        self.visit_checkboxes_mut(|cb_id, cb| {
            if cb_id == id {
                cb.toggle();
            }
        });
    }

    fn toggle_dropdown(&mut self, id: &str) {
        self.visit_dropdowns_mut(|dd_id, dd| {
            if dd_id == id {
                dd.toggle_open();
            } else {
                dd.open = false;
            }
        });
    }

    fn close_open_dropdown(&mut self) -> bool {
        let mut closed = false;
        self.visit_dropdowns_mut(|_, dd| {
            if dd.open {
                dd.open = false;
                closed = true;
            }
        });
        closed
    }

    fn close_active_sub_modal(&mut self) -> bool {
        if let ActiveDialog::Options(d) = self
            && d.active_sub_modal.is_some()
        {
            d.close_sub_modal();
            return true;
        }
        false
    }

    fn has_open_dropdown(&self) -> bool {
        match self {
            ActiveDialog::AddDownload(d) => d.category_dropdown.open || d.queue_dropdown.open,
            ActiveDialog::Options(d) => match d.active_sub_modal {
                Some(OptionsSubModalKind::DebridAccount) => d.debrid_modal.provider_dropdown.open,
                Some(OptionsSubModalKind::Keys) => {
                    d.keys_modal.prevent_dropdown.open || d.keys_modal.force_dropdown.open
                }
                Some(_) => false,
                None => {
                    d.lang_dropdown.open
                        || d.scale_dropdown.open
                        || d.speed_unit_dropdown.open
                        || d.cat_dropdown.open
                        || d.theme_dropdown.open
                        || d.extract_subfolder_dropdown.open
                        || d.dup_mode_dropdown.open
                        || d.conn_profile_dropdown.open
                        || d.dns_mode_dropdown.open
                        || d.doh_provider_dropdown.open
                        || d.bind_adapter_dropdown.open
                        || d.debrid_prov_dropdown.open
                }
            },
            ActiveDialog::Scheduler(d) => d.power_action_dropdown.open,
            ActiveDialog::SiteGrabber(d) => d.filter_dropdown.open,
            ActiveDialog::MediaHelpers(d) => d.audio_format_dropdown.open,
            ActiveDialog::ChecksumTool(d) => d.algo_dropdown.open || d.subfolder_dropdown.open,
            _ => false,
        }
    }

    fn update_dropdown_hover(&mut self, hits: &[DialogHit], x: f32, y: f32) -> bool {
        let mut changed = false;
        self.visit_dropdowns_mut(|dd_id, dd| {
            if !dd.open {
                return;
            }
            if let Some(h) = hits
                .iter()
                .rfind(|h| matches!(h.target, DialogHitTarget::Dropdown(id) if id == dd_id))
                && dd.update_hover(h.rect, x, y)
            {
                changed = true;
            }
        });
        changed
    }

    fn update_tab_hover(&mut self, x: f32, y: f32, rect: RectF) -> bool {
        match self {
            ActiveDialog::Progress(d) => d.tabs.update_hover(x, y, rect),
            ActiveDialog::Options(d) => {
                d.active_sub_modal.is_none() && d.tab_strip.update_hover(x, y, rect)
            }
            ActiveDialog::TorrentInspector(d) => d.tabs.update_hover(x, y, rect),
            ActiveDialog::MediaHelpers(d) => d.tabs.update_hover(x, y, rect),
            ActiveDialog::ChecksumTool(d) => d.tabs.update_hover(x, y, rect),
            _ => false,
        }
    }

    fn apply_dropdown_change_side_effects(
        &mut self,
        dd_id: &str,
        cfg: &AppConfig,
        downloads_root: &Path,
        store_dir: &Path,
    ) {
        if dd_id == "add_category"
            && let ActiveDialog::AddDownload(d) = self
        {
            let cats = if cfg.categories.is_empty() {
                AppConfig::default_categories(downloads_root)
            } else {
                cfg.categories.clone()
            };
            let sel = d.selected_category().to_string();
            if let Some(rule) = cats.iter().find(|c| c.name.eq_ignore_ascii_case(&sel)) {
                let raw = rule.default_folder.trim();
                if !raw.is_empty()
                    && let Some(safe) =
                        mhs_app::normalize_safe_capture_save_directory(raw, store_dir)
                {
                    d.save_dir_input.set_text(&safe);
                }
            }
            d.update_remember_folder_label();
        } else if let ActiveDialog::Options(d) = self
            && d.active_sub_modal.is_none()
        {
            d.sync_dropdown_to_draft(dd_id);
        }
    }

    fn handle_open_dropdown_click(
        &mut self,
        hits: &[DialogHit],
        x: f32,
        y: f32,
        cfg: &AppConfig,
        downloads_root: &Path,
        store_dir: &Path,
    ) -> bool {
        let mut consumed = false;
        let mut changed_dd_id: Option<String> = None;
        self.visit_dropdowns_mut(|dd_id, dd| {
            if !dd.open {
                return;
            }
            if let Some(hit) = hits
                .iter()
                .rfind(|h| matches!(h.target, DialogHitTarget::Dropdown(id) if id == dd_id))
            {
                let (c, changed) = dd.handle_click(hit.rect, x, y);
                if c {
                    consumed = true;
                    if changed {
                        changed_dd_id = Some(dd_id.to_string());
                    }
                }
            } else {
                dd.open = false;
            }
        });
        if let Some(ref dd_id) = changed_dd_id {
            self.apply_dropdown_change_side_effects(dd_id, cfg, downloads_root, store_dir);
        }
        consumed
    }

    fn update_slider_from_x(
        &mut self,
        id: &str,
        rect: RectF,
        x: f32,
    ) -> (bool, Option<EngineCommand>) {
        match (self, id) {
            (ActiveDialog::SpeedLimiter(d), "spd_limit_slider") => {
                let _ = d.set_from_slider_x(rect, x);
                (true, None)
            }
            (ActiveDialog::Progress(d), "prog_speed_slider") => {
                let cmd = d.set_speed_from_slider_x(rect, x);
                (true, Some(cmd))
            }
            _ => (false, None),
        }
    }

    fn handle_tab_click(&mut self, x: f32, y: f32, rect: RectF) -> bool {
        match self {
            ActiveDialog::Progress(d) => {
                if let Some(idx) = d.tabs.click(x, y, rect) {
                    d.active_tab = ProgressTab::from_index(idx);
                    return true;
                }
            }
            ActiveDialog::Options(d) => {
                if d.active_sub_modal.is_none()
                    && let Some(idx) = d.tab_strip.click(x, y, rect)
                {
                    d.select_tab(OptionsTab::from_index(idx));
                    return true;
                }
            }
            ActiveDialog::TorrentInspector(d) => {
                if let Some(idx) = d.tabs.click(x, y, rect) {
                    let tab = match idx {
                        1 => TorrentInspectorTab::Files,
                        2 => TorrentInspectorTab::PeersTrackersPieceMap,
                        _ => TorrentInspectorTab::General,
                    };
                    d.select_tab(tab);
                    return true;
                }
            }
            ActiveDialog::MediaHelpers(d) => {
                if let Some(idx) = d.tabs.click(x, y, rect) {
                    let tab = match idx {
                        1 => MediaHelpersTab::GalleryExtractor,
                        2 => MediaHelpersTab::ManagedHelpers,
                        _ => MediaHelpersTab::VideoExtractor,
                    };
                    d.select_tab(tab);
                    return true;
                }
            }
            ActiveDialog::ChecksumTool(d) => {
                if let Some(idx) = d.tabs.click(x, y, rect) {
                    let tab = if idx == 1 {
                        ChecksumToolTab::SafeArchiveExtractor
                    } else {
                        ChecksumToolTab::ChecksumVerifier
                    };
                    d.select_tab(tab);
                    return true;
                }
            }
            _ => {}
        }
        false
    }

    fn handle_tab_nav(&mut self, nav: TabNavKey) -> bool {
        let bounds = RectF::new(0.0, 0.0, 680.0, 32.0);
        let opt_bounds = RectF::new(0.0, 0.0, 656.0, 56.0);
        match self {
            ActiveDialog::Progress(d) => {
                if d.tabs.handle_key(nav, bounds) {
                    d.active_tab = ProgressTab::from_index(d.tabs.selected_index());
                    true
                } else {
                    false
                }
            }
            ActiveDialog::Options(d) => {
                if d.active_sub_modal.is_none() && d.tab_strip.handle_key(nav, opt_bounds) {
                    let idx = d.tab_strip.selected_index();
                    d.select_tab(OptionsTab::from_index(idx));
                    true
                } else {
                    false
                }
            }
            ActiveDialog::TorrentInspector(d) => {
                if d.tabs.handle_key(nav, bounds) {
                    d.active_tab = match d.tabs.selected_index() {
                        1 => TorrentInspectorTab::Files,
                        2 => TorrentInspectorTab::PeersTrackersPieceMap,
                        _ => TorrentInspectorTab::General,
                    };
                    true
                } else {
                    false
                }
            }
            ActiveDialog::MediaHelpers(d) => {
                if d.tabs.handle_key(nav, bounds) {
                    d.active_tab = match d.tabs.selected_index() {
                        1 => MediaHelpersTab::GalleryExtractor,
                        2 => MediaHelpersTab::ManagedHelpers,
                        _ => MediaHelpersTab::VideoExtractor,
                    };
                    true
                } else {
                    false
                }
            }
            ActiveDialog::ChecksumTool(d) => {
                if d.tabs.handle_key(nav, bounds) {
                    let tab = if d.tabs.selected_index() == 1 {
                        ChecksumToolTab::SafeArchiveExtractor
                    } else {
                        ChecksumToolTab::ChecksumVerifier
                    };
                    d.select_tab(tab);
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    fn handle_focused_input_key(
        &mut self,
        focused_id: &str,
        key: TextInputKey,
        shift: bool,
        clipboard: &mut dyn ClipboardBackend,
        cfg: &AppConfig,
        downloads_root: &Path,
    ) -> bool {
        let mut handled = false;
        self.visit_text_inputs_mut(|id, inp| {
            if id == focused_id {
                handled = inp.handle_key(key, shift, clipboard);
            }
        });
        if handled {
            match self {
                ActiveDialog::AddDownload(d)
                    if matches!(focused_id, "add_url" | "add_filename") =>
                {
                    d.on_url_or_filename_edited(cfg, downloads_root);
                }
                ActiveDialog::BatchDownload(d)
                    if matches!(focused_id, "batch_pat" | "batch_from" | "batch_to") =>
                {
                    d.refresh_preview();
                }
                ActiveDialog::SpeedLimiter(d) if focused_id == "spd_limit_kbps" => {
                    d.sync_slider_from_input();
                }
                ActiveDialog::Options(d) if d.active_sub_modal.is_none() => {
                    d.sync_input_to_draft(focused_id);
                }
                _ => {}
            }
        }
        handled
    }

    fn handle_action(
        &mut self,
        action_id: &str,
        cfg: &AppConfig,
        clipboard: &mut dyn ClipboardBackend,
    ) -> ActiveActionOutcome {
        let mut out = ActiveActionOutcome::default();
        match self {
            ActiveDialog::AddDownload(d) => match action_id {
                "add_conn_dec" => d.max_connections = (d.max_connections - 1).max(1),
                "add_conn_inc" => {
                    let cap = cfg.max_allowed_connections_cap();
                    d.max_connections = (d.max_connections + 1).min(cap);
                }
                "add_browse" => {
                    out.browse_folder_target = Some("add_savedir");
                }
                "add_probe" => {
                    if let Some(cmd) = d.probe_command(next_dialog_request_id()) {
                        out.commands.push(cmd);
                    }
                }
                "add_dup_overwrite" => d.resolve_duplicate_overwrite(),
                "add_dup_unique" => d.resolve_duplicate_unique(),
                "add_dup_cancel" => d.cancel_duplicate_prompt(),
                _ => {}
            },
            ActiveDialog::Progress(d) => match action_id {
                "prog_unit_bytes" => {
                    d.select_speed_unit_pill(false);
                }
                "prog_unit_bits" => {
                    d.select_speed_unit_pill(true);
                }
                "prog_unit_toggle" => {
                    d.toggle_speed_unit();
                }
                "prog_toggle_details" => {
                    d.toggle_details();
                    if d.standalone {
                        out.resized_client = Some(d.target_window_size_dip());
                    }
                }
                "prog_limit_apply" => {
                    if let Ok(cmd) = d.sync_speed_from_input() {
                        out.commands.push(cmd);
                    }
                }
                "prog_apply_rename" => {
                    if let Ok(cmd) = d.apply_rename_command() {
                        out.commands.push(cmd);
                    }
                }
                "prog_apply_checksum" => {
                    out.commands.push(d.apply_checksum_command());
                }
                "prog_force_recheck" => {
                    out.commands.push(d.force_recheck_command());
                }
                _ => {}
            },
            ActiveDialog::Properties(d) => match action_id {
                "props_conn_dec" => d.max_connections = (d.max_connections - 1).max(1),
                "props_conn_inc" => {
                    let cap = cfg.max_allowed_connections_cap();
                    d.max_connections = (d.max_connections + 1).min(cap);
                }
                "props_extract" => {
                    if let Ok(cmd) = d.extract_archive_command(next_dialog_request_id(), cfg) {
                        out.commands.push(cmd);
                    }
                }
                _ => {}
            },
            ActiveDialog::CompletionPopup(d) => {
                if action_id == "comp_snooze" {
                    d.cycle_snooze();
                }
            }
            ActiveDialog::About(d) => {
                if let Some(url) = d.external_url_for_action(action_id) {
                    out.open_url_request = Some(url.to_string());
                }
            }
            ActiveDialog::Registration(d) => {
                if action_id == "reg_upd" {
                    out.commands.push(d.force_check_updates_command());
                    out.commands.push(EngineCommand::OpenUpdater);
                    out.closed = true;
                } else if let Some(url) = d.external_url_for_action(action_id) {
                    out.open_url_request = Some(url.to_string());
                }
            }
            ActiveDialog::TellAFriend(d) => match action_id {
                "tell_copy" => {
                    d.copy_link(clipboard);
                }
                "tell_copy_msg" => {
                    d.copy_message(clipboard);
                }
                _ => {
                    if let Some(url) = d.external_url_for_action(action_id) {
                        out.open_url_request = Some(url);
                    }
                }
            },
            ActiveDialog::BrowserExtensionGuide(d) => match action_id {
                "ext_open_folder" => {
                    out.open_folder_request = Some(d.extension_dir_path());
                }
                "ext_copy_path" => {
                    let _ = d.copy_path(clipboard);
                }
                _ => {}
            },
            ActiveDialog::CliMcpHelp(d) => {
                if action_id == "cli_copy" {
                    let _ = d.copy_all(clipboard);
                }
            }
            ActiveDialog::Options(d) => {
                if d.active_sub_modal == Some(OptionsSubModalKind::ProxyBypass)
                    && action_id == "prx_add_host"
                {
                    let pat = d.proxy_bypass_modal.new_host_input.text().to_string();
                    let conns = d.proxy_bypass_modal.new_host_conns;
                    match d.proxy_bypass_modal.add_host_limit(&pat, conns) {
                        Ok(()) => {
                            d.proxy_bypass_modal.new_host_input.set_text("");
                            d.proxy_bypass_modal.error = None;
                        }
                        Err(e) => d.proxy_bypass_modal.error = Some(e),
                    }
                } else {
                    let _ = d.perform_action(action_id);
                }
                drain_options_side_effects_into_action(d, &mut out);
            }
            ActiveDialog::Scheduler(d) => {
                if let Some(idx_str) = action_id.strip_prefix("sch_q:")
                    && let Ok(idx) = idx_str.parse::<usize>()
                {
                    d.select_queue(idx);
                } else if let Some(day_str) = action_id.strip_prefix("sch_day:")
                    && let Ok(day) = day_str.parse::<usize>()
                    && day < 7
                {
                    d.day_checks[day] = !d.day_checks[day];
                } else if let Some(item_str) = action_id.strip_prefix("sch_item:")
                    && let Ok(idx) = item_str.parse::<usize>()
                    && idx < d.queue_items.len()
                {
                    d.selected_item_index = Some(idx);
                } else {
                    match action_id {
                        "sch_add_q" => {
                            let _ = d.add_queue_from_input();
                        }
                        "sch_del_q" => {
                            let _ = d.delete_selected_queue();
                        }
                        "sch_conc_dec" => d.max_concurrent = (d.max_concurrent - 1).max(1),
                        "sch_conc_inc" => d.max_concurrent = (d.max_concurrent + 1).min(16),
                        "sch_ret_dec" => d.retries_per_file = (d.retries_per_file - 1).max(0),
                        "sch_ret_inc" => d.retries_per_file = (d.retries_per_file + 1).min(50),
                        "sch_item_up" => {
                            if let Some(cmd) = d.move_selected_item_up_command() {
                                out.commands.push(cmd);
                            }
                        }
                        "sch_item_down" => {
                            if let Some(cmd) = d.move_selected_item_down_command() {
                                out.commands.push(cmd);
                            }
                        }
                        "sch_item_remove" => {
                            if let Some(cmd) = d.remove_selected_item_command() {
                                out.commands.push(cmd);
                            }
                        }
                        _ => {}
                    }
                }
            }
            ActiveDialog::BatchDownload(d) => match action_id {
                "batch_pad_dec" => {
                    d.pad_width = d.pad_width.saturating_sub(1).max(1);
                    d.refresh_preview();
                }
                "batch_pad_inc" => {
                    d.pad_width = (d.pad_width + 1).min(8);
                    d.refresh_preview();
                }
                "batch_browse" => {
                    out.browse_folder_target = Some("batch_folder");
                }
                _ => {}
            },
            ActiveDialog::SiteGrabber(d) => {
                if let Some(idx_str) = action_id.strip_prefix("grab_row:")
                    && let Ok(idx) = idx_str.parse::<usize>()
                    && let Some((_, _, checked)) = d.discovered_urls.get_mut(idx)
                {
                    *checked = !*checked;
                } else {
                    match action_id {
                        "grab_depth_dec" => d.depth = (d.depth - 1).max(1),
                        "grab_depth_inc" => d.depth = (d.depth + 1).min(3),
                        "grab_check_all" => {
                            for (_, _, checked) in &mut d.discovered_urls {
                                *checked = true;
                            }
                        }
                        "grab_uncheck_all" => {
                            for (_, _, checked) in &mut d.discovered_urls {
                                *checked = false;
                            }
                        }
                        _ => {}
                    }
                }
            }
            ActiveDialog::ImportExport(d) => {
                if action_id == "ie_open_file" {
                    out.browse_file_target = Some((
                        "ie_open_file".to_string(),
                        "EF2 / Text Link Lists (*.ef2;*.txt)",
                        &["*.ef2", "*.txt"],
                    ));
                } else if action_id == "ie_export_ef2" {
                    out.save_file_target = Some((
                        "ie_export_ef2".to_string(),
                        "downloads.ef2".to_string(),
                        "IDM / MHS Export File (*.ef2)",
                        &["*.ef2"],
                    ));
                } else if action_id == "ie_export_txt" {
                    out.save_file_target = Some((
                        "ie_export_txt".to_string(),
                        "downloads.txt".to_string(),
                        "Text Link List (*.txt)",
                        &["*.txt"],
                    ));
                } else if let Some(idx_str) = action_id.strip_prefix("ie_row:")
                    && let Ok(idx) = idx_str.parse::<usize>()
                    && let Some((_, checked)) = d.entries.get_mut(idx)
                {
                    *checked = !*checked;
                }
            }
            ActiveDialog::BrowserBatchLinks(d) => {
                if action_id == "blinks_check_all" {
                    d.check_all_visible();
                } else if action_id == "blinks_uncheck_all" {
                    d.uncheck_all_visible();
                } else if action_id == "blinks_browse" {
                    out.browse_folder_target = Some("blinks_savedir");
                } else if action_id == "blinks_probe" {
                    if let Some(cmd) = d.probe_sizes_command(next_dialog_request_id()) {
                        out.commands.push(cmd);
                    }
                } else if action_id == "blinks_import" {
                    out.browse_file_target = Some((
                        "blinks_import".to_string(),
                        "EF2 / Text Files (*.ef2;*.txt)",
                        &["*.ef2", "*.txt"],
                    ));
                } else if let Some(idx_str) = action_id.strip_prefix("blinks_row:")
                    && let Ok(idx) = idx_str.parse::<usize>()
                {
                    d.toggle_row(idx);
                }
            }
            ActiveDialog::TorrentInspector(d) => {
                if action_id == "tor_browse" {
                    out.browse_folder_target = Some("tor_save");
                } else if action_id == "tor_browse_file" {
                    out.browse_file_target = Some((
                        "tor_src".to_string(),
                        "Torrent Files (*.torrent)",
                        &["*.torrent"],
                    ));
                } else if action_id == "tor_fetch" {
                    let _ = d.inspect_current_source(cfg);
                } else if action_id == "tor_select_all" {
                    for f in &mut d.files {
                        f.selected = true;
                    }
                } else if action_id == "tor_select_none" {
                    for f in &mut d.files {
                        f.selected = false;
                    }
                } else if let Some(idx_str) = action_id.strip_prefix("tor_file:")
                    && let Ok(idx) = idx_str.parse::<usize>()
                    && let Some(file) = d.files.get_mut(idx)
                {
                    file.selected = !file.selected;
                }
            }
            ActiveDialog::CreateTorrent(d) => {
                if let Some(idx_str) = action_id.strip_prefix("ctor_del_trk:")
                    && let Ok(idx) = idx_str.parse::<usize>()
                    && idx < d.trackers.len()
                {
                    d.trackers.remove(idx);
                } else {
                    match action_id {
                        "ctor_browse_src_file" => {
                            out.browse_file_target =
                                Some(("ctor_src".to_string(), "All Files (*.*)", &["*.*"]));
                        }
                        "ctor_browse_src_dir" => {
                            out.browse_folder_target = Some("ctor_src");
                        }
                        "ctor_browse_out" => {
                            out.save_file_target = Some((
                                "ctor_out".to_string(),
                                "archive.torrent".to_string(),
                                "Torrent Files (*.torrent)",
                                &["*.torrent"],
                            ));
                        }
                        "ctor_add_trk" => {
                            let trk = d.new_tracker_input.text().trim().to_string();
                            if !trk.is_empty() && !d.trackers.iter().any(|t| t == &trk) {
                                d.trackers.push(trk);
                                d.new_tracker_input.set_text("");
                            }
                        }
                        "ctor_add_webseed" => {
                            let ws = d.webseed_input.text().trim().to_string();
                            if !ws.is_empty() && !d.webseeds.iter().any(|w| w == &ws) {
                                d.webseeds.push(ws);
                                d.webseed_input.set_text("");
                            }
                        }
                        "ctor_piece_dec" => {
                            d.piece_size_bytes = (d.piece_size_bytes / 2).max(16_384);
                        }
                        "ctor_piece_inc" => {
                            d.piece_size_bytes = (d.piece_size_bytes * 2).min(16_777_216);
                        }
                        _ => {}
                    }
                }
            }
            ActiveDialog::MediaHelpers(d) => {
                if let Some(idx_str) = action_id.strip_prefix("med_helper:")
                    && let Ok(idx) = idx_str.parse::<usize>()
                {
                    if let Some(cmd) = d.install_helper_command(idx, next_dialog_request_id()) {
                        out.commands.push(cmd);
                    }
                } else if let Some(idx_str) = action_id.strip_prefix("med_item:")
                    && let Ok(idx) = idx_str.parse::<usize>()
                {
                    d.toggle_discovered_item(idx);
                } else if action_id == "med_check_all" {
                    d.check_all_discovered();
                } else if action_id == "med_uncheck_all" {
                    d.uncheck_all_discovered();
                }
            }
            ActiveDialog::RssFeedManager(d) => {
                if let Some(idx_str) = action_id.strip_prefix("rss_sel:")
                    && let Ok(idx) = idx_str.parse::<usize>()
                {
                    d.select_feed(idx);
                } else if let Some(idx_str) = action_id.strip_prefix("rss_enc:")
                    && let Ok(idx) = idx_str.parse::<usize>()
                {
                    d.toggle_enclosure(idx);
                } else {
                    match action_id {
                        "rss_del" => {
                            d.remove_selected();
                        }
                        "rss_int_dec" => {
                            d.check_interval_minutes = (d.check_interval_minutes - 5).max(5);
                        }
                        "rss_int_inc" => {
                            d.check_interval_minutes = (d.check_interval_minutes + 5).min(1440);
                        }
                        "rss_fetch" => {
                            if let Ok(cmd) = d.fetch_feed_command(next_dialog_request_id()) {
                                out.commands.push(cmd);
                            }
                        }
                        "rss_dl_enc" => {
                            if let Ok(cmd) = d.download_selected_enclosures_command() {
                                out.commands.push(cmd);
                            }
                        }
                        _ => {}
                    }
                }
            }
            ActiveDialog::LanRemotePairing(d) => {
                if action_id == "rem_open_web" {
                    if !d.lan_url.trim().is_empty() {
                        out.open_url_request = Some(d.lan_url.clone());
                    }
                } else if action_id == "rem_copy_url" {
                    let _ = d.copy_lan_url(clipboard);
                } else if let Some(idx_str) = action_id.strip_prefix("rem_revoke:")
                    && let Ok(idx) = idx_str.parse::<usize>()
                    && let Some(dev_id) = d.paired_devices.get(idx).map(|dev| dev.device_id.clone())
                {
                    d.revoke_device(&dev_id);
                }
            }
            ActiveDialog::ChecksumTool(_) => match action_id {
                "ck_browse_file" => {
                    out.browse_file_target =
                        Some(("ck_file".to_string(), "All Files (*.*)", &["*.*"]));
                }
                "ck_browse_arch" => {
                    out.browse_file_target = Some((
                        "ck_arch_file".to_string(),
                        "Archive Files (*.zip;*.tar;*.gz;*.tgz;*.7z;*.rar)",
                        &["*.zip", "*.tar", "*.gz", "*.tgz", "*.7z", "*.rar"],
                    ));
                }
                "ck_browse_dest" => {
                    out.browse_folder_target = Some("ck_arch_dest");
                }
                _ => {}
            },
            ActiveDialog::AutoUpdater(d) => match action_id {
                "upd_open_github" => {
                    if let Some(url) = d.github_release_url() {
                        out.open_url_request = Some(url.to_string());
                    }
                }
                "upd_recheck" => {
                    out.commands.push(d.recheck_command());
                }
                _ => {}
            },
            _ => {}
        }
        out
    }
}

fn drain_options_side_effects_into_outcome(
    d: &mut OptionsDialog,
    outcome: &mut ModalInteractionOutcome,
) {
    for eff in d.take_side_effects() {
        match eff {
            OptionsSideEffect::RestartBridge => {
                outcome.commands.push(EngineCommand::RestartBridge);
            }
            OptionsSideEffect::RegisterNativeHost { extension_id } => {
                let ext = extension_id.trim().to_string();
                outcome.commands.push(EngineCommand::RegisterNativeHost {
                    request_id: next_dialog_request_id(),
                    extension_id: (!ext.is_empty()).then_some(ext),
                });
            }
            OptionsSideEffect::PreviewSound { path, is_error } => {
                let trimmed = path.trim().to_string();
                outcome.commands.push(EngineCommand::PreviewSound {
                    wav_path: (!trimmed.is_empty()).then_some(trimmed),
                    is_error,
                });
            }
            OptionsSideEffect::VerifyDebrid { provider, token } => {
                outcome.commands.push(EngineCommand::VerifyDebridAccount {
                    request_id: next_dialog_request_id(),
                    provider,
                    api_token: token,
                });
            }
            OptionsSideEffect::PurgeVault => {
                outcome.commands.push(EngineCommand::ForgetAllSignIns);
            }
            OptionsSideEffect::CheckForUpdates => {
                outcome
                    .commands
                    .push(EngineCommand::CheckForUpdates { force: true });
            }
            OptionsSideEffect::ResetSkippedVersion => {
                outcome.commands.push(EngineCommand::ResetSkippedVersion);
            }
            OptionsSideEffect::RefreshReleaseCatalog {
                include_prereleases,
            } => {
                outcome.commands.push(EngineCommand::FetchReleaseCatalog {
                    include_prereleases: Some(include_prereleases),
                });
            }
            OptionsSideEffect::SwitchToVersion {
                tag_name,
                allow_reinstall,
            } => {
                outcome.commands.push(EngineCommand::SwitchToVersion {
                    tag_name,
                    allow_reinstall,
                });
            }
            OptionsSideEffect::CleanUpdateStaging => {
                outcome.commands.push(EngineCommand::CleanUpdateStaging);
            }
            OptionsSideEffect::OpenExternalUrl(url) => {
                if let Ok(parsed) = validate_external_uri(&url, false)
                    && parsed.scheme().eq_ignore_ascii_case("https")
                {
                    outcome.open_url_request = Some(url);
                }
            }
            OptionsSideEffect::ReloadThemes { .. } => {
                outcome.reload_themes_requested = true;
            }
            OptionsSideEffect::BrowseFolder { target } => {
                outcome.browse_folder_target = Some(target);
            }
            OptionsSideEffect::BrowseFile {
                target,
                filter_label,
                extensions,
            } => {
                outcome.browse_file_target = Some((target.to_string(), filter_label, extensions));
            }
        }
    }
}

fn drain_options_side_effects_into_action(d: &mut OptionsDialog, out: &mut ActiveActionOutcome) {
    for eff in d.take_side_effects() {
        match eff {
            OptionsSideEffect::RestartBridge => {
                out.commands.push(EngineCommand::RestartBridge);
            }
            OptionsSideEffect::RegisterNativeHost { extension_id } => {
                let ext = extension_id.trim().to_string();
                out.commands.push(EngineCommand::RegisterNativeHost {
                    request_id: next_dialog_request_id(),
                    extension_id: (!ext.is_empty()).then_some(ext),
                });
            }
            OptionsSideEffect::PreviewSound { path, is_error } => {
                let trimmed = path.trim().to_string();
                out.commands.push(EngineCommand::PreviewSound {
                    wav_path: (!trimmed.is_empty()).then_some(trimmed),
                    is_error,
                });
            }
            OptionsSideEffect::VerifyDebrid { provider, token } => {
                out.commands.push(EngineCommand::VerifyDebridAccount {
                    request_id: next_dialog_request_id(),
                    provider,
                    api_token: token,
                });
            }
            OptionsSideEffect::PurgeVault => {
                out.commands.push(EngineCommand::ForgetAllSignIns);
            }
            OptionsSideEffect::CheckForUpdates => {
                out.commands
                    .push(EngineCommand::CheckForUpdates { force: true });
            }
            OptionsSideEffect::ResetSkippedVersion => {
                out.commands.push(EngineCommand::ResetSkippedVersion);
            }
            OptionsSideEffect::RefreshReleaseCatalog {
                include_prereleases,
            } => {
                out.commands.push(EngineCommand::FetchReleaseCatalog {
                    include_prereleases: Some(include_prereleases),
                });
            }
            OptionsSideEffect::SwitchToVersion {
                tag_name,
                allow_reinstall,
            } => {
                out.commands.push(EngineCommand::SwitchToVersion {
                    tag_name,
                    allow_reinstall,
                });
            }
            OptionsSideEffect::CleanUpdateStaging => {
                out.commands.push(EngineCommand::CleanUpdateStaging);
            }
            OptionsSideEffect::OpenExternalUrl(url) => {
                if let Ok(parsed) = validate_external_uri(&url, false)
                    && parsed.scheme().eq_ignore_ascii_case("https")
                {
                    out.open_url_request = Some(url);
                }
            }
            OptionsSideEffect::ReloadThemes { .. } => {
                out.reload_themes_requested = true;
            }
            OptionsSideEffect::BrowseFolder { target } => {
                out.browse_folder_target = Some(target);
            }
            OptionsSideEffect::BrowseFile {
                target,
                filter_label,
                extensions,
            } => {
                out.browse_file_target = Some((target.to_string(), filter_label, extensions));
            }
        }
    }
}

/// Measured startup performance and working set metrics from `--bench-first-paint`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BenchFirstPaintMetrics {
    pub first_paint_ms: f64,
    pub working_set_mib: f64,
    pub used_warp: bool,
}

/// Desktop GUI runtime launch options passed from `bins/mhs-desktop`.
#[derive(Debug, Clone, Default)]
pub struct DesktopGuiOptions {
    pub start_minimized: bool,
    pub from_host_stealth: bool,
    pub prefer_warp: bool,
    pub auto_close_ms: u32,
    pub initial_url: Option<String>,
    pub initial_save_dir: Option<String>,
    pub initial_file_name: Option<String>,
    pub base_dir: Option<PathBuf>,
}

pub(crate) struct OleInitGuard {
    should_uninit: bool,
}

impl OleInitGuard {
    pub(crate) fn initialize() -> Self {
        let res = unsafe { OleInitialize(None) };
        Self {
            should_uninit: res.is_ok(),
        }
    }
}

impl Drop for OleInitGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe {
                OleUninitialize();
            }
        }
    }
}

/// Queries the high-resolution Windows monotonic QueryPerformanceCounter value.
pub fn query_performance_counter() -> i64 {
    let mut counter = 0i64;
    let _ = unsafe { QueryPerformanceCounter(&mut counter) };
    counter
}

/// Queries the Windows QueryPerformanceFrequency tick rate (ticks per second).
pub fn query_performance_frequency() -> i64 {
    let mut freq = 0i64;
    let _ = unsafe { QueryPerformanceFrequency(&mut freq) };
    freq
}

/// Queries current process working set memory in MiB via `K32GetProcessMemoryInfo`.
pub fn current_process_working_set_mib() -> f64 {
    unsafe {
        let proc = windows_sys::Win32::System::Threading::GetCurrentProcess();
        let mut pmc: windows_sys::Win32::System::ProcessStatus::PROCESS_MEMORY_COUNTERS =
            std::mem::zeroed();
        pmc.cb = std::mem::size_of::<
            windows_sys::Win32::System::ProcessStatus::PROCESS_MEMORY_COUNTERS,
        >() as u32;
        if windows_sys::Win32::System::ProcessStatus::K32GetProcessMemoryInfo(
            proc, &mut pmc, pmc.cb,
        ) != 0
        {
            pmc.WorkingSetSize as f64 / (1024.0 * 1024.0)
        } else {
            0.0
        }
    }
}

/// Executes the real cold Win32 + Direct2D first-paint benchmark probe: creates [`MainWindow`],
/// builds and presents the complete first frame, then measures elapsed QPC ms & process working set.
pub fn run_bench_first_paint(
    start_qpc: i64,
    qpc_freq: i64,
    cfg: &AppConfig,
    base_dir: Option<&Path>,
) -> MhsResult<BenchFirstPaintMetrics> {
    let _ole = OleInitGuard::initialize();
    let registry = ThemeRegistry::new(base_dir);
    let palette =
        ThemePaletteRuntime::from_registry(&registry, &cfg.theme_name, cfg.ui_scale_percent);
    let mut main_win = MainWindow::new(
        MainWindowConfig {
            visible: false,
            start_minimized: false,
            prefer_warp: false,
            enable_tray: false,
            enable_drop_target: false,
            ..Default::default()
        },
        cfg,
        palette,
    )?;
    let snap = UiSnapshot::default();
    main_win.render_frame(&snap, cfg)?;

    let end_qpc = query_performance_counter();
    let first_paint_ms = if qpc_freq > 0 {
        ((end_qpc - start_qpc).max(0) as f64) * 1000.0 / (qpc_freq as f64)
    } else {
        0.0
    };
    let working_set_mib = current_process_working_set_mib();
    let used_warp = main_win.used_warp();
    drop(main_win);

    Ok(BenchFirstPaintMetrics {
        first_paint_ms,
        working_set_mib,
        used_warp,
    })
}

/// Runs the native Win32/Direct2D STA window loop wired event-driven to [`AppKernel`].
pub fn run_desktop_gui(kernel: Arc<AppKernel>, options: DesktopGuiOptions) -> MhsResult<i32> {
    let _ole = OleInitGuard::initialize();
    let cfg = kernel.config_snapshot();
    let themes_base_dir = options
        .base_dir
        .clone()
        .unwrap_or_else(default_store_base_dir);
    let mut registry = ThemeRegistry::new(Some(&themes_base_dir));
    let mut active_theme = cfg.theme_name.clone();
    let mut active_scale = cfg.ui_scale_percent;
    let mut active_lang = cfg.language_code.clone();
    let palette = ThemePaletteRuntime::from_registry(&registry, &active_theme, active_scale);

    let win_cfg = MainWindowConfig {
        visible: !options.start_minimized && !options.from_host_stealth,
        start_minimized: options.start_minimized || options.from_host_stealth,
        prefer_warp: options.prefer_warp,
        enable_tray: true,
        enable_drop_target: true,
        ..Default::default()
    };

    let mut main_win = MainWindow::new(win_cfg, &cfg, palette.clone())?;
    main_win.set_paths(&cfg, options.base_dir.as_deref());
    main_win.set_standalone_progress_popups(true);
    let hwnd = main_win.hwnd();

    let mut popup_mgr =
        StandalonePopupManager::new(options.prefer_warp, palette, &cfg, options.base_dir.clone())?;

    let snap = kernel.snapshot();
    main_win.sync_snapshot_arc(Arc::clone(&snap), Arc::clone(&cfg));
    popup_mgr.sync_snapshot(&snap, &cfg);
    if let Some((dirty_marker_path, summary)) = kernel.take_prior_crash_info() {
        main_win.open_crash_recovery(snap.items.clone(), dirty_marker_path, summary);
    }
    if main_win.should_present_frame() {
        main_win.render_latest()?;
    }

    let mut events_rx = kernel.subscribe_events();
    kernel.set_snapshot_wakeup_hook(Some(main_win.snapshot_wakeup_hook()));

    if let Some(ref url) = options.initial_url
        && !url.trim().is_empty()
    {
        let _ = kernel.request_browser_capture(AddDownloadRequest {
            url: url.trim().to_string(),
            file_name: options.initial_file_name.clone(),
            save_directory: options.initial_save_dir.clone(),
            start_immediately: true,
            ..Default::default()
        });
    }

    let stop_event_pump = Arc::new(AtomicBool::new(false));
    let event_pump_handle = if let Ok(rt_handle) = tokio::runtime::Handle::try_current() {
        let mut wake_rx = kernel.subscribe_events();
        let stop_clone = Arc::clone(&stop_event_pump);
        let live_hwnd = main_win.live_hwnd_handle();
        Some(rt_handle.spawn(async move {
            loop {
                match wake_rx.recv().await {
                    Ok(UiEvent::SnapshotUpdated { .. }) => {}
                    Ok(_) => {
                        if stop_clone.load(Ordering::Acquire) {
                            break;
                        }
                        if let Ok(guard) = live_hwnd.lock()
                            && *guard != 0
                        {
                            unsafe {
                                let h = HWND(*guard as *mut c_void);
                                if !h.is_invalid() {
                                    let _ =
                                        PostMessageW(Some(h), WM_APP_EVENT, WPARAM(0), LPARAM(0));
                                }
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        if !stop_clone.load(Ordering::Acquire)
                            && let Ok(guard) = live_hwnd.lock()
                            && *guard != 0
                        {
                            unsafe {
                                let h = HWND(*guard as *mut c_void);
                                if !h.is_invalid() {
                                    let _ =
                                        PostMessageW(Some(h), WM_APP_EVENT, WPARAM(0), LPARAM(0));
                                }
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }))
    } else {
        None
    };

    if options.auto_close_ms > 0 && !hwnd.is_invalid() {
        unsafe {
            let _ = SetTimer(Some(hwnd), AUTO_CLOSE_TIMER_ID, options.auto_close_ms, None);
        }
    }

    let mut msg = MSG::default();
    let mut last_gen = snap.generation;
    let mut popup_coalesce_timer_running = false;

    // Drain any startup events (such as `options.initial_url`) before entering GetMessageW wait.
    pump_desktop_cycle(
        &kernel,
        &mut main_win,
        &mut popup_mgr,
        &mut events_rx,
        &mut registry,
        &themes_base_dir,
        &mut active_theme,
        &mut active_scale,
        &mut active_lang,
        &mut last_gen,
        hwnd,
        &mut popup_coalesce_timer_running,
    );

    loop {
        if main_win.is_exit_requested() {
            break;
        }
        let get_res = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if get_res.0 <= 0 {
            break;
        }
        if msg.message == WM_TIMER && msg.wParam.0 == AUTO_CLOSE_TIMER_ID {
            unsafe {
                let _ = KillTimer(Some(hwnd), AUTO_CLOSE_TIMER_ID);
                PostQuitMessage(0);
            }
            continue;
        }
        if msg.message == WM_TIMER && msg.wParam.0 == POPUP_COALESCE_TIMER_ID {
            let current_cfg = kernel.config_snapshot();
            popup_mgr.poll_completion_coalesce(&current_cfg, Instant::now());
        } else {
            unsafe {
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            }
        }

        // Drain any remaining queued messages cleanly before running a single coalesced frame/event sync.
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() } {
            if msg.message == WM_QUIT {
                main_win.request_exit();
                break;
            }
            if msg.message == WM_TIMER && msg.wParam.0 == AUTO_CLOSE_TIMER_ID {
                unsafe {
                    let _ = KillTimer(Some(hwnd), AUTO_CLOSE_TIMER_ID);
                    PostQuitMessage(0);
                }
                main_win.request_exit();
                break;
            }
            if msg.message == WM_TIMER && msg.wParam.0 == POPUP_COALESCE_TIMER_ID {
                let current_cfg = kernel.config_snapshot();
                popup_mgr.poll_completion_coalesce(&current_cfg, Instant::now());
            } else {
                unsafe {
                    let _ = TranslateMessage(&msg);
                    let _ = DispatchMessageW(&msg);
                }
            }
        }

        main_win.handle_chrome_actions();

        let cmds = main_win.drain_engine_commands();
        for cmd in cmds {
            if matches!(cmd, EngineCommand::Shutdown) {
                main_win.request_exit();
            }
            let _ = kernel.dispatch(cmd);
        }

        pump_desktop_cycle(
            &kernel,
            &mut main_win,
            &mut popup_mgr,
            &mut events_rx,
            &mut registry,
            &themes_base_dir,
            &mut active_theme,
            &mut active_scale,
            &mut active_lang,
            &mut last_gen,
            hwnd,
            &mut popup_coalesce_timer_running,
        );

        if main_win.is_exit_requested() {
            break;
        }
        if main_win.should_present_frame() {
            let _ = main_win.render_latest();
        }
    }

    stop_event_pump.store(true, Ordering::Release);
    if let Some(handle) = event_pump_handle {
        handle.abort();
    }
    kernel.set_snapshot_wakeup_hook(None);
    if popup_coalesce_timer_running && !hwnd.is_invalid() {
        unsafe {
            let _ = KillTimer(Some(hwnd), POPUP_COALESCE_TIMER_ID);
        }
    }
    if options.auto_close_ms > 0 && !hwnd.is_invalid() {
        unsafe {
            let _ = KillTimer(Some(hwnd), AUTO_CLOSE_TIMER_ID);
        }
    }
    popup_mgr.close_all();
    drop(popup_mgr);
    drop(main_win);
    Ok(0)
}

#[allow(clippy::too_many_arguments)]
fn pump_desktop_cycle(
    kernel: &Arc<AppKernel>,
    main_win: &mut MainWindow,
    popup_mgr: &mut StandalonePopupManager,
    events_rx: &mut tokio::sync::broadcast::Receiver<UiEvent>,
    registry: &mut ThemeRegistry,
    themes_base_dir: &Path,
    active_theme: &mut String,
    active_scale: &mut i32,
    active_lang: &mut String,
    last_gen: &mut u64,
    hwnd: HWND,
    popup_coalesce_timer_running: &mut bool,
) {
    let initial_cfg = kernel.config_snapshot();
    if let Some(tab_opt) = main_win.take_standalone_options_request() {
        popup_mgr.open_options(&initial_cfg, tab_opt);
    }
    for req in main_win.take_standalone_file_info_requests() {
        popup_mgr.open_file_info(req, &initial_cfg);
    }
    for urls in main_win.take_standalone_batch_links_requests() {
        popup_mgr.open_batch_urls(urls, &initial_cfg);
    }
    for src in main_win.take_standalone_torrent_requests() {
        popup_mgr.open_torrent_source(&src, &initial_cfg);
    }
    if let Some(balloon_action) = main_win.take_pending_balloon_action() {
        match balloon_action {
            TrayBalloonAction::RestoreMainWindow => main_win.show_and_activate(),
            TrayBalloonAction::OpenUpdater => {
                if let Some(info) = kernel.latest_update_result() {
                    main_win.open_updater(info);
                } else {
                    main_win.open_dialog(DialogId::AutoUpdater, &initial_cfg, None);
                }
                main_win.show_and_activate();
            }
            TrayBalloonAction::OpenCrashRecovery => {
                main_win.open_dialog(DialogId::CrashRecovery, &initial_cfg, None);
                main_win.show_and_activate();
            }
            TrayBalloonAction::OpenQueueCountdown => {
                main_win.show_and_activate();
            }
            TrayBalloonAction::OpenDownloadFolder(dir) => {
                execute_shell_action_unlocked(&ShellActionRequest::OpenFolder(dir));
            }
        }
    }

    loop {
        match events_rx.try_recv() {
            Ok(UiEvent::ShowMainWindowRequested) => {
                main_win.show_and_activate();
            }
            Ok(UiEvent::OpenUpdaterRequested) => {
                let latest_cfg = kernel.config_snapshot();
                if let Some(info) = kernel.latest_update_result() {
                    main_win.open_updater(info);
                } else {
                    main_win.open_dialog(DialogId::AutoUpdater, &latest_cfg, None);
                }
                for cmd in main_win.drain_engine_commands() {
                    if matches!(cmd, EngineCommand::Shutdown) {
                        main_win.request_exit();
                    }
                    let _ = kernel.dispatch(cmd);
                }
                main_win.show_and_activate();
            }
            Ok(UiEvent::CaptureDialogRequested(req)) => {
                let latest_cfg = kernel.config_snapshot();
                popup_mgr.enqueue_capture(*req, &latest_cfg);
            }
            Ok(UiEvent::BatchCaptureDialogRequested(req)) => {
                let latest_cfg = kernel.config_snapshot();
                popup_mgr.open_batch_capture(*req, &latest_cfg);
            }
            Ok(UiEvent::ProgressPopupRequested { id }) => {
                let latest_cfg = kernel.config_snapshot();
                let current = kernel.snapshot();
                if let Some(row) = current.items.iter().find(|r| r.id == id) {
                    popup_mgr.open_or_focus_progress(row, &latest_cfg);
                }
            }
            Ok(UiEvent::ProbeUrlResult {
                request_id,
                total_bytes,
                resume_supported,
                suggested_file_name,
                error,
            }) => {
                popup_mgr.apply_probe_result(
                    request_id,
                    total_bytes,
                    resume_supported,
                    suggested_file_name.as_deref(),
                    error.as_deref(),
                );
                let _ = main_win.handle_ui_event(&UiEvent::ProbeUrlResult {
                    request_id,
                    total_bytes,
                    resume_supported,
                    suggested_file_name,
                    error,
                });
            }
            Ok(UiEvent::DownloadCompleted {
                id,
                file_name,
                save_directory,
                open_when_complete,
                show_complete_dialog,
                exit_app_on_complete,
            }) => {
                let latest_cfg = kernel.config_snapshot();
                if latest_cfg.play_sound_complete {
                    let custom = latest_cfg.sound_complete_wav.trim();
                    let _ = play_wav_or_system_sound(
                        (!custom.is_empty()).then_some(custom),
                        SoundKind::Complete,
                    );
                }
                if open_when_complete && !file_name.trim().is_empty() {
                    let full_path = PathBuf::from(&save_directory).join(&file_name);
                    let _ = open_file_default(&full_path);
                }
                let current = kernel.snapshot();
                if let Some(row) = current.items.iter().find(|r| r.id == id).cloned()
                    && show_complete_dialog
                {
                    popup_mgr.on_download_completed(row, &latest_cfg, Instant::now());
                }
                if !main_win.is_visible() {
                    main_win.show_tray_balloon(
                        "Download Complete",
                        &file_name,
                        false,
                        TrayBalloonAction::OpenDownloadFolder(PathBuf::from(&save_directory)),
                    );
                }
                if exit_app_on_complete {
                    main_win.request_exit();
                    let _ = kernel.dispatch(EngineCommand::Shutdown);
                    unsafe {
                        PostQuitMessage(0);
                    }
                    break;
                }
            }
            Ok(UiEvent::DownloadFailed {
                file_name, error, ..
            }) => {
                let latest_cfg = kernel.config_snapshot();
                if latest_cfg.play_sound_error {
                    let custom = latest_cfg.sound_error_wav.trim();
                    let _ = play_wav_or_system_sound(
                        (!custom.is_empty()).then_some(custom),
                        SoundKind::Error,
                    );
                }
                main_win.show_tray_balloon(
                    "Download Failed",
                    &format!("{file_name}: {error}"),
                    true,
                    TrayBalloonAction::RestoreMainWindow,
                );
            }
            Ok(UiEvent::PriorCrashDetected {
                dirty_marker_path,
                summary,
            }) => {
                let current = kernel.snapshot();
                main_win.open_crash_recovery(current.items.clone(), dirty_marker_path, summary);
                main_win.show_tray_balloon(
                    "Crash Recovery Available",
                    "A previous session exited unexpectedly. Click to inspect recovery.",
                    true,
                    TrayBalloonAction::OpenCrashRecovery,
                );
            }
            Ok(UiEvent::QueueCompletionCountdown {
                actions,
                countdown_secs,
            }) => {
                let qname = actions.queue_name.clone();
                let power = actions.system_power_action_when_done.clone();
                let run_cmd = actions.run_command_when_done.clone();
                let exit_app = actions.exit_app_when_done;
                let hang_up = actions.hang_up_when_done;
                let dlg = QueueCountdownDialog::new(
                    qname.clone(),
                    power,
                    run_cmd,
                    exit_app,
                    hang_up,
                    countdown_secs,
                    Some(EngineCommand::ExecuteQueueCompletionActions(actions)),
                );
                main_win.open_queue_countdown(dlg);
                main_win.show_and_activate();
                main_win.show_tray_balloon(
                    "Queue Completed",
                    &format!("{qname} finished — post-queue action starting in {countdown_secs}s"),
                    false,
                    TrayBalloonAction::OpenQueueCountdown,
                );
            }
            Ok(UiEvent::QueueCompleted(actions))
            | Ok(UiEvent::QueueCompletionConfirmed(actions)) => {
                if actions.exit_app_when_done {
                    main_win.request_exit();
                    let _ = kernel.dispatch(EngineCommand::Shutdown);
                    unsafe {
                        PostQuitMessage(0);
                    }
                    break;
                }
            }
            Ok(UiEvent::UpdateAvailableNotified { latest_version, .. }) => {
                main_win.show_tray_balloon(
                    "Update Available",
                    &format!("MHS Download Manager v{latest_version} is available."),
                    false,
                    TrayBalloonAction::OpenUpdater,
                );
            }
            Ok(ev @ UiEvent::DebridVerified { .. }) => {
                if let UiEvent::DebridVerified {
                    ref provider,
                    ok,
                    ref username,
                    ref account_status,
                    ref error,
                    ..
                } = ev
                {
                    let msg = if ok {
                        if username.trim().is_empty() {
                            format!("{provider}: {account_status}")
                        } else {
                            format!("{provider}: {username} ({account_status})")
                        }
                    } else {
                        error
                            .clone()
                            .unwrap_or_else(|| format!("{provider}: verification failed"))
                    };
                    popup_mgr.apply_debrid_verify_result(provider, &msg, ok);
                }
                let _ = main_win.handle_ui_event(&ev);
            }
            Ok(ev @ UiEvent::BridgeRestarted { .. }) => {
                if let UiEvent::BridgeRestarted {
                    success,
                    ref message,
                    ..
                } = ev
                {
                    popup_mgr.apply_side_effect_status(message, !success);
                }
                let _ = main_win.handle_ui_event(&ev);
            }
            Ok(ev @ UiEvent::NativeHostRegistered { .. }) => {
                if let UiEvent::NativeHostRegistered {
                    ok, ref message, ..
                } = ev
                {
                    popup_mgr.apply_side_effect_status(message, !ok);
                }
                let _ = main_win.handle_ui_event(&ev);
            }
            Ok(ev @ UiEvent::BatchSizesProbed { .. }) => {
                if let UiEvent::BatchSizesProbed {
                    request_id,
                    ref sizes,
                } = ev
                {
                    popup_mgr.apply_batch_sizes_probed(request_id, sizes);
                }
                let _ = main_win.handle_ui_event(&ev);
            }
            Ok(ev @ UiEvent::NetworkDiagnosticsCompleted { .. }) => {
                if let UiEvent::NetworkDiagnosticsCompleted { ref report, .. } = ev {
                    let mut adapters: Vec<String> = report
                        .adapters
                        .iter()
                        .map(|a| a.name.clone())
                        .filter(|n| !n.trim().is_empty())
                        .collect();
                    if !adapters.is_empty() {
                        adapters.insert(0, "Any / System Default".to_string());
                        popup_mgr.update_options_adapters(adapters);
                    }
                }
                let _ = main_win.handle_ui_event(&ev);
            }
            Ok(
                ev @ (UiEvent::SiteCrawlCompleted { .. }
                | UiEvent::RssFeedFetched { .. }
                | UiEvent::MediaProbeCompleted { .. }
                | UiEvent::MediaHelperInstallProgress { .. }
                | UiEvent::ArchiveExtractCompleted { .. }
                | UiEvent::TorrentCreated { .. }
                | UiEvent::SpeedTestCompleted { .. }
                | UiEvent::UpdateDownloadProgress { .. }),
            ) => {
                let _ = main_win.handle_ui_event(&ev);
            }
            Ok(UiEvent::ShutdownRequested) | Err(TryRecvError::Closed) => {
                main_win.request_exit();
                unsafe {
                    PostQuitMessage(0);
                }
                break;
            }
            Ok(_) | Err(TryRecvError::Lagged(_)) => {}
            Err(TryRecvError::Empty) => break,
        }
    }

    if main_win.is_exit_requested() {
        return;
    }

    let mut force_theme_reload = main_win.take_pending_reload_themes();
    if popup_mgr.take_reload_themes_request() {
        force_theme_reload = true;
    }

    let current_cfg = kernel.config_snapshot();
    if force_theme_reload
        || !registry
            .list_available_theme_names()
            .iter()
            .any(|n| n.eq_ignore_ascii_case(&current_cfg.theme_name))
    {
        let refreshed_names = reload_custom_themes(registry, themes_base_dir);
        main_win.reload_available_themes(refreshed_names);
    }

    if force_theme_reload
        || current_cfg.theme_name != *active_theme
        || current_cfg.ui_scale_percent != *active_scale
        || current_cfg.language_code != *active_lang
    {
        *active_theme = current_cfg.theme_name.clone();
        *active_scale = current_cfg.ui_scale_percent;
        *active_lang = current_cfg.language_code.clone();
        let next_palette =
            ThemePaletteRuntime::from_registry(registry, active_theme, *active_scale);
        main_win.apply_language_and_theme(active_lang, next_palette.clone());
        popup_mgr.apply_theme(next_palette);
    }

    let current_snap = kernel.snapshot();
    if current_snap.generation != *last_gen {
        *last_gen = current_snap.generation;
        main_win.sync_snapshot_arc(Arc::clone(&current_snap), Arc::clone(&current_cfg));
        popup_mgr.sync_snapshot(&current_snap, &current_cfg);
    }

    popup_mgr.poll_completion_coalesce(&current_cfg, Instant::now());
    let (popup_cmds, popup_shells) = popup_mgr.pump_events_and_render(&current_cfg);
    if popup_mgr.take_reload_themes_request() {
        let refreshed_names = reload_custom_themes(registry, themes_base_dir);
        main_win.reload_available_themes(refreshed_names);
    }
    for cmd in popup_cmds {
        if let EngineCommand::SwitchToVersion {
            ref tag_name,
            allow_reinstall,
        } = cmd
        {
            main_win.open_updater_for_switch(tag_name, allow_reinstall);
            main_win.show_and_activate();
        }
        if matches!(cmd, EngineCommand::Shutdown) {
            main_win.request_exit();
        }
        let _ = kernel.dispatch(cmd);
    }
    for shell_action in popup_shells {
        execute_shell_action_unlocked(&shell_action);
    }

    let need_coalesce = popup_mgr.has_pending_coalesce();
    if need_coalesce && !*popup_coalesce_timer_running && !hwnd.is_invalid() {
        unsafe {
            let _ = SetTimer(Some(hwnd), POPUP_COALESCE_TIMER_ID, 620, None);
        }
        *popup_coalesce_timer_running = true;
    } else if !need_coalesce && *popup_coalesce_timer_running && !hwnd.is_invalid() {
        unsafe {
            let _ = KillTimer(Some(hwnd), POPUP_COALESCE_TIMER_ID);
        }
        *popup_coalesce_timer_running = false;
    }
}

// ============================================================================
// Shared Modal Interactive Hit-Testing, Focus & Retained Drawing Helpers
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DialogHitTarget {
    ModalClose,
    FooterButton(String),
    TabStrip,
    TextInput(&'static str),
    Checkbox(&'static str),
    Dropdown(&'static str),
    CheckedListBox(&'static str),
    Slider(&'static str),
    Action(String),
}

#[derive(Debug, Clone)]
pub(crate) struct DialogHit {
    pub rect: RectF,
    pub target: DialogHitTarget,
}

/// Outcome returned by interactive [`UiRouter`] mouse/keyboard handlers.
#[derive(Debug, Clone, Default)]
pub struct ModalInteractionOutcome {
    pub handled: bool,
    pub needs_render: bool,
    pub closed: bool,
    pub commands: Vec<EngineCommand>,
    pub open_file_request: Option<PathBuf>,
    pub open_with_request: Option<PathBuf>,
    pub open_folder_request: Option<PathBuf>,
    pub open_url_request: Option<String>,
    pub browse_folder_target: Option<&'static str>,
    pub browse_file_target: Option<(String, &'static str, &'static [&'static str])>,
    pub save_file_target: Option<(String, String, &'static str, &'static [&'static str])>,
    pub reload_themes_requested: bool,
    pub resized_client: Option<(f32, f32)>,
}

pub(crate) fn record_hit(
    hits: &mut Option<&mut Vec<DialogHit>>,
    rect: RectF,
    target: DialogHitTarget,
) {
    if let Some(list) = hits.as_deref_mut() {
        list.push(DialogHit { rect, target });
    }
}

pub(crate) fn record_action_hit(
    hits: &mut Option<&mut Vec<DialogHit>>,
    rect: RectF,
    action_id: impl Into<String>,
) {
    record_hit(hits, rect, DialogHitTarget::Action(action_id.into()));
}

pub(crate) fn render_modal_frame_with_hits(
    frame: &ModalDialogFrame,
    bounds: RectF,
    palette: &ThemePaletteRuntime,
    draw_list: &mut DrawList,
    hits: &mut Option<&mut Vec<DialogHit>>,
) -> MhsResult<(RectF, RectF)> {
    let res = frame.build_draw_list(bounds, palette, draw_list)?;
    if let Some(list) = hits.as_deref_mut()
        && let Ok((header_rect, _, _, btn_rects)) =
            frame.layout_rects(bounds, palette.scale_factor())
    {
        list.push(DialogHit {
            rect: ModalDialogFrame::close_button_rect(header_rect),
            target: DialogHitTarget::ModalClose,
        });
        for (btn, rect) in frame.buttons.iter().zip(btn_rects) {
            if btn.enabled {
                list.push(DialogHit {
                    rect,
                    target: DialogHitTarget::FooterButton(btn.id.clone()),
                });
            }
        }
    }
    Ok(res)
}

pub(crate) fn render_text_input(
    input: &TextInput,
    id: &'static str,
    rect: RectF,
    palette: &ThemePaletteRuntime,
    draw_list: &mut DrawList,
    hits: &mut Option<&mut Vec<DialogHit>>,
) {
    input.build_draw_list(rect, palette, draw_list);
    record_hit(hits, rect, DialogHitTarget::TextInput(id));
}

pub(crate) fn render_checkbox(
    cb: &Checkbox,
    id: &'static str,
    rect: RectF,
    palette: &ThemePaletteRuntime,
    draw_list: &mut DrawList,
    hits: &mut Option<&mut Vec<DialogHit>>,
) {
    cb.build_draw_list(rect, palette, draw_list);
    record_hit(hits, rect, DialogHitTarget::Checkbox(id));
}

pub(crate) fn render_dropdown(
    dd: &Dropdown,
    id: &'static str,
    rect: RectF,
    palette: &ThemePaletteRuntime,
    draw_list: &mut DrawList,
    hits: &mut Option<&mut Vec<DialogHit>>,
) {
    dd.build_draw_list(rect, palette, draw_list);
    record_hit(hits, rect, DialogHitTarget::Dropdown(id));
}

pub(crate) fn render_slider(
    sl: &Slider,
    id: &'static str,
    rect: RectF,
    palette: &ThemePaletteRuntime,
    draw_list: &mut DrawList,
    hits: &mut Option<&mut Vec<DialogHit>>,
) {
    sl.build_draw_list(rect, palette, draw_list);
    record_hit(hits, rect, DialogHitTarget::Slider(id));
}

pub(crate) fn render_tab_strip(
    tabs: &mut TabStrip,
    rect: RectF,
    palette: &ThemePaletteRuntime,
    draw_list: &mut DrawList,
    hits: &mut Option<&mut Vec<DialogHit>>,
) -> MhsResult<()> {
    tabs.build_draw_list(rect, palette, draw_list)?;
    record_hit(hits, rect, DialogHitTarget::TabStrip);
    Ok(())
}

pub(crate) fn render_action_button(
    action_id: impl Into<String>,
    label: &str,
    variant: ButtonVariant,
    rect: RectF,
    palette: &ThemePaletteRuntime,
    draw_list: &mut DrawList,
    hits: &mut Option<&mut Vec<DialogHit>>,
) {
    let id_str = action_id.into();
    let btn = Button::new(id_str.as_str(), label, variant);
    btn.build_draw_list(rect, palette, draw_list);
    record_action_hit(hits, rect, id_str);
}

pub(crate) fn default_store_base_dir() -> PathBuf {
    if let Ok(local) = mhs_win32::acl::get_local_app_data_dir() {
        return local.join("ShihabMehediIDM");
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA")
        && !local.trim().is_empty()
    {
        return PathBuf::from(local).join("ShihabMehediIDM");
    }
    PathBuf::from("ShihabMehediIDM")
}

// ============================================================================
// Shared Dialog Validators & Retained Theme-Token Drawing Helpers
// ============================================================================

/// Validates a download target URL (`http`, `https`, `ftp`, `ftps`, or `magnet`) while rejecting
/// unsafe schemes (`javascript:`, `file:`, `data:`), control/newline characters, and private SSRF targets.
pub fn validate_download_url(raw: &str) -> Result<String, String> {
    if raw.chars().any(|c| c.is_control()) {
        return Err("URL contains disallowed control or newline characters".to_string());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("URL cannot be empty".to_string());
    }
    let parsed = validate_external_uri(trimmed, true)
        .map_err(|e| format!("Invalid or disallowed URL: {e}"))?;
    let scheme = parsed.scheme();
    if scheme.eq_ignore_ascii_case("magnet") {
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("xt=urn:btih:") || lower.contains("xt=urn:btmh:") {
            return Ok(trimmed.to_string());
        }
        return Err("Magnet URI missing valid xt=urn:btih/btmh hash".to_string());
    }
    if matches!(scheme, "http" | "https" | "ftp" | "ftps") {
        Ok(trimmed.to_string())
    } else {
        Err(format!("Unsupported URL scheme '{scheme}'"))
    }
}

/// Validates an HTTP/HTTPS-only endpoint URL (for RSS feeds, DoH endpoints, PAC scripts, speed tests).
pub fn validate_http_only_url(raw: &str) -> Result<String, String> {
    if raw.chars().any(|c| c.is_control()) {
        return Err("URL contains disallowed control or newline characters".to_string());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("URL cannot be empty".to_string());
    }
    let parsed = validate_external_uri(trimmed, false)
        .map_err(|e| format!("Invalid or disallowed URL: {e}"))?;
    if matches!(parsed.scheme(), "http" | "https") {
        Ok(trimmed.to_string())
    } else {
        Err(format!(
            "Only http:// or https:// URLs are allowed (got '{}')",
            parsed.scheme()
        ))
    }
}

/// Validates a TCP/UDP port in `1..=65535`.
pub fn validate_port(port: i32) -> Result<u16, String> {
    if (1..=65535).contains(&port) {
        Ok(port as u16)
    } else {
        Err(format!("Port must be between 1 and 65535 (got {port})"))
    }
}

/// Validates and normalizes `HH:mm` wall-clock strings (accepting `7:5` -> `07:05`).
pub fn validate_hhmm(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let Some((h_raw, m_raw)) = trimmed.split_once(':') else {
        return Err("Time must be formatted as HH:mm".to_string());
    };
    let h: u32 = h_raw
        .trim()
        .parse()
        .map_err(|_| "Hour must be numeric (0..23)".to_string())?;
    let m: u32 = m_raw
        .trim()
        .parse()
        .map_err(|_| "Minute must be numeric (0..59)".to_string())?;
    if h > 23 || m > 59 {
        return Err(format!("Time out of range (got {h:02}:{m:02})"));
    }
    Ok(format!("{h:02}:{m:02}"))
}

/// Validates an ISO calendar date string (`YYYY-MM-DD`).
pub fn validate_yyyy_mm_dd(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let parts: Vec<&str> = trimmed.split('-').collect();
    if parts.len() != 3 {
        return Err("Date must be formatted as YYYY-MM-DD".to_string());
    }
    let y: i32 = parts[0]
        .parse()
        .map_err(|_| "Invalid year in YYYY-MM-DD".to_string())?;
    let m: u32 = parts[1]
        .parse()
        .map_err(|_| "Invalid month in YYYY-MM-DD".to_string())?;
    let d: u32 = parts[2]
        .parse()
        .map_err(|_| "Invalid day in YYYY-MM-DD".to_string())?;
    if chrono::NaiveDate::from_ymd_opt(y, m, d).is_none() {
        return Err(format!("Invalid calendar date: {trimmed}"));
    }
    Ok(format!("{y:04}-{m:02}-{d:02}"))
}

/// Formats a byte count concisely (`Unknown`, `B`, `KB`, `MB`, `GB`).
pub fn format_bytes_compact(bytes: i64) -> String {
    if bytes < 0 {
        return "Unknown".to_string();
    }
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let kb = bytes as f64 / 1024.0;
    if kb < 1024.0 {
        return format!("{kb:.1} KB");
    }
    let mb = kb / 1024.0;
    if mb < 1024.0 {
        return format!("{mb:.2} MB");
    }
    let gb = mb / 1024.0;
    format!("{gb:.2} GB")
}

/// Draws a standard left-aligned form label strictly via [`ColorToken`].
pub fn draw_field_label(draw_list: &mut DrawList, rect: RectF, text: &str) {
    draw_list.draw_text(
        rect,
        text,
        TextDrawStyle::default()
            .with_size(12.0)
            .with_weight(600)
            .with_alignment(TextAlignment::Leading),
        ColorToken::TextSecondary,
    );
}

/// Draws a two-column key/value readout row strictly via [`ColorToken`].
pub fn draw_kv_row(draw_list: &mut DrawList, x: f32, y: f32, width: f32, key: &str, value: &str) {
    let key_w = (width * 0.34).clamp(90.0, 210.0);
    draw_list.draw_text(
        RectF::new(x, y, key_w, 20.0),
        key,
        TextDrawStyle::default()
            .with_size(12.0)
            .with_weight(600)
            .with_alignment(TextAlignment::Leading),
        ColorToken::TextSecondary,
    );
    draw_list.draw_text(
        RectF::new(x + key_w + 8.0, y, (width - key_w - 8.0).max(20.0), 20.0),
        value,
        TextDrawStyle::default()
            .with_size(12.0)
            .with_alignment(TextAlignment::Leading),
        ColorToken::TextPrimary,
    );
}

/// Draws an inline error or informational banner strictly via [`ColorToken`].
pub fn draw_validation_banner(
    draw_list: &mut DrawList,
    rect: RectF,
    message: &str,
    is_error: bool,
) {
    if message.is_empty() || rect.width < 20.0 || rect.height < 14.0 {
        return;
    }
    let col = if is_error {
        ColorToken::AccentRed
    } else {
        ColorToken::AccentCyan
    };
    draw_list.fill_rounded_rect(rect, 5.0, crate::widgets::ThemeColor::with_alpha(col, 0.16));
    draw_list.stroke_rounded_rect(rect, 5.0, 1.0, col);
    draw_list.draw_text(
        rect.inset(8.0, 0.0),
        message,
        TextDrawStyle::default()
            .with_size(11.5)
            .with_weight(600)
            .with_alignment(TextAlignment::Leading),
        col,
    );
}

/// Draws a QR code boolean matrix cleanly inside `rect` using theme-invariant white quiet zone
/// (`ColorToken::CloseTextHot` = `#FFFFFF`) and dark slate modules (`ColorToken::ComboArrowFg` = `#0F172A`)
/// so QR codes remain scannable on both dark and light themes.
pub fn draw_qr_matrix_box(draw_list: &mut DrawList, rect: RectF, matrix: &[Vec<bool>]) {
    draw_list.fill_rounded_rect(rect, 6.0, ColorToken::CloseTextHot);
    draw_list.stroke_rounded_rect(rect, 6.0, 1.0, ColorToken::Border);
    let rows = matrix.len();
    if rows == 0 {
        return;
    }
    let cols = matrix[0].len();
    if cols == 0 {
        return;
    }
    let pad = 6.0;
    let inner = rect.inset(pad, pad);
    let cell_w = inner.width / (cols as f32);
    let cell_h = inner.height / (rows as f32);
    for (r, line) in matrix.iter().enumerate() {
        for (c, &dark) in line.iter().enumerate() {
            if dark {
                draw_list.fill_rect(
                    RectF::new(
                        inner.x + (c as f32) * cell_w,
                        inner.y + (r as f32) * cell_h,
                        cell_w.ceil(),
                        cell_h.ceil(),
                    ),
                    ColorToken::ComboArrowFg,
                );
            }
        }
    }
}

/// Enumerates non-loopback Windows network adapter friendly names via `GetAdaptersAddresses`,
/// prepending `"Any / System Default"` to match `mhs_net::enumerate_live_adapter_names`.
pub(crate) fn enumerate_live_adapter_names() -> Vec<String> {
    use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
        GetAdaptersAddresses, IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::Networking::WinSock::AF_UNSPEC;

    const MAX_ADAPTER_BUF_BYTES: usize = 4 * 1024 * 1024;
    let mut names = vec!["Any / System Default".to_string()];
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut buf_bytes: u32 = 32 * 1024;
    let mut aligned_buf: Vec<u64>;

    loop {
        let words = (buf_bytes as usize)
            .div_ceil(std::mem::size_of::<u64>())
            .max(1);
        aligned_buf = vec![0u64; words];
        let mut size = (aligned_buf.len() * std::mem::size_of::<u64>()) as u32;
        let rc = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC as u32,
                flags,
                std::ptr::null(),
                aligned_buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>(),
                &mut size,
            )
        };
        if rc == NO_ERROR {
            break;
        }
        if rc == ERROR_BUFFER_OVERFLOW
            && (size as usize) <= MAX_ADAPTER_BUF_BYTES
            && size > buf_bytes
        {
            buf_bytes = size;
            continue;
        }
        return names;
    }

    let mut cur = aligned_buf.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    while !cur.is_null() {
        let adapter = unsafe { &*cur };
        if adapter.IfType != IF_TYPE_SOFTWARE_LOOPBACK && !adapter.FriendlyName.is_null() {
            let mut len = 0usize;
            unsafe {
                while len < 4096 && *adapter.FriendlyName.add(len) != 0 {
                    len += 1;
                }
                let friendly =
                    String::from_utf16_lossy(std::slice::from_raw_parts(adapter.FriendlyName, len));
                let trimmed = friendly.trim();
                if !trimmed.is_empty() && !names.iter().any(|n| n.eq_ignore_ascii_case(trimmed)) {
                    names.push(trimmed.to_string());
                }
            }
        }
        cur = adapter.Next;
    }
    names
}

/// Encodes a payload into a 2D boolean QR module matrix using `mhs-servers::render_qr_matrix`.
pub(crate) fn encode_qr_2d(payload: &str) -> Vec<Vec<bool>> {
    match mhs_servers::render_qr_matrix(payload) {
        Ok((width, flat)) if width > 0 => flat.chunks(width).map(|row| row.to_vec()).collect(),
        _ => Vec::new(),
    }
}

pub(crate) fn effective_downloads_root(cfg: &AppConfig, fallback: &Path) -> PathBuf {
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
    fallback.to_path_buf()
}

fn placeholder_row() -> DownloadRowView {
    DownloadRowView {
        id: String::new(),
        url: String::new(),
        file_name: "Select a download".to_string(),
        save_directory: String::new(),
        category_name: "General".to_string(),
        queue_name: "Main Download Queue".to_string(),
        status: mhs_core::models::DownloadStatus::Paused,
        status_text: "Paused".to_string(),
        total_bytes: 0,
        downloaded_bytes: 0,
        percent: 0.0,
        speed_bps: 0.0,
        eta_seconds: -1,
        date_added: String::new(),
        last_try_date: String::new(),
        checksum_status: String::new(),
        expected_checksum: String::new(),
        computed_checksum: String::new(),
        sha256_hex: String::new(),
        is_active: false,
        is_private: false,
        is_hls: false,
        is_torrent: false,
        is_ytdlp: false,
        is_gallery: false,
        resume_supported: true,
        max_connections: 8,
        use_item_speed_limit: false,
        item_speed_limit_kb: 512,
        server_ip: String::new(),
        server_country_code: String::new(),
        torrent_uploaded_bytes: 0,
        torrent_upload_speed_bps: 0.0,
        torrent_active_peers: 0,
        torrent_listen_port: 0,
        active_workers: 0,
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

// Keep unused-import lints satisfied on PointF when helper signatures expand.
#[allow(dead_code)]
fn _keep_pointf_type(_p: PointF) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::widgets::{DrawCommand, MemoryClipboard};

    #[test]
    fn qr_matrix_box_uses_theme_invariant_white_bg_and_dark_modules() {
        let mut dl = DrawList::new();
        let matrix = vec![vec![true, false], vec![false, true]];
        draw_qr_matrix_box(&mut dl, RectF::new(10.0, 10.0, 100.0, 100.0), &matrix);

        let has_white_bg = dl.commands().iter().any(|c| {
            matches!(
                c,
                DrawCommand::FillRoundedRect { color, .. }
                    if color.token == ColorToken::CloseTextHot
            )
        });
        let dark_module_count = dl
            .commands()
            .iter()
            .filter(|c| {
                matches!(
                    c,
                    DrawCommand::FillRect { color, .. }
                        if color.token == ColorToken::ComboArrowFg
                )
            })
            .count();
        assert!(
            has_white_bg,
            "QR quiet-zone background must use CloseTextHot (#FFFFFF)"
        );
        assert_eq!(
            dark_module_count, 2,
            "QR dark modules must use ComboArrowFg (#0F172A)"
        );
    }

    #[test]
    fn enumerate_live_adapter_names_starts_with_default_and_deduplicates() {
        let names = enumerate_live_adapter_names();
        assert_eq!(
            names.first().map(String::as_str),
            Some("Any / System Default")
        );
        for (i, a) in names.iter().enumerate() {
            assert!(!a.trim().is_empty());
            for b in &names[i + 1..] {
                assert!(!a.eq_ignore_ascii_case(b), "duplicate adapter entry: {a}");
            }
        }
    }

    #[test]
    fn backdrop_click_preserves_options_but_dismisses_about() {
        let cfg = AppConfig::default();
        let mut clip = MemoryClipboard::default();
        let mut router = UiRouter::new();

        router.open(DialogId::Options, &cfg, None);
        assert!(router.is_open());
        let out = router.handle_left_click(5.0, 5.0, &cfg, &mut clip);
        assert!(
            !out.closed,
            "stray outside click must never discard Options dialog"
        );
        assert!(router.is_open());

        router.open(DialogId::About, &cfg, None);
        assert!(router.is_open());
        let out_about = router.handle_left_click(5.0, 5.0, &cfg, &mut clip);
        assert!(
            out_about.closed,
            "outside click should dismiss lightweight About dialog"
        );
        assert!(!router.is_open());
    }

    #[test]
    fn options_side_effects_drain_to_commands_and_browse_targets() {
        let cfg = AppConfig::default();
        let mut clip = MemoryClipboard::default();
        let mut router = UiRouter::new();
        router.open(DialogId::Options, &cfg, None);

        // Tab 0 -> click Restart Bridge
        let btn_rect = router
            .find_hit_rect("opt_restart_bridge")
            .expect("opt_restart_bridge hit rect");
        let c = btn_rect.center();
        let out = router.handle_left_click(c.x, c.y, &cfg, &mut clip);
        assert!(
            out.commands
                .iter()
                .any(|cmd| matches!(cmd, EngineCommand::RestartBridge)),
            "clicking opt_restart_bridge must emit EngineCommand::RestartBridge"
        );

        // Switch to Save to tab and trigger temp dir browse + apply_browse_result
        if let Some(ActiveDialog::Options(d)) = router.active_dialog_mut() {
            d.select_tab(OptionsTab::SaveTo);
        }
        router.refresh_hits();
        let browse_rect = router
            .find_hit_rect("opt_browse_tmp_dir")
            .expect("opt_browse_tmp_dir hit rect");
        let bc = browse_rect.center();
        let out_b = router.handle_left_click(bc.x, bc.y, &cfg, &mut clip);
        assert_eq!(out_b.browse_folder_target, Some(BROWSE_FOLDER_TEMP_DIR));
        assert!(router.apply_browse_result(BROWSE_FOLDER_TEMP_DIR, r"C:\Temp\MhsTmp"));
        if let Some(ActiveDialog::Options(d)) = router.active_dialog() {
            assert_eq!(d.tmp_dir_input.text(), r"C:\Temp\MhsTmp");
        } else {
            panic!("expected Options dialog");
        }

        // Switch to Sounds tab and trigger browse file + preview sound
        if let Some(ActiveDialog::Options(d)) = router.active_dialog_mut() {
            d.select_tab(OptionsTab::Sounds);
        }
        router.refresh_hits();
        let snd_browse = router
            .find_hit_rect("opt_browse_snd_comp")
            .expect("opt_browse_snd_comp hit rect");
        let sc = snd_browse.center();
        let out_sf = router.handle_left_click(sc.x, sc.y, &cfg, &mut clip);
        assert!(
            out_sf
                .browse_file_target
                .as_ref()
                .is_some_and(|(id, _, _)| id == BROWSE_FILE_SOUND_COMPLETE)
        );
        assert!(router.apply_browse_file_result(BROWSE_FILE_SOUND_COMPLETE, r"C:\Sounds\ok.wav"));

        let snd_play = router
            .find_hit_rect("opt_play_snd_comp")
            .expect("opt_play_snd_comp hit rect");
        let sp = snd_play.center();
        let out_sp = router.handle_left_click(sp.x, sp.y, &cfg, &mut clip);
        assert!(out_sp.commands.iter().any(|cmd| matches!(
            cmd,
            EngineCommand::PreviewSound {
                wav_path: Some(p),
                is_error: false
            } if p == r"C:\Sounds\ok.wav"
        )));
    }

    #[test]
    fn keyboard_dropdown_and_arrows_do_not_hijack_options_tabs() {
        const VK_LEFT: u16 = 0x25;
        const VK_RIGHT: u16 = 0x27;
        const VK_DOWN: u16 = 0x28;
        const VK_RETURN: u16 = 0x0D;
        const VK_ESCAPE: u16 = 0x1B;

        let cfg = AppConfig::default();
        let mut clip = MemoryClipboard::default();
        let mut router = UiRouter::new();
        router.open(DialogId::Options, &cfg, None);

        // Focus Language dropdown on Tab 0
        let dd_rect = router
            .find_hit_rect("opt_gen_lang")
            .expect("opt_gen_lang dropdown rect");
        let dc = dd_rect.center();
        let _ = router.handle_left_click(dc.x, dc.y, &cfg, &mut clip);
        assert_eq!(router.focused_control_id(), Some("opt_gen_lang"));

        // Down arrow + Return selects next language and closes dropdown without closing Options
        let out_down = router.handle_key_down(VK_DOWN, false, false, &cfg, &mut clip);
        assert!(out_down.handled && !out_down.closed);
        let out_enter = router.handle_key_down(VK_RETURN, false, false, &cfg, &mut clip);
        assert!(out_enter.handled && !out_enter.closed);

        // With dropdown still focused (now closed), Right arrow must NOT jump to File Types tab!
        let _ = router.handle_key_down(VK_RIGHT, false, false, &cfg, &mut clip);
        let _ = router.handle_key_down(VK_LEFT, false, false, &cfg, &mut clip);
        if let Some(ActiveDialog::Options(d)) = router.active_dialog() {
            assert_eq!(
                d.active_tab(),
                OptionsTab::General,
                "Left/Right while a Dropdown is focused must not hijack Settings tabs"
            );
        } else {
            panic!("expected Options dialog");
        }

        // Esc closes Options cleanly when no dropdown/sub-modal/confirm is open
        let out_esc = router.handle_key_down(VK_ESCAPE, false, false, &cfg, &mut clip);
        assert!(out_esc.closed);
        assert!(!router.is_open());
    }

    #[test]
    fn ime_composition_and_commit_updates_focused_input() {
        let cfg = AppConfig::default();
        let mut router = UiRouter::new();
        router.open(DialogId::QuickAdd, &cfg, None);
        assert_eq!(router.focused_control_id(), Some("quick_url"));

        assert!(router.handle_ime_event(&ImeEvent::Composition("https://".to_string())));
        if let Some(ActiveDialog::QuickAdd(d)) = router.active_dialog() {
            assert_eq!(d.url_input.ime_composition(), Some("https://"));
        }
        assert!(
            router.handle_ime_event(&ImeEvent::Result("https://example.org/a.zip".to_string()))
        );
        if let Some(ActiveDialog::QuickAdd(d)) = router.active_dialog() {
            assert_eq!(d.url_input.ime_composition(), None);
            assert_eq!(d.url_input.text(), "https://example.org/a.zip");
        }
    }

    #[test]
    fn media_helpers_uses_store_base_dir_not_downloads_root() {
        let cfg = AppConfig::default();
        let mut router = UiRouter::new();
        let dl_root = PathBuf::from(r"C:\Users\Test\Downloads");
        let store_base = PathBuf::from(r"C:\Users\Test\AppData\Local\ShihabMehediIDM");
        router.set_paths(dl_root.clone(), Some(store_base.clone()));
        router.open(DialogId::MediaHelpers, &cfg, None);

        if let Some(ActiveDialog::MediaHelpers(d)) = router.active_dialog() {
            assert!(!d.helper_rows.is_empty());
            assert!(
                d.helper_rows.iter().all(|h| {
                    !h.local_path.starts_with(dl_root.to_string_lossy().as_ref())
                        && h.local_path
                            .starts_with(store_base.to_string_lossy().as_ref())
                }),
                "MediaHelpersDialog must probe store_base_dir, never Downloads root"
            );
        } else {
            panic!("expected MediaHelpers dialog");
        }
    }
}
