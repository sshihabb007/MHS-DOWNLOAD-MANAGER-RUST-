use mhs_app::{DownloadRowView, EngineCommand};
use mhs_core::error::MhsResult;
use mhs_core::format::{format_eta, format_speed};
use mhs_core::models::{DownloadStatus, SegmentChunk};

use crate::chrome_window::DEFAULT_CAPTION_HEIGHT_DIP;
use crate::font_cache::TextAlignment;
use crate::theme_runtime::{ColorToken, ThemePaletteRuntime};
use crate::widgets::{
    Button, ButtonVariant, Checkbox, DrawList, ModalDialogFrame, PieceState, PointF, RectF,
    SegmentMapBar, Slider, SpeedSparkline, SpeedUnit, TabItem, TabStrip, TextDrawStyle, TextInput,
};

use super::{
    DialogHit, draw_kv_row, format_bytes_compact, render_action_button, render_checkbox,
    render_modal_frame_with_hits, render_slider, render_tab_strip, render_text_input,
};

pub const PROGRESS_WINDOW_WIDTH_DIP: f32 = 596.0;
pub const PROGRESS_WINDOW_HEIGHT_EXPANDED_DIP: f32 = 474.0;
pub const PROGRESS_WINDOW_HEIGHT_COLLAPSED_DIP: f32 = 318.0;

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
    pub tabs: TabStrip,
    pub active_tab: ProgressTab,
    pub segment_bar: SegmentMapBar,
    pub sparkline: SpeedSparkline,
    pub details_expanded: bool,
    pub use_item_speed_limit: Checkbox,
    pub item_speed_limit_kbps: i32,
    pub speed_slider: Slider,
    pub show_complete_dialog: Checkbox,
    pub open_when_complete: Checkbox,
    pub exit_app_on_complete: Checkbox,
    pub auto_extract: Checkbox,
    pub stop_live_recording: bool,
    pub deferred_rename_input: TextInput,
    pub item_checksum_input: TextInput,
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
    pub torrent_active_peers: i32,
    pub torrent_uploaded_bytes: i64,
    pub torrent_listen_port: i32,
    pub torrent_files: Vec<(String, i64, bool)>,
    pub torrent_peers: Vec<(String, String, f64)>,
    pub torrent_trackers: Vec<(String, String)>,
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

        let limit_kb = row.item_speed_limit_kb.max(16);
        let mut deferred_rename_input =
            TextInput::new("prog_deferred_rename").with_placeholder("Optional rename when done");
        deferred_rename_input.set_text(&row.file_name);
        let mut item_checksum_input =
            TextInput::new("prog_checksum").with_placeholder("Expected checksum (sha256:...)");
        item_checksum_input.set_text(&row.expected_checksum);

        let mut sparkline = SpeedSparkline::new(default_speed_unit);
        sparkline.push_sample(row.speed_bps);

        Self {
            standalone: false,
            download_id: row.id.clone(),
            url: row.url.clone(),
            file_name: row.file_name.clone(),
            is_torrent: row.is_torrent,
            is_ytdlp: row.is_ytdlp,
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
            speed_slider: Slider::new("prog_speed_slider", 16.0, 102_400.0, 16.0, limit_kb as f64),
            show_complete_dialog: Checkbox::new(
                "prog_show_done",
                "Show completion popup when done",
                true,
            ),
            open_when_complete: Checkbox::new(
                "prog_open_done",
                "Open file automatically on completion",
                false,
            ),
            exit_app_on_complete: Checkbox::new(
                "prog_exit_done",
                "Exit MHS Download Manager when complete",
                false,
            ),
            auto_extract: Checkbox::new(
                "prog_auto_extract",
                "Safe archive extract on completion",
                false,
            ),
            stop_live_recording: false,
            deferred_rename_input,
            item_checksum_input,
            torrent_pieces: Vec::new(),
            segments: row.segments.clone(),
            total_bytes: row.total_bytes,
            downloaded_bytes: row.downloaded_bytes,
            percent: row.percent,
            status: row.status,
            status_text: row.status_text.clone(),
            speed_bps: row.speed_bps,
            eta_seconds: row.eta_seconds,
            resume_supported: row.resume_supported,
            torrent_active_peers: row.torrent_active_peers,
            torrent_uploaded_bytes: row.torrent_uploaded_bytes,
            torrent_listen_port: row.torrent_listen_port,
            torrent_files: Vec::new(),
            torrent_peers: Vec::new(),
            torrent_trackers: Vec::new(),
        }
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
        format!("{:.1}% \u{2014} {}", self.percent, self.file_name)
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

    /// Standalone `"Cancel"` pauses an active transfer before closing the popup without deleting files.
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

    pub fn update_from_row(&mut self, row: &DownloadRowView, pieces: Option<&[PieceState]>) {
        self.url = row.url.clone();
        self.file_name = row.file_name.clone();
        self.is_ytdlp = row.is_ytdlp;
        self.segments = row.segments.clone();
        self.total_bytes = row.total_bytes;
        self.downloaded_bytes = row.downloaded_bytes;
        self.percent = row.percent;
        self.status = row.status;
        self.status_text = row.status_text.clone();
        self.speed_bps = row.speed_bps;
        self.eta_seconds = row.eta_seconds;
        self.resume_supported = row.resume_supported;
        self.torrent_active_peers = row.torrent_active_peers;
        self.torrent_uploaded_bytes = row.torrent_uploaded_bytes;
        self.torrent_listen_port = row.torrent_listen_port;
        self.sparkline.push_sample(row.speed_bps);
        if let Some(p) = pieces {
            self.torrent_pieces = p.to_vec();
        }
    }

    pub fn toggle_speed_unit(&mut self) -> SpeedUnit {
        self.sparkline.toggle_unit()
    }

    pub fn set_item_speed_limit_kbps(&mut self, kbps: i32) -> Result<i32, String> {
        if !(16..=1_000_000).contains(&kbps) {
            return Err("Speed limit must be between 16 KB/s and 1,000,000 KB/s".to_string());
        }
        self.item_speed_limit_kbps = kbps;
        self.speed_slider.set_value(kbps as f64);
        Ok(kbps)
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
        if self.is_ytdlp {
            footer_buttons.push(
                Button::new("prog_stop_live", "Stop & Save MP4", ButtonVariant::Success)
                    .with_width(138.0),
            );
        }
        footer_buttons.push(pause_or_resume);
        footer_buttons.push(Button::new(
            "prog_cancel",
            "Cancel Transfer",
            ButtonVariant::Danger,
        ));
        footer_buttons.push(Button::new("prog_close", "Hide", ButtonVariant::Secondary));
        let frame = ModalDialogFrame::new(title, footer_buttons);
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;

        let tab_rect = RectF::new(content.x + 8.0, content.y + 4.0, content.width - 16.0, 32.0);
        render_tab_strip(&mut self.tabs, tab_rect, palette, draw_list, &mut hits)?;

        let body = RectF::from_ltrb(
            content.x + 14.0,
            tab_rect.bottom() + 10.0,
            content.right() - 14.0,
            content.bottom() - 10.0,
        );

        match self.active_tab {
            ProgressTab::Transfer => {
                draw_list.draw_text(
                    RectF::new(body.x, body.y, body.width, 20.0),
                    &self.url,
                    TextDrawStyle::default()
                        .with_size(12.0)
                        .with_weight(600)
                        .with_alignment(TextAlignment::Leading),
                    ColorToken::AccentCyan,
                );
                let mut y = body.y + 24.0;
                draw_kv_row(
                    draw_list,
                    body.x,
                    y,
                    body.width,
                    "Status:",
                    &self.status_text,
                );
                y += 20.0;
                draw_kv_row(
                    draw_list,
                    body.x,
                    y,
                    body.width,
                    "Transferred:",
                    &format!(
                        "{} / {} ({:.1}%)",
                        format_bytes_compact(self.downloaded_bytes),
                        format_bytes_compact(self.total_bytes),
                        self.percent
                    ),
                );
                y += 20.0;
                let speed_txt =
                    format_speed(self.speed_bps, self.sparkline.unit().as_mhs_unit_str());
                let eta_txt = format_eta(self.eta_seconds);
                draw_kv_row(
                    draw_list,
                    body.x,
                    y,
                    (body.width - 84.0).max(100.0),
                    "Rate / ETA:",
                    &format!(
                        "{}  |  ETA: {}",
                        if speed_txt.is_empty() {
                            "0 B/s"
                        } else {
                            &speed_txt
                        },
                        if eta_txt.is_empty() { "--" } else { &eta_txt }
                    ),
                );
                render_action_button(
                    "prog_unit_toggle",
                    self.sparkline.unit().as_mhs_unit_str(),
                    ButtonVariant::Secondary,
                    RectF::new((body.right() - 74.0).max(body.x), y - 1.0, 74.0, 22.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                y += 20.0;
                draw_kv_row(
                    draw_list,
                    body.x,
                    y,
                    body.width,
                    "Resume / Mode:",
                    if self.resume_supported { "Yes" } else { "No" },
                );
                y += 26.0;

                let bar_rect = RectF::new(body.x, y, body.width, 26.0);
                if self.is_torrent && !self.torrent_pieces.is_empty() {
                    self.segment_bar.build_torrent_draw_list(
                        bar_rect,
                        &self.torrent_pieces,
                        palette,
                        draw_list,
                    );
                } else {
                    self.segment_bar.build_http_draw_list(
                        bar_rect,
                        self.total_bytes,
                        &self.segments,
                        palette,
                        draw_list,
                    );
                }
                y += 34.0;

                if self.details_expanded && body.bottom() - y > 48.0 {
                    let spark_rect =
                        RectF::new(body.x, y, body.width, (body.bottom() - y).min(150.0));
                    self.sparkline
                        .build_draw_list(spark_rect, palette, draw_list);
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
                    &mut hits,
                );
                y += 32.0;
                draw_kv_row(
                    draw_list,
                    body.x,
                    y,
                    body.width,
                    "Per-Item Cap:",
                    &format!("{} KB/s", self.item_speed_limit_kbps),
                );
                y += 28.0;
                render_slider(
                    &self.speed_slider,
                    "prog_speed_slider",
                    RectF::new(body.x, y, body.width, 24.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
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
                        &mut hits,
                    );
                    y += 28.0;
                }
                y += 4.0;
                render_text_input(
                    &self.deferred_rename_input,
                    "prog_deferred_rename",
                    RectF::new(body.x, y, body.width, 26.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                y += 34.0;
                render_text_input(
                    &self.item_checksum_input,
                    "prog_checksum",
                    RectF::new(body.x, y, body.width, 26.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
            }
            ProgressTab::Files => {
                let mut y = body.y + 4.0;
                if self.torrent_files.is_empty() {
                    draw_list.draw_text(
                        RectF::new(body.x, y, body.width, 24.0),
                        "Magnet metadata pending or single-file payload",
                        TextDrawStyle::default().with_size(12.0),
                        ColorToken::TextSecondary,
                    );
                } else {
                    for (path, len, selected) in self.torrent_files.iter().take(12) {
                        let mark = if *selected { "[x]" } else { "[ ]" };
                        draw_kv_row(
                            draw_list,
                            body.x,
                            y,
                            body.width,
                            mark,
                            &format!("{path} ({})", format_bytes_compact(*len)),
                        );
                        y += 20.0;
                    }
                }
            }
            ProgressTab::Peers => {
                let mut y = body.y + 4.0;
                draw_kv_row(
                    draw_list,
                    body.x,
                    y,
                    body.width,
                    "Active Peers / Port:",
                    &format!(
                        "{} peers | Port {}",
                        self.torrent_active_peers, self.torrent_listen_port
                    ),
                );
                y += 24.0;
                draw_kv_row(
                    draw_list,
                    body.x,
                    y,
                    body.width,
                    "Uploaded:",
                    &format_bytes_compact(self.torrent_uploaded_bytes),
                );
                y += 24.0;
                for (ip, client, rate) in self.torrent_peers.iter().take(10) {
                    draw_kv_row(
                        draw_list,
                        body.x,
                        y,
                        body.width,
                        ip,
                        &format!("{client} ({rate:.1} KB/s)"),
                    );
                    y += 18.0;
                }
            }
            ProgressTab::Trackers => {
                let mut y = body.y + 4.0;
                let bar_rect = RectF::new(body.x, y, body.width, 26.0);
                self.segment_bar.build_torrent_draw_list(
                    bar_rect,
                    &self.torrent_pieces,
                    palette,
                    draw_list,
                );
                y += 34.0;
                for (url, status) in self.torrent_trackers.iter().take(10) {
                    draw_kv_row(draw_list, body.x, y, body.width, status, url);
                    y += 20.0;
                }
            }
        }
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
            page_rect.y + 10.0,
            page_rect.right() - 12.0,
            page_rect.bottom() - 10.0,
        );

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
                y += 22.0;

                draw_kv_row(
                    draw_list,
                    body.x,
                    y,
                    body.width,
                    "Status:",
                    &self.status_text,
                );
                y += 20.0;
                draw_kv_row(
                    draw_list,
                    body.x,
                    y,
                    body.width,
                    "File size:",
                    &format_bytes_compact(self.total_bytes),
                );
                y += 20.0;
                draw_kv_row(
                    draw_list,
                    body.x,
                    y,
                    body.width,
                    "Downloaded:",
                    &format!(
                        "{} ({:.2}%)",
                        format_bytes_compact(self.downloaded_bytes),
                        self.percent
                    ),
                );
                y += 20.0;

                let speed_txt =
                    format_speed(self.speed_bps, self.sparkline.unit().as_mhs_unit_str());
                let speed_key_w = (body.width * 0.34).clamp(90.0, 210.0);
                draw_list.draw_text(
                    RectF::new(body.x, y, speed_key_w, 20.0),
                    "Transfer rate:",
                    TextDrawStyle::default()
                        .with_size(12.0)
                        .with_weight(600)
                        .with_alignment(TextAlignment::Leading),
                    ColorToken::TextSecondary,
                );
                draw_list.draw_text(
                    RectF::new(
                        body.x + speed_key_w + 8.0,
                        y,
                        (body.width - speed_key_w - 92.0).max(20.0),
                        20.0,
                    ),
                    if speed_txt.is_empty() {
                        "0 B/sec"
                    } else {
                        &speed_txt
                    },
                    TextDrawStyle::default()
                        .with_size(12.0)
                        .with_alignment(TextAlignment::Leading),
                    ColorToken::TextPrimary,
                );
                render_action_button(
                    "prog_unit_toggle",
                    self.sparkline.unit().as_mhs_unit_str(),
                    ButtonVariant::Secondary,
                    RectF::new((body.right() - 74.0).max(body.x), y - 1.0, 74.0, 22.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                y += 20.0;

                let eta_txt = format_eta(self.eta_seconds);
                draw_kv_row(
                    draw_list,
                    body.x,
                    y,
                    body.width,
                    "Time left:",
                    if eta_txt.is_empty() { "--" } else { &eta_txt },
                );
                y += 20.0;

                draw_kv_row(
                    draw_list,
                    body.x,
                    y,
                    body.width,
                    "Resume capability:",
                    if self.resume_supported { "Yes" } else { "No" },
                );
                y += 24.0;

                let bar_rect = RectF::new(body.x, y, body.width, 22.0);
                if self.is_torrent && !self.torrent_pieces.is_empty() {
                    self.segment_bar.build_torrent_draw_list(
                        bar_rect,
                        &self.torrent_pieces,
                        palette,
                        draw_list,
                    );
                } else {
                    self.segment_bar.build_http_draw_list(
                        bar_rect,
                        self.total_bytes,
                        &self.segments,
                        palette,
                        draw_list,
                    );
                }
                y += 30.0;

                // Controls strip: "<< Hide details" / "Show details >>" on left; Stop/Pause/Resume + Cancel on right
                let toggle_lbl = if self.details_expanded {
                    "<< Hide details"
                } else {
                    "Show details >>"
                };
                render_action_button(
                    "prog_toggle_details",
                    toggle_lbl,
                    ButtonVariant::Secondary,
                    RectF::new(body.x, y, 130.0, 28.0),
                    palette,
                    draw_list,
                    &mut hits,
                );

                let cancel_rect = RectF::new(body.right() - 92.0, y, 92.0, 28.0);
                Button::new("prog_cancel", "Cancel", ButtonVariant::Danger).build_draw_list(
                    cancel_rect,
                    palette,
                    draw_list,
                );
                super::record_hit(
                    &mut hits,
                    cancel_rect,
                    super::DialogHitTarget::FooterButton("prog_cancel".to_string()),
                );

                let (pause_id, pause_lbl, pause_variant) = if self.is_active() {
                    ("prog_pause", "Pause", ButtonVariant::Secondary)
                } else {
                    ("prog_resume", "Resume", ButtonVariant::Primary)
                };
                let pause_rect = RectF::new(cancel_rect.x - 8.0 - 92.0, y, 92.0, 28.0);
                Button::new(pause_id, pause_lbl, pause_variant)
                    .build_draw_list(pause_rect, palette, draw_list);
                super::record_hit(
                    &mut hits,
                    pause_rect,
                    super::DialogHitTarget::FooterButton(pause_id.to_string()),
                );

                if self.is_ytdlp && self.is_active() {
                    let live_rect = RectF::new(pause_rect.x - 8.0 - 134.0, y, 134.0, 28.0);
                    Button::new("prog_stop_live", "Stop & Save MP4", ButtonVariant::Success)
                        .build_draw_list(live_rect, palette, draw_list);
                    super::record_hit(
                        &mut hits,
                        live_rect,
                        super::DialogHitTarget::FooterButton("prog_stop_live".to_string()),
                    );
                }
                y += 36.0;

                if self.details_expanded && body.bottom() - y > 40.0 {
                    let avail_h = body.bottom() - y;
                    let spark_h = (avail_h * 0.42).clamp(40.0, 58.0);
                    let spark_rect = RectF::new(body.x, y, body.width, spark_h);
                    self.sparkline
                        .build_draw_list(spark_rect, palette, draw_list);
                    let table_y = spark_rect.bottom() + 6.0;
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
                    &mut hits,
                );
                y += 32.0;
                draw_kv_row(
                    draw_list,
                    body.x,
                    y,
                    body.width,
                    "Per-Item Cap:",
                    &format!("{} KB/s", self.item_speed_limit_kbps),
                );
                y += 28.0;
                render_slider(
                    &self.speed_slider,
                    "prog_speed_slider",
                    RectF::new(body.x, y, body.width, 24.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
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
                        &mut hits,
                    );
                    y += 28.0;
                }
                y += 4.0;
                render_text_input(
                    &self.deferred_rename_input,
                    "prog_deferred_rename",
                    RectF::new(body.x, y, body.width, 26.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                y += 34.0;
                render_text_input(
                    &self.item_checksum_input,
                    "prog_checksum",
                    RectF::new(body.x, y, body.width, 26.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
            }
            ProgressTab::Files => {
                let mut y = body.y + 4.0;
                if self.torrent_files.is_empty() {
                    draw_list.draw_text(
                        RectF::new(body.x, y, body.width, 24.0),
                        "Magnet metadata pending or single-file payload",
                        TextDrawStyle::default().with_size(12.0),
                        ColorToken::TextSecondary,
                    );
                } else {
                    for (path, len, selected) in self.torrent_files.iter().take(12) {
                        let mark = if *selected { "[x]" } else { "[ ]" };
                        draw_kv_row(
                            draw_list,
                            body.x,
                            y,
                            body.width,
                            mark,
                            &format!("{path} ({})", format_bytes_compact(*len)),
                        );
                        y += 20.0;
                    }
                }
            }
            ProgressTab::Peers => {
                let mut y = body.y + 4.0;
                draw_kv_row(
                    draw_list,
                    body.x,
                    y,
                    body.width,
                    "Active Peers / Port:",
                    &format!(
                        "{} peers | Port {}",
                        self.torrent_active_peers, self.torrent_listen_port
                    ),
                );
                y += 24.0;
                draw_kv_row(
                    draw_list,
                    body.x,
                    y,
                    body.width,
                    "Uploaded:",
                    &format_bytes_compact(self.torrent_uploaded_bytes),
                );
                y += 24.0;
                for (ip, client, rate) in self.torrent_peers.iter().take(10) {
                    draw_kv_row(
                        draw_list,
                        body.x,
                        y,
                        body.width,
                        ip,
                        &format!("{client} ({rate:.1} KB/s)"),
                    );
                    y += 18.0;
                }
            }
            ProgressTab::Trackers => {
                let mut y = body.y + 4.0;
                let bar_rect = RectF::new(body.x, y, body.width, 26.0);
                self.segment_bar.build_torrent_draw_list(
                    bar_rect,
                    &self.torrent_pieces,
                    palette,
                    draw_list,
                );
                y += 34.0;
                for (url, status) in self.torrent_trackers.iter().take(10) {
                    draw_kv_row(draw_list, body.x, y, body.width, status, url);
                    y += 20.0;
                }
            }
        }
        Ok(())
    }

    fn draw_connections_table(&self, rect: RectF, draw_list: &mut DrawList) {
        draw_list.fill_rect(rect, ColorToken::BackgroundMain);
        draw_list.stroke_rect(rect, 1.0, ColorToken::Border);

        let hdr_rect = RectF::new(rect.x, rect.y, rect.width, 20.0);
        draw_list.fill_rect(hdr_rect, ColorToken::GridHeaderBackground);
        draw_list.draw_line(
            PointF::new(rect.x, hdr_rect.bottom()),
            PointF::new(rect.right(), hdr_rect.bottom()),
            1.0,
            ColorToken::GridHeaderBorder,
        );

        let col_n_w = 34.0;
        let col_range_w = (rect.width * 0.34).clamp(110.0, 200.0);
        let col_dl_w = (rect.width * 0.24).clamp(80.0, 140.0);
        let col_info_w = (rect.width - col_n_w - col_range_w - col_dl_w).max(60.0);

        let hdr_style = TextDrawStyle::default()
            .with_size(11.0)
            .with_weight(600)
            .with_alignment(TextAlignment::Leading);
        let mut cx = rect.x + 6.0;
        for (w, label) in [
            (col_n_w, "N."),
            (col_range_w, "Byte Range"),
            (col_dl_w, "Downloaded"),
            (col_info_w - 8.0, "Info"),
        ] {
            draw_list.draw_text(
                RectF::new(cx, hdr_rect.y, w, hdr_rect.height),
                label,
                hdr_style,
                ColorToken::GridHeaderText,
            );
            cx += w;
        }

        let row_h = 18.0;
        let max_rows = ((rect.height - hdr_rect.height - 2.0).max(0.0) / row_h).floor() as usize;
        let row_style = TextDrawStyle::default()
            .with_size(11.0)
            .with_alignment(TextAlignment::Leading);

        if self.segments.is_empty() {
            draw_list.draw_text(
                RectF::new(
                    rect.x + 8.0,
                    hdr_rect.bottom() + 4.0,
                    rect.width - 16.0,
                    row_h,
                ),
                &self.status_text,
                row_style,
                ColorToken::TextSecondary,
            );
            return;
        }

        for (i, seg) in self.segments.iter().take(max_rows.max(1)).enumerate() {
            let ry = hdr_rect.bottom() + (i as f32) * row_h;
            if ry + row_h > rect.bottom() {
                break;
            }
            if i % 2 == 1 {
                draw_list.fill_rect(
                    RectF::new(rect.x + 1.0, ry, rect.width - 2.0, row_h),
                    ColorToken::GridAlternate,
                );
            }
            let num_txt = format!("{}", seg.segment_index + 1);
            let range_txt = if seg.end_byte >= seg.start_byte {
                format!("{}-{}", seg.start_byte, seg.end_byte)
            } else {
                format!("{}-...", seg.start_byte)
            };
            let dl_txt = format_bytes_compact(seg.downloaded_bytes);
            let info_txt = if seg.segment_state.is_empty() {
                &self.status_text
            } else {
                &seg.segment_state
            };

            let mut rx = rect.x + 6.0;
            for (w, val, tok) in [
                (col_n_w, num_txt.as_str(), ColorToken::TextSecondary),
                (col_range_w, range_txt.as_str(), ColorToken::TextPrimary),
                (col_dl_w, dl_txt.as_str(), ColorToken::TextPrimary),
                (col_info_w - 8.0, info_txt, ColorToken::AccentCyan),
            ] {
                draw_list.draw_text(RectF::new(rx, ry, w, row_h), val, row_style, tok);
                rx += w;
            }
        }
    }
}
