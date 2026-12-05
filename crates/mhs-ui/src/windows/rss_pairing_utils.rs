use std::fs::File;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use mhs_app::{DownloadRowView, EngineCommand};
use mhs_core::checksum::{
    ChecksumAlgo, compute_reader_checksum, parse_expected_checksum, verify_hex_constant_time,
};
use mhs_core::error::MhsResult;
use mhs_core::models::{AppConfig, PairedRemoteDevice, RssFeedConfig};
use mhs_servers::{get_local_lan_dashboard_url, render_qr_matrix};
use qrcode::QrCode;

use crate::theme_runtime::{ColorToken, ThemePaletteRuntime};
use crate::widgets::{
    Button, ButtonVariant, Checkbox, DrawList, Dropdown, ModalDialogFrame, RectF, SpeedSparkline,
    SpeedUnit, TextDrawStyle, TextInput,
};

use super::{
    DialogHit, draw_field_label, draw_kv_row, draw_qr_matrix_box, draw_validation_banner,
    record_action_hit, render_action_button, render_checkbox, render_dropdown,
    render_modal_frame_with_hits, render_text_input, validate_http_only_url, validate_port,
};

#[derive(Debug, Clone)]
pub struct RssFeedManagerDialog {
    pub feeds: Vec<RssFeedConfig>,
    pub selected_feed_index: Option<usize>,
    pub feed_url_input: TextInput,
    pub include_filter_input: TextInput,
    pub exclude_filter_input: TextInput,
    pub check_interval_minutes: i32,
    pub auto_download: Checkbox,
    pub discovered_enclosures: Vec<(String, String, bool)>,
    pub error: Option<String>,
}

impl RssFeedManagerDialog {
    pub fn new(cfg: &AppConfig) -> Self {
        let feeds = cfg.rss_feeds.clone();
        let selected_feed_index = (!feeds.is_empty()).then_some(0);
        Self {
            feeds,
            selected_feed_index,
            feed_url_input: TextInput::new("rss_url")
                .with_placeholder("https://example.com/feed.xml"),
            include_filter_input: TextInput::new("rss_inc").with_placeholder("*.mkv or regex"),
            exclude_filter_input: TextInput::new("rss_exc").with_placeholder("Optional exclude"),
            check_interval_minutes: 30,
            auto_download: Checkbox::new("rss_auto", "Auto-download matching enclosures", true),
            discovered_enclosures: Vec::new(),
            error: None,
        }
    }

    pub fn add_feed(
        &mut self,
        url: &str,
        include_pattern: &str,
        exclude_pattern: &str,
        interval_minutes: i32,
    ) -> Result<(), String> {
        let valid_url = validate_http_only_url(url).inspect_err(|e| {
            self.error = Some(e.clone());
        })?;
        if !(5..=1440).contains(&interval_minutes) {
            let err = "Check interval must be in 5..=1440 minutes".to_string();
            self.error = Some(err.clone());
            return Err(err);
        }
        let feed = RssFeedConfig {
            title: format!("Feed #{}", self.feeds.len() + 1),
            feed_url: valid_url,
            filter_pattern: if include_pattern.trim().is_empty() {
                "*".to_string()
            } else {
                include_pattern.trim().to_string()
            },
            exclude_pattern: exclude_pattern.trim().to_string(),
            check_interval_minutes: interval_minutes,
            auto_download: self.auto_download.checked,
            ..Default::default()
        };
        self.feeds.push(feed);
        self.selected_feed_index = Some(self.feeds.len() - 1);
        self.error = None;
        Ok(())
    }

    pub fn remove_selected(&mut self) -> bool {
        let Some(idx) = self.selected_feed_index else {
            return false;
        };
        if idx < self.feeds.len() {
            self.feeds.remove(idx);
            self.selected_feed_index = if self.feeds.is_empty() {
                None
            } else {
                Some(idx.min(self.feeds.len() - 1))
            };
            true
        } else {
            false
        }
    }

    pub fn apply_config(&self, cfg: &AppConfig) -> EngineCommand {
        let mut updated = cfg.clone();
        updated.rss_feeds = self.feeds.clone();
        EngineCommand::update_config(updated)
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
            "RSS / Atom Feed Manager",
            vec![
                Button::new("rss_save", "+ Save Feed", ButtonVariant::Secondary),
                Button::new("rss_apply", "Apply Feeds", ButtonVariant::Success),
                Button::new("rss_close", "Close", ButtonVariant::Secondary),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 14.0;
        let w = content.width - 28.0;
        let mut y = content.y + 12.0;

        draw_field_label(draw_list, RectF::new(x, y, 90.0, 24.0), "Feed URL:");
        render_text_input(
            &self.feed_url_input,
            "rss_url",
            RectF::new(x + 96.0, y, w - 96.0, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 30.0;
        render_checkbox(
            &self.auto_download,
            "rss_auto",
            RectF::new(x, y, (w - 90.0).max(120.0), 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "rss_del",
            "Remove",
            ButtonVariant::Secondary,
            RectF::new(x + w - 82.0, y, 82.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 28.0;
        draw_kv_row(
            draw_list,
            x,
            y,
            w,
            "Saved Feeds:",
            &format!(
                "{} configured (poll every {} min)",
                self.feeds.len(),
                self.check_interval_minutes
            ),
        );
        y += 24.0;
        for (idx, f) in self.feeds.iter().take(6).enumerate() {
            let row_rect = RectF::new(x, y, w, 20.0);
            if self.selected_feed_index == Some(idx) {
                draw_list.fill_rounded_rect(row_rect, 3.0, ColorToken::CaptionButtonHover);
            }
            draw_kv_row(draw_list, x, y, w, &f.title, &f.feed_url);
            record_action_hit(&mut hits, row_rect, format!("rss_sel:{idx}"));
            y += 20.0;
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

#[derive(Debug, Clone)]
pub struct LanRemotePairingDialog {
    pub enabled: Checkbox,
    pub port: i32,
    pub lan_url: String,
    pub pairing_code: String,
    pub pairing_expires_utc: String,
    pub qr_matrix: Vec<Vec<bool>>,
    pub paired_devices: Vec<PairedRemoteDevice>,
    pub error: Option<String>,
}

impl LanRemotePairingDialog {
    pub fn new(cfg: &mut AppConfig) -> Self {
        let port = if (1024..=65535).contains(&cfg.remote_web_port) {
            cfg.remote_web_port
        } else {
            8463
        };
        let code = ensure_fresh_pairing_code_on_config(cfg, false);
        let lan_url = get_local_lan_dashboard_url(port as u16);
        let pair_uri = format!("{lan_url}/#pair={code}");
        let qr_matrix = if let Ok(qr) = QrCode::new(pair_uri.as_bytes()) {
            let size = qr.width();
            (0..size)
                .map(|y| {
                    (0..size)
                        .map(|x| qr[(x, y)] == qrcode::Color::Dark)
                        .collect()
                })
                .collect()
        } else {
            super::encode_qr_2d(&pair_uri)
        };

        Self {
            enabled: Checkbox::new(
                "rem_enabled",
                "Enable LAN Remote Control Web Dashboard & REST API",
                cfg.remote_web_enabled,
            ),
            port,
            lan_url,
            pairing_code: code,
            pairing_expires_utc: cfg.remote_pairing_expires_utc.clone(),
            qr_matrix,
            paired_devices: cfg.paired_remote_devices.clone(),
            error: None,
        }
    }

    pub fn regenerate_code(&mut self, cfg: &mut AppConfig) {
        let code = ensure_fresh_pairing_code_on_config(cfg, true);
        self.pairing_code = code.clone();
        self.pairing_expires_utc = cfg.remote_pairing_expires_utc.clone();
        self.lan_url = get_local_lan_dashboard_url(self.port as u16);
        let pair_uri = format!("{}/#pair={}", self.lan_url, code);
        self.qr_matrix = match render_qr_matrix(&pair_uri) {
            Ok((width, flat)) if width > 0 => flat.chunks(width).map(|r| r.to_vec()).collect(),
            _ => Vec::new(),
        };
    }

    pub fn countdown_seconds_remaining(&self) -> i64 {
        let trimmed = self.pairing_expires_utc.trim();
        if let Ok(parsed) = DateTime::parse_from_rfc3339(trimmed) {
            let rem = parsed.with_timezone(&Utc) - Utc::now();
            return rem.num_seconds().max(0);
        }
        if !self.pairing_code.is_empty() {
            return (ChronoDuration::minutes(10)).num_seconds();
        }
        0
    }

    pub fn revoke_device(&mut self, device_id: &str) -> bool {
        let before = self.paired_devices.len();
        self.paired_devices.retain(|d| d.device_id != device_id);
        self.paired_devices.len() != before
    }

    pub fn apply_to_config(&mut self, cfg: &AppConfig) -> Result<EngineCommand, String> {
        validate_port(self.port).inspect_err(|e| {
            self.error = Some(e.clone());
        })?;
        if !(1024..=65535).contains(&self.port) {
            let err = "Remote Web UI port must be 1024..=65535".to_string();
            self.error = Some(err.clone());
            return Err(err);
        }
        let mut updated = cfg.clone();
        updated.remote_web_enabled = self.enabled.checked;
        updated.remote_web_port = self.port;
        updated.remote_pairing_code = self.pairing_code.clone();
        updated.remote_pairing_expires_utc = self.pairing_expires_utc.clone();
        updated.paired_remote_devices = self.paired_devices.clone();
        self.error = None;
        Ok(EngineCommand::update_config(updated))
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
            "LAN Remote Web UI & Mobile QR Pairing",
            vec![
                Button::new("rem_regen", "New Code", ButtonVariant::Secondary),
                Button::new("rem_save", "Save & Apply", ButtonVariant::Success),
                Button::new("rem_close", "Close", ButtonVariant::Secondary),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 14.0;
        let w = content.width - 28.0;
        render_checkbox(
            &self.enabled,
            "rem_enabled",
            RectF::new(x, content.y + 12.0, w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );

        draw_qr_matrix_box(
            draw_list,
            RectF::new(x, content.y + 46.0, 148.0, 148.0),
            &self.qr_matrix,
        );

        let rx = x + 164.0;
        let rw = (w - 164.0).max(160.0);
        draw_kv_row(
            draw_list,
            rx,
            content.y + 50.0,
            rw,
            "LAN Dashboard:",
            &self.lan_url,
        );
        draw_kv_row(
            draw_list,
            rx,
            content.y + 76.0,
            rw,
            "8-Digit Code:",
            &self.pairing_code,
        );
        draw_kv_row(
            draw_list,
            rx,
            content.y + 102.0,
            rw,
            "Expires In:",
            &format!("{}s", self.countdown_seconds_remaining()),
        );
        draw_kv_row(
            draw_list,
            rx,
            content.y + 128.0,
            rw,
            "Paired Devices:",
            &format!("{} device(s)", self.paired_devices.len()),
        );
        let mut dev_y = content.y + 154.0;
        for (idx, dev) in self.paired_devices.iter().take(4).enumerate() {
            draw_kv_row(
                draw_list,
                rx,
                dev_y,
                (rw - 86.0).max(80.0),
                &dev.device_name,
                &dev.last_seen_ip,
            );
            render_action_button(
                format!("rem_revoke:{idx}"),
                "Revoke",
                ButtonVariant::Danger,
                RectF::new(rx + rw - 78.0, dev_y - 1.0, 78.0, 22.0),
                palette,
                draw_list,
                &mut hits,
            );
            dev_y += 24.0;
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

fn ensure_fresh_pairing_code_on_config(cfg: &mut AppConfig, force_rotate: bool) -> String {
    let now = Utc::now();
    if !force_rotate
        && cfg.remote_pairing_code.trim().len() == 8
        && cfg
            .remote_pairing_code
            .trim()
            .chars()
            .all(|c| c.is_ascii_digit())
        && DateTime::parse_from_rfc3339(cfg.remote_pairing_expires_utc.trim())
            .is_ok_and(|exp| now <= exp.with_timezone(&Utc))
    {
        return cfg.remote_pairing_code.clone();
    }
    let code = mhs_storage::generate_random_eight_digit_code();
    cfg.remote_pairing_code = code.clone();
    cfg.remote_pairing_expires_utc = (now + ChronoDuration::minutes(10)).to_rfc3339();
    code
}

#[derive(Debug, Clone)]
pub struct NetworkDiagnosticsDialog {
    pub adapters: Vec<String>,
    pub bound_adapter: String,
    pub dns_mode: String,
    pub dns_endpoint: String,
    pub proxy_summary: String,
    pub bridge_listening: bool,
    pub bridge_port: i32,
}

impl NetworkDiagnosticsDialog {
    pub fn new(cfg: &AppConfig, bridge_listening: bool) -> Self {
        let dns_endpoint = match cfg.dns_mode.as_str() {
            "PlainDNS" => cfg.plain_dns_server.clone(),
            "EncryptedDoH" => cfg.custom_doh_url.clone(),
            _ => "System Resolver".to_string(),
        };
        let proxy_summary = if cfg.use_socks_proxy {
            format!("SOCKS5 {}:{}", cfg.socks_host, cfg.socks_port)
        } else if cfg.use_http_proxy {
            format!("HTTP {}:{}", cfg.proxy_address, cfg.proxy_port)
        } else if !cfg.pac_script_url.trim().is_empty() {
            format!("PAC {}", cfg.pac_script_url)
        } else {
            "Direct (No Proxy)".to_string()
        };
        let adapters = vec!["(Any / System Default Routing)".to_string()];
        Self {
            adapters,
            bound_adapter: if cfg.bound_network_adapter.trim().is_empty() {
                "(Any / System Default Routing)".to_string()
            } else {
                cfg.bound_network_adapter.clone()
            },
            dns_mode: cfg.dns_mode.clone(),
            dns_endpoint,
            proxy_summary,
            bridge_listening,
            bridge_port: cfg.local_bridge_port,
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
            "Network Diagnostics",
            vec![Button::new("diag_close", "Close", ButtonVariant::Secondary)],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 14.0;
        let w = content.width - 28.0;
        let mut y = content.y + 16.0;
        draw_kv_row(draw_list, x, y, w, "Bound Adapter:", &self.bound_adapter);
        y += 24.0;
        draw_kv_row(
            draw_list,
            x,
            y,
            w,
            "DNS Mode:",
            &format!("{} ({})", self.dns_mode, self.dns_endpoint),
        );
        y += 24.0;
        draw_kv_row(draw_list, x, y, w, "Proxy / VPN:", &self.proxy_summary);
        y += 24.0;
        draw_kv_row(
            draw_list,
            x,
            y,
            w,
            "Local Bridge:",
            &format!(
                "127.0.0.1:{} ({})",
                self.bridge_port,
                if self.bridge_listening {
                    "Listening"
                } else {
                    "Stopped"
                }
            ),
        );
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct SpeedTestDialog {
    pub test_url_input: TextInput,
    pub connections: i32,
    pub running: bool,
    pub sparkline: SpeedSparkline,
    pub error: Option<String>,
}

impl Default for SpeedTestDialog {
    fn default() -> Self {
        Self::new()
    }
}

impl SpeedTestDialog {
    pub fn new() -> Self {
        let mut test_url_input = TextInput::new("spdtest_url");
        test_url_input.set_text("https://speed.cloudflare.com/__down?bytes=26214400");
        Self {
            test_url_input,
            connections: 8,
            running: false,
            sparkline: SpeedSparkline::new(SpeedUnit::MegaBytesPerSec),
            error: None,
        }
    }

    pub fn validate(&mut self) -> Result<String, String> {
        let url = validate_http_only_url(self.test_url_input.text()).inspect_err(|e| {
            self.error = Some(e.clone());
        })?;
        self.error = None;
        Ok(url)
    }

    pub fn record_sample(&mut self, bps: f64) {
        self.sparkline.push_sample(bps);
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
            "Connection Speed Test",
            vec![
                Button::new("spdt_start", "Run Test", ButtonVariant::Success),
                Button::new("spdt_close", "Close", ButtonVariant::Secondary),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 14.0;
        let w = content.width - 28.0;
        render_text_input(
            &self.test_url_input,
            "spdtest_url",
            RectF::new(x, content.y + 14.0, w, 26.0),
            palette,
            draw_list,
            &mut hits,
        );
        self.sparkline.build_draw_list(
            RectF::new(x, content.y + 52.0, w, (content.height - 96.0).max(80.0)),
            palette,
            draw_list,
        );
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

#[derive(Debug, Clone)]
pub struct ChecksumToolDialog {
    pub file_path_input: TextInput,
    pub expected_digest_input: TextInput,
    pub algo_dropdown: Dropdown,
    pub result_text: String,
    pub verified: Option<bool>,
}

impl Default for ChecksumToolDialog {
    fn default() -> Self {
        Self::new()
    }
}

impl ChecksumToolDialog {
    pub fn new() -> Self {
        let algos = vec![
            "SHA-256".to_string(),
            "SHA-512".to_string(),
            "SHA-1".to_string(),
            "MD5".to_string(),
            "CRC32".to_string(),
        ];
        Self {
            file_path_input: TextInput::new("ck_file").with_placeholder("Target file path"),
            expected_digest_input: TextInput::new("ck_expected")
                .with_placeholder("Optional expected hash (hex or algo:hex)"),
            algo_dropdown: Dropdown::new("ck_algo", algos),
            result_text: String::new(),
            verified: None,
        }
    }

    pub fn verify_file(&mut self) -> Result<String, String> {
        let path = self.file_path_input.text().trim();
        if path.is_empty() {
            return Err("File path is required".to_string());
        }
        let file = File::open(path).map_err(|e| format!("Cannot open {path}: {e}"))?;
        let algo = match self.algo_dropdown.selected_index().unwrap_or(0) {
            1 => ChecksumAlgo::Sha512,
            2 => ChecksumAlgo::Sha1,
            3 => ChecksumAlgo::Md5,
            4 => ChecksumAlgo::Crc32,
            _ => ChecksumAlgo::Sha256,
        };
        let exp = self.expected_digest_input.text().trim();
        if exp.is_empty() {
            let digest = compute_reader_checksum(file, algo).map_err(|e| e.to_string())?;
            self.verified = None;
            self.result_text = format!("{}: {}", algo.display_name(), digest);
            return Ok(digest);
        }
        let parsed = parse_expected_checksum(exp).map_err(|e| e.to_string())?;
        let digest = compute_reader_checksum(file, parsed.algo).map_err(|e| e.to_string())?;
        let ok = verify_hex_constant_time(&parsed.hex, &digest);
        self.verified = Some(ok);
        self.result_text = if ok {
            format!("MATCH VERIFIED ({}): {digest}", parsed.algo.display_name())
        } else {
            format!("MISMATCH ({}): got {digest}", parsed.algo.display_name())
        };
        if ok {
            Ok(digest)
        } else {
            Err(self.result_text.clone())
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
            "Multi-Algorithm Checksum Verifier",
            vec![
                Button::new("ck_run", "Compute / Verify", ButtonVariant::Success),
                Button::new("ck_close", "Close", ButtonVariant::Secondary),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 14.0;
        let w = content.width - 28.0;
        render_text_input(
            &self.file_path_input,
            "ck_file",
            RectF::new(x, content.y + 14.0, w, 26.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_text_input(
            &self.expected_digest_input,
            "ck_expected",
            RectF::new(x + 148.0, content.y + 48.0, (w - 148.0).max(140.0), 26.0),
            palette,
            draw_list,
            &mut hits,
        );
        if !self.result_text.is_empty() {
            draw_validation_banner(
                draw_list,
                RectF::new(x, content.y + 92.0, w, 24.0),
                &self.result_text,
                self.verified == Some(false),
            );
        }
        render_dropdown(
            &self.algo_dropdown,
            "ck_algo",
            RectF::new(x, content.y + 48.0, 140.0, 26.0),
            palette,
            draw_list,
            &mut hits,
        );
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct CrashRecoveryDialog {
    pub unfinished_items: Vec<DownloadRowView>,
    pub crash_summary: String,
}

impl CrashRecoveryDialog {
    pub fn new(unfinished_items: Vec<DownloadRowView>) -> Self {
        let crash_summary = format!(
            "Detected unexpected exit in previous session. {} unfinished download(s) can resume from verified checkpoints.",
            unfinished_items.len()
        );
        Self {
            unfinished_items,
            crash_summary,
        }
    }

    pub fn resume_all_commands(&self) -> Vec<EngineCommand> {
        self.unfinished_items
            .iter()
            .map(|it| EngineCommand::Resume {
                target: it.id.clone(),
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
            "Crash Recovery — Unfinished Transfers",
            vec![
                Button::new("rec_resume", "Resume All", ButtonVariant::Success),
                Button::new("rec_dismiss", "Dismiss", ButtonVariant::Secondary),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        draw_list.draw_text(
            RectF::new(
                content.x + 14.0,
                content.y + 16.0,
                content.width - 28.0,
                48.0,
            ),
            &self.crash_summary,
            TextDrawStyle::default().with_size(12.5),
            ColorToken::TextPrimary,
        );
        Ok(())
    }
}
