use std::path::{Path, PathBuf};

use mhs_app::{
    AddDownloadRequest, BatchCaptureRequest, BatchLinkEntry, DownloadRowView, EngineCommand,
    TorrentInspectSummary, inspect_torrent_target_blocking, normalize_safe_capture_save_directory,
    try_validate_local_torrent_file_path,
};
use mhs_core::error::MhsResult;
use mhs_core::models::AppConfig;

use crate::chrome_window::DEFAULT_CAPTION_HEIGHT_DIP;
use crate::theme_runtime::{ColorToken, ThemePaletteRuntime};
use crate::widgets::{
    Button, ButtonVariant, Checkbox, DrawList, Dropdown, ModalDialogFrame, PieceState, PointF,
    RectF, SegmentMapBar, TabItem, TabStrip, TextDrawStyle, TextInput,
};

use super::progress_dialog::draw_vertical_scrollbar;
use super::{
    DialogHit, DialogHitTarget, default_store_base_dir, draw_field_label, draw_kv_row,
    draw_validation_banner, format_bytes_compact, record_action_hit, record_hit,
    render_action_button, render_checkbox, render_dropdown, render_modal_frame_with_hits,
    render_tab_strip, render_text_input, validate_download_url, validate_http_only_url,
};

pub const TORRENT_ADD_WINDOW_WIDTH_DIP: f32 = 740.0;
pub const TORRENT_ADD_WINDOW_HEIGHT_DIP: f32 = 560.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum TorrentInspectorTab {
    General = 0,
    Files = 1,
    PeersTrackersPieceMap = 2,
}

#[derive(Debug, Clone)]
pub struct TorrentFileChoice {
    pub index: i32,
    pub relative_path: String,
    pub size_bytes: i64,
    pub selected: bool,
}

#[derive(Debug)]
pub struct TorrentInspectorDialog {
    pub standalone: bool,
    pub preserved_capture: Option<AddDownloadRequest>,
    pub source_input: TextInput,
    pub save_dir_input: TextInput,
    pub rename_input: TextInput,
    pub info_hash_hex: String,
    pub torrent_name: String,
    pub total_bytes: i64,
    pub is_private: bool,
    pub sequential: Checkbox,
    pub keep_seeding: Checkbox,
    pub create_subfolder: Checkbox,
    pub accelerate_via_debrid: Checkbox,
    pub files: Vec<TorrentFileChoice>,
    pub peers: Vec<(String, String)>,
    pub trackers: Vec<(String, String)>,
    pub pieces: Vec<PieceState>,
    pub segment_bar: SegmentMapBar,
    pub tabs: TabStrip,
    pub active_tab: TorrentInspectorTab,
    pub files_scroll_offset: usize,
    pub peers_scroll_offset: usize,
    pub last_visible_rows: usize,
    pub status_message: Option<String>,
    pub error: Option<String>,
    store_base_dir: PathBuf,
}

impl TorrentInspectorDialog {
    pub fn new(initial_source: &str) -> Self {
        let mut source_input = TextInput::new("tor_src")
            .with_placeholder("magnet:?xt=urn:btih:... or path to .torrent");
        source_input.set_text(initial_source);
        let tabs = TabStrip::new(vec![
            TabItem::new("tor_gen", "General"),
            TabItem::new("tor_files", "Files"),
            TabItem::new("tor_peers", "Peers / Trackers / PieceMap"),
        ]);
        let mut dlg = Self {
            standalone: false,
            preserved_capture: None,
            source_input,
            save_dir_input: TextInput::new("tor_save").with_placeholder("Save directory"),
            rename_input: TextInput::new("tor_rename").with_placeholder("Optional rename"),
            info_hash_hex: String::new(),
            torrent_name: String::new(),
            total_bytes: -1,
            is_private: false,
            sequential: Checkbox::new("tor_seq", "Sequential piece download", true),
            keep_seeding: Checkbox::new("tor_seed", "Keep seeding after completion", false),
            create_subfolder: Checkbox::new(
                "tor_sub",
                "Create subfolder for multi-file torrent",
                true,
            ),
            accelerate_via_debrid: Checkbox::new(
                "tor_debrid",
                "Accelerate via Debrid Cloud (fails closed if Debrid errors)",
                false,
            ),
            files: Vec::new(),
            peers: Vec::new(),
            trackers: Vec::new(),
            pieces: Vec::new(),
            segment_bar: SegmentMapBar::new(),
            tabs,
            active_tab: TorrentInspectorTab::General,
            files_scroll_offset: 0,
            peers_scroll_offset: 0,
            last_visible_rows: 10,
            status_message: None,
            error: None,
            store_base_dir: default_store_base_dir(),
        };
        let src = initial_source.trim();
        let lower = src.to_ascii_lowercase();
        if (lower.starts_with("magnet:?") || try_validate_local_torrent_file_path(src).is_some())
            && let Ok(summary) = inspect_torrent_target_blocking(&AppConfig::default(), src)
        {
            dlg.load_summary(&summary);
        }
        dlg
    }

    pub fn new_with_config(cfg: &AppConfig, initial_source: &str, default_dir: &Path) -> Self {
        let mut dlg = Self::new(initial_source);
        let base_dir = default_store_base_dir();
        dlg.store_base_dir = base_dir.clone();
        let fallback_dir = cfg
            .categories
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case("Torrents"))
            .or_else(|| cfg.categories.first())
            .map(|c| c.default_folder.trim())
            .filter(|s| !s.is_empty())
            .and_then(|d| normalize_safe_capture_save_directory(d, &base_dir))
            .unwrap_or_else(|| default_dir.to_string_lossy().into_owned());
        dlg.save_dir_input.set_text(&fallback_dir);
        dlg.keep_seeding.checked = cfg.torrent_keep_seeding_default;
        dlg.sequential.checked = cfg.torrent_sequential_default;
        if !initial_source.trim().is_empty() {
            let _ = dlg.inspect_current_source(cfg);
        }
        dlg
    }

    /// Creates a standalone v1.2.4 `ShihabTorrentAddDialog` (`740×560`) from a `.torrent` or
    /// `magnet:?` capture request, inspecting magnet/local `.torrent` metadata synchronously without
    /// blocking on the network.
    pub fn from_capture_request(
        cfg: &AppConfig,
        req: &AddDownloadRequest,
        default_dir: &Path,
    ) -> Self {
        let mut dlg = Self::new_with_config(cfg, req.url.trim(), default_dir);
        dlg.standalone = true;
        dlg.preserved_capture = Some(req.clone());

        if let Some(ref dir) = req.save_directory
            && !dir.trim().is_empty()
            && let Some(safe) =
                normalize_safe_capture_save_directory(dir.trim(), &dlg.store_base_dir)
        {
            dlg.save_dir_input.set_text(&safe);
        }
        if let Some(ref name) = req.file_name
            && !name.trim().is_empty()
        {
            dlg.rename_input.set_text(name.trim());
        }
        dlg.keep_seeding.checked = req.keep_seeding.unwrap_or(cfg.torrent_keep_seeding_default);
        dlg.sequential.checked = req.sequential.unwrap_or(cfg.torrent_sequential_default);
        dlg.create_subfolder.checked = req.create_subfolder.unwrap_or(true);
        dlg.accelerate_via_debrid.checked = req.use_debrid_for_torrent;
        dlg
    }

    pub fn inspect_current_source(&mut self, cfg: &AppConfig) -> Result<(), String> {
        let src = self.source_input.text().trim().to_string();
        if src.is_empty() {
            let err = "Enter a magnet:? URI or local .torrent file path first".to_string();
            self.error = Some(err.clone());
            return Err(err);
        }
        match inspect_torrent_target_blocking(cfg, &src) {
            Ok(summary) => {
                self.load_summary(&summary);
                self.error = None;
                self.status_message = Some(format!(
                    "Loaded torrent metadata ({} file(s), {})",
                    self.files.len(),
                    format_bytes_compact(self.total_bytes)
                ));
                Ok(())
            }
            Err(err) => {
                let msg = format!("Failed to inspect torrent: {err}");
                self.error = Some(msg.clone());
                Err(msg)
            }
        }
    }

    pub fn sync_from_row(&mut self, row: &DownloadRowView) {
        if !row.torrent_files.is_empty() && self.files.is_empty() {
            self.files = row
                .torrent_files
                .iter()
                .map(|f| TorrentFileChoice {
                    index: f.index as i32,
                    relative_path: f.relative_path.clone(),
                    size_bytes: f.size_bytes as i64,
                    selected: f.selected,
                })
                .collect();
        }
        self.peers = row
            .torrent_peers
            .iter()
            .map(|p| {
                let ep = if p.country_badge.is_empty() {
                    p.endpoint.clone()
                } else {
                    format!("{} {}", p.country_badge, p.endpoint)
                };
                (
                    ep,
                    format!(
                        "{} ({:.0}%, Dn {}, Up {})",
                        p.client_name,
                        p.progress_percent,
                        format_bytes_compact(p.downloaded_bytes as i64),
                        format_bytes_compact(p.uploaded_bytes as i64),
                    ),
                )
            })
            .collect();
        self.trackers = row
            .torrent_trackers
            .iter()
            .map(|t| {
                (
                    t.url.clone(),
                    format!("{} (P:{})", t.status, t.peers_returned),
                )
            })
            .collect();
        if !row.torrent_pieces.is_empty() {
            self.pieces = row
                .torrent_pieces
                .iter()
                .copied()
                .map(PieceState::from)
                .collect();
        }
    }

    pub fn select_all_files(&mut self) {
        for f in &mut self.files {
            f.selected = true;
        }
        self.error = None;
    }

    pub fn select_no_files(&mut self) {
        for f in &mut self.files {
            f.selected = false;
        }
    }

    pub fn scroll_active_tab(&mut self, delta: isize) -> bool {
        let vis = self.last_visible_rows.max(1);
        let (offset, total) = match self.active_tab {
            TorrentInspectorTab::Files => (&mut self.files_scroll_offset, self.files.len()),
            TorrentInspectorTab::PeersTrackersPieceMap => (
                &mut self.peers_scroll_offset,
                self.peers.len() + self.trackers.len(),
            ),
            TorrentInspectorTab::General => return false,
        };
        if total <= vis {
            *offset = 0;
            return false;
        }
        let max_off = total.saturating_sub(vis);
        let next = if delta < 0 {
            offset.saturating_sub(delta.unsigned_abs()).min(max_off)
        } else {
            offset.saturating_add(delta as usize).min(max_off)
        };
        let changed = next != *offset;
        *offset = next;
        changed
    }

    pub fn set_store_base_dir(&mut self, dir: PathBuf) {
        self.store_base_dir = dir;
    }

    pub fn select_tab(&mut self, tab: TorrentInspectorTab) {
        self.active_tab = tab;
        let _ = self
            .tabs
            .select(tab as usize, RectF::new(0.0, 0.0, 620.0, 32.0));
    }

    pub fn load_summary(&mut self, summary: &TorrentInspectSummary) {
        self.torrent_name = summary.name.clone();
        self.info_hash_hex = summary.info_hash_hex.clone();
        self.total_bytes = summary.total_bytes;
        self.is_private = summary.is_private;
        if self.rename_input.text().trim().is_empty() {
            self.rename_input.set_text(&summary.name);
        }
        self.files = summary
            .files
            .iter()
            .map(|f| TorrentFileChoice {
                index: f.index as i32,
                relative_path: f.relative_path.clone(),
                size_bytes: f.size_bytes,
                selected: true,
            })
            .collect();
        self.files_scroll_offset = 0;
    }

    pub fn selected_file_indices(&self) -> Vec<i32> {
        if self.files.is_empty() || self.files.iter().all(|f| f.selected) {
            return Vec::new();
        }
        self.files
            .iter()
            .filter(|f| f.selected)
            .map(|f| f.index)
            .collect()
    }

    pub fn to_engine_command(
        &mut self,
        start_immediately: bool,
        _cfg: &AppConfig,
    ) -> Result<EngineCommand, String> {
        let raw = self.source_input.text();
        if raw.chars().any(|c| c.is_control()) {
            let err = "Torrent source contains disallowed control characters".to_string();
            self.error = Some(err.clone());
            return Err(err);
        }
        let src = raw.trim();
        if src.is_empty() {
            let err = "Enter a valid magnet:? URI or .torrent path".to_string();
            self.error = Some(err.clone());
            return Err(err);
        }

        let is_uri = src.contains("://")
            || url::Url::parse(src).is_ok_and(|parsed| parsed.scheme().len() > 1);
        let validated = if is_uri {
            let lower = src.to_ascii_lowercase();
            if lower.starts_with("magnet:")
                || lower.starts_with("http://")
                || lower.starts_with("https://")
            {
                validate_download_url(src).inspect_err(|e| {
                    self.error = Some(e.clone());
                })?
            } else {
                let err = format!("Unsupported torrent URI scheme in \"{src}\"");
                self.error = Some(err.clone());
                return Err(err);
            }
        } else {
            try_validate_local_torrent_file_path(src).ok_or_else(|| {
                let err = format!("Invalid or unsafe local .torrent file path: \"{src}\"");
                self.error = Some(err.clone());
                err
            })?
        };

        if !self.files.is_empty() && self.files.iter().all(|f| !f.selected) {
            let err = "Select at least one file inside the torrent".to_string();
            self.error = Some(err.clone());
            return Err(err);
        }

        let save_dir_raw = self.save_dir_input.text().trim();
        let save_directory = if save_dir_raw.is_empty() {
            None
        } else {
            Some(
                normalize_safe_capture_save_directory(save_dir_raw, &self.store_base_dir)
                    .ok_or_else(|| {
                        let err = format!(
                            "Save directory \"{save_dir_raw}\" is invalid, unsafe, or protected"
                        );
                        self.error = Some(err.clone());
                        err
                    })?,
            )
        };
        let file_name = self.rename_input.text().trim();
        let base = self.preserved_capture.clone().unwrap_or_default();
        self.error = None;

        Ok(EngineCommand::add_download(AddDownloadRequest {
            url: validated,
            file_name: (!file_name.is_empty())
                .then(|| file_name.to_string())
                .or(base.file_name),
            save_directory: save_directory.or(base.save_directory),
            category: base.category.or_else(|| Some("Torrents".to_string())),
            queue: base
                .queue
                .or_else(|| (!start_immediately).then(|| "Main Download Queue".to_string())),
            kind: Some("torrent".to_string()),
            start_immediately,
            silent_mode: false,
            open_progress_popup: start_immediately,
            keep_seeding: Some(self.keep_seeding.checked),
            sequential: Some(self.sequential.checked),
            create_subfolder: Some(self.create_subfolder.checked),
            selected_torrent_files: self.selected_file_indices(),
            use_debrid_for_torrent: self.accelerate_via_debrid.checked,
            ..base
        }))
    }

    pub fn build_draw_list(
        &mut self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) -> MhsResult<()> {
        self.render_into(bounds, palette, draw_list, None)
    }

    pub(crate) fn render_into(
        &mut self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        mut hits: Option<&mut Vec<DialogHit>>,
    ) -> MhsResult<()> {
        let content = if self.standalone {
            RectF::from_ltrb(
                bounds.x + 1.0,
                bounds.y + DEFAULT_CAPTION_HEIGHT_DIP,
                bounds.right() - 1.0,
                bounds.bottom() - 1.0,
            )
        } else {
            let frame = ModalDialogFrame::new(
                "BitTorrent / Magnet Inspector",
                vec![
                    Button::new("tor_queue", "Add to Queue", ButtonVariant::Secondary),
                    Button::new("tor_start", "Download Now", ButtonVariant::Success),
                    Button::new("tor_cancel", "Cancel", ButtonVariant::Secondary),
                ],
            );
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?.0
        };
        let tab_rect = RectF::new(content.x + 8.0, content.y + 4.0, content.width - 16.0, 32.0);
        render_tab_strip(&mut self.tabs, tab_rect, palette, draw_list, &mut hits)?;

        let x = content.x + 14.0;
        let w = content.width - 28.0;
        let mut y = tab_rect.bottom() + 10.0;
        let body_bottom = if self.standalone {
            content.bottom() - 78.0
        } else {
            content.bottom() - 32.0
        };

        match self.active_tab {
            TorrentInspectorTab::General => {
                draw_field_label(draw_list, RectF::new(x, y, 96.0, 24.0), "Source:");
                let tools_w = 198.0;
                let src_w = (w - 100.0 - tools_w).max(120.0);
                render_text_input(
                    &self.source_input,
                    "tor_src",
                    RectF::new(x + 100.0, y, src_w, 24.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                let bx = x + 100.0 + src_w + 6.0;
                render_action_button(
                    "tor_fetch",
                    "Fetch Info",
                    ButtonVariant::Primary,
                    RectF::new(bx, y, 82.0, 24.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                render_action_button(
                    "tor_browse_file",
                    "Browse .torrent",
                    ButtonVariant::Secondary,
                    RectF::new(bx + 86.0, y, 106.0, 24.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                y += 30.0;

                draw_kv_row(
                    draw_list,
                    x,
                    y,
                    w,
                    "Info-Hash:",
                    if self.info_hash_hex.is_empty() {
                        "Pending (click Fetch Info)"
                    } else {
                        &self.info_hash_hex
                    },
                );
                y += 22.0;
                draw_kv_row(
                    draw_list,
                    x,
                    y,
                    w,
                    "Total / Private:",
                    &format!(
                        "{} | {} | {} file(s)",
                        format_bytes_compact(self.total_bytes),
                        if self.is_private {
                            "Private (BEP-27)"
                        } else {
                            "Public"
                        },
                        self.files.len()
                    ),
                );
                y += 26.0;

                draw_field_label(draw_list, RectF::new(x, y, 96.0, 24.0), "Save To:");
                let browse_w = 84.0;
                let save_w = (w - 100.0 - browse_w - 6.0).max(120.0);
                render_text_input(
                    &self.save_dir_input,
                    "tor_save",
                    RectF::new(x + 100.0, y, save_w, 24.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                render_action_button(
                    "tor_browse",
                    "Browse...",
                    ButtonVariant::Secondary,
                    RectF::new(x + 100.0 + save_w + 6.0, y, browse_w, 24.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                y += 30.0;

                draw_field_label(draw_list, RectF::new(x, y, 96.0, 24.0), "Save Name:");
                render_text_input(
                    &self.rename_input,
                    "tor_rename",
                    RectF::new(x + 100.0, y, w - 100.0, 24.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                y += 30.0;

                render_checkbox(
                    &self.sequential,
                    "tor_seq",
                    RectF::new(x, y, w, 22.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                y += 24.0;
                render_checkbox(
                    &self.keep_seeding,
                    "tor_seed",
                    RectF::new(x, y, w, 22.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                y += 24.0;
                render_checkbox(
                    &self.create_subfolder,
                    "tor_sub",
                    RectF::new(x, y, w, 22.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                y += 24.0;
                render_checkbox(
                    &self.accelerate_via_debrid,
                    "tor_debrid",
                    RectF::new(x, y, w, 22.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
            }
            TorrentInspectorTab::Files => {
                let sel_cnt = self.files.iter().filter(|f| f.selected).count();
                draw_kv_row(
                    draw_list,
                    x,
                    y,
                    (w - 190.0).max(120.0),
                    "Files:",
                    &format!("{sel_cnt} / {} selected", self.files.len()),
                );
                render_action_button(
                    "tor_select_all",
                    "Select All",
                    ButtonVariant::Secondary,
                    RectF::new(x + w - 182.0, y - 1.0, 86.0, 22.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                render_action_button(
                    "tor_select_none",
                    "Select None",
                    ButtonVariant::Secondary,
                    RectF::new(x + w - 90.0, y - 1.0, 90.0, 22.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                y += 26.0;

                let list_rect = RectF::from_ltrb(x, y, x + w, body_bottom.max(y + 50.0));
                draw_list.fill_rect(list_rect, ColorToken::BackgroundCard);
                draw_list.stroke_rect(list_rect, 1.0, ColorToken::Border);
                let row_h = 20.0;
                let vis = ((list_rect.height - 4.0).max(0.0) / row_h).floor().max(1.0) as usize;
                self.last_visible_rows = vis;
                let max_off = self.files.len().saturating_sub(vis);
                if self.files_scroll_offset > max_off {
                    self.files_scroll_offset = max_off;
                }
                let has_scroll = self.files.len() > vis;
                let sb_w = if has_scroll { 8.0 } else { 0.0 };
                let inner_w = (list_rect.width - sb_w - 12.0).max(80.0);

                draw_list.push_clip(list_rect.inset(1.0, 1.0));
                for (i, f) in self
                    .files
                    .iter()
                    .skip(self.files_scroll_offset)
                    .take(vis)
                    .enumerate()
                {
                    let actual_idx = self.files_scroll_offset + i;
                    let ry = list_rect.y + 2.0 + (i as f32) * row_h;
                    let row_rect = RectF::new(list_rect.x + 2.0, ry, inner_w + 6.0, row_h);
                    if f.selected {
                        draw_list.fill_rect(row_rect, ColorToken::GridRowSelectedFill);
                    }
                    draw_kv_row(
                        draw_list,
                        list_rect.x + 6.0,
                        ry,
                        inner_w,
                        if f.selected { "[x]" } else { "[ ]" },
                        &format!(
                            "{} ({})",
                            f.relative_path,
                            format_bytes_compact(f.size_bytes)
                        ),
                    );
                    record_action_hit(&mut hits, row_rect, format!("tor_file:{actual_idx}"));
                }
                draw_list.pop_clip();
                if has_scroll {
                    draw_vertical_scrollbar(
                        draw_list,
                        RectF::from_ltrb(
                            list_rect.right() - sb_w,
                            list_rect.y + 1.0,
                            list_rect.right() - 1.0,
                            list_rect.bottom() - 1.0,
                        ),
                        self.files.len(),
                        vis,
                        self.files_scroll_offset,
                    );
                }
            }
            TorrentInspectorTab::PeersTrackersPieceMap => {
                self.segment_bar.build_torrent_draw_list(
                    RectF::new(x, y, w, 24.0),
                    &self.pieces,
                    palette,
                    draw_list,
                );
                y += 30.0;
                draw_kv_row(
                    draw_list,
                    x,
                    y,
                    w,
                    "Peers / Trackers:",
                    &format!(
                        "{} peers | {} trackers | {} pieces",
                        self.peers.len(),
                        self.trackers.len(),
                        self.pieces.len()
                    ),
                );
                y += 24.0;
                let list_rect = RectF::from_ltrb(x, y, x + w, body_bottom.max(y + 50.0));
                draw_list.fill_rect(list_rect, ColorToken::BackgroundCard);
                draw_list.stroke_rect(list_rect, 1.0, ColorToken::Border);

                let mut combined: Vec<(String, String)> = Vec::new();
                for (ep, info) in &self.peers {
                    combined.push((format!("Peer {ep}"), info.clone()));
                }
                for (url, status) in &self.trackers {
                    combined.push((format!("Tracker {status}"), url.clone()));
                }
                let row_h = 20.0;
                let vis = ((list_rect.height - 4.0).max(0.0) / row_h).floor().max(1.0) as usize;
                self.last_visible_rows = vis;
                let max_off = combined.len().saturating_sub(vis);
                if self.peers_scroll_offset > max_off {
                    self.peers_scroll_offset = max_off;
                }
                let has_scroll = combined.len() > vis;
                let sb_w = if has_scroll { 8.0 } else { 0.0 };
                let inner_w = (list_rect.width - sb_w - 12.0).max(80.0);

                draw_list.push_clip(list_rect.inset(1.0, 1.0));
                if combined.is_empty() {
                    draw_list.draw_text(
                        list_rect.inset(8.0, 8.0),
                        "Peers and tracker announce results will appear once the torrent starts.",
                        TextDrawStyle::default().with_size(11.5),
                        ColorToken::TextSecondary,
                    );
                } else {
                    for (i, (k, v)) in combined
                        .iter()
                        .skip(self.peers_scroll_offset)
                        .take(vis)
                        .enumerate()
                    {
                        let ry = list_rect.y + 2.0 + (i as f32) * row_h;
                        draw_kv_row(draw_list, list_rect.x + 6.0, ry, inner_w, k, v);
                    }
                }
                draw_list.pop_clip();
                if has_scroll {
                    draw_vertical_scrollbar(
                        draw_list,
                        RectF::from_ltrb(
                            list_rect.right() - sb_w,
                            list_rect.y + 1.0,
                            list_rect.right() - 1.0,
                            list_rect.bottom() - 1.0,
                        ),
                        combined.len(),
                        vis,
                        self.peers_scroll_offset,
                    );
                }
            }
        }

        let banner_y = if self.standalone {
            content.bottom() - 72.0
        } else {
            content.bottom() - 26.0
        };
        if let Some(ref e) = self.error {
            draw_validation_banner(draw_list, RectF::new(x, banner_y, w, 22.0), e, true);
        } else if let Some(ref st) = self.status_message {
            draw_validation_banner(draw_list, RectF::new(x, banner_y, w, 22.0), st, false);
        }

        if self.standalone {
            let footer_y = content.bottom() - 44.0;
            draw_list.draw_line(
                PointF::new(content.x, footer_y),
                PointF::new(content.right(), footer_y),
                1.0,
                ColorToken::SectionDivider,
            );
            let btn_y = footer_y + 6.0;
            let cancel_rect = RectF::new(content.right() - 110.0, btn_y, 96.0, 32.0);
            let start_rect = RectF::new(cancel_rect.x - 10.0 - 150.0, btn_y, 150.0, 32.0);
            let queue_rect = RectF::new(start_rect.x - 10.0 - 134.0, btn_y, 134.0, 32.0);
            for (id, label, variant, rect) in [
                (
                    "tor_queue",
                    "Add to Queue",
                    ButtonVariant::Secondary,
                    queue_rect,
                ),
                (
                    "tor_start",
                    "Download Now",
                    ButtonVariant::Success,
                    start_rect,
                ),
                (
                    "tor_cancel",
                    "Cancel",
                    ButtonVariant::Secondary,
                    cancel_rect,
                ),
            ] {
                let btn = Button::new(id, label, variant);
                btn.build_draw_list(rect, palette, draw_list);
                record_hit(
                    &mut hits,
                    rect,
                    DialogHitTarget::FooterButton(id.to_string()),
                );
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct CreateTorrentDialog {
    pub source_path_input: TextInput,
    pub output_path_input: TextInput,
    pub piece_size_bytes: u32,
    pub private_flag: Checkbox,
    pub trackers: Vec<String>,
    pub webseeds: Vec<String>,
    pub new_tracker_input: TextInput,
    pub webseed_input: TextInput,
    pub comment_input: TextInput,
    pub creating: bool,
    pub active_request_id: Option<u64>,
    pub status_message: Option<String>,
    pub error: Option<String>,
}

impl Default for CreateTorrentDialog {
    fn default() -> Self {
        Self::new()
    }
}

impl CreateTorrentDialog {
    pub fn new() -> Self {
        Self {
            source_path_input: TextInput::new("ctor_src").with_placeholder("Source file or folder"),
            output_path_input: TextInput::new("ctor_out").with_placeholder("Output .torrent path"),
            piece_size_bytes: 262_144,
            private_flag: Checkbox::new("ctor_priv", "Private torrent (disable DHT/PEX)", false),
            trackers: vec!["udp://tracker.opentrackr.org:1337/announce".to_string()],
            webseeds: Vec::new(),
            new_tracker_input: TextInput::new("ctor_trk")
                .with_placeholder("udp://... or https://.../announce"),
            webseed_input: TextInput::new("ctor_webseed")
                .with_placeholder("Optional HTTP/HTTPS WebSeed URL"),
            comment_input: TextInput::new("ctor_comment")
                .with_placeholder("Optional torrent comment"),
            creating: false,
            active_request_id: None,
            status_message: None,
            error: None,
        }
    }

    pub fn add_tracker(&mut self) -> Result<(), String> {
        let raw = self.new_tracker_input.text().trim();
        let lower = raw.to_ascii_lowercase();
        if !(lower.starts_with("http://")
            || lower.starts_with("https://")
            || lower.starts_with("udp://"))
        {
            let err = "Tracker URL must start with udp://, http://, or https://".to_string();
            self.error = Some(err.clone());
            return Err(err);
        }
        if !self.trackers.iter().any(|t| t.eq_ignore_ascii_case(raw)) {
            self.trackers.push(raw.to_string());
        }
        self.new_tracker_input.set_text("");
        self.error = None;
        Ok(())
    }

    pub fn remove_tracker(&mut self, idx: usize) {
        if idx < self.trackers.len() {
            self.trackers.remove(idx);
        }
    }

    pub fn add_webseed(&mut self) -> Result<(), String> {
        let valid = validate_http_only_url(self.webseed_input.text()).inspect_err(|e| {
            self.error = Some(e.clone());
        })?;
        if !self.webseeds.iter().any(|w| w.eq_ignore_ascii_case(&valid)) {
            self.webseeds.push(valid);
        }
        self.webseed_input.set_text("");
        self.error = None;
        Ok(())
    }

    pub fn validate(&mut self) -> Result<(), String> {
        let src = self.source_path_input.text().trim();
        let out = self.output_path_input.text().trim();
        if src.is_empty() || out.is_empty() {
            let err = "Source path and output .torrent path are required".to_string();
            self.error = Some(err.clone());
            return Err(err);
        }
        if !self.piece_size_bytes.is_power_of_two()
            || !(16_384..=16_777_216).contains(&self.piece_size_bytes)
        {
            let err = "Piece size must be a power of 2 between 16 KiB and 16 MiB".to_string();
            self.error = Some(err.clone());
            return Err(err);
        }
        self.error = None;
        Ok(())
    }

    pub fn to_engine_command(&mut self, request_id: u64) -> Result<EngineCommand, String> {
        self.validate()?;
        let source_path = self.source_path_input.text().trim().to_string();
        let output_path = self.output_path_input.text().trim().to_string();
        let comment = {
            let c = self.comment_input.text().trim();
            (!c.is_empty()).then(|| c.to_string())
        };
        self.creating = true;
        self.active_request_id = Some(request_id);
        self.status_message = Some("Hashing pieces and generating .torrent...".to_string());
        Ok(EngineCommand::CreateTorrent {
            request_id,
            source_path,
            output_path,
            trackers: self.trackers.clone(),
            web_seeds: self.webseeds.clone(),
            is_private: self.private_flag.checked,
            piece_length: Some(self.piece_size_bytes as u64),
            comment,
        })
    }

    pub fn apply_torrent_created(
        &mut self,
        request_id: u64,
        output_path: Option<&str>,
        info_hash_hex: Option<&str>,
        error: Option<&str>,
    ) -> bool {
        if self.active_request_id != Some(request_id) {
            return false;
        }
        self.creating = false;
        self.active_request_id = None;
        if let Some(err) = error {
            self.error = Some(err.to_string());
            self.status_message = None;
        } else {
            self.error = None;
            let out = output_path.unwrap_or(self.output_path_input.text());
            let hash = info_hash_hex.unwrap_or("");
            self.status_message = Some(format!("Created {out} (Info-Hash: {hash})"));
        }
        true
    }

    pub fn build_draw_list(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) -> MhsResult<()> {
        self.render_into(bounds, palette, draw_list, None)
    }

    pub(crate) fn render_into(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        mut hits: Option<&mut Vec<DialogHit>>,
    ) -> MhsResult<()> {
        let frame = ModalDialogFrame::new(
            "Create .torrent File",
            vec![
                Button::new(
                    "ctor_ok",
                    if self.creating {
                        "Creating..."
                    } else {
                        "Create .torrent"
                    },
                    ButtonVariant::Success,
                )
                .with_enabled(!self.creating),
                Button::new("ctor_cancel", "Close", ButtonVariant::Secondary),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x_lbl = content.x + 14.0;
        let x_val = content.x + 124.0;
        let w = (content.width - 138.0).max(140.0);
        let mut y = content.y + 12.0;

        draw_field_label(draw_list, RectF::new(x_lbl, y, 106.0, 24.0), "Source Path:");
        let src_btns = 154.0;
        let src_w = (w - src_btns - 6.0).max(100.0);
        render_text_input(
            &self.source_path_input,
            "ctor_src",
            RectF::new(x_val, y, src_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "ctor_browse_src_file",
            "File...",
            ButtonVariant::Secondary,
            RectF::new(x_val + src_w + 6.0, y, 70.0, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "ctor_browse_src_dir",
            "Folder...",
            ButtonVariant::Secondary,
            RectF::new(x_val + src_w + 80.0, y, 74.0, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 30.0;

        draw_field_label(draw_list, RectF::new(x_lbl, y, 106.0, 24.0), "Output File:");
        let save_w = 82.0;
        let out_w = (w - save_w - 6.0).max(120.0);
        render_text_input(
            &self.output_path_input,
            "ctor_out",
            RectF::new(x_val, y, out_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "ctor_browse_out",
            "Save As...",
            ButtonVariant::Secondary,
            RectF::new(x_val + out_w + 6.0, y, save_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 30.0;

        draw_field_label(draw_list, RectF::new(x_lbl, y, 106.0, 24.0), "Comment:");
        render_text_input(
            &self.comment_input,
            "ctor_comment",
            RectF::new(x_val, y, w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 30.0;

        draw_kv_row(
            draw_list,
            x_lbl,
            y,
            content.width - 108.0,
            "Piece Size / Trackers:",
            &format!(
                "{} KiB | {} tracker(s) | {} webseed(s)",
                self.piece_size_bytes / 1024,
                self.trackers.len(),
                self.webseeds.len()
            ),
        );
        render_action_button(
            "ctor_piece_dec",
            "-",
            ButtonVariant::Secondary,
            RectF::new(content.right() - 78.0, y, 28.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "ctor_piece_inc",
            "+",
            ButtonVariant::Secondary,
            RectF::new(content.right() - 44.0, y, 28.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 26.0;

        render_checkbox(
            &self.private_flag,
            "ctor_priv",
            RectF::new(x_lbl, y, content.width - 28.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 28.0;

        draw_field_label(draw_list, RectF::new(x_lbl, y, 106.0, 24.0), "Add Tracker:");
        let add_w = 96.0;
        let trk_w = (w - add_w - 6.0).max(120.0);
        render_text_input(
            &self.new_tracker_input,
            "ctor_trk",
            RectF::new(x_val, y, trk_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "ctor_add_trk",
            "+ Tracker",
            ButtonVariant::Secondary,
            RectF::new(x_val + trk_w + 6.0, y, add_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 28.0;

        for (idx, trk) in self.trackers.iter().take(4).enumerate() {
            draw_kv_row(
                draw_list,
                x_lbl,
                y,
                content.width - 104.0,
                &format!("Tracker #{}:", idx + 1),
                trk,
            );
            render_action_button(
                format!("ctor_del_trk:{idx}"),
                "Remove",
                ButtonVariant::Danger,
                RectF::new(content.right() - 84.0, y, 70.0, 20.0),
                palette,
                draw_list,
                &mut hits,
            );
            y += 22.0;
        }

        draw_field_label(
            draw_list,
            RectF::new(x_lbl, y + 2.0, 106.0, 24.0),
            "Add WebSeed:",
        );
        render_text_input(
            &self.webseed_input,
            "ctor_webseed",
            RectF::new(x_val, y + 2.0, trk_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "ctor_add_webseed",
            "+ WebSeed",
            ButtonVariant::Secondary,
            RectF::new(x_val + trk_w + 6.0, y + 2.0, add_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );

        if let Some(ref e) = self.error {
            draw_validation_banner(
                draw_list,
                RectF::new(x_lbl, content.bottom() - 26.0, content.width - 28.0, 22.0),
                e,
                true,
            );
        } else if let Some(ref st) = self.status_message {
            draw_validation_banner(
                draw_list,
                RectF::new(x_lbl, content.bottom() - 26.0, content.width - 28.0, 22.0),
                st,
                false,
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum MediaHelpersTab {
    VideoExtractor = 0,
    GalleryExtractor = 1,
    ManagedHelpers = 2,
}

#[derive(Debug, Clone)]
pub struct ManagedHelperStatusRow {
    pub tool_name: String,
    pub exe_name: String,
    pub installed: bool,
    pub local_path: String,
}

#[derive(Debug)]
pub struct MediaHelpersDialog {
    pub tabs: TabStrip,
    pub active_tab: MediaHelpersTab,
    pub video_url_input: TextInput,
    pub subtitle_langs_input: TextInput,
    pub embed_subtitles: Checkbox,
    pub embed_chapters: Checkbox,
    pub audio_format_dropdown: Dropdown,
    pub gallery_url_input: TextInput,
    pub discovered_items: Vec<(String, String, bool)>,
    pub helper_rows: Vec<ManagedHelperStatusRow>,
    pub runtime_status_rows: Vec<(String, String, String)>,
    pub probing: bool,
    pub probe_request_id: Option<u64>,
    pub installing_request_id: Option<u64>,
    pub scroll_offset: usize,
    pub last_visible_rows: usize,
    pub status_message: String,
    pub error: Option<String>,
    tools_dir: PathBuf,
}

impl MediaHelpersDialog {
    pub fn new(base_dir: &Path) -> Self {
        let tabs = TabStrip::new(vec![
            TabItem::new("med_yt", "YouTube / Video Extractor"),
            TabItem::new("med_gal", "Gallery / Bulk Media"),
            TabItem::new("med_hlp", "Managed Helpers"),
        ]);
        let tools_dir = base_dir.join("tools");
        let helper_rows = build_helper_rows(&tools_dir);
        let runtime_status_rows = build_runtime_status_rows(&tools_dir);

        let audio_opts = vec![
            "Keep Video+Audio (MP4)".to_string(),
            "mp3".to_string(),
            "m4a".to_string(),
            "opus".to_string(),
            "wav".to_string(),
        ];
        Self {
            tabs,
            active_tab: MediaHelpersTab::VideoExtractor,
            video_url_input: TextInput::new("med_vid_url")
                .with_placeholder("https://www.youtube.com/watch?v=..."),
            subtitle_langs_input: TextInput::new("med_sub_langs")
                .with_placeholder("en,bn (comma-separated)"),
            embed_subtitles: Checkbox::new("med_sub_emb", "Embed subtitles", true),
            embed_chapters: Checkbox::new("med_chap_emb", "Embed chapters", true),
            audio_format_dropdown: Dropdown::new("med_aud_fmt", audio_opts),
            gallery_url_input: TextInput::new("med_gal_url")
                .with_placeholder("https://example.org/gallery/"),
            discovered_items: Vec::new(),
            helper_rows,
            runtime_status_rows,
            probing: false,
            probe_request_id: None,
            installing_request_id: None,
            scroll_offset: 0,
            last_visible_rows: 8,
            status_message: "Select a helper to install/update with SHA-256 verification."
                .to_string(),
            error: None,
            tools_dir,
        }
    }

    pub fn select_tab(&mut self, tab: MediaHelpersTab) {
        self.active_tab = tab;
        let _ = self
            .tabs
            .select(tab as usize, RectF::new(0.0, 0.0, 680.0, 32.0));
    }

    pub fn validate_current_url(&mut self) -> Result<String, String> {
        let raw = match self.active_tab {
            MediaHelpersTab::GalleryExtractor => self.gallery_url_input.text(),
            _ => self.video_url_input.text(),
        };
        validate_http_only_url(raw).inspect_err(|e| {
            self.error = Some(e.clone());
        })
    }

    pub fn probe_command(&mut self, request_id: u64) -> Result<EngineCommand, String> {
        let url = self.validate_current_url()?;
        let is_playlist = self.active_tab == MediaHelpersTab::GalleryExtractor
            || url.to_ascii_lowercase().contains("list=");
        self.probing = true;
        self.probe_request_id = Some(request_id);
        self.discovered_items.clear();
        self.scroll_offset = 0;
        self.error = None;
        self.status_message = format!("Fetching media metadata for {url}...");
        Ok(EngineCommand::ProbeMedia {
            request_id,
            url,
            is_playlist,
        })
    }

    pub fn apply_probe_completed(
        &mut self,
        request_id: u64,
        json_payload: Option<&str>,
        error: Option<&str>,
    ) -> bool {
        if self.probe_request_id != Some(request_id) {
            return false;
        }
        self.probing = false;
        self.probe_request_id = None;
        if let Some(err) = error {
            self.error = Some(err.to_string());
            self.status_message = "Media probe failed.".to_string();
            return true;
        }
        let fallback_url = match self.active_tab {
            MediaHelpersTab::GalleryExtractor => self.gallery_url_input.text().trim().to_string(),
            _ => self.video_url_input.text().trim().to_string(),
        };
        let parsed = json_payload
            .map(|p| extract_media_entries_from_json(p, &fallback_url))
            .unwrap_or_default();
        self.discovered_items = if parsed.is_empty() && !fallback_url.is_empty() {
            vec![(fallback_url, "Detected Media Item".to_string(), true)]
        } else {
            parsed
        };
        self.scroll_offset = 0;
        self.error = None;
        self.status_message = format!("Discovered {} media item(s).", self.discovered_items.len());
        true
    }

    pub fn install_helper_command(&mut self, idx: usize, request_id: u64) -> Option<EngineCommand> {
        let row = self.helper_rows.get(idx)?;
        let tool = row.tool_name.clone();
        self.installing_request_id = Some(request_id);
        self.error = None;
        self.status_message = format!("Installing / checking {tool} (SHA-256 verified)...");
        Some(EngineCommand::InstallMediaHelper { request_id, tool })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn apply_helper_install_progress(
        &mut self,
        request_id: u64,
        tool: &str,
        status: &str,
        done: bool,
        ok: bool,
        installed_path: Option<&str>,
        error: Option<&str>,
    ) -> bool {
        if self.installing_request_id != Some(request_id) {
            return false;
        }
        self.status_message = format!("{tool}: {status}");
        if done {
            self.installing_request_id = None;
            if ok {
                self.error = None;
                if let Some(row) = self
                    .helper_rows
                    .iter_mut()
                    .find(|r| r.tool_name.eq_ignore_ascii_case(tool))
                {
                    row.installed = true;
                    if let Some(p) = installed_path {
                        row.local_path = p.to_string();
                    }
                }
                self.runtime_status_rows = build_runtime_status_rows(&self.tools_dir);
            } else if let Some(err) = error {
                self.error = Some(format!("{tool} install failed: {err}"));
            }
        }
        true
    }

    pub fn toggle_discovered_item(&mut self, idx: usize) {
        if let Some((_, _, checked)) = self.discovered_items.get_mut(idx) {
            *checked = !*checked;
        }
    }

    pub fn check_all_discovered(&mut self) {
        for (_, _, checked) in &mut self.discovered_items {
            *checked = true;
        }
    }

    pub fn uncheck_all_discovered(&mut self) {
        for (_, _, checked) in &mut self.discovered_items {
            *checked = false;
        }
    }

    pub fn scroll_by(&mut self, delta: isize) -> bool {
        let vis = self.last_visible_rows.max(1);
        if self.discovered_items.len() <= vis {
            self.scroll_offset = 0;
            return false;
        }
        let max_off = self.discovered_items.len().saturating_sub(vis);
        let next = if delta < 0 {
            self.scroll_offset
                .saturating_sub(delta.unsigned_abs())
                .min(max_off)
        } else {
            self.scroll_offset
                .saturating_add(delta as usize)
                .min(max_off)
        };
        let changed = next != self.scroll_offset;
        self.scroll_offset = next;
        changed
    }

    pub fn to_engine_command(&mut self) -> Result<EngineCommand, String> {
        let sub_langs = {
            let s = self.subtitle_langs_input.text().trim();
            (!s.is_empty()).then(|| s.to_string())
        };
        let audio_idx = self.audio_format_dropdown.selected_index().unwrap_or(0);
        let audio_only = audio_idx > 0;
        let audio_extract_format = if audio_only {
            self.audio_format_dropdown
                .selected_text()
                .map(str::to_string)
        } else {
            None
        };
        let is_gallery = self.active_tab == MediaHelpersTab::GalleryExtractor;

        let checked_items: Vec<(String, String)> = self
            .discovered_items
            .iter()
            .filter(|(_, _, checked)| *checked)
            .map(|(url, title, _)| (url.clone(), title.clone()))
            .collect();

        if checked_items.len() > 1 {
            let links: Vec<BatchLinkEntry> = checked_items
                .into_iter()
                .map(|(url, title)| BatchLinkEntry {
                    url,
                    text: title,
                    ..Default::default()
                })
                .collect();
            self.error = None;
            return Ok(EngineCommand::add_batch(BatchCaptureRequest {
                links,
                start_immediately: true,
                ..Default::default()
            }));
        }

        let (url, title_opt) = if let Some((u, t)) = checked_items.into_iter().next() {
            (u, (!t.trim().is_empty()).then_some(t))
        } else {
            (self.validate_current_url()?, None)
        };

        self.error = None;
        Ok(EngineCommand::add_download(AddDownloadRequest {
            url,
            tab_title: title_opt,
            kind: Some(if is_gallery { "gallery" } else { "ytdlp" }.to_string()),
            audio_only,
            start_immediately: true,
            open_progress_popup: true,
            subtitle_languages: sub_langs,
            embed_subtitles: self.embed_subtitles.checked,
            embed_chapters: self.embed_chapters.checked,
            audio_extract_format,
            ..Default::default()
        }))
    }

    pub fn build_draw_list(
        &mut self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) -> MhsResult<()> {
        self.render_into(bounds, palette, draw_list, None)
    }

    pub(crate) fn render_into(
        &mut self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        mut hits: Option<&mut Vec<DialogHit>>,
    ) -> MhsResult<()> {
        let frame = ModalDialogFrame::new(
            "Video / Gallery Extractor & Managed Helpers",
            vec![
                Button::new(
                    "med_fetch",
                    if self.probing {
                        "Fetching..."
                    } else {
                        "Fetch Info"
                    },
                    ButtonVariant::Secondary,
                )
                .with_enabled(!self.probing),
                Button::new("med_dl", "Download Checked", ButtonVariant::Success),
                Button::new("med_close", "Close", ButtonVariant::Secondary),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let tab_rect = RectF::new(content.x + 8.0, content.y + 4.0, content.width - 16.0, 32.0);
        render_tab_strip(&mut self.tabs, tab_rect, palette, draw_list, &mut hits)?;

        let x = content.x + 14.0;
        let w = content.width - 28.0;
        let mut y = tab_rect.bottom() + 10.0;

        match self.active_tab {
            MediaHelpersTab::VideoExtractor => {
                draw_field_label(draw_list, RectF::new(x, y, 114.0, 24.0), "Video URL:");
                render_text_input(
                    &self.video_url_input,
                    "med_vid_url",
                    RectF::new(x + 118.0, y, w - 118.0, 24.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                y += 30.0;

                draw_field_label(draw_list, RectF::new(x, y, 114.0, 24.0), "Subtitle Langs:");
                let dd_w = 196.0;
                let sub_w = (w - 118.0 - dd_w - 8.0).max(110.0);
                render_text_input(
                    &self.subtitle_langs_input,
                    "med_sub_langs",
                    RectF::new(x + 118.0, y, sub_w, 24.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                let audio_dd_rect = RectF::new(x + 118.0 + sub_w + 8.0, y, dd_w, 24.0);
                y += 30.0;

                render_checkbox(
                    &self.embed_subtitles,
                    "med_sub_emb",
                    RectF::new(x, y, 160.0, 22.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                render_checkbox(
                    &self.embed_chapters,
                    "med_chap_emb",
                    RectF::new(x + 168.0, y, 160.0, 22.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                render_action_button(
                    "med_check_all",
                    "Check All",
                    ButtonVariant::Secondary,
                    RectF::new(x + w - 180.0, y, 86.0, 22.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                render_action_button(
                    "med_uncheck_all",
                    "Uncheck All",
                    ButtonVariant::Secondary,
                    RectF::new(x + w - 88.0, y, 88.0, 22.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                y += 28.0;

                let list_rect =
                    RectF::from_ltrb(x, y, x + w, (content.bottom() - 34.0).max(y + 50.0));
                self.draw_discovered_items_list(list_rect, draw_list, &mut hits);

                render_dropdown(
                    &self.audio_format_dropdown,
                    "med_aud_fmt",
                    audio_dd_rect,
                    palette,
                    draw_list,
                    &mut hits,
                );
            }
            MediaHelpersTab::GalleryExtractor => {
                draw_field_label(draw_list, RectF::new(x, y, 114.0, 24.0), "Gallery URL:");
                render_text_input(
                    &self.gallery_url_input,
                    "med_gal_url",
                    RectF::new(x + 118.0, y, w - 118.0, 24.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                y += 30.0;
                draw_list.draw_text(
                    RectF::new(x, y, (w - 186.0).max(120.0), 22.0),
                    &self.status_message,
                    TextDrawStyle::default().with_size(11.5),
                    ColorToken::TextSecondary,
                );
                render_action_button(
                    "med_check_all",
                    "Check All",
                    ButtonVariant::Secondary,
                    RectF::new(x + w - 180.0, y, 86.0, 22.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                render_action_button(
                    "med_uncheck_all",
                    "Uncheck All",
                    ButtonVariant::Secondary,
                    RectF::new(x + w - 88.0, y, 88.0, 22.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                y += 26.0;
                let list_rect =
                    RectF::from_ltrb(x, y, x + w, (content.bottom() - 34.0).max(y + 50.0));
                self.draw_discovered_items_list(list_rect, draw_list, &mut hits);
            }
            MediaHelpersTab::ManagedHelpers => {
                for (idx, helper) in self.helper_rows.iter().enumerate() {
                    draw_kv_row(
                        draw_list,
                        x,
                        y,
                        w - 110.0,
                        &helper.exe_name,
                        if helper.installed {
                            "Installed & Ready"
                        } else {
                            "Not Installed"
                        },
                    );
                    render_action_button(
                        format!("med_helper:{idx}"),
                        if helper.installed { "Check" } else { "Install" },
                        ButtonVariant::Secondary,
                        RectF::new(x + w - 96.0, y - 2.0, 96.0, 22.0),
                        palette,
                        draw_list,
                        &mut hits,
                    );
                    y += 26.0;
                }
                y += 6.0;
                draw_list.draw_line(
                    PointF::new(x, y),
                    PointF::new(x + w, y),
                    1.0,
                    ColorToken::SectionDivider,
                );
                y += 8.0;
                for (name, badge, detail) in &self.runtime_status_rows {
                    draw_kv_row(draw_list, x, y, w, name, &format!("{badge}  ({detail})"));
                    y += 24.0;
                }
                draw_list.draw_text(
                    RectF::new(x, y + 6.0, w, 24.0),
                    &self.status_message,
                    TextDrawStyle::default().with_size(11.5),
                    ColorToken::AccentCyan,
                );
            }
        }
        if let Some(ref e) = self.error {
            draw_validation_banner(
                draw_list,
                RectF::new(x, content.bottom() - 26.0, w, 22.0),
                e,
                true,
            );
        }
        Ok(())
    }

    fn draw_discovered_items_list(
        &mut self,
        list_rect: RectF,
        draw_list: &mut DrawList,
        hits: &mut Option<&mut Vec<DialogHit>>,
    ) {
        draw_list.fill_rect(list_rect, ColorToken::BackgroundCard);
        draw_list.stroke_rect(list_rect, 1.0, ColorToken::Border);
        let row_h = 20.0;
        let vis = ((list_rect.height - 4.0).max(0.0) / row_h).floor().max(1.0) as usize;
        self.last_visible_rows = vis;
        if self.discovered_items.is_empty() {
            draw_list.draw_text(
                list_rect.inset(8.0, 8.0),
                &self.status_message,
                TextDrawStyle::default().with_size(11.5),
                ColorToken::TextSecondary,
            );
            return;
        }
        let max_off = self.discovered_items.len().saturating_sub(vis);
        if self.scroll_offset > max_off {
            self.scroll_offset = max_off;
        }
        let has_scroll = self.discovered_items.len() > vis;
        let sb_w = if has_scroll { 8.0 } else { 0.0 };
        let inner_w = (list_rect.width - sb_w - 12.0).max(80.0);

        draw_list.push_clip(list_rect.inset(1.0, 1.0));
        for (i, (url, title, checked)) in self
            .discovered_items
            .iter()
            .skip(self.scroll_offset)
            .take(vis)
            .enumerate()
        {
            let actual_idx = self.scroll_offset + i;
            let ry = list_rect.y + 2.0 + (i as f32) * row_h;
            let row_rect = RectF::new(list_rect.x + 2.0, ry, inner_w + 6.0, row_h);
            if *checked {
                draw_list.fill_rect(row_rect, ColorToken::GridRowSelectedFill);
            }
            let key = format!("{} {}", if *checked { "[x]" } else { "[ ]" }, title);
            draw_kv_row(draw_list, list_rect.x + 6.0, ry, inner_w, &key, url);
            record_action_hit(hits, row_rect, format!("med_item:{actual_idx}"));
        }
        draw_list.pop_clip();
        if has_scroll {
            draw_vertical_scrollbar(
                draw_list,
                RectF::from_ltrb(
                    list_rect.right() - sb_w,
                    list_rect.y + 1.0,
                    list_rect.right() - 1.0,
                    list_rect.bottom() - 1.0,
                ),
                self.discovered_items.len(),
                vis,
                self.scroll_offset,
            );
        }
    }
}

fn build_helper_rows(tools_dir: &Path) -> Vec<ManagedHelperStatusRow> {
    ["yt-dlp", "ffmpeg", "deno", "gallery-dl"]
        .into_iter()
        .map(|name| {
            let exe = format!("{name}.exe");
            let path = tools_dir.join(&exe);
            let installed = path.is_file();
            ManagedHelperStatusRow {
                tool_name: name.to_string(),
                exe_name: exe,
                installed,
                local_path: path.to_string_lossy().into_owned(),
            }
        })
        .collect()
}

fn build_runtime_status_rows(tools_dir: &Path) -> Vec<(String, String, String)> {
    let deno_local = tools_dir.join("deno.exe");
    let js_row = if deno_local.is_file() {
        (
            "JS Runtime".to_string(),
            "Detected".to_string(),
            format!("Managed Deno ({})", deno_local.display()),
        )
    } else if executable_on_path("deno.exe") {
        (
            "JS Runtime".to_string(),
            "Detected".to_string(),
            "System deno.exe on PATH".to_string(),
        )
    } else if executable_on_path("node.exe") {
        (
            "JS Runtime".to_string(),
            "Detected".to_string(),
            "System node.exe on PATH".to_string(),
        )
    } else {
        (
            "JS Runtime".to_string(),
            "Not Installed".to_string(),
            "Install Deno above for YouTube JS signature challenges".to_string(),
        )
    };

    let bgutil_local = tools_dir.join("bgutil-pot.exe");
    let bg_row = if bgutil_local.is_file() {
        (
            "bgutil PO-Token".to_string(),
            "Detected".to_string(),
            bgutil_local.to_string_lossy().into_owned(),
        )
    } else if executable_on_path("bgutil-pot.exe") {
        (
            "bgutil PO-Token".to_string(),
            "Detected".to_string(),
            "System bgutil-pot.exe on PATH".to_string(),
        )
    } else {
        (
            "bgutil PO-Token".to_string(),
            "Optional".to_string(),
            "Not detected (optional for YouTube PO-Token attestation)".to_string(),
        )
    };
    vec![js_row, bg_row]
}

fn executable_on_path(exe_name: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| dir.join(exe_name).is_file())
}

fn extract_media_entries_from_json(raw: &str, fallback_url: &str) -> Vec<(String, String, bool)> {
    let mut out = Vec::new();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return out;
    }
    let mut pos = 0usize;
    let bytes = trimmed.as_bytes();
    while pos < bytes.len() && out.len() < 120 {
        let Some(url_key) = find_json_string_field(&trimmed[pos..], "webpage_url")
            .or_else(|| find_json_string_field(&trimmed[pos..], "url"))
        else {
            break;
        };
        let (rel_end, url_val) = url_key;
        let title_slice_start = pos.saturating_sub(200);
        let title_slice_end = (pos + rel_end + 300).min(trimmed.len());
        let title = find_json_string_field(&trimmed[title_slice_start..title_slice_end], "title")
            .map(|(_, t)| t)
            .unwrap_or_else(|| "Media Stream".to_string());
        if (url_val.starts_with("http://") || url_val.starts_with("https://"))
            && !out
                .iter()
                .any(|(existing, _, _): &(String, String, bool)| existing == &url_val)
        {
            out.push((url_val, title, true));
        }
        pos += rel_end.max(1);
    }
    if out.is_empty() && !fallback_url.is_empty() {
        let title = find_json_string_field(trimmed, "title")
            .map(|(_, t)| t)
            .unwrap_or_else(|| "Detected Video".to_string());
        out.push((fallback_url.to_string(), title, true));
    }
    out
}

fn find_json_string_field(haystack: &str, field: &str) -> Option<(usize, String)> {
    let needle = format!("\"{field}\"");
    let start = haystack.find(&needle)?;
    let rest = &haystack[start + needle.len()..];
    let colon = rest.find(':')?;
    let after_colon = rest[colon + 1..].trim_start();
    if !after_colon.starts_with('"') {
        return None;
    }
    let chars = after_colon[1..].char_indices();
    let mut val = String::new();
    let mut escaped = false;
    for (i, ch) in chars {
        if escaped {
            match ch {
                'n' => val.push('\n'),
                't' => val.push('\t'),
                '\\' | '"' | '/' => val.push(ch),
                other => val.push(other),
            }
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            let offset = start
                + needle.len()
                + colon
                + 1
                + (rest[colon + 1..].len() - after_colon.len())
                + 2
                + i;
            return Some((offset, val));
        } else {
            val.push(ch);
        }
    }
    None
}
