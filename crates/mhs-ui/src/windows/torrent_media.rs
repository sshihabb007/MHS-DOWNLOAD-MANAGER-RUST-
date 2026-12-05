use std::path::{Path, PathBuf};

use mhs_app::{
    AddDownloadRequest, BatchCaptureRequest, BatchLinkEntry, EngineCommand, TorrentInspectSummary,
    inspect_torrent_target_blocking, normalize_safe_capture_save_directory,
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
        Self {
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
                "Accelerate via Debrid Cloud",
                false,
            ),
            files: Vec::new(),
            peers: Vec::new(),
            trackers: Vec::new(),
            pieces: Vec::new(),
            segment_bar: SegmentMapBar::new(),
            tabs,
            active_tab: TorrentInspectorTab::General,
            error: None,
            store_base_dir: default_store_base_dir(),
        }
    }

    /// Creates a standalone v1.2.4 `ShihabTorrentAddDialog` (`740×560`) from a `.torrent` or
    /// `magnet:?` capture request, inspecting magnet/local `.torrent` metadata synchronously without
    /// blocking on the network.
    pub fn from_capture_request(
        cfg: &AppConfig,
        req: &AddDownloadRequest,
        default_dir: &Path,
    ) -> Self {
        let mut dlg = Self::new(req.url.trim());
        dlg.standalone = true;
        dlg.preserved_capture = Some(req.clone());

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

        let resolved_save = req
            .save_directory
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|d| normalize_safe_capture_save_directory(d, &base_dir))
            .unwrap_or(fallback_dir);
        dlg.save_dir_input.set_text(&resolved_save);

        if let Some(ref name) = req.file_name
            && !name.trim().is_empty()
        {
            dlg.rename_input.set_text(name.trim());
        }
        dlg.keep_seeding.checked = req.keep_seeding.unwrap_or(cfg.torrent_keep_seeding_default);
        dlg.sequential.checked = req.sequential.unwrap_or(cfg.torrent_sequential_default);
        dlg.create_subfolder.checked = req.create_subfolder.unwrap_or(true);

        let src = req.url.trim();
        let lower = src.to_ascii_lowercase();
        if (lower.starts_with("magnet:?") || try_validate_local_torrent_file_path(src).is_some())
            && let Ok(summary) = inspect_torrent_target_blocking(cfg, src)
        {
            dlg.load_summary(&summary);
            if let Some(ref override_name) = req.file_name
                && !override_name.trim().is_empty()
            {
                dlg.rename_input.set_text(override_name.trim());
            }
        }
        dlg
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
        self.rename_input.set_text(&summary.name);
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
        cfg: &AppConfig,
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
            referer: base.referer,
            cookies: base.cookies,
            user_agent: base.user_agent,
            origin: base.origin,
            omit_cookies: base.omit_cookies,
            mime_type: base.mime_type,
            file_size: base.file_size,
            tab_title: base.tab_title,
            kind: Some("torrent".to_string()),
            start_immediately,
            silent_mode: false,
            open_progress_popup: self.standalone && start_immediately,
            keep_seeding: Some(self.keep_seeding.checked || cfg.torrent_keep_seeding_default),
            sequential: Some(self.sequential.checked),
            create_subfolder: Some(self.create_subfolder.checked),
            selected_torrent_files: self.selected_file_indices(),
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

        match self.active_tab {
            TorrentInspectorTab::General => {
                draw_field_label(draw_list, RectF::new(x, y, 120.0, 24.0), "Source:");
                render_text_input(
                    &self.source_input,
                    "tor_src",
                    RectF::new(x + 126.0, y, w - 126.0, 24.0),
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
                        "Pending"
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
                        "{} | {}",
                        format_bytes_compact(self.total_bytes),
                        if self.is_private {
                            "Private (BEP-27)"
                        } else {
                            "Public"
                        }
                    ),
                );
                y += 26.0;
                if self.standalone {
                    draw_field_label(draw_list, RectF::new(x, y, 120.0, 24.0), "Save To:");
                    let browse_w = 84.0;
                    let save_w = (w - 126.0 - browse_w - 8.0).max(120.0);
                    render_text_input(
                        &self.save_dir_input,
                        "tor_save",
                        RectF::new(x + 126.0, y, save_w, 24.0),
                        palette,
                        draw_list,
                        &mut hits,
                    );
                    render_action_button(
                        "tor_browse",
                        "Browse...",
                        ButtonVariant::Secondary,
                        RectF::new(x + 126.0 + save_w + 8.0, y, browse_w, 24.0),
                        palette,
                        draw_list,
                        &mut hits,
                    );
                    y += 30.0;

                    draw_field_label(draw_list, RectF::new(x, y, 120.0, 24.0), "Save Name:");
                    render_text_input(
                        &self.rename_input,
                        "tor_rename",
                        RectF::new(x + 126.0, y, w - 126.0, 24.0),
                        palette,
                        draw_list,
                        &mut hits,
                    );
                    y += 30.0;
                }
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
                if self.standalone {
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
            }
            TorrentInspectorTab::Files => {
                draw_kv_row(
                    draw_list,
                    x,
                    y,
                    w,
                    "Files:",
                    &format!("{} files in torrent", self.files.len()),
                );
                y += 24.0;
                for (idx, f) in self.files.iter().take(12).enumerate() {
                    let row_rect = RectF::new(x, y, w, 20.0);
                    draw_kv_row(
                        draw_list,
                        x,
                        y,
                        w,
                        if f.selected { "[x]" } else { "[ ]" },
                        &format!(
                            "{} ({})",
                            f.relative_path,
                            format_bytes_compact(f.size_bytes)
                        ),
                    );
                    record_action_hit(&mut hits, row_rect, format!("tor_file:{idx}"));
                    y += 20.0;
                }
            }
            TorrentInspectorTab::PeersTrackersPieceMap => {
                self.segment_bar.build_torrent_draw_list(
                    RectF::new(x, y, w, 24.0),
                    &self.pieces,
                    palette,
                    draw_list,
                );
                y += 32.0;
                draw_kv_row(
                    draw_list,
                    x,
                    y,
                    w,
                    "Peers / Trackers:",
                    &format!(
                        "{} peers | {} trackers",
                        self.peers.len(),
                        self.trackers.len()
                    ),
                );
            }
        }
        let banner_y = if self.standalone {
            content.bottom() - 72.0
        } else {
            content.bottom() - 26.0
        };
        if let Some(ref e) = self.error {
            draw_validation_banner(draw_list, RectF::new(x, banner_y, w, 22.0), e, true);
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
            new_tracker_input: TextInput::new("ctor_trk").with_placeholder("Tracker announce URL"),
            error: None,
        }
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
                Button::new("ctor_ok", "Create .torrent", ButtonVariant::Success),
                Button::new("ctor_cancel", "Cancel", ButtonVariant::Secondary),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x_lbl = content.x + 14.0;
        let x_val = content.x + 136.0;
        let w = (content.width - 150.0).max(140.0);
        let mut y = content.y + 14.0;

        draw_field_label(draw_list, RectF::new(x_lbl, y, 116.0, 24.0), "Source Path:");
        render_text_input(
            &self.source_path_input,
            "ctor_src",
            RectF::new(x_val, y, w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 32.0;
        draw_field_label(draw_list, RectF::new(x_lbl, y, 116.0, 24.0), "Output File:");
        render_text_input(
            &self.output_path_input,
            "ctor_out",
            RectF::new(x_val, y, w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 32.0;
        draw_kv_row(
            draw_list,
            x_lbl,
            y,
            content.width - 108.0,
            "Piece Size / Trackers:",
            &format!(
                "{} KiB | {} trackers",
                self.piece_size_bytes / 1024,
                self.trackers.len()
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
        if let Some(ref e) = self.error {
            draw_validation_banner(
                draw_list,
                RectF::new(x_lbl, content.bottom() - 26.0, content.width - 28.0, 22.0),
                e,
                true,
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
    pub status_message: String,
    pub error: Option<String>,
}

impl MediaHelpersDialog {
    pub fn new(base_dir: &Path) -> Self {
        let tabs = TabStrip::new(vec![
            TabItem::new("med_yt", "YouTube / Video Extractor"),
            TabItem::new("med_gal", "Gallery / Bulk Media"),
            TabItem::new("med_hlp", "Managed Helpers"),
        ]);
        let tools_dir = base_dir.join("tools");
        let helper_rows = ["yt-dlp", "ffmpeg", "deno", "gallery-dl"]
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
            .collect();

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
            subtitle_langs_input: TextInput::new("med_sub_langs"),
            embed_subtitles: Checkbox::new("med_sub_emb", "Embed subtitles", true),
            embed_chapters: Checkbox::new("med_chap_emb", "Embed chapters", true),
            audio_format_dropdown: Dropdown::new("med_aud_fmt", audio_opts),
            gallery_url_input: TextInput::new("med_gal_url")
                .with_placeholder("https://example.org/gallery/"),
            discovered_items: Vec::new(),
            helper_rows,
            status_message: "Select a helper to install/update with SHA-256 verification."
                .to_string(),
            error: None,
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

    pub fn to_engine_command(&mut self) -> Result<EngineCommand, String> {
        if !self.discovered_items.is_empty() {
            let links: Vec<BatchLinkEntry> = self
                .discovered_items
                .iter()
                .filter(|(_, _, checked)| *checked)
                .map(|(url, title, _)| BatchLinkEntry {
                    url: url.clone(),
                    text: title.clone(),
                    ..Default::default()
                })
                .collect();
            if !links.is_empty() {
                return Ok(EngineCommand::add_batch(BatchCaptureRequest {
                    links,
                    start_immediately: true,
                    ..Default::default()
                }));
            }
        }
        let url = self.validate_current_url()?;
        let is_gallery = self.active_tab == MediaHelpersTab::GalleryExtractor;
        let audio_only = self.audio_format_dropdown.selected_index().unwrap_or(0) > 0;
        self.error = None;
        Ok(EngineCommand::add_download(AddDownloadRequest {
            url,
            kind: Some(if is_gallery { "gallery" } else { "ytdlp" }.to_string()),
            audio_only,
            start_immediately: true,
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
                Button::new("med_fetch", "Fetch Info", ButtonVariant::Secondary),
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
                draw_field_label(draw_list, RectF::new(x, y, 120.0, 24.0), "Video URL:");
                render_text_input(
                    &self.video_url_input,
                    "med_vid_url",
                    RectF::new(x + 126.0, y, w - 126.0, 24.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                y += 32.0;
                render_checkbox(
                    &self.embed_subtitles,
                    "med_sub_emb",
                    RectF::new(x, y, 150.0, 22.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                render_checkbox(
                    &self.embed_chapters,
                    "med_chap_emb",
                    RectF::new(x + 160.0, y, 150.0, 22.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                render_dropdown(
                    &self.audio_format_dropdown,
                    "med_aud_fmt",
                    RectF::new(x + 320.0, y, (w - 320.0).max(120.0), 24.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
            }
            MediaHelpersTab::GalleryExtractor => {
                draw_field_label(draw_list, RectF::new(x, y, 120.0, 24.0), "Gallery URL:");
                render_text_input(
                    &self.gallery_url_input,
                    "med_gal_url",
                    RectF::new(x + 126.0, y, w - 126.0, 24.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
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
                draw_list.draw_text(
                    RectF::new(x, y + 6.0, w, 22.0),
                    &self.status_message,
                    TextDrawStyle::default().with_size(11.5),
                    ColorToken::TextSecondary,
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
}
