use std::fs::File;
use std::path::Path;

use chrono::{Duration as ChronoDuration, Utc};
use mhs_app::{
    AddDownloadRequest, DownloadRowView, EngineCommand, normalize_safe_capture_save_directory,
};
use mhs_core::checksum::{
    ChecksumAlgo, compute_reader_checksum, parse_expected_checksum, verify_hex_constant_time,
};
use mhs_core::error::MhsResult;
use mhs_core::models::AppConfig;

use crate::chrome_window::DEFAULT_CAPTION_HEIGHT_DIP;
use crate::font_cache::TextAlignment;
use crate::theme_runtime::{ColorToken, ThemePaletteRuntime};
use crate::widgets::{
    Button, ButtonVariant, Checkbox, ClipboardBackend, DrawList, ModalDialogFrame, PointF, RectF,
    Slider, TextDrawStyle, TextInput,
};

pub const COMPLETION_SINGLE_WIDTH_DIP: f32 = 590.0;
pub const COMPLETION_SINGLE_HEIGHT_DIP: f32 = 285.0;
pub const COMPLETION_BATCH_WIDTH_DIP: f32 = 490.0;
pub const COMPLETION_BATCH_HEIGHT_DIP: f32 = 260.0;

use super::{
    DialogHit, draw_field_label, draw_kv_row, draw_validation_banner, format_bytes_compact,
    render_action_button, render_checkbox, render_modal_frame_with_hits, render_slider,
    render_text_input, validate_download_url, validate_http_only_url,
};

#[derive(Debug, Clone)]
pub struct PropertiesDialog {
    pub download_id: String,
    pub file_name: String,
    pub save_path: String,
    pub url_input: TextInput,
    pub referer_input: TextInput,
    pub expected_checksum_input: TextInput,
    pub description_input: TextInput,
    pub auth_user_input: TextInput,
    pub auth_pass_input: TextInput,
    pub archive_pass_input: TextInput,
    pub max_connections: i32,
    pub auto_extract: Checkbox,
    pub bypass_debrid: Checkbox,
    pub is_private: Checkbox,
    pub computed_sha256: String,
    pub checksum_status: String,
    pub total_bytes: i64,
    pub downloaded_bytes: i64,
    pub resume_supported: bool,
    pub server_badge: String,
    pub validation_error: Option<String>,
}

impl PropertiesDialog {
    pub fn new(row: &DownloadRowView, cfg: &AppConfig) -> Self {
        let mut url_input = TextInput::new("props_url");
        url_input.set_text(&row.url);
        let mut expected_checksum_input = TextInput::new("props_expected");
        expected_checksum_input.set_text(&row.expected_checksum);
        let full_path = Path::new(&row.save_directory).join(&row.file_name);
        let server_badge = if row.server_country_code.is_empty() {
            row.server_ip.clone()
        } else {
            format!("[{}] {}", row.server_country_code, row.server_ip)
        };
        Self {
            download_id: row.id.clone(),
            file_name: row.file_name.clone(),
            save_path: full_path.to_string_lossy().into_owned(),
            url_input,
            referer_input: TextInput::new("props_referer"),
            expected_checksum_input,
            description_input: TextInput::new("props_desc"),
            auth_user_input: TextInput::new("props_user"),
            auth_pass_input: TextInput::new("props_pass").with_password_mode(true),
            archive_pass_input: TextInput::new("props_arch_pass").with_password_mode(true),
            max_connections: row
                .max_connections
                .clamp(1, cfg.max_allowed_connections_cap()),
            auto_extract: Checkbox::new("props_auto_extract", "Auto-extract archive", false),
            bypass_debrid: Checkbox::new("props_bypass_debrid", "Bypass Debrid", false),
            is_private: Checkbox::new("props_private", "Private / Incognito", row.is_private),
            computed_sha256: row.sha256_hex.clone(),
            checksum_status: row.checksum_status.clone(),
            total_bytes: row.total_bytes,
            downloaded_bytes: row.downloaded_bytes,
            resume_supported: row.resume_supported,
            server_badge,
            validation_error: None,
        }
    }

    pub fn validate(&mut self, cfg: &AppConfig) -> Result<(), String> {
        if let Err(err) = validate_download_url(self.url_input.text()) {
            self.validation_error = Some(err.clone());
            return Err(err);
        }
        let ref_txt = self.referer_input.text().trim();
        if !ref_txt.is_empty()
            && let Err(err) = validate_http_only_url(ref_txt)
        {
            self.validation_error = Some(err.clone());
            return Err(err);
        }
        let cap = cfg.max_allowed_connections_cap();
        if self.max_connections < 1 || self.max_connections > cap {
            let err = format!("Max connections must be 1..={cap}");
            self.validation_error = Some(err.clone());
            return Err(err);
        }
        self.validation_error = None;
        Ok(())
    }

    pub fn verify_checksum_sync(&mut self) -> Result<String, String> {
        let file = File::open(&self.save_path)
            .map_err(|e| format!("Cannot open {}: {e}", self.save_path))?;
        let spec = self.expected_checksum_input.text().trim();
        if spec.is_empty() {
            let hex =
                compute_reader_checksum(file, ChecksumAlgo::Sha256).map_err(|e| e.to_string())?;
            self.computed_sha256 = hex.clone();
            self.checksum_status = "SHA-256 Computed".to_string();
            return Ok(hex);
        }
        let parsed = parse_expected_checksum(spec).map_err(|e| e.to_string())?;
        let actual = compute_reader_checksum(file, parsed.algo).map_err(|e| e.to_string())?;
        let ok = verify_hex_constant_time(&parsed.hex, &actual);
        if parsed.algo == ChecksumAlgo::Sha256 {
            self.computed_sha256 = actual.clone();
        }
        self.checksum_status = if ok {
            format!("Verified ({})", parsed.algo.display_name())
        } else {
            format!("Mismatch ({})", parsed.algo.display_name())
        };
        if ok {
            Ok(actual)
        } else {
            Err(format!(
                "Checksum mismatch: expected {}, got {actual}",
                parsed.hex
            ))
        }
    }

    pub fn copy_hash_to_clipboard(&self, clipboard: &mut dyn ClipboardBackend) -> bool {
        let target = if !self.computed_sha256.trim().is_empty() {
            self.computed_sha256.trim()
        } else {
            self.expected_checksum_input.text().trim()
        };
        if target.is_empty() {
            return false;
        }
        clipboard.set_text(target)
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
            format!("File Properties — {}", self.file_name),
            vec![
                Button::new("props_verify", "Verify Hash", ButtonVariant::Secondary),
                Button::new("props_copy_hash", "Copy Hash", ButtonVariant::Secondary),
                Button::new("props_save", "Save", ButtonVariant::Success),
                Button::new("props_close", "Close", ButtonVariant::Secondary),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let mut y = content.y + 12.0;
        let x_lbl = content.x + 14.0;
        let x_val = content.x + 134.0;
        let w_val = (content.width - 148.0).max(160.0);

        draw_field_label(
            draw_list,
            RectF::new(x_lbl, y, 114.0, 24.0),
            "Address (URL):",
        );
        render_text_input(
            &self.url_input,
            "props_url",
            RectF::new(x_val, y, w_val, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 30.0;

        draw_kv_row(
            draw_list,
            x_lbl,
            y,
            content.width - 28.0,
            "Saved As:",
            &self.save_path,
        );
        y += 22.0;
        draw_kv_row(
            draw_list,
            x_lbl,
            y,
            content.width - 28.0,
            "Size / Server:",
            &format!(
                "{} | Downloaded: {} | Resume: {} | {}",
                format_bytes_compact(self.total_bytes),
                format_bytes_compact(self.downloaded_bytes),
                if self.resume_supported { "Yes" } else { "No" },
                self.server_badge
            ),
        );
        y += 22.0;
        draw_kv_row(
            draw_list,
            x_lbl,
            y,
            content.width - 28.0,
            "SHA-256:",
            if self.computed_sha256.is_empty() {
                "(computed on completion)"
            } else {
                &self.computed_sha256
            },
        );
        y += 26.0;
        draw_field_label(
            draw_list,
            RectF::new(x_lbl, y, 114.0, 24.0),
            "Expected Hash:",
        );
        render_text_input(
            &self.expected_checksum_input,
            "props_expected",
            RectF::new(x_val, y, w_val, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 30.0;

        render_checkbox(
            &self.auto_extract,
            "props_auto_extract",
            RectF::new(x_lbl, y, 220.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_checkbox(
            &self.is_private,
            "props_private",
            RectF::new(x_lbl + 230.0, y, 220.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );

        if let Some(ref err) = self.validation_error {
            draw_validation_banner(
                draw_list,
                RectF::new(x_lbl, content.bottom() - 28.0, content.width - 28.0, 22.0),
                err,
                true,
            );
        } else if !self.checksum_status.is_empty() {
            draw_validation_banner(
                draw_list,
                RectF::new(x_lbl, content.bottom() - 28.0, content.width - 28.0, 22.0),
                &self.checksum_status,
                false,
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct AboutDialog {
    pub version: String,
    pub author: String,
    pub license: String,
    pub theme_name: String,
    pub adapter_mode: String,
    pub bridge_port: i32,
    pub total_items: usize,
}

impl AboutDialog {
    pub fn new(cfg: &AppConfig, is_warp: bool, total_items: usize) -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").to_string(),
            author: "Mehedi Hasan Shihab".to_string(),
            license: "MIT Open-Source License".to_string(),
            theme_name: cfg.theme_name.clone(),
            adapter_mode: if is_warp {
                "Direct2D 1.1 WARP Software Fallback".to_string()
            } else {
                "Direct2D 1.1 + DirectWrite Hardware GPU".to_string()
            },
            bridge_port: cfg.local_bridge_port,
            total_items,
        }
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
            "About — MHS Download Manager",
            vec![Button::new(
                "about_close",
                "Close",
                ButtonVariant::Secondary,
            )],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 18.0;
        let w = content.width - 36.0;
        let mut y = content.y + 16.0;

        draw_list.draw_text(
            RectF::new(x, y, w, 26.0),
            &format!("MHS Download Manager v{}", self.version),
            TextDrawStyle::default()
                .with_size(16.0)
                .with_weight(700)
                .with_alignment(TextAlignment::Leading),
            ColorToken::AccentPrimary,
        );
        y += 34.0;
        draw_kv_row(draw_list, x, y, w, "Developer:", &self.author);
        y += 24.0;
        draw_kv_row(draw_list, x, y, w, "License:", &self.license);
        y += 24.0;
        draw_kv_row(draw_list, x, y, w, "Render Backend:", &self.adapter_mode);
        y += 24.0;
        draw_kv_row(draw_list, x, y, w, "Active Theme:", &self.theme_name);
        y += 24.0;
        draw_kv_row(
            draw_list,
            x,
            y,
            w,
            "Bridge / Queue:",
            &format!(
                "127.0.0.1:{} | {} items",
                self.bridge_port, self.total_items
            ),
        );
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct QuickAddDialog {
    pub url_input: TextInput,
    pub start_immediately: Checkbox,
    pub validation_error: Option<String>,
}

impl Default for QuickAddDialog {
    fn default() -> Self {
        Self::new()
    }
}

impl QuickAddDialog {
    pub fn new() -> Self {
        let mut url_input = TextInput::new("quick_url").with_placeholder("Paste download URL...");
        url_input.set_focused(true);
        Self {
            url_input,
            start_immediately: Checkbox::new("quick_start_now", "Start download immediately", true),
            validation_error: None,
        }
    }

    pub fn to_engine_command(
        &mut self,
        cfg: &AppConfig,
        base_dir: &Path,
    ) -> Result<EngineCommand, String> {
        let url = match validate_download_url(self.url_input.text()) {
            Ok(u) => u,
            Err(e) => {
                self.validation_error = Some(e.clone());
                return Err(e);
            }
        };
        self.validation_error = None;
        let fallback_dir = cfg
            .categories
            .first()
            .map(|c| c.default_folder.as_str())
            .filter(|s| !s.trim().is_empty())
            .and_then(|d| normalize_safe_capture_save_directory(d, base_dir));
        Ok(EngineCommand::add_download(AddDownloadRequest {
            url,
            save_directory: fallback_dir,
            start_immediately: self.start_immediately.checked,
            ..Default::default()
        }))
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
            "Quick Add Download",
            vec![
                Button::new("quick_ok", "Add", ButtonVariant::Success),
                Button::new("quick_cancel", "Cancel", ButtonVariant::Secondary),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        render_text_input(
            &self.url_input,
            "quick_url",
            RectF::new(
                content.x + 14.0,
                content.y + 18.0,
                content.width - 28.0,
                28.0,
            ),
            palette,
            draw_list,
            &mut hits,
        );
        render_checkbox(
            &self.start_immediately,
            "quick_start_now",
            RectF::new(
                content.x + 14.0,
                content.y + 58.0,
                content.width - 28.0,
                22.0,
            ),
            palette,
            draw_list,
            &mut hits,
        );
        if let Some(ref err) = self.validation_error {
            draw_validation_banner(
                draw_list,
                RectF::new(
                    content.x + 14.0,
                    content.bottom() - 26.0,
                    content.width - 28.0,
                    22.0,
                ),
                err,
                true,
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct SpeedLimiterDialog {
    pub enabled: Checkbox,
    pub limit_input: TextInput,
    pub slider: Slider,
    pub validation_error: Option<String>,
}

impl SpeedLimiterDialog {
    pub fn new(enabled: bool, limit_kbps: i32) -> Self {
        let safe_kbps = limit_kbps.max(16);
        let mut limit_input = TextInput::new("spd_limit_kbps");
        limit_input.set_text(safe_kbps.to_string());
        Self {
            enabled: Checkbox::new(
                "spd_limit_enable",
                "Enable Global Bandwidth Speed Limiter",
                enabled,
            ),
            limit_input,
            slider: Slider::new(
                "spd_limit_slider",
                16.0,
                2_000_000.0,
                16.0,
                safe_kbps as f64,
            ),
            validation_error: None,
        }
    }

    pub fn to_engine_command(&mut self) -> Result<EngineCommand, String> {
        let parsed = self
            .limit_input
            .text()
            .trim()
            .parse::<i32>()
            .map_err(|_| "Speed limit must be an integer (KB/s)".to_string())?;
        if !(16..=2_000_000).contains(&parsed) {
            let err = "Speed limit must be in 16..=2,000,000 KB/s".to_string();
            self.validation_error = Some(err.clone());
            return Err(err);
        }
        self.validation_error = None;
        Ok(EngineCommand::SetGlobalSpeedLimit {
            enabled: self.enabled.checked,
            limit_kbps: parsed,
        })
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
            "Global Speed Limiter",
            vec![
                Button::new("lim_apply", "Apply", ButtonVariant::Success),
                Button::new("lim_cancel", "Cancel", ButtonVariant::Secondary),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        render_checkbox(
            &self.enabled,
            "spd_limit_enable",
            RectF::new(
                content.x + 14.0,
                content.y + 14.0,
                content.width - 28.0,
                24.0,
            ),
            palette,
            draw_list,
            &mut hits,
        );
        draw_field_label(
            draw_list,
            RectF::new(content.x + 14.0, content.y + 48.0, 160.0, 24.0),
            "Limit (KB/s):",
        );
        render_text_input(
            &self.limit_input,
            "spd_limit_kbps",
            RectF::new(content.x + 180.0, content.y + 48.0, 160.0, 26.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_slider(
            &self.slider,
            "spd_limit_slider",
            RectF::new(
                content.x + 14.0,
                content.y + 84.0,
                content.width - 28.0,
                24.0,
            ),
            palette,
            draw_list,
            &mut hits,
        );
        if let Some(ref err) = self.validation_error {
            draw_validation_banner(
                draw_list,
                RectF::new(
                    content.x + 14.0,
                    content.bottom() - 26.0,
                    content.width - 28.0,
                    22.0,
                ),
                err,
                true,
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnoozeChoice {
    NoSnooze = 0,
    Snooze30Minutes = 1,
    Snooze1Hour = 2,
    Snooze8Hours = 3,
    UntilRestart = 4,
}

#[derive(Debug, Clone)]
pub struct CompletionPopupDialog {
    pub standalone: bool,
    pub files: Vec<DownloadRowView>,
    pub dont_show_again: Checkbox,
    pub snooze: SnoozeChoice,
}

impl CompletionPopupDialog {
    pub fn new(files: Vec<DownloadRowView>, cfg: &AppConfig) -> Self {
        let snooze = if cfg
            .complete_dialog_snooze_until_utc
            .eq_ignore_ascii_case("RESTART")
        {
            SnoozeChoice::UntilRestart
        } else {
            SnoozeChoice::NoSnooze
        };
        Self {
            standalone: false,
            files,
            dont_show_again: Checkbox::new(
                "comp_dont_show",
                "Don't show this dialog again",
                !cfg.show_download_complete_dialog,
            ),
            snooze,
        }
    }

    pub fn new_standalone(files: Vec<DownloadRowView>, cfg: &AppConfig) -> Self {
        let mut dlg = Self::new(files, cfg);
        dlg.standalone = true;
        dlg
    }

    pub fn window_title(&self) -> String {
        if self.files.len() <= 1 {
            "Download Complete".to_string()
        } else {
            format!("Downloads Complete ({} files)", self.files.len())
        }
    }

    pub fn preferred_window_size_dip(&self) -> (f32, f32) {
        if self.files.len() <= 1 {
            (COMPLETION_SINGLE_WIDTH_DIP, COMPLETION_SINGLE_HEIGHT_DIP)
        } else {
            (COMPLETION_BATCH_WIDTH_DIP, COMPLETION_BATCH_HEIGHT_DIP)
        }
    }

    pub fn set_snooze(&mut self, choice: SnoozeChoice, cfg: &mut AppConfig) {
        self.snooze = choice;
        let now = Utc::now();
        cfg.complete_dialog_snooze_until_utc = match choice {
            SnoozeChoice::NoSnooze => String::new(),
            SnoozeChoice::Snooze30Minutes => (now + ChronoDuration::minutes(30)).to_rfc3339(),
            SnoozeChoice::Snooze1Hour => (now + ChronoDuration::hours(1)).to_rfc3339(),
            SnoozeChoice::Snooze8Hours => (now + ChronoDuration::hours(8)).to_rfc3339(),
            SnoozeChoice::UntilRestart => "RESTART".to_string(),
        };
        cfg.show_download_complete_dialog = !self.dont_show_again.checked;
    }

    pub fn total_bytes(&self) -> i64 {
        self.files.iter().map(|f| f.downloaded_bytes.max(0)).sum()
    }

    pub fn cycle_snooze(&mut self) -> SnoozeChoice {
        self.snooze = match self.snooze {
            SnoozeChoice::NoSnooze => SnoozeChoice::Snooze30Minutes,
            SnoozeChoice::Snooze30Minutes => SnoozeChoice::Snooze1Hour,
            SnoozeChoice::Snooze1Hour => SnoozeChoice::Snooze8Hours,
            SnoozeChoice::Snooze8Hours => SnoozeChoice::UntilRestart,
            SnoozeChoice::UntilRestart => SnoozeChoice::NoSnooze,
        };
        self.snooze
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
        if self.standalone {
            return self.render_standalone_v124(bounds, palette, draw_list, hits);
        }
        let title = self.window_title();
        let frame = ModalDialogFrame::new(
            title,
            vec![
                Button::new("comp_open", "Open", ButtonVariant::Success),
                Button::new("comp_open_folder", "Open Folder", ButtonVariant::Secondary),
                Button::new("comp_close", "Close", ButtonVariant::Secondary),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let mut y = content.y + 12.0;
        let x = content.x + 14.0;
        let w = content.width - 28.0;

        draw_list.draw_text(
            RectF::new(x, y, w, 24.0),
            &format!(
                "{} completed ({})",
                self.files.len().max(1),
                format_bytes_compact(self.total_bytes())
            ),
            TextDrawStyle::default().with_size(14.0).with_weight(700),
            ColorToken::AccentGreen,
        );
        y += 30.0;

        for row in self.files.iter().take(6) {
            draw_kv_row(
                draw_list,
                x,
                y,
                w,
                &row.file_name,
                &format!(
                    "{}  |  SHA-256: {}",
                    format_bytes_compact(row.downloaded_bytes),
                    if row.sha256_hex.is_empty() {
                        "-"
                    } else {
                        &row.sha256_hex
                    }
                ),
            );
            y += 22.0;
        }
        render_checkbox(
            &self.dont_show_again,
            "comp_dont_show",
            RectF::new(x, content.bottom() - 32.0, 260.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        let snooze_lbl = match self.snooze {
            SnoozeChoice::NoSnooze => "Snooze: Off",
            SnoozeChoice::Snooze30Minutes => "Snooze: 30m",
            SnoozeChoice::Snooze1Hour => "Snooze: 1h",
            SnoozeChoice::Snooze8Hours => "Snooze: 8h",
            SnoozeChoice::UntilRestart => "Snooze: Restart",
        };
        render_action_button(
            "comp_snooze",
            snooze_lbl,
            ButtonVariant::Secondary,
            RectF::new(
                (content.right() - 154.0).max(x + 266.0),
                content.bottom() - 34.0,
                140.0,
                26.0,
            ),
            palette,
            draw_list,
            &mut hits,
        );
        Ok(())
    }

    fn render_standalone_v124(
        &self,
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
        let x = content.x + 16.0;
        let w = (content.width - 32.0).max(180.0);
        let mut y = content.y + 12.0;

        let is_single = self.files.len() <= 1;
        let heading = if is_single {
            "Download completed successfully".to_string()
        } else {
            format!(
                "{} downloads completed ({})",
                self.files.len(),
                format_bytes_compact(self.total_bytes())
            )
        };
        draw_list.draw_text(
            RectF::new(x, y, w, 24.0),
            &heading,
            TextDrawStyle::default().with_size(14.0).with_weight(700),
            ColorToken::AccentGreen,
        );
        y += 28.0;

        if is_single {
            if let Some(first) = self.files.first() {
                draw_kv_row(draw_list, x, y, w, "File:", &first.file_name);
                y += 20.0;
                draw_kv_row(
                    draw_list,
                    x,
                    y,
                    w,
                    "Size:",
                    &format_bytes_compact(first.downloaded_bytes),
                );
                y += 20.0;
                draw_kv_row(draw_list, x, y, w, "Saved in:", &first.save_directory);
                y += 20.0;
                if !first.sha256_hex.is_empty() {
                    draw_kv_row(draw_list, x, y, w, "SHA-256:", &first.sha256_hex);
                }
            }
        } else {
            for row in self.files.iter().take(4) {
                draw_kv_row(
                    draw_list,
                    x,
                    y,
                    w,
                    &row.file_name,
                    &format_bytes_compact(row.downloaded_bytes),
                );
                y += 20.0;
            }
        }

        let opt_y = content.bottom() - 78.0;
        render_checkbox(
            &self.dont_show_again,
            "comp_dont_show",
            RectF::new(x, opt_y, 240.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        let snooze_lbl = match self.snooze {
            SnoozeChoice::NoSnooze => "Remind: Never (Snooze Off)",
            SnoozeChoice::Snooze30Minutes => "Snooze: 30 min",
            SnoozeChoice::Snooze1Hour => "Snooze: 1 hour",
            SnoozeChoice::Snooze8Hours => "Snooze: 8 hours",
            SnoozeChoice::UntilRestart => "Snooze: Until Restart",
        };
        render_action_button(
            "comp_snooze",
            snooze_lbl,
            ButtonVariant::Secondary,
            RectF::new(
                (content.right() - 196.0).max(x + 244.0),
                opt_y - 2.0,
                180.0,
                26.0,
            ),
            palette,
            draw_list,
            &mut hits,
        );

        let footer_y = content.bottom() - 44.0;
        draw_list.draw_line(
            PointF::new(content.x, footer_y),
            PointF::new(content.right(), footer_y),
            1.0,
            ColorToken::SectionDivider,
        );
        let btn_y = footer_y + 7.0;
        let close_rect = RectF::new(content.right() - 106.0, btn_y, 90.0, 30.0);
        let folder_rect = RectF::new(close_rect.x - 10.0 - 110.0, btn_y, 110.0, 30.0);

        let mut footer_defs: Vec<(&str, &str, ButtonVariant, RectF)> = Vec::new();
        if is_single {
            let open_with_rect = RectF::new(folder_rect.x - 10.0 - 100.0, btn_y, 100.0, 30.0);
            let open_rect = RectF::new(open_with_rect.x - 10.0 - 94.0, btn_y, 94.0, 30.0);
            footer_defs.push(("comp_open", "Open", ButtonVariant::Success, open_rect));
            footer_defs.push((
                "comp_open_with",
                "Open With",
                ButtonVariant::Secondary,
                open_with_rect,
            ));
        }
        footer_defs.push((
            "comp_open_folder",
            "Open Folder",
            if is_single {
                ButtonVariant::Secondary
            } else {
                ButtonVariant::Primary
            },
            folder_rect,
        ));
        footer_defs.push(("comp_close", "Close", ButtonVariant::Secondary, close_rect));

        for (id, label, variant, rect) in footer_defs {
            let btn = Button::new(id, label, variant);
            btn.build_draw_list(rect, palette, draw_list);
            super::record_hit(
                &mut hits,
                rect,
                super::DialogHitTarget::FooterButton(id.to_string()),
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct DeleteConfirmDialog {
    pub items: Vec<DownloadRowView>,
    pub also_delete_disk_files: Checkbox,
}

impl DeleteConfirmDialog {
    pub fn new(items: Vec<DownloadRowView>, initial_delete_from_disk: bool) -> Self {
        Self {
            items,
            also_delete_disk_files: Checkbox::new(
                "del_disk",
                "Also permanently delete downloaded file(s) from hard disk",
                initial_delete_from_disk,
            ),
        }
    }

    pub fn to_engine_commands(&self) -> Vec<EngineCommand> {
        let delete_file = self.also_delete_disk_files.checked;
        self.items
            .iter()
            .map(|it| EngineCommand::Remove {
                id: it.id.clone(),
                delete_file,
            })
            .collect()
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
            "Delete Download",
            vec![
                Button::new("del_ok", "Delete", ButtonVariant::Danger),
                Button::new("del_cancel", "Cancel", ButtonVariant::Secondary),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let msg = if self.items.len() == 1 {
            format!("Remove \"{}\" from transfer list?", self.items[0].file_name)
        } else {
            format!("Remove {} selected transfers?", self.items.len())
        };
        draw_list.draw_text(
            RectF::new(
                content.x + 14.0,
                content.y + 18.0,
                content.width - 28.0,
                28.0,
            ),
            &msg,
            TextDrawStyle::default().with_size(13.0),
            ColorToken::TextPrimary,
        );
        render_checkbox(
            &self.also_delete_disk_files,
            "del_disk",
            RectF::new(
                content.x + 14.0,
                content.y + 56.0,
                content.width - 28.0,
                24.0,
            ),
            palette,
            draw_list,
            &mut hits,
        );
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct RegistrationDialog {
    pub repo_url: String,
    pub version: String,
}

impl RegistrationDialog {
    pub fn new(cfg: &AppConfig) -> Self {
        let slug = if cfg.update_repo_slug.trim().is_empty() {
            "sshihabb007/MHS-DOWNLOAD-MANAGER"
        } else {
            cfg.update_repo_slug.trim()
        };
        Self {
            repo_url: format!("https://github.com/{slug}"),
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    pub fn check_updates_command(&self) -> EngineCommand {
        EngineCommand::TriggerUpdateCheck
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
            "Registration & Open-Source License",
            vec![
                Button::new("reg_upd", "Check Updates", ButtonVariant::Primary),
                Button::new("reg_close", "Close", ButtonVariant::Secondary),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        draw_kv_row(
            draw_list,
            content.x + 14.0,
            content.y + 18.0,
            content.width - 28.0,
            "Status:",
            "REGISTERED — FREE & OPEN-SOURCE MIT EDITION",
        );
        draw_kv_row(
            draw_list,
            content.x + 14.0,
            content.y + 46.0,
            content.width - 28.0,
            "Product:",
            &format!("MHS Download Manager v{}", self.version),
        );
        draw_kv_row(
            draw_list,
            content.x + 14.0,
            content.y + 74.0,
            content.width - 28.0,
            "Repository:",
            &self.repo_url,
        );
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct TellAFriendDialog {
    pub release_url: String,
    pub invite_message: String,
    pub qr_matrix: Vec<Vec<bool>>,
    pub last_copied: Option<String>,
}

impl TellAFriendDialog {
    pub fn new(cfg: &AppConfig) -> Self {
        let slug = if cfg.update_repo_slug.trim().is_empty() {
            "sshihabb007/MHS-DOWNLOAD-MANAGER"
        } else {
            cfg.update_repo_slug.trim()
        };
        let release_url = format!("https://github.com/{slug}/releases/latest");
        let invite_message = format!(
            "Check out MHS Download Manager v{} — free & open-source Windows download accelerator:\n{}",
            env!("CARGO_PKG_VERSION"),
            release_url
        );
        let qr_matrix = super::encode_qr_2d(&release_url);
        Self {
            release_url,
            invite_message,
            qr_matrix,
            last_copied: None,
        }
    }

    pub fn copy_link(&mut self, clipboard: &mut dyn ClipboardBackend) -> bool {
        if clipboard.set_text(&self.release_url) {
            self.last_copied = Some("Link copied".to_string());
            true
        } else {
            false
        }
    }

    pub fn copy_message(&mut self, clipboard: &mut dyn ClipboardBackend) -> bool {
        if clipboard.set_text(&self.invite_message) {
            self.last_copied = Some("Message copied".to_string());
            true
        } else {
            false
        }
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
            "Tell a Friend",
            vec![
                Button::new("tell_copy", "Copy Link", ButtonVariant::Primary),
                Button::new("tell_close", "Close", ButtonVariant::Secondary),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        super::draw_qr_matrix_box(
            draw_list,
            RectF::new(content.x + 14.0, content.y + 14.0, 120.0, 120.0),
            &self.qr_matrix,
        );
        draw_kv_row(
            draw_list,
            content.x + 148.0,
            content.y + 20.0,
            content.width - 162.0,
            "Release URL:",
            &self.release_url,
        );
        if let Some(ref msg) = self.last_copied {
            draw_validation_banner(
                draw_list,
                RectF::new(
                    content.x + 148.0,
                    content.y + 56.0,
                    (content.width - 162.0).max(120.0),
                    22.0,
                ),
                msg,
                false,
            );
        }
        Ok(())
    }
}
