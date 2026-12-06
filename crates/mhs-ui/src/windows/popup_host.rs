use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use mhs_app::{
    AddDownloadRequest, BatchCaptureRequest, DownloadRowView, EngineCommand, UiSnapshot,
    try_validate_local_torrent_file_path,
};
use mhs_core::error::MhsResult;
use mhs_core::format::{SPEED_UNIT_BITS_PER_SEC, normalize_speed_unit};
use mhs_core::models::{AppConfig, DownloadStatus};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, InvalidateRect, PAINTSTRUCT};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree};
use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState;
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog,
    IShellItem, SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    WM_CHAR, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT,
    WM_SIZE,
};
use windows::core::HSTRING;

use super::add_download::{
    AddDownloadDialog, FILE_INFO_WINDOW_HEIGHT_DIP, FILE_INFO_WINDOW_WIDTH_DIP,
};
use super::batch_grabber::{
    BATCH_LINKS_WINDOW_HEIGHT_DIP, BATCH_LINKS_WINDOW_WIDTH_DIP, BrowserBatchLinksDialog,
};
use super::main_window::{CompletionCoalescer, ShellActionRequest};
use super::progress_dialog::{PROGRESS_WINDOW_WIDTH_DIP, ProgressDialog};
use super::properties_about::{
    COMPLETION_BATCH_HEIGHT_DIP, COMPLETION_BATCH_WIDTH_DIP, COMPLETION_SINGLE_HEIGHT_DIP,
    COMPLETION_SINGLE_WIDTH_DIP, CompletionPopupDialog,
};
use super::torrent_media::{
    TORRENT_ADD_WINDOW_HEIGHT_DIP, TORRENT_ADD_WINDOW_WIDTH_DIP, TorrentInspectorDialog,
};
use super::{
    ActiveDialog, ModalInteractionOutcome, OleInitGuard, UiRouter, effective_downloads_root,
};
use crate::chrome_window::{ChromeAction, ChromeWindow, ChromeWindowConfig};
use crate::d2d_device::{
    BrushCache, D2dDeviceManager, DEFAULT_DPI, HwndRenderTarget, sanitize_dpi,
};
use crate::font_cache::FontCache;
use crate::theme_runtime::{ColorToken, ThemePaletteRuntime};
use crate::widgets::{DrawList, PieceState, RectF, SpeedUnit, Win32Clipboard, render_draw_list};

/// Role of a standalone OS Win32 popup window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StandalonePopupKind {
    FileInfo,
    TorrentAdd,
    Progress,
    Completion,
    BatchLinks,
}

impl StandalonePopupKind {
    #[inline]
    pub const fn allows_background_minimize(self) -> bool {
        matches!(self, Self::Progress)
    }

    #[inline]
    pub const fn allows_interactive_browse(self) -> bool {
        matches!(self, Self::FileInfo | Self::TorrentAdd)
    }
}

struct PopupRenderResources {
    // Field drop order is significant: release cached brushes and text layouts BEFORE device.
    brushes: BrushCache,
    fonts: FontCache,
    device: D2dDeviceManager,
    _ole_guard: OleInitGuard,
}

impl PopupRenderResources {
    fn new(prefer_warp: bool) -> MhsResult<Rc<RefCell<Self>>> {
        let ole_guard = OleInitGuard::initialize();
        let device = D2dDeviceManager::new(prefer_warp)?;
        let fonts = FontCache::from_device(&device);
        let brushes = BrushCache::new();
        Ok(Rc::new(RefCell::new(Self {
            brushes,
            fonts,
            device,
            _ole_guard: ole_guard,
        })))
    }
}

struct StandalonePopupInner {
    kind: StandalonePopupKind,
    hwnd: HWND,
    router: UiRouter,
    palette: ThemePaletteRuntime,
    latest_config: Arc<AppConfig>,
    draw_list: DrawList,
    needs_render: bool,
    closed: bool,
    visible: bool,
    allow_system_dialogs: bool,
    pending_commands: Vec<EngineCommand>,
    pending_shell_actions: Vec<ShellActionRequest>,
    pending_browse_target: Option<&'static str>,
    pending_resize_dip: Option<(f32, f32)>,
    // Release swap chain & target bitmap BEFORE ChromeWindow::Drop calls DestroyWindow(hwnd).
    target: HwndRenderTarget,
    d2d: Rc<RefCell<PopupRenderResources>>,
}

impl StandalonePopupInner {
    fn lparam_to_dip(&self, lparam: LPARAM) -> (f32, f32) {
        let px_x = ((lparam.0 as usize & 0xFFFF) as u16) as i16 as f32;
        let px_y = (((lparam.0 as usize >> 16) & 0xFFFF) as u16) as i16 as f32;
        let scale = (sanitize_dpi(self.target.dpi()) / DEFAULT_DPI) * self.palette.scale_factor();
        (px_x / scale.max(0.5), px_y / scale.max(0.5))
    }

    fn apply_outcome(&mut self, out: ModalInteractionOutcome) -> bool {
        let mut invalidate = out.needs_render || out.closed;
        if !out.commands.is_empty() {
            self.pending_commands.extend(out.commands);
        }
        if let Some(url) = out.open_url_request {
            self.pending_shell_actions
                .push(ShellActionRequest::OpenExternalUrl(url));
        }
        if let Some(p) = out.open_file_request {
            self.pending_shell_actions
                .push(ShellActionRequest::OpenPath(p));
        }
        if let Some(p) = out.open_with_request {
            self.pending_shell_actions
                .push(ShellActionRequest::OpenWith(p));
        }
        if let Some(p) = out.open_folder_request {
            self.pending_shell_actions
                .push(ShellActionRequest::OpenFolder(p));
        }
        if let Some(target_id) = out.browse_folder_target
            && self.allow_system_dialogs
        {
            self.pending_browse_target = Some(target_id);
        }
        if let Some((w, h)) = out.resized_client {
            self.pending_resize_dip = Some((w, h));
            invalidate = true;
        }
        if out.closed {
            self.closed = true;
        }
        if invalidate {
            self.needs_render = true;
        }
        invalidate
    }

    fn handle_win32_message(
        &mut self,
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Option<LRESULT> {
        match msg {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                unsafe {
                    let _ = BeginPaint(hwnd, &mut ps);
                    let _ = EndPaint(hwnd, &ps);
                }
                self.needs_render = true;
                Some(LRESULT(0))
            }
            WM_SIZE => {
                self.needs_render = true;
                None
            }
            WM_MOUSEMOVE => {
                let (dx, dy) = self.lparam_to_dip(lparam);
                if self.router.handle_mouse_move(dx, dy) {
                    self.needs_render = true;
                    invalidate_hwnd(hwnd);
                }
                None
            }
            WM_LBUTTONDOWN => {
                let (dx, dy) = self.lparam_to_dip(lparam);
                let cfg = Arc::clone(&self.latest_config);
                let mut clip = Win32Clipboard;
                let out = self.router.handle_left_click(dx, dy, &cfg, &mut clip);
                if self.apply_outcome(out) {
                    invalidate_hwnd(hwnd);
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let (dx, dy) = self.lparam_to_dip(lparam);
                if self.router.handle_left_up(dx, dy) {
                    self.needs_render = true;
                    invalidate_hwnd(hwnd);
                }
                None
            }
            WM_MOUSEWHEEL => {
                let delta = (((wparam.0 >> 16) & 0xFFFF) as u16) as i16;
                if self.router.handle_wheel(f32::from(delta) / 120.0) {
                    self.needs_render = true;
                    invalidate_hwnd(hwnd);
                }
                Some(LRESULT(0))
            }
            WM_KEYDOWN => {
                let vk = (wparam.0 & 0xFFFF) as u16;
                let (ctrl, shift) = current_ctrl_shift();
                let cfg = Arc::clone(&self.latest_config);
                let mut clip = Win32Clipboard;
                let out = self
                    .router
                    .handle_key_down(vk, ctrl, shift, &cfg, &mut clip);
                let handled = out.handled;
                if self.apply_outcome(out) {
                    invalidate_hwnd(hwnd);
                }
                handled.then_some(LRESULT(0))
            }
            WM_CHAR => {
                if let Some(ch) = char::from_u32((wparam.0 & 0xFFFF) as u32) {
                    let mut clip = Win32Clipboard;
                    let out = self.router.handle_char(ch, &mut clip);
                    let handled = out.handled;
                    if self.apply_outcome(out) {
                        invalidate_hwnd(hwnd);
                    }
                    if handled {
                        return Some(LRESULT(0));
                    }
                }
                None
            }
            _ => None,
        }
    }

    fn resize_target(&mut self, width: u32, height: u32, dpi: f32) {
        let w = width.max(1);
        let h = height.max(1);
        if !self.target.is_current(&self.d2d.borrow().device) {
            if let Ok(next) = self
                .d2d
                .borrow()
                .device
                .create_hwnd_target(self.hwnd, w, h, dpi)
            {
                self.target = next;
                self.needs_render = true;
            }
            return;
        }
        if self.target.width() != w
            || self.target.height() != h
            || (self.target.dpi() - dpi).abs() > 0.5
        {
            let _ = self.target.resize(w, h, dpi);
            self.needs_render = true;
        }
    }

    fn render_frame(&mut self, chrome: &ChromeWindow) -> MhsResult<()> {
        let (client_w, client_h, dpi) = chrome.client_size_and_dpi();
        self.resize_target(client_w, client_h, dpi);

        let scale = (sanitize_dpi(dpi) / DEFAULT_DPI) * self.palette.scale_factor();
        let dip_bounds = RectF::new(
            0.0,
            0.0,
            (client_w as f32 / scale).max(160.0),
            (client_h as f32 / scale).max(120.0),
        );

        self.draw_list.clear();
        self.router
            .build_draw_list(dip_bounds, &self.palette, &mut self.draw_list)?;

        let mut d2d = self.d2d.borrow_mut();
        let PopupRenderResources {
            brushes,
            fonts,
            device,
            ..
        } = &mut *d2d;

        self.target.begin_draw();
        self.target
            .clear(self.palette.color(ColorToken::BackgroundMain));
        render_draw_list(
            &self.draw_list,
            device.device_context(),
            brushes,
            fonts,
            &self.palette,
        )?;
        chrome.render_chrome(device, brushes, fonts)?;

        let hr = self.target.end_draw_and_present(0)?;
        if device.handle_present_result(hr)? {
            brushes.clear();
            *fonts = FontCache::from_device(device);
            self.target = device.create_hwnd_target(self.hwnd, client_w, client_h, dpi)?;
        }
        self.needs_render = false;
        Ok(())
    }
}

/// Standalone OS Win32 popup window backed by [`ChromeWindow`] + Direct2D 1.1.
pub struct StandalonePopupWindow {
    inner: Rc<RefCell<StandalonePopupInner>>,
    chrome: ChromeWindow,
}

impl Drop for StandalonePopupWindow {
    fn drop(&mut self) {
        self.chrome.set_message_hook(None);
    }
}

struct PopupHostContext {
    downloads_root: PathBuf,
    base_dir: Option<PathBuf>,
    palette: ThemePaletteRuntime,
    d2d: Rc<RefCell<PopupRenderResources>>,
    allow_system_dialogs: bool,
}

impl StandalonePopupWindow {
    fn create(
        kind: StandalonePopupKind,
        chrome_cfg: ChromeWindowConfig,
        dialog: ActiveDialog,
        cfg: &AppConfig,
        ctx: PopupHostContext,
    ) -> MhsResult<Self> {
        let visible = chrome_cfg.visible;
        let mut chrome = ChromeWindow::new(chrome_cfg, ctx.palette.clone())?;
        let hwnd = chrome.hwnd();
        let (w, h, dpi) = chrome.client_size_and_dpi();
        let target = ctx
            .d2d
            .borrow()
            .device
            .create_hwnd_target(hwnd, w, h, dpi)?;

        let router = UiRouter::from_standalone_dialog(
            dialog,
            ctx.downloads_root,
            ctx.base_dir,
            ctx.palette.clone(),
        );
        let inner = Rc::new(RefCell::new(StandalonePopupInner {
            kind,
            hwnd,
            router,
            palette: ctx.palette,
            latest_config: Arc::new(cfg.clone()),
            draw_list: DrawList::with_capacity(256, 2048, 64),
            needs_render: true,
            closed: false,
            visible,
            allow_system_dialogs: ctx.allow_system_dialogs,
            pending_commands: Vec::new(),
            pending_shell_actions: Vec::new(),
            pending_browse_target: None,
            pending_resize_dip: None,
            target,
            d2d: ctx.d2d,
        }));

        let weak: Weak<RefCell<StandalonePopupInner>> = Rc::downgrade(&inner);
        chrome.set_message_hook(Some(Rc::new(move |msg_hwnd, msg, wparam, lparam| {
            let strong = weak.upgrade()?;
            let Ok(mut st) = strong.try_borrow_mut() else {
                return None;
            };
            st.handle_win32_message(msg_hwnd, msg, wparam, lparam)
        })));

        let mut win = Self { inner, chrome };
        if visible {
            win.chrome.show_and_activate();
            let _ = win.render_if_needed();
        }
        Ok(win)
    }

    pub fn hwnd(&self) -> HWND {
        self.chrome.hwnd()
    }

    pub fn kind(&self) -> StandalonePopupKind {
        self.inner.borrow().kind
    }

    pub fn is_closed(&self) -> bool {
        self.inner.borrow().closed || !self.chrome.is_alive()
    }

    pub fn is_visible(&self) -> bool {
        self.chrome.is_visible()
    }

    pub fn needs_render(&self) -> bool {
        self.inner.borrow().needs_render
    }

    pub fn show_and_activate(&mut self) {
        self.inner.borrow_mut().visible = true;
        self.inner.borrow_mut().needs_render = true;
        self.chrome.show_and_activate();
    }

    pub fn apply_theme(&mut self, palette: ThemePaletteRuntime) {
        self.chrome.apply_theme(palette.clone());
        let mut st = self.inner.borrow_mut();
        st.palette = palette.clone();
        st.router.set_palette(palette);
        st.needs_render = true;
    }

    pub fn render_if_needed(&mut self) -> MhsResult<()> {
        let mut st = self.inner.borrow_mut();
        if st.closed || (!st.needs_render && st.visible) {
            return Ok(());
        }
        st.render_frame(&self.chrome)
    }

    pub fn force_render(&mut self) -> MhsResult<()> {
        let mut st = self.inner.borrow_mut();
        if st.closed {
            return Ok(());
        }
        st.render_frame(&self.chrome)
    }

    fn handle_actions_and_render(
        &mut self,
        cfg: &AppConfig,
        out_cmds: &mut Vec<EngineCommand>,
        out_shells: &mut Vec<ShellActionRequest>,
    ) {
        let actions = self.chrome.take_actions();
        let (allow_bg_min, kind) = {
            let st = self.inner.borrow();
            (st.kind.allows_background_minimize(), st.kind)
        };

        let (resize_dip, browse_target) = {
            let mut st = self.inner.borrow_mut();
            st.latest_config = Arc::new(cfg.clone());
            for action in actions {
                match action {
                    ChromeAction::Close => {
                        st.closed = true;
                    }
                    ChromeAction::BackgroundMinimize => {
                        if allow_bg_min {
                            st.closed = true;
                        }
                    }
                    ChromeAction::DpiChanged { .. } | ChromeAction::Resized { .. } => {
                        st.needs_render = true;
                    }
                    ChromeAction::Minimize | ChromeAction::MaximizeRestore => {
                        st.needs_render = true;
                    }
                }
            }
            out_cmds.extend(std::mem::take(&mut st.pending_commands));
            out_shells.extend(std::mem::take(&mut st.pending_shell_actions));
            if st.closed {
                return;
            }
            (
                st.pending_resize_dip.take(),
                st.pending_browse_target.take(),
            )
        };

        if let Some((w_dip, h_dip)) = resize_dip {
            self.chrome.resize_client_dip(w_dip, h_dip);
            let (cw, ch, dpi) = self.chrome.client_size_and_dpi();
            self.inner.borrow_mut().resize_target(cw, ch, dpi);
        }

        if let Some(target_id) = browse_target
            && kind.allows_interactive_browse()
        {
            let (owner_hwnd, current_dir) = {
                let st = self.inner.borrow();
                let dir = match st.router.active_dialog() {
                    Some(ActiveDialog::AddDownload(d)) => {
                        d.save_dir_input.text().trim().to_string()
                    }
                    Some(ActiveDialog::TorrentInspector(d)) => {
                        d.save_dir_input.text().trim().to_string()
                    }
                    _ => String::new(),
                };
                (st.hwnd, dir)
            };
            if let Some(chosen) = browse_folder_blocking(owner_hwnd, &current_dir) {
                let mut st = self.inner.borrow_mut();
                if st.router.apply_browse_result(target_id, &chosen) {
                    st.needs_render = true;
                }
            }
            self.chrome.show_and_activate();
        }

        let (cw, ch, dpi) = self.chrome.client_size_and_dpi();
        {
            let mut st = self.inner.borrow_mut();
            st.resize_target(cw, ch, dpi);
            if st.needs_render && st.visible && !st.closed {
                let _ = st.render_frame(&self.chrome);
            }
        }
    }
}

/// Manages all v1.2.4 standalone OS popup windows cleanly outside `MainWindow`.
pub struct StandalonePopupManager {
    // Declare popups strictly BEFORE `d2d` so every window & swapchain drops before D2D device.
    active_capture: Option<StandalonePopupWindow>,
    pending_captures: VecDeque<AddDownloadRequest>,
    progress_popups: HashMap<String, StandalonePopupWindow>,
    completion_coalescer: CompletionCoalescer,
    completion_popups: Vec<StandalonePopupWindow>,
    batch_popup: Option<StandalonePopupWindow>,
    pending_commands: Vec<EngineCommand>,
    pending_shell_actions: Vec<ShellActionRequest>,
    palette: ThemePaletteRuntime,
    downloads_root: PathBuf,
    base_dir: Option<PathBuf>,
    next_probe_id: AtomicU64,
    visible_windows: bool,
    allow_system_dialogs: bool,
    d2d: Rc<RefCell<PopupRenderResources>>,
}

impl Drop for StandalonePopupManager {
    fn drop(&mut self) {
        self.close_all();
    }
}

impl StandalonePopupManager {
    pub fn new(
        prefer_warp: bool,
        palette: ThemePaletteRuntime,
        cfg: &AppConfig,
        base_dir: Option<PathBuf>,
    ) -> MhsResult<Self> {
        let d2d = PopupRenderResources::new(prefer_warp)?;
        let fallback = base_dir
            .clone()
            .unwrap_or_else(super::default_store_base_dir)
            .join("Downloads");
        let downloads_root = effective_downloads_root(cfg, &fallback);
        Ok(Self {
            active_capture: None,
            pending_captures: VecDeque::new(),
            progress_popups: HashMap::new(),
            completion_coalescer: CompletionCoalescer::default(),
            completion_popups: Vec::new(),
            batch_popup: None,
            pending_commands: Vec::new(),
            pending_shell_actions: Vec::new(),
            palette,
            downloads_root,
            base_dir,
            next_probe_id: AtomicU64::new(1),
            visible_windows: true,
            allow_system_dialogs: true,
            d2d,
        })
    }

    /// Creates an isolated hidden-window instance for deterministic Win32/D2D soak & parity tests.
    pub fn new_hidden_for_test(
        prefer_warp: bool,
        palette: ThemePaletteRuntime,
        cfg: &AppConfig,
        base_dir: PathBuf,
    ) -> MhsResult<Self> {
        let mut mgr = Self::new(prefer_warp, palette, cfg, Some(base_dir))?;
        mgr.visible_windows = false;
        mgr.allow_system_dialogs = false;
        Ok(mgr)
    }

    pub fn close_all(&mut self) {
        self.pending_captures.clear();
        self.active_capture = None;
        self.progress_popups.clear();
        self.completion_popups.clear();
        self.batch_popup = None;
    }

    pub fn set_paths(&mut self, cfg: &AppConfig, base_dir: Option<PathBuf>) {
        self.base_dir = base_dir.clone();
        let fallback = base_dir
            .unwrap_or_else(super::default_store_base_dir)
            .join("Downloads");
        self.downloads_root = effective_downloads_root(cfg, &fallback);
    }

    pub fn apply_theme(&mut self, palette: ThemePaletteRuntime) {
        self.palette = palette.clone();
        if let Some(ref mut win) = self.active_capture {
            win.apply_theme(palette.clone());
        }
        for win in self.progress_popups.values_mut() {
            win.apply_theme(palette.clone());
        }
        for win in &mut self.completion_popups {
            win.apply_theme(palette.clone());
        }
        if let Some(ref mut win) = self.batch_popup {
            win.apply_theme(palette);
        }
    }

    #[inline]
    pub fn has_pending_coalesce(&self) -> bool {
        self.completion_coalescer.has_pending()
    }

    #[inline]
    pub fn open_progress_count(&self) -> usize {
        self.progress_popups.len()
    }

    #[inline]
    pub fn has_active_capture(&self) -> bool {
        self.active_capture.is_some()
    }

    #[inline]
    pub fn open_completion_count(&self) -> usize {
        self.completion_popups.len()
    }

    #[inline]
    pub fn has_batch_popup(&self) -> bool {
        self.batch_popup.is_some()
    }

    fn create_popup_window(
        &self,
        kind: StandalonePopupKind,
        chrome_cfg: ChromeWindowConfig,
        dialog: ActiveDialog,
        cfg: &AppConfig,
        allow_system_dialogs: bool,
    ) -> MhsResult<StandalonePopupWindow> {
        let root = effective_downloads_root(cfg, &self.downloads_root);
        StandalonePopupWindow::create(
            kind,
            chrome_cfg,
            dialog,
            cfg,
            PopupHostContext {
                downloads_root: root,
                base_dir: self.base_dir.clone(),
                palette: self.palette.clone(),
                d2d: Rc::clone(&self.d2d),
                allow_system_dialogs,
            },
        )
    }

    pub fn enqueue_capture(&mut self, req: AddDownloadRequest, cfg: &AppConfig) {
        self.pending_captures.push_back(req);
        self.pump_capture_queue(cfg);
    }

    fn pump_capture_queue(&mut self, cfg: &AppConfig) {
        if let Some(ref win) = self.active_capture
            && !win.is_closed()
        {
            return;
        }
        self.active_capture = None;

        while let Some(req) = self.pending_captures.pop_front() {
            let root = effective_downloads_root(cfg, &self.downloads_root);
            if is_torrent_capture(&req) {
                let dlg = TorrentInspectorDialog::from_capture_request(cfg, &req, &root);
                let title = if dlg.torrent_name.trim().is_empty() {
                    "Add Torrent / Magnet".to_string()
                } else {
                    format!("Add Torrent \u{2014} {}", dlg.torrent_name.trim())
                };
                let chrome_cfg = ChromeWindowConfig {
                    title,
                    width_dip: TORRENT_ADD_WINDOW_WIDTH_DIP,
                    height_dip: TORRENT_ADD_WINDOW_HEIGHT_DIP,
                    min_width_dip: TORRENT_ADD_WINDOW_WIDTH_DIP,
                    min_height_dip: TORRENT_ADD_WINDOW_HEIGHT_DIP,
                    resizable: false,
                    visible: self.visible_windows,
                    intercept_close: true,
                    intercept_minimize: false,
                    top_most: true,
                    center_on_screen: true,
                    show_background_minimize: false,
                    show_minimize_button: true,
                    show_disabled_maximize_slot: true,
                    show_in_taskbar: false,
                    ..Default::default()
                };
                if let Ok(win) = self.create_popup_window(
                    StandalonePopupKind::TorrentAdd,
                    chrome_cfg,
                    ActiveDialog::TorrentInspector(Box::new(dlg)),
                    cfg,
                    self.allow_system_dialogs,
                ) {
                    self.active_capture = Some(win);
                    break;
                }
            } else {
                let probe_id = self.next_probe_id.fetch_add(1, Ordering::Relaxed);
                let dlg = AddDownloadDialog::from_capture_request(cfg, &req, &root, probe_id);
                let should_probe = dlg.probing;
                let chrome_cfg = ChromeWindowConfig {
                    title: "Download File Info".to_string(),
                    width_dip: FILE_INFO_WINDOW_WIDTH_DIP,
                    height_dip: FILE_INFO_WINDOW_HEIGHT_DIP,
                    min_width_dip: FILE_INFO_WINDOW_WIDTH_DIP,
                    min_height_dip: FILE_INFO_WINDOW_HEIGHT_DIP,
                    resizable: false,
                    visible: self.visible_windows,
                    intercept_close: true,
                    intercept_minimize: false,
                    top_most: true,
                    center_on_screen: true,
                    show_background_minimize: false,
                    show_minimize_button: true,
                    show_disabled_maximize_slot: true,
                    show_in_taskbar: false,
                    ..Default::default()
                };
                if let Ok(win) = self.create_popup_window(
                    StandalonePopupKind::FileInfo,
                    chrome_cfg,
                    ActiveDialog::AddDownload(Box::new(dlg)),
                    cfg,
                    self.allow_system_dialogs,
                ) {
                    if should_probe {
                        self.pending_commands.push(EngineCommand::ProbeCaptureUrl {
                            request_id: probe_id,
                            url: req.url,
                            referer: req.referer.unwrap_or_default(),
                            cookies: if req.omit_cookies {
                                String::new()
                            } else {
                                req.cookies.unwrap_or_default()
                            },
                            user_agent: req.user_agent.unwrap_or_default(),
                            origin: req.origin.unwrap_or_default(),
                            omit_cookies: req.omit_cookies,
                        });
                    }
                    self.active_capture = Some(win);
                    break;
                }
            }
        }
    }

    pub fn open_batch_capture(&mut self, req: BatchCaptureRequest, cfg: &AppConfig) {
        if req.links.is_empty() {
            return;
        }
        let dlg = BrowserBatchLinksDialog::from_capture_request(&req);
        let chrome_cfg = ChromeWindowConfig {
            title: "Download All Links".to_string(),
            width_dip: BATCH_LINKS_WINDOW_WIDTH_DIP,
            height_dip: BATCH_LINKS_WINDOW_HEIGHT_DIP,
            min_width_dip: 560.0,
            min_height_dip: 380.0,
            resizable: true,
            visible: self.visible_windows,
            intercept_close: true,
            intercept_minimize: false,
            top_most: true,
            center_on_screen: true,
            show_background_minimize: false,
            show_minimize_button: true,
            show_disabled_maximize_slot: false,
            show_in_taskbar: true,
            ..Default::default()
        };
        if let Ok(win) = self.create_popup_window(
            StandalonePopupKind::BatchLinks,
            chrome_cfg,
            ActiveDialog::BrowserBatchLinks(Box::new(dlg)),
            cfg,
            false,
        ) {
            self.batch_popup = Some(win);
        }
    }

    pub fn open_or_focus_progress(&mut self, row: &DownloadRowView, cfg: &AppConfig) {
        if row.status == DownloadStatus::Completed {
            return;
        }
        if let Some(existing) = self.progress_popups.get_mut(&row.id)
            && !existing.is_closed()
        {
            let title = {
                let mut st = existing.inner.borrow_mut();
                let next = if let Some(ActiveDialog::Progress(dlg)) = st.router.active_dialog_mut()
                {
                    let pieces: Vec<PieceState> = row
                        .torrent_pieces
                        .iter()
                        .copied()
                        .map(PieceState::from)
                        .collect();
                    dlg.update_from_row(row, (!pieces.is_empty()).then_some(pieces.as_slice()));
                    Some(dlg.window_title())
                } else {
                    None
                };
                if next.is_some() {
                    st.needs_render = true;
                }
                next
            };
            if let Some(t) = title {
                existing.chrome.set_title(&t);
            }
            if self.visible_windows {
                existing.show_and_activate();
            }
            return;
        }
        self.progress_popups.remove(&row.id);

        let unit = if normalize_speed_unit(&cfg.default_speed_unit) == SPEED_UNIT_BITS_PER_SEC {
            SpeedUnit::MegaBitsPerSec
        } else {
            SpeedUnit::MegaBytesPerSec
        };
        let dlg = ProgressDialog::new_standalone(row, unit);
        let (w_dip, h_dip) = dlg.target_window_size_dip();
        let chrome_cfg = ChromeWindowConfig {
            title: dlg.window_title(),
            width_dip: w_dip,
            height_dip: h_dip,
            min_width_dip: PROGRESS_WINDOW_WIDTH_DIP,
            min_height_dip: super::progress_dialog::PROGRESS_WINDOW_HEIGHT_COLLAPSED_DIP,
            resizable: false,
            visible: self.visible_windows,
            intercept_close: true,
            intercept_minimize: false,
            top_most: false,
            center_on_screen: true,
            show_background_minimize: true,
            show_minimize_button: true,
            show_disabled_maximize_slot: true,
            show_in_taskbar: true,
            ..Default::default()
        };
        if let Ok(win) = self.create_popup_window(
            StandalonePopupKind::Progress,
            chrome_cfg,
            ActiveDialog::Progress(Box::new(dlg)),
            cfg,
            false,
        ) {
            self.progress_popups.insert(row.id.clone(), win);
        }
    }

    pub fn apply_probe_result(
        &mut self,
        request_id: u64,
        total_bytes: i64,
        resume_supported: bool,
        suggested_file_name: Option<&str>,
        error: Option<&str>,
    ) {
        let Some(ref mut win) = self.active_capture else {
            return;
        };
        let updated = {
            let mut st = win.inner.borrow_mut();
            let changed =
                if let Some(ActiveDialog::AddDownload(dlg)) = st.router.active_dialog_mut() {
                    dlg.apply_probe_result(
                        request_id,
                        total_bytes,
                        resume_supported,
                        suggested_file_name,
                        error,
                    )
                } else {
                    false
                };
            if changed {
                st.needs_render = true;
            }
            changed
        };
        if updated {
            invalidate_hwnd(win.hwnd());
        }
    }

    pub fn on_download_completed(&mut self, row: DownloadRowView, cfg: &AppConfig, now: Instant) {
        self.progress_popups.remove(&row.id);
        let _ = cfg;
        self.completion_coalescer.push(row, now);
    }

    pub fn poll_completion_coalesce(&mut self, cfg: &AppConfig, now: Instant) {
        let Some(base_popup) = self.completion_coalescer.poll_ready(cfg, now) else {
            return;
        };
        let dlg = CompletionPopupDialog::new_standalone(base_popup.files, cfg);
        let (w_dip, h_dip) = dlg.preferred_window_size_dip();
        let chrome_cfg = ChromeWindowConfig {
            title: dlg.window_title(),
            width_dip: w_dip,
            height_dip: h_dip,
            min_width_dip: COMPLETION_BATCH_WIDTH_DIP.min(COMPLETION_SINGLE_WIDTH_DIP),
            min_height_dip: COMPLETION_BATCH_HEIGHT_DIP.min(COMPLETION_SINGLE_HEIGHT_DIP),
            resizable: false,
            visible: self.visible_windows,
            intercept_close: true,
            intercept_minimize: false,
            top_most: true,
            center_on_screen: true,
            show_background_minimize: false,
            show_minimize_button: false,
            show_disabled_maximize_slot: false,
            show_in_taskbar: false,
            ..Default::default()
        };
        if let Ok(win) = self.create_popup_window(
            StandalonePopupKind::Completion,
            chrome_cfg,
            ActiveDialog::CompletionPopup(Box::new(dlg)),
            cfg,
            false,
        ) {
            self.completion_popups.push(win);
        }
    }

    pub fn sync_snapshot(&mut self, snapshot: &UiSnapshot, cfg: &AppConfig) {
        let _ = cfg;
        if self.progress_popups.is_empty() {
            return;
        }
        let mut to_remove = Vec::new();
        for (id, win) in &mut self.progress_popups {
            if win.is_closed() {
                to_remove.push(id.clone());
                continue;
            }
            let Some(row) = snapshot.items.iter().find(|r| &r.id == id) else {
                to_remove.push(id.clone());
                continue;
            };
            if row.status == DownloadStatus::Completed {
                to_remove.push(id.clone());
                continue;
            }
            let next_title = {
                let mut st = win.inner.borrow_mut();
                let next = if let Some(ActiveDialog::Progress(dlg)) = st.router.active_dialog_mut()
                {
                    let pieces: Vec<PieceState> = row
                        .torrent_pieces
                        .iter()
                        .copied()
                        .map(PieceState::from)
                        .collect();
                    dlg.update_from_row(row, (!pieces.is_empty()).then_some(pieces.as_slice()));
                    Some(dlg.window_title())
                } else {
                    None
                };
                if next.is_some() {
                    st.needs_render = true;
                }
                next
            };
            if let Some(title) = next_title {
                win.chrome.set_title(&title);
            }
            invalidate_hwnd(win.hwnd());
        }
        for id in to_remove {
            self.progress_popups.remove(&id);
        }
    }

    pub fn pump_events_and_render(
        &mut self,
        cfg: &AppConfig,
    ) -> (Vec<EngineCommand>, Vec<ShellActionRequest>) {
        let mut cmds = std::mem::take(&mut self.pending_commands);
        let mut shells = std::mem::take(&mut self.pending_shell_actions);

        if let Some(ref mut win) = self.active_capture {
            win.handle_actions_and_render(cfg, &mut cmds, &mut shells);
            if win.is_closed() {
                self.active_capture = None;
            }
        }
        self.pump_capture_queue(cfg);
        cmds.extend(std::mem::take(&mut self.pending_commands));
        shells.extend(std::mem::take(&mut self.pending_shell_actions));

        let mut closed_prog = Vec::new();
        for (id, win) in &mut self.progress_popups {
            win.handle_actions_and_render(cfg, &mut cmds, &mut shells);
            if win.is_closed() {
                closed_prog.push(id.clone());
            }
        }
        for id in closed_prog {
            self.progress_popups.remove(&id);
        }

        for win in &mut self.completion_popups {
            win.handle_actions_and_render(cfg, &mut cmds, &mut shells);
        }
        self.completion_popups.retain(|w| !w.is_closed());

        if let Some(ref mut win) = self.batch_popup {
            win.handle_actions_and_render(cfg, &mut cmds, &mut shells);
            if win.is_closed() {
                self.batch_popup = None;
            }
        }

        (cmds, shells)
    }

    /// Explicitly renders all open hidden test popups (used by headless D2D/USER handle soak tests).
    pub fn render_all_for_test(&mut self) -> MhsResult<()> {
        if let Some(ref mut w) = self.active_capture {
            w.force_render()?;
        }
        for w in self.progress_popups.values_mut() {
            w.force_render()?;
        }
        for w in &mut self.completion_popups {
            w.force_render()?;
        }
        if let Some(ref mut w) = self.batch_popup {
            w.force_render()?;
        }
        Ok(())
    }
}

fn is_torrent_capture(req: &AddDownloadRequest) -> bool {
    let url = req.url.trim();
    if try_validate_local_torrent_file_path(url).is_some() {
        return true;
    }
    if req
        .kind
        .as_deref()
        .is_some_and(|k| k.eq_ignore_ascii_case("torrent"))
    {
        return true;
    }
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("magnet:?") {
        return true;
    }
    let no_query = lower.split('?').next().unwrap_or(&lower);
    no_query.ends_with(".torrent")
        || req
            .mime_type
            .as_deref()
            .is_some_and(|m| m.to_ascii_lowercase().contains("x-bittorrent"))
}

fn browse_folder_blocking(owner_hwnd: HWND, initial_dir: &str) -> Option<String> {
    unsafe {
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL).ok()?;
        let mut opts = dialog.GetOptions().ok()?;
        opts |= FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST;
        let _ = dialog.SetOptions(opts);
        let _ = dialog.SetTitle(&HSTRING::from("Select Download Folder"));

        let trimmed = initial_dir.trim();
        if !trimmed.is_empty() && Path::new(trimmed).is_dir() {
            let wide_dir = HSTRING::from(trimmed);
            if let Ok(folder_item) =
                SHCreateItemFromParsingName::<_, _, IShellItem>(&wide_dir, None)
            {
                let _ = dialog.SetFolder(&folder_item);
            }
        }

        if dialog.Show(Some(owner_hwnd)).is_err() {
            return None;
        }
        let item = dialog.GetResult().ok()?;
        let display = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path_str = display.to_string().ok();
        CoTaskMemFree(Some(display.0 as *const _));
        path_str
    }
}

fn current_ctrl_shift() -> (bool, bool) {
    unsafe {
        let ctrl = (GetKeyState(0x11) as u16 & 0x8000) != 0;
        let shift = (GetKeyState(0x10) as u16 & 0x8000) != 0;
        (ctrl, shift)
    }
}

fn invalidate_hwnd(hwnd: HWND) {
    if !hwnd.is_invalid() {
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }
}
