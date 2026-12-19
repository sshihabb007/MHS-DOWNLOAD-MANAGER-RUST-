use mhs_app::{
    DownloadRowView, EngineCommand, TorrentFileRowView, TorrentPeerRowView, TorrentTrackerRowView,
};
use mhs_core::error::MhsResult;
use mhs_core::format::{format_eta, format_speed};
use mhs_core::models::{DownloadStatus, SegmentChunk};
use mhs_core::path_safety::sanitize_file_name;

use crate::chrome_window::DEFAULT_CAPTION_HEIGHT_DIP;
use crate::font_cache::TextAlignment;
use crate::theme_runtime::{ColorToken, ThemePaletteRuntime};
use crate::widgets::{
    Button, ButtonVariant, Checkbox, DrawList, ModalDialogFrame, PieceState, PointF, RectF,
    SegmentMapBar, SegmentVisualState, Slider, SpeedSparkline, SpeedUnit, TabItem, TabStrip,
    TextDrawStyle, TextInput, classify_http_segment_state,
};

use super::{
    DialogHit, draw_field_label, draw_kv_row, draw_validation_banner, format_bytes_compact,
    record_action_hit, render_action_button, render_checkbox, render_modal_frame_with_hits,
    render_slider, render_tab_strip, render_text_input,
};

pub const PROGRESS_WINDOW_WIDTH_DIP: f32 = 596.0;
pub const PROGRESS_WINDOW_HEIGHT_EXPANDED_DIP: f32 = 474.0;
pub const PROGRESS_WINDOW_HEIGHT_COLLAPSED_DIP: f32 = 318.0;

const MIN_LIMIT_KBPS: f64 = 16.0;
const MAX_LIMIT_KBPS: f64 = 1_000_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProgressTab {
    Transfer = 0,
    SpeedLimiter = 1,
    OptionsOnCompletion = 2,
    Files = 3,
    Peers = 4,
    Trackers = 5,
}

impl ProgressTab {
    pub fn from_index(idx: usize) -> Self {
        match idx {
            1 => Self::SpeedLimiter,
            2 => Self::OptionsOnCompletion,
            3 => Self::Files,
            4 => Self::Peers,
            5 => Self::Trackers,
            _ => Self::Transfer,
        }
    }
}

#[derive(Debug)]
pub struct ProgressDialog {
    pub standalone: bool,
    pub download_id: String,
    pub url: String,
    pub file_name: String,
    pub is_torrent: bool,
    pub is_ytdlp: bool,
    pub is_hls: bool,
    pub tabs: TabStrip,
    pub active_tab: ProgressTab,
    pub segment_bar: SegmentMapBar,
    pub sparkline: SpeedSparkline,
    pub details_expanded: bool,
    pub use_item_speed_limit: Checkbox,
    pub item_speed_limit_kbps: i32,
    pub speed_limit_input: TextInput,
    pub speed_limit_error: Option<String>,
    pub speed_slider: Slider,
    pub show_complete_dialog: Checkbox,
    pub open_when_complete: Checkbox,
    pub exit_app_on_complete: Checkbox,
    pub auto_extract: Checkbox,
    pub stop_live_recording: bool,
    pub deferred_rename_input: TextInput,
    pub item_checksum_input: TextInput,
    pub completion_status: Option<String>,
    pub torrent_pieces: Vec<PieceState>,
    pub segments: Vec<SegmentChunk>,
    pub total_bytes: i64,
    pub downloaded_bytes: i64,
    pub percent: f64,
    pub status: DownloadStatus,
    pub status_text: String,
    pub speed_bps: f64,
    pub eta_seconds: i64,
    pub resume_supported: bool,
    pub server_ip: String,
    pub server_country_code: String,
    pub torrent_active_peers: i32,
    pub torrent_uploaded_bytes: i64,
    pub torrent_upload_speed_bps: f64,
    pub torrent_listen_port: i32,
    pub torrent_files: Vec<(String, i64, bool)>,
    pub torrent_peers: Vec<(String, String, f64)>,
    pub torrent_trackers: Vec<(String, String)>,
    pub torrent_file_rows: Vec<TorrentFileRowView>,
    pub torrent_peer_rows: Vec<TorrentPeerRowView>,
    pub torrent_tracker_rows: Vec<TorrentTrackerRowView>,
    pub connections_scroll_offset: usize,
    pub files_scroll_offset: usize,
    pub peers_scroll_offset: usize,
    pub trackers_scroll_offset: usize,
    pub last_visible_rows: usize,
}

impl ProgressDialog {
    pub fn new(row: &DownloadRowView, default_speed_unit: SpeedUnit) -> Self {
        let mut tab_items = vec![
            TabItem::new("transfer", "Transfer"),
            TabItem::new("speed_limit", "Speed Limiter"),
            TabItem::new("completion", "Options on Completion"),
        ];
        if row.is_torrent {
            tab_items.push(TabItem::new("files", "Files"));
            tab_items.push(TabItem::new("peers", "Peers"));
            tab_items.push(TabItem::new("trackers", "Trackers"));
        }

        let limit_kb = if row.speed_limit_kbps > 0 {
            row.speed_limit_kbps
        } else {
            row.item_speed_limit_kb
        }
        .clamp(16, 1_000_000);
        let mut speed_limit_input =
            TextInput::new("prog_limit_kbps").with_placeholder("16..1000000 KB/s");
        speed_limit_input.set_text(limit_kb.to_string());

        let mut deferred_rename_input =
            TextInput::new("prog_deferred_rename").with_placeholder("Optional rename when done");
        if !row.deferred_rename_target.trim().is_empty() {
            deferred_rename_input.set_text(&row.deferred_rename_target);
        } else {
            deferred_rename_input.set_text(&row.file_name);
        }
        let mut item_checksum_input =
            TextInput::new("prog_checksum").with_placeholder("Expected checksum (sha256:...)");
        item_checksum_input.set_text(&row.expected_checksum);

        let mut sparkline = SpeedSparkline::new(default_speed_unit);
        sparkline.push_sample(row.speed_bps);

        let mut dlg = Self {
            standalone: false,
            download_id: row.id.clone(),
            url: row.url.clone(),
            file_name: row.file_name.clone(),
            is_torrent: row.is_torrent,
            is_ytdlp: row.is_ytdlp,
            is_hls: row.is_hls,
            tabs: TabStrip::new(tab_items),
            active_tab: ProgressTab::Transfer,
            segment_bar: SegmentMapBar::new(),
            sparkline,
            details_expanded: true,
            use_item_speed_limit: Checkbox::new(
                "prog_limit_enable",
                "Enable per-download speed limit",
                row.use_item_speed_limit,
            ),
            item_speed_limit_kbps: limit_kb,
            speed_limit_input,
            speed_limit_error: None,
            speed_slider: Slider::new(
                "prog_speed_slider",
                0.0,
                1.0,
                0.005,
                kbps_to_log_slider(limit_kb),
            ),
            show_complete_dialog: Checkbox::new(
                "prog_show_done",
                "Show completion popup when done",
                row.show_complete_dialog,
            ),
            open_when_complete: Checkbox::new(
                "prog_open_done",
                "Open file automatically on completion",
                row.open_when_complete,
            ),
            exit_app_on_complete: Checkbox::new(
                "prog_exit_done",
                "Exit MHS Download Manager when complete",
                row.exit_app_on_complete,
            ),
            auto_extract: Checkbox::new(
                "prog_auto_extract",
                "Safe archive extract on completion",
                row.auto_extract,
            ),
            stop_live_recording: false,
            deferred_rename_input,
            item_checksum_input,
            completion_status: None,
            torrent_pieces: row
                .torrent_pieces
                .iter()
                .copied()
                .map(PieceState::from)
                .collect(),
            segments: row.segments.clone(),
            total_bytes: row.total_bytes,
            downloaded_bytes: row.downloaded_bytes,
            percent: row.percent,
            status: row.status,
            status_text: row.status_text.clone(),
            speed_bps: row.speed_bps,
            eta_seconds: row.eta_seconds,
            resume_supported: row.resume_supported,
            server_ip: row.server_ip.clone(),
            server_country_code: row.server_country_code.clone(),
            torrent_active_peers: row.torrent_active_peers,
            torrent_uploaded_bytes: row.torrent_uploaded_bytes,
            torrent_upload_speed_bps: row.torrent_upload_speed_bps,
            torrent_listen_port: row.torrent_listen_port,
            torrent_files: Vec::new(),
            torrent_peers: Vec::new(),
            torrent_trackers: Vec::new(),
            torrent_file_rows: Vec::new(),
            torrent_peer_rows: Vec::new(),
            torrent_tracker_rows: Vec::new(),
            connections_scroll_offset: 0,
            files_scroll_offset: 0,
            peers_scroll_offset: 0,
            trackers_scroll_offset: 0,
            last_visible_rows: 8,
        };
        dlg.sync_torrent_collections(row);
        dlg
    }

    /// Creates a standalone v1.2.4 `ShihabDownloadProgressForm` (`596×474` expanded / `596×318` collapsed).
    pub fn new_standalone(row: &DownloadRowView, default_speed_unit: SpeedUnit) -> Self {
        let mut dlg = Self::new(row, default_speed_unit);
        dlg.standalone = true;
        let mut tab_items = vec![
            TabItem::new("transfer", "Download status"),
            TabItem::new("speed_limit", "Speed Limiter"),
            TabItem::new("completion", "Options on completion"),
        ];
        if row.is_torrent {
            tab_items.push(TabItem::new("files", "Files"));
            tab_items.push(TabItem::new("peers", "Peers"));
            tab_items.push(TabItem::new("trackers", "Trackers"));
        }
        dlg.tabs = TabStrip::new(tab_items);
        dlg
    }

    pub fn window_title(&self) -> String {
        let pct = self.clamped_percent();
        format!("{pct:.1}% \u{2014} {}", self.file_name)
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self.status,
            DownloadStatus::Downloading
                | DownloadStatus::Connecting
                | DownloadStatus::Queued
                | DownloadStatus::Rebuilding
        )
    }

    pub fn should_auto_close_on_complete(&self) -> bool {
        self.status == DownloadStatus::Completed
    }

    pub fn toggle_details(&mut self) -> bool {
        self.details_expanded = !self.details_expanded;
        self.details_expanded
    }

    pub fn target_window_size_dip(&self) -> (f32, f32) {
        (
            PROGRESS_WINDOW_WIDTH_DIP,
            if self.details_expanded {
                PROGRESS_WINDOW_HEIGHT_EXPANDED_DIP
            } else {
                PROGRESS_WINDOW_HEIGHT_COLLAPSED_DIP
            },
        )
    }

    /// Pauses an active transfer before closing the progress dialog without deleting files.
    pub fn standalone_cancel_command(&self) -> Option<EngineCommand> {
        if self.is_active() {
            Some(self.pause_command())
        } else {
            None
        }
    }

    pub fn select_tab(&mut self, tab: ProgressTab) {
        let idx = tab as usize;
        if idx < self.tabs.tabs().len() {
            self.active_tab = tab;
            let _ = self.tabs.select(idx, RectF::new(0.0, 0.0, 620.0, 34.0));
        }
    }

    fn sync_torrent_collections(&mut self, row: &DownloadRowView) {
        self.torrent_file_rows = row.torrent_files.clone();
        self.torrent_peer_rows = row.torrent_peers.clone();
        self.torrent_tracker_rows = row.torrent_trackers.clone();
        self.torrent_files = row
            .torrent_files
            .iter()
            .map(|f| (f.relative_path.clone(), f.size_bytes as i64, f.selected))
            .collect();
        self.torrent_peers = row
            .torrent_peers
            .iter()
            .map(|p| {
                let label = if p.country_badge.is_empty() {
                    p.endpoint.clone()
                } else {
                    format!("{} {}", p.country_badge, p.endpoint)
                };
                (label, p.client_name.clone(), p.progress_percent)
            })
            .collect();
        self.torrent_trackers = row
            .torrent_trackers
            .iter()
            .map(|t| (t.url.clone(), t.status.clone()))
            .collect();
    }

    pub fn update_from_row(&mut self, row: &DownloadRowView, pieces: Option<&[PieceState]>) {
        self.url = row.url.clone();
        self.file_name = row.file_name.clone();
        self.is_torrent = row.is_torrent;
        self.is_ytdlp = row.is_ytdlp;
        self.is_hls = row.is_hls;
        self.segments = row.segments.clone();
        self.total_bytes = row.total_bytes;
        self.downloaded_bytes = row.downloaded_bytes;
        self.percent = row.percent;
        self.status = row.status;
        self.status_text = row.status_text.clone();
        self.speed_bps = row.speed_bps;
        self.eta_seconds = row.eta_seconds;
        self.resume_supported = row.resume_supported;
        self.server_ip = row.server_ip.clone();
        self.server_country_code = row.server_country_code.clone();
        self.torrent_active_peers = row.torrent_active_peers;
        self.torrent_uploaded_bytes = row.torrent_uploaded_bytes;
        self.torrent_upload_speed_bps = row.torrent_upload_speed_bps;
        self.torrent_listen_port = row.torrent_listen_port;
        self.sync_torrent_collections(row);
        self.sparkline.push_sample(row.speed_bps);
        if let Some(p) = pieces {
            if self.torrent_pieces != p {
                self.torrent_pieces.clear();
                self.torrent_pieces.extend_from_slice(p);
            }
        } else if !row.torrent_pieces.is_empty() {
            self.torrent_pieces.clear();
            self.torrent_pieces
                .extend(row.torrent_pieces.iter().copied().map(PieceState::from));
        }
    }

    pub fn toggle_speed_unit(&mut self) -> SpeedUnit {
        self.sparkline.toggle_unit()
    }

    pub fn set_speed_unit(&mut self, unit: SpeedUnit) {
        self.sparkline.set_unit(unit);
    }

    pub fn select_speed_unit_pill(&mut self, clicked_bits: bool) -> SpeedUnit {
        let cur_bits = self.sparkline.unit() == SpeedUnit::MegaBitsPerSec;
        let next_bits = if clicked_bits == cur_bits {
            !cur_bits
        } else {
            clicked_bits
        };
        let unit = if next_bits {
            SpeedUnit::MegaBitsPerSec
        } else {
            SpeedUnit::MegaBytesPerSec
        };
        self.sparkline.set_unit(unit);
        unit
    }

    pub fn set_item_speed_limit_kbps(&mut self, kbps: i32) -> Result<i32, String> {
        if !(16..=1_000_000).contains(&kbps) {
            let err = "Speed limit must be between 16 KB/s and 1,000,000 KB/s".to_string();
            self.speed_limit_error = Some(err.clone());
            return Err(err);
        }
        self.item_speed_limit_kbps = kbps;
        self.speed_limit_input.set_text(kbps.to_string());
        self.speed_slider.set_value(kbps_to_log_slider(kbps));
        self.speed_limit_error = None;
        Ok(kbps)
    }

    pub fn set_speed_from_slider_x(&mut self, rect: RectF, x: f32) -> EngineCommand {
        let norm = self.speed_slider.set_from_x(rect, x);
        let kbps = log_slider_to_kbps(norm);
        self.item_speed_limit_kbps = kbps;
        self.speed_limit_input.set_text(kbps.to_string());
        self.speed_limit_error = None;
        self.speed_limit_command()
    }

    pub fn sync_speed_from_input(&mut self) -> Result<EngineCommand, String> {
        let raw = self.speed_limit_input.text().trim();
        let parsed = raw.parse::<i32>().map_err(|_| {
            let msg = "Speed limit must be an integer (16..=1,000,000 KB/s)".to_string();
            self.speed_limit_error = Some(msg.clone());
            msg
        })?;
        self.set_item_speed_limit_kbps(parsed)?;
        Ok(self.speed_limit_command())
    }

    pub fn speed_limit_command(&self) -> EngineCommand {
        EngineCommand::SetItemSpeedLimit {
            id: self.download_id.clone(),
            enabled: self.use_item_speed_limit.checked,
            limit_kbps: self.item_speed_limit_kbps.clamp(16, 1_000_000),
        }
    }

    pub fn completion_options_command(&self) -> EngineCommand {
        EngineCommand::UpdateItemCompletionOptions {
            id: self.download_id.clone(),
            open_when_complete: Some(self.open_when_complete.checked),
            show_complete_dialog: Some(self.show_complete_dialog.checked),
            exit_app_on_complete: Some(self.exit_app_on_complete.checked),
            auto_extract: Some(self.auto_extract.checked),
        }
    }

    pub fn apply_rename_command(&mut self) -> Result<EngineCommand, String> {
        let raw = self.deferred_rename_input.text().trim();
        let safe = sanitize_file_name(raw);
        if safe.is_empty() {
            let msg = "Enter a valid file name for deferred rename".to_string();
            self.completion_status = Some(msg.clone());
            return Err(msg);
        }
        self.deferred_rename_input.set_text(&safe);
        self.completion_status = Some(format!("Deferred rename saved: {safe}"));
        Ok(EngineCommand::UpdateDownloadProperties {
            id: self.download_id.clone(),
            url: None,
            file_name: None,
            save_directory: None,
            category_name: None,
            queue_name: None,
            referer: None,
            description: None,
            auth_user: None,
            auth_password: None,
            archive_password: None,
            expected_checksum: None,
            deferred_rename_target: Some(safe),
            max_connections: None,
            auto_extract: None,
            bypass_debrid: None,
            open_when_complete: None,
            exit_app_on_complete: None,
        })
    }

    pub fn apply_checksum_command(&mut self) -> EngineCommand {
        let cksum = self.item_checksum_input.text().trim().to_string();
        self.completion_status = Some(if cksum.is_empty() {
            "Expected checksum cleared".to_string()
        } else {
            "Expected checksum updated".to_string()
        });
        EngineCommand::UpdateDownloadProperties {
            id: self.download_id.clone(),
            url: None,
            file_name: None,
            save_directory: None,
            category_name: None,
            queue_name: None,
            referer: None,
            description: None,
            auth_user: None,
            auth_password: None,
            archive_password: None,
            expected_checksum: Some(cksum),
            deferred_rename_target: None,
            max_connections: None,
            auto_extract: None,
            bypass_debrid: None,
            open_when_complete: None,
            exit_app_on_complete: None,
        }
    }

    pub fn stop_live_recording_command(&self) -> EngineCommand {
        EngineCommand::StopLiveRecording {
            target: self.download_id.clone(),
        }
    }

    pub fn force_recheck_command(&self) -> EngineCommand {
        EngineCommand::ForceRecheckTorrent {
            id: self.download_id.clone(),
        }
    }

    pub fn pause_command(&self) -> EngineCommand {
        EngineCommand::Pause {
            target: self.download_id.clone(),
        }
    }

    pub fn resume_command(&self) -> EngineCommand {
        EngineCommand::Resume {
            target: self.download_id.clone(),
        }
    }

    pub fn cancel_command(&self, delete_file: bool) -> EngineCommand {
        EngineCommand::Remove {
            id: self.download_id.clone(),
            delete_file,
        }
    }

    pub fn scroll_active_list(&mut self, delta_rows: isize) -> bool {
        let visible = self.last_visible_rows.max(1);
        let (offset, total) = match self.active_tab {
            ProgressTab::Transfer => (&mut self.connections_scroll_offset, self.segments.len()),
            ProgressTab::Files => (&mut self.files_scroll_offset, self.torrent_file_rows.len()),
            ProgressTab::Peers => (&mut self.peers_scroll_offset, self.torrent_peer_rows.len()),
            ProgressTab::Trackers => (
                &mut self.trackers_scroll_offset,
                self.torrent_tracker_rows.len(),
            ),
            ProgressTab::SpeedLimiter | ProgressTab::OptionsOnCompletion => return false,
        };
        if total <= visible {
            *offset = 0;
            return false;
        }
        let max_off = total.saturating_sub(visible);
        let next = if delta_rows < 0 {
            offset
                .saturating_sub(delta_rows.unsigned_abs())
                .min(max_off)
        } else {
            offset.saturating_add(delta_rows as usize).min(max_off)
        };
        let changed = next != *offset;
        *offset = next;
        changed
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
        if self.standalone {
            return self.render_standalone_v124(bounds, palette, draw_list, hits);
        }
        let title = self.window_title();
        let pause_or_resume = if self.is_active() {
            Button::new("prog_pause", "Pause", ButtonVariant::Secondary)
        } else {
            Button::new("prog_resume", "Resume", ButtonVariant::Primary)
        };
        let mut footer_buttons = Vec::new();
        if (self.is_ytdlp || self.is_hls) && self.is_active() {
            footer_buttons.push(
                Button::new("prog_stop_live", "Stop & Save MP4", ButtonVariant::Success)
                    .with_width(138.0),
            );
        }
        if self.is_torrent {
            footer_buttons.push(
                Button::new(
                    "prog_force_recheck",
                    "Force Recheck",
                    ButtonVariant::Secondary,
                )
                .with_width(120.0),
            );
        }
        footer_buttons.push(pause_or_resume);
        footer_buttons.push(Button::new("prog_cancel", "Cancel", ButtonVariant::Danger));
        footer_buttons.push(Button::new("prog_close", "Hide", ButtonVariant::Secondary));
        let frame = ModalDialogFrame::new(title, footer_buttons);
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;

        let tab_rect = RectF::new(content.x + 8.0, content.y + 4.0, content.width - 16.0, 32.0);
        render_tab_strip(&mut self.tabs, tab_rect, palette, draw_list, &mut hits)?;

        let body = RectF::from_ltrb(
            content.x + 14.0,
            tab_rect.bottom() + 8.0,
            content.right() - 14.0,
            content.bottom() - 8.0,
        );
        self.render_tab_body(body, false, palette, draw_list, &mut hits);
        Ok(())
    }

    /// Exact v1.2.4 `ShihabDownloadProgressForm` (`596×474` expanded / `596×318` collapsed)
    /// rendered directly beneath `ChromeWindow`'s 32 DIP titlebar.
    fn render_standalone_v124(
        &mut self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        mut hits: Option<&mut Vec<DialogHit>>,
    ) -> MhsResult<()> {
        let content = RectF::from_ltrb(
            bounds.x + 1.0,
            bounds.y + DEFAULT_CAPTION_HEIGHT_DIP,
            bounds.right() - 1.0,
            bounds.bottom() - 1.0,
        );
        let tab_rect = RectF::new(
            content.x + 12.0,
            content.y + 8.0,
            content.width - 24.0,
            32.0,
        );
        render_tab_strip(&mut self.tabs, tab_rect, palette, draw_list, &mut hits)?;

        let page_rect = RectF::from_ltrb(
            content.x + 12.0,
            tab_rect.bottom(),
            content.right() - 12.0,
            content.bottom() - 12.0,
        );
        draw_list.fill_rect(page_rect, ColorToken::TabPageSurface);
        draw_list.stroke_rect(page_rect, 1.0, ColorToken::TabFrameBorder);

        let body = RectF::from_ltrb(
            page_rect.x + 12.0,
            page_rect.y + 8.0,
            page_rect.right() - 12.0,
            page_rect.bottom() - 8.0,
        );
        self.render_tab_body(body, true, palette, draw_list, &mut hits);
        Ok(())
    }

    fn render_tab_body(
        &mut self,
        body: RectF,
        standalone_controls: bool,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        hits: &mut Option<&mut Vec<DialogHit>>,
    ) {
        match self.active_tab {
            ProgressTab::Transfer => {
                let mut y = body.y;
                draw_list.draw_text(
                    RectF::new(body.x, y, body.width, 18.0),
                    &self.url,
                    TextDrawStyle::default()
                        .with_size(11.5)
                        .with_weight(600)
                        .with_alignment(TextAlignment::Leading),
                    ColorToken::AccentCyan,
                );
                y += 20.0;

                let status_display = normalize_progress_status_text(self.status, &self.status_text);
                draw_kv_row(draw_list, body.x, y, body.width, "Status:", status_display);
                y += 18.0;

                let pct = self.clamped_percent();
                draw_kv_row(
                    draw_list,
                    body.x,
                    y,
                    body.width,
                    "Downloaded:",
                    &format!(
                        "{} / {} ({pct:.1}%)",
                        format_bytes_compact(self.downloaded_bytes),
                        format_bytes_compact(self.total_bytes),
                    ),
                );
                y += 19.0;

                let speed_txt = self.formatted_rate_display();
                let eta_txt = format_eta(self.eta_seconds);
                let rate_key_w = (body.width * 0.30).clamp(86.0, 180.0);
                draw_list.draw_text(
                    RectF::new(body.x, y, rate_key_w, 20.0),
                    "Transfer rate:",
                    TextDrawStyle::default()
                        .with_size(12.0)
                        .with_weight(600)
                        .with_alignment(TextAlignment::Leading),
                    ColorToken::TextSecondary,
                );
                let pill_w = 108.0;
                draw_list.draw_text(
                    RectF::new(
                        body.x + rate_key_w + 6.0,
                        y,
                        (body.width - rate_key_w - pill_w - 14.0).max(20.0),
                        20.0,
                    ),
                    &format!(
                        "{speed_txt}  |  ETA: {}",
                        if eta_txt.is_empty() { "--" } else { &eta_txt }
                    ),
                    TextDrawStyle::default()
                        .with_size(11.5)
                        .with_alignment(TextAlignment::Leading),
                    ColorToken::TextPrimary,
                );
                self.draw_dual_speed_unit_pill(
                    RectF::new((body.right() - pill_w).max(body.x), y - 1.0, pill_w, 22.0),
                    draw_list,
                    hits,
                );
                y += 21.0;

                let (resume_txt, resume_color) = self.resume_capability_display();
                draw_colored_kv_row(
                    draw_list,
                    body.x,
                    y,
                    body.width,
                    "Resume capability:",
                    &resume_txt,
                    resume_color,
                );
                y += 22.0;

                let overall_rect = RectF::new(body.x, y, body.width, 21.0);
                self.draw_overall_progress_bar(overall_rect, draw_list);
                y += 26.0;

                let spark_h = if self.details_expanded { 42.0 } else { 36.0 };
                if body.bottom() - y >= spark_h + 32.0 {
                    self.sparkline.build_draw_list(
                        RectF::new(body.x, y, body.width, spark_h),
                        palette,
                        draw_list,
                    );
                    y += spark_h + 6.0;
                }

                let toggle_lbl = if self.details_expanded {
                    "<< Hide details"
                } else {
                    "Show details >>"
                };
                render_action_button(
                    "prog_toggle_details",
                    toggle_lbl,
                    ButtonVariant::Secondary,
                    RectF::new(body.x, y, 130.0, 26.0),
                    palette,
                    draw_list,
                    hits,
                );

                if standalone_controls {
                    let cancel_rect = RectF::new(body.right() - 88.0, y, 88.0, 26.0);
                    Button::new("prog_cancel", "Cancel", ButtonVariant::Danger).build_draw_list(
                        cancel_rect,
                        palette,
                        draw_list,
                    );
                    super::record_hit(
                        hits,
                        cancel_rect,
                        super::DialogHitTarget::FooterButton("prog_cancel".to_string()),
                    );

                    let (pause_id, pause_lbl, pause_variant) = if self.is_active() {
                        ("prog_pause", "Pause", ButtonVariant::Secondary)
                    } else {
                        ("prog_resume", "Resume", ButtonVariant::Primary)
                    };
                    let pause_rect = RectF::new(cancel_rect.x - 6.0 - 88.0, y, 88.0, 26.0);
                    Button::new(pause_id, pause_lbl, pause_variant)
                        .build_draw_list(pause_rect, palette, draw_list);
                    super::record_hit(
                        hits,
                        pause_rect,
                        super::DialogHitTarget::FooterButton(pause_id.to_string()),
                    );

                    if (self.is_ytdlp || self.is_hls) && self.is_active() {
                        let live_rect = RectF::new(pause_rect.x - 6.0 - 134.0, y, 134.0, 26.0);
                        Button::new("prog_stop_live", "Stop & Save MP4", ButtonVariant::Success)
                            .build_draw_list(live_rect, palette, draw_list);
                        super::record_hit(
                            hits,
                            live_rect,
                            super::DialogHitTarget::FooterButton("prog_stop_live".to_string()),
                        );
                    } else if self.is_torrent {
                        let recheck_rect = RectF::new(pause_rect.x - 6.0 - 116.0, y, 116.0, 26.0);
                        render_action_button(
                            "prog_force_recheck",
                            "Force Recheck",
                            ButtonVariant::Secondary,
                            recheck_rect,
                            palette,
                            draw_list,
                            hits,
                        );
                    }
                }
                y += 32.0;

                if self.details_expanded && body.bottom() - y > 38.0 {
                    draw_list.draw_text(
                        RectF::new(body.x, y, body.width, 16.0),
                        "Start positions and download progress by connections (Dynamic Segmentation):",
                        TextDrawStyle::default()
                            .with_size(11.0)
                            .with_alignment(TextAlignment::Leading),
                        ColorToken::TextSecondary,
                    );
                    y += 17.0;
                    let seg_rect = RectF::new(body.x, y, body.width, 16.0);
                    if self.is_torrent && !self.torrent_pieces.is_empty() {
                        self.segment_bar.build_torrent_draw_list(
                            seg_rect,
                            &self.torrent_pieces,
                            palette,
                            draw_list,
                        );
                    } else {
                        self.segment_bar.build_http_draw_list(
                            seg_rect,
                            self.total_bytes,
                            &self.segments,
                            palette,
                            draw_list,
                        );
                    }
                    let table_y = seg_rect.bottom() + 5.0;
                    if body.bottom() - table_y >= 34.0 {
                        self.draw_connections_table(
                            RectF::from_ltrb(body.x, table_y, body.right(), body.bottom()),
                            draw_list,
                        );
                    }
                }
            }
            ProgressTab::SpeedLimiter => {
                let mut y = body.y + 8.0;
                render_checkbox(
                    &self.use_item_speed_limit,
                    "prog_limit_enable",
                    RectF::new(body.x, y, body.width, 24.0),
                    palette,
                    draw_list,
                    hits,
                );
                y += 32.0;
                draw_field_label(
                    draw_list,
                    RectF::new(body.x, y, 150.0, 24.0),
                    "Max Speed (KB/s):",
                );
                render_text_input(
                    &self.speed_limit_input,
                    "prog_limit_kbps",
                    RectF::new(body.x + 156.0, y, 140.0, 24.0),
                    palette,
                    draw_list,
                    hits,
                );
                render_action_button(
                    "prog_limit_apply",
                    "Apply Limit",
                    ButtonVariant::Primary,
                    RectF::new(body.x + 306.0, y, 110.0, 24.0),
                    palette,
                    draw_list,
                    hits,
                );
                y += 34.0;
                draw_kv_row(
                    draw_list,
                    body.x,
                    y,
                    body.width,
                    "Effective Cap (Log Scale):",
                    &format!(
                        "{} KB/s (16 KB/s .. 1,000,000 KB/s)",
                        self.item_speed_limit_kbps
                    ),
                );
                y += 24.0;
                render_slider(
                    &self.speed_slider,
                    "prog_speed_slider",
                    RectF::new(body.x, y, body.width, 24.0),
                    palette,
                    draw_list,
                    hits,
                );
                if let Some(ref err) = self.speed_limit_error {
                    draw_validation_banner(
                        draw_list,
                        RectF::new(body.x, body.bottom() - 26.0, body.width, 22.0),
                        err,
                        true,
                    );
                }
            }
            ProgressTab::OptionsOnCompletion => {
                let mut y = body.y + 6.0;
                for (id, cb) in [
                    ("prog_show_done", &self.show_complete_dialog),
                    ("prog_open_done", &self.open_when_complete),
                    ("prog_exit_done", &self.exit_app_on_complete),
                    ("prog_auto_extract", &self.auto_extract),
                ] {
                    render_checkbox(
                        cb,
                        id,
                        RectF::new(body.x, y, body.width, 24.0),
                        palette,
                        draw_list,
                        hits,
                    );
                    y += 26.0;
                }
                y += 6.0;
                draw_field_label(
                    draw_list,
                    RectF::new(body.x, y, 124.0, 24.0),
                    "Rename On Done:",
                );
                let btn_w = 104.0;
                let inp_w = (body.width - 130.0 - btn_w - 8.0).max(120.0);
                render_text_input(
                    &self.deferred_rename_input,
                    "prog_deferred_rename",
                    RectF::new(body.x + 130.0, y, inp_w, 24.0),
                    palette,
                    draw_list,
                    hits,
                );
                render_action_button(
                    "prog_apply_rename",
                    "Apply Name",
                    ButtonVariant::Primary,
                    RectF::new(body.x + 130.0 + inp_w + 8.0, y, btn_w, 24.0),
                    palette,
                    draw_list,
                    hits,
                );
                y += 32.0;
                draw_field_label(
                    draw_list,
                    RectF::new(body.x, y, 124.0, 24.0),
                    "Expected Hash:",
                );
                render_text_input(
                    &self.item_checksum_input,
                    "prog_checksum",
                    RectF::new(body.x + 130.0, y, inp_w, 24.0),
                    palette,
                    draw_list,
                    hits,
                );
                render_action_button(
                    "prog_apply_checksum",
                    "Save Hash",
                    ButtonVariant::Secondary,
                    RectF::new(body.x + 130.0 + inp_w + 8.0, y, btn_w, 24.0),
                    palette,
                    draw_list,
                    hits,
                );
                if let Some(ref st) = self.completion_status {
                    draw_validation_banner(
                        draw_list,
                        RectF::new(body.x, body.bottom() - 26.0, body.width, 22.0),
                        st,
                        false,
                    );
                }
            }
            ProgressTab::Files => {
                let mut y = body.y + 2.0;
                draw_kv_row(
                    draw_list,
                    body.x,
                    y,
                    (body.width - 126.0).max(100.0),
                    "Torrent Files:",
                    &format!("{} file(s)", self.torrent_file_rows.len()),
                );
                render_action_button(
                    "prog_force_recheck",
                    "Force Recheck",
                    ButtonVariant::Secondary,
                    RectF::new(body.right() - 118.0, y - 1.0, 118.0, 22.0),
                    palette,
                    draw_list,
                    hits,
                );
                y += 26.0;
                let list_rect = RectF::from_ltrb(body.x, y, body.right(), body.bottom());
                self.draw_torrent_files_list(list_rect, draw_list);
            }
            ProgressTab::Peers => {
                let mut y = body.y + 2.0;
                let up_speed = format_speed(
                    self.torrent_upload_speed_bps,
                    self.sparkline.unit().as_mhs_unit_str(),
                );
                draw_kv_row(
                    draw_list,
                    body.x,
                    y,
                    body.width,
                    "Active Peers / Port:",
                    &format!(
                        "{} peers | Port {} | Up: {}",
                        self.torrent_active_peers,
                        self.torrent_listen_port,
                        if up_speed.is_empty() {
                            "0 B/s"
                        } else {
                            &up_speed
                        }
                    ),
                );
                y += 22.0;
                draw_kv_row(
                    draw_list,
                    body.x,
                    y,
                    body.width,
                    "Uploaded Total:",
                    &format_bytes_compact(self.torrent_uploaded_bytes),
                );
                y += 24.0;
                let list_rect = RectF::from_ltrb(body.x, y, body.right(), body.bottom());
                self.draw_torrent_peers_list(list_rect, draw_list);
            }
            ProgressTab::Trackers => {
                let mut y = body.y + 2.0;
                let bar_rect = RectF::new(body.x, y, body.width, 22.0);
                self.segment_bar.build_torrent_draw_list(
                    bar_rect,
                    &self.torrent_pieces,
                    palette,
                    draw_list,
                );
                y += 28.0;
                draw_kv_row(
                    draw_list,
                    body.x,
                    y,
                    (body.width - 126.0).max(100.0),
                    "Announce Trackers:",
                    &format!("{} tracker(s)", self.torrent_tracker_rows.len()),
                );
                render_action_button(
                    "prog_force_recheck",
                    "Force Recheck",
                    ButtonVariant::Secondary,
                    RectF::new(body.right() - 118.0, y - 1.0, 118.0, 22.0),
                    palette,
                    draw_list,
                    hits,
                );
                y += 26.0;
                let list_rect = RectF::from_ltrb(body.x, y, body.right(), body.bottom());
                self.draw_torrent_trackers_list(list_rect, draw_list);
            }
        }
    }

    fn draw_dual_speed_unit_pill(
        &self,
        rect: RectF,
        draw_list: &mut DrawList,
        hits: &mut Option<&mut Vec<DialogHit>>,
    ) {
        let radius = (rect.height * 0.5).min(10.0);
        draw_list.fill_rounded_rect(rect, radius, ColorToken::BackgroundCard);
        draw_list.stroke_rounded_rect(rect, radius, 1.0, ColorToken::Border);

        let inner = rect.inset(2.0, 2.0);
        let half_w = (inner.width * 0.5).max(4.0);
        let left_rect = RectF::new(inner.x, inner.y, half_w, inner.height);
        let right_rect = RectF::new(
            inner.x + half_w,
            inner.y,
            inner.width - half_w,
            inner.height,
        );
        let is_bits = self.sparkline.unit() == SpeedUnit::MegaBitsPerSec;
        let active_rect = if is_bits { right_rect } else { left_rect };
        let inner_r = (inner.height * 0.5).min(8.0);
        draw_list.fill_rounded_rect_horizontal_gradient(
            active_rect,
            inner_r,
            ColorToken::ProgressBarGradStart,
            ColorToken::ProgressBarGradEnd,
        );
        let pill_style = TextDrawStyle::default()
            .with_size(10.5)
            .with_weight(700)
            .with_alignment(TextAlignment::Center);
        draw_list.draw_text(
            left_rect,
            "MBps",
            pill_style,
            if is_bits {
                ColorToken::TextSecondary
            } else {
                ColorToken::CloseTextHot
            },
        );
        draw_list.draw_text(
            right_rect,
            "Mbps",
            pill_style,
            if is_bits {
                ColorToken::CloseTextHot
            } else {
                ColorToken::TextSecondary
            },
        );
        record_action_hit(hits, rect, "prog_unit_toggle");
        record_action_hit(hits, left_rect, "prog_unit_bytes");
        record_action_hit(hits, right_rect, "prog_unit_bits");
    }

    fn clamped_percent(&self) -> f64 {
        if self.percent.is_finite() {
            self.percent.clamp(0.0, 100.0)
        } else {
            0.0
        }
    }

    fn formatted_speed_text(&self) -> String {
        if !self.speed_bps.is_finite() || self.speed_bps <= 1.0 {
            return match self.sparkline.unit() {
                SpeedUnit::MegaBitsPerSec => "0 bps".to_string(),
                SpeedUnit::MegaBytesPerSec => "0 B/sec".to_string(),
            };
        }
        let formatted = format_speed(self.speed_bps, self.sparkline.unit().as_mhs_unit_str());
        if formatted.is_empty() {
            match self.sparkline.unit() {
                SpeedUnit::MegaBitsPerSec => "0 bps".to_string(),
                SpeedUnit::MegaBytesPerSec => "0 B/sec".to_string(),
            }
        } else {
            formatted
        }
    }

    fn formatted_rate_display(&self) -> String {
        let dl = self.formatted_speed_text();
        if self.is_torrent {
            let up = if self.torrent_upload_speed_bps.is_finite()
                && self.torrent_upload_speed_bps > 1.0
            {
                let f = format_speed(
                    self.torrent_upload_speed_bps,
                    self.sparkline.unit().as_mhs_unit_str(),
                );
                if f.is_empty() { "0 B/s".to_string() } else { f }
            } else {
                "0 B/s".to_string()
            };
            format!("Dn: {dl}  Up: {up}")
        } else {
            dl
        }
    }

    fn resume_capability_display(&self) -> (String, ColorToken) {
        let color = if self.resume_supported || self.is_torrent {
            ColorToken::AccentGreen
        } else {
            ColorToken::AccentAmber
        };
        let text = if self.is_torrent {
            let ratio = if self.total_bytes > 0 {
                (self.torrent_uploaded_bytes.max(0) as f64) / (self.total_bytes as f64)
            } else {
                0.0
            };
            format!(
                "Yes (SHA-1 Verified)  \u{2022}  Peers: {}  \u{2022}  Ratio: {:.2}",
                self.torrent_active_peers, ratio
            )
        } else if !self.server_ip.trim().is_empty() {
            let yes_no = if self.resume_supported { "Yes" } else { "No" };
            let ip = self.server_ip.trim();
            let cc = self.server_country_code.trim();
            let server = if cc.is_empty() {
                ip.to_string()
            } else {
                format!("[{cc}] {ip}")
            };
            format!("{yes_no}   \u{2022}   Server: {server}")
        } else if self.resume_supported {
            "Yes".to_string()
        } else {
            "No".to_string()
        };
        (text, color)
    }

    fn draw_overall_progress_bar(&self, bar_rect: RectF, draw_list: &mut DrawList) {
        if bar_rect.width < 2.0 || bar_rect.height < 2.0 {
            return;
        }
        draw_list.fill_rounded_rect(bar_rect, 3.0, ColorToken::ProgressBarTrack);

        let pct = self.clamped_percent();
        let is_live_indeterminate =
            self.total_bytes <= 0 && self.downloaded_bytes > 0 && self.is_active();
        let fill_w = if is_live_indeterminate {
            (bar_rect.width * 0.45).min(bar_rect.width)
        } else if pct > 0.05 {
            (bar_rect.width * (pct as f32 / 100.0)).min(bar_rect.width)
        } else {
            0.0
        };

        if fill_w > 0.0 {
            draw_list.push_clip(bar_rect.inset(0.5, 0.5));
            draw_list.fill_rounded_rect_horizontal_gradient(
                RectF::new(bar_rect.x, bar_rect.y, fill_w, bar_rect.height),
                3.0,
                ColorToken::ProgressBarGradStart,
                ColorToken::ProgressBarGradEnd,
            );
            draw_list.pop_clip();
        }

        draw_list.stroke_rounded_rect(bar_rect, 3.0, 1.0, ColorToken::ProgressBarBorder);

        let label = if is_live_indeterminate {
            "Live".to_string()
        } else {
            format!("{pct:.1}%")
        };
        draw_list.draw_text(
            bar_rect,
            &label,
            TextDrawStyle::default()
                .with_size(11.5)
                .with_weight(700)
                .with_alignment(TextAlignment::Center),
            ColorToken::ProgressBarLabelText,
        );
    }

    fn draw_connections_table(&mut self, rect: RectF, draw_list: &mut DrawList) {
        draw_list.fill_rect(rect, ColorToken::BackgroundMain);
        draw_list.stroke_rect(rect, 1.0, ColorToken::Border);

        let hdr_rect = RectF::new(rect.x, rect.y, rect.width, 19.0);
        draw_list.fill_rect(hdr_rect, ColorToken::GridHeaderBackground);
        draw_list.draw_line(
            PointF::new(rect.x, hdr_rect.bottom()),
            PointF::new(rect.right(), hdr_rect.bottom()),
            1.0,
            ColorToken::GridHeaderBorder,
        );

        let row_h = 16.0;
        let max_rows = ((rect.height - hdr_rect.height - 2.0).max(0.0) / row_h).floor() as usize;
        let visible_rows = max_rows.max(1);
        self.last_visible_rows = visible_rows;
        let has_scroll = self.segments.len() > visible_rows;
        let sb_w = if has_scroll { 8.0 } else { 0.0 };
        let content_w = (rect.width - sb_w).max(80.0);

        let col_n_w = 34.0;
        let col_range_w = (content_w * 0.35).clamp(110.0, 210.0);
        let col_dl_w = (content_w * 0.22).clamp(76.0, 130.0);
        let col_info_w = (content_w - col_n_w - col_range_w - col_dl_w - 6.0).max(50.0);

        let hdr_style = TextDrawStyle::default()
            .with_size(11.0)
            .with_weight(600)
            .with_alignment(TextAlignment::Leading);
        let mut cx = rect.x + 6.0;
        for (w, label) in [
            (col_n_w, "N."),
            (col_range_w, "Byte Range"),
            (col_dl_w, "Downloaded"),
            (col_info_w - 6.0, "Info"),
        ] {
            draw_list.draw_text(
                RectF::new(cx, hdr_rect.y, w, hdr_rect.height),
                label,
                hdr_style,
                ColorToken::GridHeaderText,
            );
            cx += w;
        }

        let row_style = TextDrawStyle::default()
            .with_size(11.0)
            .with_alignment(TextAlignment::Leading);

        if self.segments.is_empty() {
            let empty_status = if self.status == DownloadStatus::Downloading {
                "Single stream active"
            } else {
                normalize_progress_status_text(self.status, &self.status_text)
            };
            draw_list.draw_text(
                RectF::new(
                    rect.x + 8.0,
                    hdr_rect.bottom() + 4.0,
                    rect.width - 16.0,
                    row_h,
                ),
                empty_status,
                row_style,
                ColorToken::TextSecondary,
            );
            return;
        }

        let max_off = self.segments.len().saturating_sub(visible_rows);
        if self.connections_scroll_offset > max_off {
            self.connections_scroll_offset = max_off;
        }

        let body_clip = RectF::from_ltrb(
            rect.x + 1.0,
            hdr_rect.bottom(),
            rect.right() - 1.0 - sb_w,
            rect.bottom() - 1.0,
        );
        draw_list.push_clip(body_clip);
        for (vis_idx, seg) in self
            .segments
            .iter()
            .skip(self.connections_scroll_offset)
            .take(visible_rows)
            .enumerate()
        {
            let ry = hdr_rect.bottom() + (vis_idx as f32) * row_h;
            if ry + row_h > rect.bottom() {
                break;
            }
            if vis_idx % 2 == 1 {
                draw_list.fill_rect(
                    RectF::new(rect.x + 1.0, ry, content_w - 2.0, row_h),
                    ColorToken::GridAlternate,
                );
            }
            let num_txt = format!("{}", seg.segment_index.max(1));
            let range_txt = if seg.end_byte < 0 {
                "Stream".to_string()
            } else {
                format!(
                    "{} - {}",
                    format_bytes_compact(seg.start_byte),
                    format_bytes_compact(seg.end_byte)
                )
            };
            let dl_txt = format_bytes_compact(seg.downloaded_bytes);
            let info_txt = if seg.segment_state.trim().is_empty() {
                normalize_progress_status_text(self.status, &self.status_text)
            } else {
                seg.segment_state.trim()
            };
            let ratio = if seg.total_span() > 0 {
                (seg.downloaded_bytes.max(0) as f64 / seg.total_span() as f64).clamp(0.0, 1.0)
                    as f32
            } else {
                0.0
            };
            let info_color = match classify_http_segment_state(seg, ratio) {
                SegmentVisualState::Completed => ColorToken::AccentGreen,
                SegmentVisualState::Active => ColorToken::AccentCyan,
                SegmentVisualState::Paused => ColorToken::AccentAmber,
                SegmentVisualState::Error => ColorToken::AccentRed,
                SegmentVisualState::Available | SegmentVisualState::Idle => {
                    ColorToken::TextSecondary
                }
            };

            let mut rx = rect.x + 6.0;
            for (w, val, tok) in [
                (col_n_w, num_txt.as_str(), ColorToken::TextSecondary),
                (col_range_w, range_txt.as_str(), ColorToken::TextPrimary),
                (col_dl_w, dl_txt.as_str(), ColorToken::TextPrimary),
                (col_info_w - 6.0, info_txt, info_color),
            ] {
                draw_list.draw_text(RectF::new(rx, ry, w, row_h), val, row_style, tok);
                rx += w;
            }
        }
        draw_list.pop_clip();

        if has_scroll {
            draw_vertical_scrollbar(
                draw_list,
                RectF::from_ltrb(
                    rect.right() - sb_w,
                    hdr_rect.bottom(),
                    rect.right() - 1.0,
                    rect.bottom() - 1.0,
                ),
                self.segments.len(),
                visible_rows,
                self.connections_scroll_offset,
            );
        }
    }

    fn draw_torrent_files_list(&mut self, rect: RectF, draw_list: &mut DrawList) {
        draw_list.fill_rect(rect, ColorToken::BackgroundCard);
        draw_list.stroke_rect(rect, 1.0, ColorToken::Border);
        let row_h = 20.0;
        let visible_rows = ((rect.height - 4.0).max(0.0) / row_h).floor().max(1.0) as usize;
        self.last_visible_rows = visible_rows;
        if self.torrent_file_rows.is_empty() {
            draw_list.draw_text(
                rect.inset(8.0, 8.0),
                "Magnet metadata pending or single-file payload",
                TextDrawStyle::default().with_size(12.0),
                ColorToken::TextSecondary,
            );
            return;
        }
        let max_off = self.torrent_file_rows.len().saturating_sub(visible_rows);
        if self.files_scroll_offset > max_off {
            self.files_scroll_offset = max_off;
        }
        let has_scroll = self.torrent_file_rows.len() > visible_rows;
        let sb_w = if has_scroll { 8.0 } else { 0.0 };
        let content_w = (rect.width - sb_w - 12.0).max(80.0);
        draw_list.push_clip(rect.inset(1.0, 1.0));
        for (i, f) in self
            .torrent_file_rows
            .iter()
            .skip(self.files_scroll_offset)
            .take(visible_rows)
            .enumerate()
        {
            let ry = rect.y + 2.0 + (i as f32) * row_h;
            let pct = if f.size_bytes > 0 {
                (f.completed_bytes as f64 / f.size_bytes as f64 * 100.0).clamp(0.0, 100.0)
            } else {
                0.0
            };
            let mark = if f.selected { "[x]" } else { "[ ]" };
            draw_kv_row(
                draw_list,
                rect.x + 6.0,
                ry,
                content_w,
                &format!("{mark} {}", f.relative_path),
                &format!(
                    "{} / {} ({pct:.0}%)",
                    format_bytes_compact(f.completed_bytes as i64),
                    format_bytes_compact(f.size_bytes as i64),
                ),
            );
        }
        draw_list.pop_clip();
        if has_scroll {
            draw_vertical_scrollbar(
                draw_list,
                RectF::from_ltrb(
                    rect.right() - sb_w,
                    rect.y + 1.0,
                    rect.right() - 1.0,
                    rect.bottom() - 1.0,
                ),
                self.torrent_file_rows.len(),
                visible_rows,
                self.files_scroll_offset,
            );
        }
    }

    fn draw_torrent_peers_list(&mut self, rect: RectF, draw_list: &mut DrawList) {
        draw_list.fill_rect(rect, ColorToken::BackgroundCard);
        draw_list.stroke_rect(rect, 1.0, ColorToken::Border);
        let row_h = 20.0;
        let visible_rows = ((rect.height - 4.0).max(0.0) / row_h).floor().max(1.0) as usize;
        self.last_visible_rows = visible_rows;
        if self.torrent_peer_rows.is_empty() {
            draw_list.draw_text(
                rect.inset(8.0, 8.0),
                "No connected peers yet",
                TextDrawStyle::default().with_size(12.0),
                ColorToken::TextSecondary,
            );
            return;
        }
        let max_off = self.torrent_peer_rows.len().saturating_sub(visible_rows);
        if self.peers_scroll_offset > max_off {
            self.peers_scroll_offset = max_off;
        }
        let has_scroll = self.torrent_peer_rows.len() > visible_rows;
        let sb_w = if has_scroll { 8.0 } else { 0.0 };
        let content_w = (rect.width - sb_w - 12.0).max(80.0);
        draw_list.push_clip(rect.inset(1.0, 1.0));
        for (i, p) in self
            .torrent_peer_rows
            .iter()
            .skip(self.peers_scroll_offset)
            .take(visible_rows)
            .enumerate()
        {
            let ry = rect.y + 2.0 + (i as f32) * row_h;
            let ep = if p.country_badge.is_empty() {
                p.endpoint.clone()
            } else {
                format!("{} {}", p.country_badge, p.endpoint)
            };
            draw_kv_row(
                draw_list,
                rect.x + 6.0,
                ry,
                content_w,
                &ep,
                &format!(
                    "{} | {:.0}% | Dn {} / Up {} {}",
                    p.client_name,
                    p.progress_percent,
                    format_bytes_compact(p.downloaded_bytes as i64),
                    format_bytes_compact(p.uploaded_bytes as i64),
                    p.flags
                ),
            );
        }
        draw_list.pop_clip();
        if has_scroll {
            draw_vertical_scrollbar(
                draw_list,
                RectF::from_ltrb(
                    rect.right() - sb_w,
                    rect.y + 1.0,
                    rect.right() - 1.0,
                    rect.bottom() - 1.0,
                ),
                self.torrent_peer_rows.len(),
                visible_rows,
                self.peers_scroll_offset,
            );
        }
    }

    fn draw_torrent_trackers_list(&mut self, rect: RectF, draw_list: &mut DrawList) {
        draw_list.fill_rect(rect, ColorToken::BackgroundCard);
        draw_list.stroke_rect(rect, 1.0, ColorToken::Border);
        let row_h = 20.0;
        let visible_rows = ((rect.height - 4.0).max(0.0) / row_h).floor().max(1.0) as usize;
        self.last_visible_rows = visible_rows;
        if self.torrent_tracker_rows.is_empty() {
            draw_list.draw_text(
                rect.inset(8.0, 8.0),
                "No trackers announced yet",
                TextDrawStyle::default().with_size(12.0),
                ColorToken::TextSecondary,
            );
            return;
        }
        let max_off = self.torrent_tracker_rows.len().saturating_sub(visible_rows);
        if self.trackers_scroll_offset > max_off {
            self.trackers_scroll_offset = max_off;
        }
        let has_scroll = self.torrent_tracker_rows.len() > visible_rows;
        let sb_w = if has_scroll { 8.0 } else { 0.0 };
        let content_w = (rect.width - sb_w - 12.0).max(80.0);
        draw_list.push_clip(rect.inset(1.0, 1.0));
        for (i, t) in self
            .torrent_tracker_rows
            .iter()
            .skip(self.trackers_scroll_offset)
            .take(visible_rows)
            .enumerate()
        {
            let ry = rect.y + 2.0 + (i as f32) * row_h;
            let st = if t.seeders >= 0 || t.leechers >= 0 {
                format!(
                    "{} (S:{} L:{} P:{})",
                    t.status,
                    t.seeders.max(0),
                    t.leechers.max(0),
                    t.peers_returned
                )
            } else {
                format!("{} (P:{})", t.status, t.peers_returned)
            };
            draw_kv_row(draw_list, rect.x + 6.0, ry, content_w, &st, &t.url);
        }
        draw_list.pop_clip();
        if has_scroll {
            draw_vertical_scrollbar(
                draw_list,
                RectF::from_ltrb(
                    rect.right() - sb_w,
                    rect.y + 1.0,
                    rect.right() - 1.0,
                    rect.bottom() - 1.0,
                ),
                self.torrent_tracker_rows.len(),
                visible_rows,
                self.trackers_scroll_offset,
            );
        }
    }
}

pub(crate) fn kbps_to_log_slider(kbps: i32) -> f64 {
    let clamped = (kbps as f64).clamp(MIN_LIMIT_KBPS, MAX_LIMIT_KBPS);
    ((clamped / MIN_LIMIT_KBPS).ln() / (MAX_LIMIT_KBPS / MIN_LIMIT_KBPS).ln()).clamp(0.0, 1.0)
}

pub(crate) fn log_slider_to_kbps(norm: f64) -> i32 {
    let t = norm.clamp(0.0, 1.0);
    let val = MIN_LIMIT_KBPS * (MAX_LIMIT_KBPS / MIN_LIMIT_KBPS).powf(t);
    (val.round() as i32).clamp(16, 1_000_000)
}

pub(crate) fn draw_vertical_scrollbar(
    draw_list: &mut DrawList,
    track: RectF,
    total_rows: usize,
    visible_rows: usize,
    scroll_offset: usize,
) {
    if total_rows <= visible_rows || track.height < 12.0 || track.width < 3.0 {
        return;
    }
    draw_list.fill_rect(track, ColorToken::BackgroundMain);
    let ratio = (visible_rows as f32 / total_rows as f32).clamp(0.08, 1.0);
    let thumb_h = (track.height * ratio).max(16.0).min(track.height);
    let max_off = total_rows.saturating_sub(visible_rows).max(1) as f32;
    let frac = (scroll_offset as f32 / max_off).clamp(0.0, 1.0);
    let thumb_y = track.y + frac * (track.height - thumb_h);
    draw_list.fill_rounded_rect(
        RectF::new(
            track.x + 1.0,
            thumb_y,
            (track.width - 2.0).max(2.0),
            thumb_h,
        ),
        3.0,
        ColorToken::ScrollbarThumb,
    );
}

fn draw_colored_kv_row(
    draw_list: &mut DrawList,
    x: f32,
    y: f32,
    width: f32,
    key: &str,
    value: &str,
    value_color: ColorToken,
) {
    let key_w = (width * 0.30).clamp(86.0, 180.0);
    draw_list.draw_text(
        RectF::new(x, y, key_w, 19.0),
        key,
        TextDrawStyle::default()
            .with_size(12.0)
            .with_weight(600)
            .with_alignment(TextAlignment::Leading),
        ColorToken::TextSecondary,
    );
    draw_list.draw_text(
        RectF::new(x + key_w + 6.0, y, (width - key_w - 6.0).max(20.0), 19.0),
        value,
        TextDrawStyle::default()
            .with_size(12.0)
            .with_weight(600)
            .with_alignment(TextAlignment::Leading),
        value_color,
    );
}

#[inline]
fn semantic_status_label(status: DownloadStatus) -> &'static str {
    match status {
        DownloadStatus::Downloading => "Downloading",
        DownloadStatus::Connecting => "Connecting...",
        DownloadStatus::Rebuilding => "Merging / Finalizing...",
        DownloadStatus::Paused | DownloadStatus::WaitingRefresh => "Paused",
        DownloadStatus::Completed => "Completed",
        DownloadStatus::Queued => "Queued",
        DownloadStatus::Error => "Error",
    }
}

#[inline]
fn normalize_progress_status_text(status: DownloadStatus, status_text: &str) -> &str {
    let trimmed = status_text.trim();
    if trimmed.is_empty() || (trimmed.ends_with('%') && !trimmed.chars().any(char::is_alphabetic)) {
        semantic_status_label(status)
    } else {
        trimmed
    }
}
