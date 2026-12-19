use std::fs::File;
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use mhs_app::{
    BatchCaptureRequest, BatchLinkEntry, DownloadRowView, EngineCommand, NetworkDiagnosticsReport,
    RssEntryView,
};
use mhs_core::checksum::{
    ChecksumAlgo, compute_reader_checksum, parse_expected_checksum, verify_hex_constant_time,
};
use mhs_core::error::MhsResult;
use mhs_core::models::{AppConfig, PairedRemoteDevice, RssFeedConfig};
use mhs_servers::{get_local_lan_dashboard_url, render_qr_matrix};
use qrcode::QrCode;

use crate::theme_runtime::{ColorToken, ThemePaletteRuntime};
use crate::widgets::{
    Button, ButtonVariant, Checkbox, ClipboardBackend, DrawList, Dropdown, ModalDialogFrame, RectF,
    SpeedSparkline, SpeedUnit, TabItem, TabStrip, TextDrawStyle, TextInput,
};

use super::progress_dialog::draw_vertical_scrollbar;
use super::{
    DialogHit, draw_field_label, draw_kv_row, draw_qr_matrix_box, draw_validation_banner,
    format_bytes_compact, record_action_hit, render_action_button, render_checkbox,
    render_dropdown, render_modal_frame_with_hits, render_tab_strip, render_text_input,
    validate_http_only_url, validate_port,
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
    pub fetching: bool,
    pub active_request_id: Option<u64>,
    pub feeds_scroll_offset: usize,
    pub enclosures_scroll_offset: usize,
    pub status_message: Option<String>,
    pub error: Option<String>,
}

impl RssFeedManagerDialog {
    pub fn new(cfg: &AppConfig) -> Self {
        let feeds = cfg.rss_feeds.clone();
        let selected_feed_index = (!feeds.is_empty()).then_some(0);
        let mut dlg = Self {
            feeds,
            selected_feed_index,
            feed_url_input: TextInput::new("rss_url")
                .with_placeholder("https://example.com/feed.xml"),
            include_filter_input: TextInput::new("rss_inc")
                .with_placeholder("Include filter (* or *.mkv)"),
            exclude_filter_input: TextInput::new("rss_exc")
                .with_placeholder("Optional exclude filter"),
            check_interval_minutes: 30,
            auto_download: Checkbox::new("rss_auto", "Auto-download matching enclosures", true),
            discovered_enclosures: Vec::new(),
            fetching: false,
            active_request_id: None,
            feeds_scroll_offset: 0,
            enclosures_scroll_offset: 0,
            status_message: None,
            error: None,
        };
        if let Some(idx) = dlg.selected_feed_index {
            dlg.select_feed(idx);
        }
        dlg
    }

    pub fn select_feed(&mut self, idx: usize) -> bool {
        let Some(f) = self.feeds.get(idx).cloned() else {
            return false;
        };
        self.selected_feed_index = Some(idx);
        self.feed_url_input.set_text(&f.feed_url);
        self.include_filter_input.set_text(&f.filter_pattern);
        self.exclude_filter_input.set_text(&f.exclude_pattern);
        self.check_interval_minutes = f.check_interval_minutes.clamp(5, 1440);
        self.auto_download.checked = f.auto_download;
        self.error = None;
        true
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
        let inc = if include_pattern.trim().is_empty() {
            "*".to_string()
        } else {
            include_pattern.trim().to_string()
        };
        let exc = exclude_pattern.trim().to_string();
        if let Some(existing) = self
            .feeds
            .iter_mut()
            .find(|f| f.feed_url.eq_ignore_ascii_case(&valid_url))
        {
            existing.filter_pattern = inc;
            existing.exclude_pattern = exc;
            existing.check_interval_minutes = interval_minutes;
            existing.auto_download = self.auto_download.checked;
            self.status_message = Some("Updated existing RSS feed settings.".to_string());
        } else {
            let feed = RssFeedConfig {
                title: format!("Feed #{}", self.feeds.len() + 1),
                feed_url: valid_url,
                filter_pattern: inc,
                exclude_pattern: exc,
                check_interval_minutes: interval_minutes,
                auto_download: self.auto_download.checked,
                ..Default::default()
            };
            self.feeds.push(feed);
            self.selected_feed_index = Some(self.feeds.len() - 1);
            self.status_message = Some("Added RSS feed.".to_string());
        }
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
            if let Some(next) = self.selected_feed_index {
                self.select_feed(next);
            }
            true
        } else {
            false
        }
    }

    pub fn fetch_feed_command(&mut self, request_id: u64) -> Result<EngineCommand, String> {
        let feed_url = validate_http_only_url(self.feed_url_input.text()).inspect_err(|e| {
            self.error = Some(e.clone());
        })?;
        self.fetching = true;
        self.active_request_id = Some(request_id);
        self.error = None;
        self.status_message = Some(format!("Fetching feed {feed_url}..."));
        Ok(EngineCommand::FetchRssFeed {
            request_id,
            feed_url,
        })
    }

    pub fn apply_feed_fetched(
        &mut self,
        request_id: u64,
        feed_title: &str,
        entries: &[RssEntryView],
        error: Option<&str>,
    ) -> bool {
        if self.active_request_id != Some(request_id) {
            return false;
        }
        self.fetching = false;
        self.active_request_id = None;
        if let Some(err) = error {
            self.error = Some(err.to_string());
            self.status_message = None;
            return true;
        }
        let inc = self.include_filter_input.text().trim().to_ascii_lowercase();
        let exc = self.exclude_filter_input.text().trim().to_ascii_lowercase();
        self.discovered_enclosures = entries
            .iter()
            .filter(|e| !e.download_url.trim().is_empty())
            .map(|e| {
                let hay = format!("{} {}", e.title, e.download_url).to_ascii_lowercase();
                let inc_ok = inc.is_empty()
                    || inc == "*"
                    || inc
                        .split([',', ';'])
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .any(|pat| wildcard_contains(&hay, pat));
                let exc_hit = !exc.is_empty()
                    && exc
                        .split([',', ';'])
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .any(|pat| wildcard_contains(&hay, pat));
                let label = if e.size_bytes > 0 {
                    format!("{} ({})", e.title, format_bytes_compact(e.size_bytes))
                } else {
                    e.title.clone()
                };
                (e.download_url.clone(), label, inc_ok && !exc_hit)
            })
            .collect();
        self.enclosures_scroll_offset = 0;
        if let Some(idx) = self.selected_feed_index
            && let Some(feed) = self.feeds.get_mut(idx)
            && !feed_title.trim().is_empty()
        {
            feed.title = feed_title.trim().to_string();
        }
        self.error = None;
        self.status_message = Some(format!(
            "Loaded {} enclosure(s) from {}",
            self.discovered_enclosures.len(),
            if feed_title.trim().is_empty() {
                "feed"
            } else {
                feed_title.trim()
            }
        ));
        true
    }

    pub fn toggle_enclosure(&mut self, idx: usize) {
        if let Some((_, _, checked)) = self.discovered_enclosures.get_mut(idx) {
            *checked = !*checked;
        }
    }

    pub fn download_selected_enclosures_command(&mut self) -> Result<EngineCommand, String> {
        let links: Vec<BatchLinkEntry> = self
            .discovered_enclosures
            .iter()
            .filter(|(_, _, checked)| *checked)
            .map(|(url, title, _)| BatchLinkEntry {
                url: url.clone(),
                text: title.clone(),
                ..Default::default()
            })
            .collect();
        if links.is_empty() {
            let err = "Select at least one discovered enclosure to download".to_string();
            self.error = Some(err.clone());
            return Err(err);
        }
        self.error = None;
        Ok(EngineCommand::add_batch(BatchCaptureRequest {
            page_url: self.feed_url_input.text().trim().to_string(),
            links,
            start_immediately: true,
            ..Default::default()
        }))
    }

    pub fn scroll_by(&mut self, delta: isize) -> bool {
        if !self.discovered_enclosures.is_empty() {
            let max_off = self.discovered_enclosures.len().saturating_sub(5);
            let next = scroll_clamp(self.enclosures_scroll_offset, max_off, delta);
            let changed = next != self.enclosures_scroll_offset;
            self.enclosures_scroll_offset = next;
            return changed;
        }
        let max_off = self.feeds.len().saturating_sub(5);
        let next = scroll_clamp(self.feeds_scroll_offset, max_off, delta);
        let changed = next != self.feeds_scroll_offset;
        self.feeds_scroll_offset = next;
        changed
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
                Button::new(
                    "rss_fetch",
                    if self.fetching {
                        "Fetching..."
                    } else {
                        "Fetch Feed Now"
                    },
                    ButtonVariant::Primary,
                )
                .with_enabled(!self.fetching),
                Button::new("rss_save", "+ Save Feed", ButtonVariant::Secondary),
                Button::new("rss_apply", "Apply Feeds", ButtonVariant::Success),
                Button::new("rss_close", "Close", ButtonVariant::Secondary),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 14.0;
        let w = content.width - 28.0;
        let mut y = content.y + 10.0;

        draw_field_label(draw_list, RectF::new(x, y, 90.0, 24.0), "Feed URL:");
        render_text_input(
            &self.feed_url_input,
            "rss_url",
            RectF::new(x + 94.0, y, w - 94.0, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 28.0;

        let half_w = ((w - 102.0) * 0.5).max(90.0);
        draw_field_label(draw_list, RectF::new(x, y, 90.0, 24.0), "Inc / Exc:");
        render_text_input(
            &self.include_filter_input,
            "rss_inc",
            RectF::new(x + 94.0, y, half_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_text_input(
            &self.exclude_filter_input,
            "rss_exc",
            RectF::new(x + 94.0 + half_w + 8.0, y, half_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 28.0;

        render_checkbox(
            &self.auto_download,
            "rss_auto",
            RectF::new(x, y, 250.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        draw_list.draw_text(
            RectF::new(x + 258.0, y, 128.0, 22.0),
            &format!("Interval: {}m", self.check_interval_minutes),
            TextDrawStyle::default().with_size(11.5).with_weight(600),
            ColorToken::TextSecondary,
        );
        render_action_button(
            "rss_int_dec",
            "-",
            ButtonVariant::Secondary,
            RectF::new(x + 388.0, y, 26.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "rss_int_inc",
            "+",
            ButtonVariant::Secondary,
            RectF::new(x + 418.0, y, 26.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "rss_del",
            "Remove Feed",
            ButtonVariant::Danger,
            RectF::new(x + w - 98.0, y, 98.0, 22.0),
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
            &format!("{} configured (click to edit)", self.feeds.len()),
        );
        y += 20.0;
        let feeds_rect = RectF::new(x, y, w, 104.0);
        draw_list.fill_rect(feeds_rect, ColorToken::BackgroundCard);
        draw_list.stroke_rect(feeds_rect, 1.0, ColorToken::Border);
        let vis_feeds = 5usize;
        let f_off = self
            .feeds_scroll_offset
            .min(self.feeds.len().saturating_sub(vis_feeds));
        let f_scroll = self.feeds.len() > vis_feeds;
        let f_sb_w = if f_scroll { 8.0 } else { 0.0 };
        let f_inner_w = (feeds_rect.width - f_sb_w - 12.0).max(80.0);
        draw_list.push_clip(feeds_rect.inset(1.0, 1.0));
        for (i, f) in self.feeds.iter().skip(f_off).take(vis_feeds).enumerate() {
            let actual = f_off + i;
            let ry = feeds_rect.y + 2.0 + (i as f32) * 20.0;
            let row_rect = RectF::new(feeds_rect.x + 2.0, ry, f_inner_w + 6.0, 20.0);
            if self.selected_feed_index == Some(actual) {
                draw_list.fill_rounded_rect(row_rect, 3.0, ColorToken::CaptionButtonHover);
            }
            draw_kv_row(
                draw_list,
                feeds_rect.x + 6.0,
                ry,
                f_inner_w,
                &format!("{} ({}m)", f.title, f.check_interval_minutes),
                &f.feed_url,
            );
            record_action_hit(&mut hits, row_rect, format!("rss_sel:{actual}"));
        }
        draw_list.pop_clip();
        if f_scroll {
            draw_vertical_scrollbar(
                draw_list,
                RectF::from_ltrb(
                    feeds_rect.right() - f_sb_w,
                    feeds_rect.y + 1.0,
                    feeds_rect.right() - 1.0,
                    feeds_rect.bottom() - 1.0,
                ),
                self.feeds.len(),
                vis_feeds,
                f_off,
            );
        }
        y = feeds_rect.bottom() + 8.0;

        let checked_enc = self
            .discovered_enclosures
            .iter()
            .filter(|(_, _, c)| *c)
            .count();
        draw_kv_row(
            draw_list,
            x,
            y,
            (w - 156.0).max(100.0),
            "Discovered Enclosures:",
            &format!(
                "{checked_enc} / {} selected",
                self.discovered_enclosures.len()
            ),
        );
        render_action_button(
            "rss_dl_enc",
            "Download Selected",
            ButtonVariant::Success,
            RectF::new(x + w - 148.0, y - 1.0, 148.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 24.0;

        let enc_bottom = if self.error.is_some() || self.status_message.is_some() {
            content.bottom() - 32.0
        } else {
            content.bottom() - 8.0
        };
        let enc_rect = RectF::from_ltrb(x, y, x + w, enc_bottom.max(y + 44.0));
        draw_list.fill_rect(enc_rect, ColorToken::BackgroundCard);
        draw_list.stroke_rect(enc_rect, 1.0, ColorToken::Border);
        let vis_enc = ((enc_rect.height - 4.0).max(0.0) / 20.0).floor().max(1.0) as usize;
        let e_off = self
            .enclosures_scroll_offset
            .min(self.discovered_enclosures.len().saturating_sub(vis_enc));
        let e_scroll = self.discovered_enclosures.len() > vis_enc;
        let e_sb_w = if e_scroll { 8.0 } else { 0.0 };
        let e_inner_w = (enc_rect.width - e_sb_w - 12.0).max(80.0);
        draw_list.push_clip(enc_rect.inset(1.0, 1.0));
        if self.discovered_enclosures.is_empty() {
            draw_list.draw_text(
                enc_rect.inset(8.0, 8.0),
                "Click 'Fetch Feed Now' to preview downloadable RSS/Atom enclosures.",
                TextDrawStyle::default().with_size(11.5),
                ColorToken::TextSecondary,
            );
        } else {
            for (i, (url, title, checked)) in self
                .discovered_enclosures
                .iter()
                .skip(e_off)
                .take(vis_enc)
                .enumerate()
            {
                let actual = e_off + i;
                let ry = enc_rect.y + 2.0 + (i as f32) * 20.0;
                let row_rect = RectF::new(enc_rect.x + 2.0, ry, e_inner_w + 6.0, 20.0);
                if *checked {
                    draw_list.fill_rect(row_rect, ColorToken::GridRowSelectedFill);
                }
                draw_kv_row(
                    draw_list,
                    enc_rect.x + 6.0,
                    ry,
                    e_inner_w,
                    &format!("{} {title}", if *checked { "[x]" } else { "[ ]" }),
                    url,
                );
                record_action_hit(&mut hits, row_rect, format!("rss_enc:{actual}"));
            }
        }
        draw_list.pop_clip();
        if e_scroll {
            draw_vertical_scrollbar(
                draw_list,
                RectF::from_ltrb(
                    enc_rect.right() - e_sb_w,
                    enc_rect.y + 1.0,
                    enc_rect.right() - 1.0,
                    enc_rect.bottom() - 1.0,
                ),
                self.discovered_enclosures.len(),
                vis_enc,
                e_off,
            );
        }

        if let Some(ref e) = self.error {
            draw_validation_banner(
                draw_list,
                RectF::new(x, content.bottom() - 26.0, w, 22.0),
                e,
                true,
            );
        } else if let Some(ref st) = self.status_message {
            draw_validation_banner(
                draw_list,
                RectF::new(x, content.bottom() - 26.0, w, 22.0),
                st,
                false,
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct LanRemotePairingDialog {
    pub enabled: Checkbox,
    pub port: i32,
    pub port_input: TextInput,
    pub lan_url: String,
    pub lan_url_input: TextInput,
    pub pairing_code: String,
    pub pairing_expires_utc: String,
    pub qr_matrix: Vec<Vec<bool>>,
    pub paired_devices: Vec<PairedRemoteDevice>,
    pub devices_scroll_offset: usize,
    pub status_message: Option<String>,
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
        let qr_matrix = build_qr_matrix(&pair_uri);

        let mut port_input = TextInput::new("rem_port").with_placeholder("1024..65535");
        port_input.set_text(port.to_string());
        let mut lan_url_input = TextInput::new("rem_lan_url");
        lan_url_input.set_text(&lan_url);
        lan_url_input.set_read_only(true);

        Self {
            enabled: Checkbox::new(
                "rem_enabled",
                "Enable LAN Remote Control Web Dashboard & REST API",
                cfg.remote_web_enabled,
            ),
            port,
            port_input,
            lan_url,
            lan_url_input,
            pairing_code: code,
            pairing_expires_utc: cfg.remote_pairing_expires_utc.clone(),
            qr_matrix,
            paired_devices: cfg.paired_remote_devices.clone(),
            devices_scroll_offset: 0,
            status_message: None,
            error: None,
        }
    }

    pub fn sync_port_from_input(&mut self) -> Result<u16, String> {
        let parsed = self.port_input.text().trim().parse::<i32>().map_err(|_| {
            let err = "Remote Web UI port must be numeric (1024..=65535)".to_string();
            self.error = Some(err.clone());
            err
        })?;
        validate_port(parsed).inspect_err(|e| {
            self.error = Some(e.clone());
        })?;
        if !(1024..=65535).contains(&parsed) {
            let err = "Remote Web UI port must be 1024..=65535".to_string();
            self.error = Some(err.clone());
            return Err(err);
        }
        self.port = parsed;
        self.lan_url = get_local_lan_dashboard_url(self.port as u16);
        self.lan_url_input.set_text(&self.lan_url);
        let pair_uri = format!("{}/#pair={}", self.lan_url, self.pairing_code);
        self.qr_matrix = build_qr_matrix(&pair_uri);
        self.error = None;
        Ok(self.port as u16)
    }

    pub fn copy_lan_url(&mut self, clipboard: &mut dyn ClipboardBackend) -> bool {
        if clipboard.set_text(&self.lan_url) {
            self.status_message = Some("Copied LAN Dashboard URL to clipboard!".to_string());
            true
        } else {
            false
        }
    }

    pub fn regenerate_code(&mut self, cfg: &mut AppConfig) {
        let _ = self.sync_port_from_input();
        let code = ensure_fresh_pairing_code_on_config(cfg, true);
        self.pairing_code = code.clone();
        self.pairing_expires_utc = cfg.remote_pairing_expires_utc.clone();
        self.lan_url = get_local_lan_dashboard_url(self.port as u16);
        self.lan_url_input.set_text(&self.lan_url);
        let pair_uri = format!("{}/#pair={}", self.lan_url, code);
        self.qr_matrix = build_qr_matrix(&pair_uri);
        self.status_message = Some("Generated fresh 8-digit pairing code.".to_string());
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

    pub fn scroll_devices(&mut self, delta: isize) -> bool {
        let max_off = self.paired_devices.len().saturating_sub(5);
        let next = scroll_clamp(self.devices_scroll_offset, max_off, delta);
        let changed = next != self.devices_scroll_offset;
        self.devices_scroll_offset = next;
        changed
    }

    pub fn apply_to_config(&mut self, cfg: &AppConfig) -> Result<EngineCommand, String> {
        if !self.port_input.text().trim().is_empty() {
            self.sync_port_from_input()?;
        }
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
                Button::new("rem_open_web", "Open Web UI", ButtonVariant::Primary),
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
            RectF::new(x, content.y + 10.0, (w - 156.0).max(200.0), 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        draw_field_label(
            draw_list,
            RectF::new(x + w - 150.0, content.y + 10.0, 44.0, 24.0),
            "Port:",
        );
        render_text_input(
            &self.port_input,
            "rem_port",
            RectF::new(x + w - 102.0, content.y + 10.0, 102.0, 24.0),
            palette,
            draw_list,
            &mut hits,
        );

        draw_qr_matrix_box(
            draw_list,
            RectF::new(x, content.y + 44.0, 152.0, 152.0),
            &self.qr_matrix,
        );
        draw_list.draw_text(
            RectF::new(x, content.y + 202.0, 152.0, 42.0),
            "CLI / MCP Tip:\nmdm.exe --cli pair",
            TextDrawStyle::default()
                .with_size(10.5)
                .with_word_wrapping(true),
            ColorToken::TextSecondary,
        );

        let rx = x + 166.0;
        let rw = (w - 166.0).max(160.0);
        draw_field_label(
            draw_list,
            RectF::new(rx, content.y + 44.0, rw, 18.0),
            "LAN Dashboard URL:",
        );
        let copy_w = 82.0;
        render_text_input(
            &self.lan_url_input,
            "rem_lan_url",
            RectF::new(rx, content.y + 64.0, (rw - copy_w - 6.0).max(100.0), 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "rem_copy_url",
            "Copy URL",
            ButtonVariant::Secondary,
            RectF::new(rx + rw - copy_w, content.y + 64.0, copy_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );

        draw_kv_row(
            draw_list,
            rx,
            content.y + 96.0,
            rw,
            "8-Digit Code:",
            &format!(
                "{}  (expires in {}s)",
                self.pairing_code,
                self.countdown_seconds_remaining()
            ),
        );
        draw_kv_row(
            draw_list,
            rx,
            content.y + 120.0,
            rw,
            "Paired Devices:",
            &format!("{} device(s)", self.paired_devices.len()),
        );

        let dev_bottom = if self.error.is_some() || self.status_message.is_some() {
            content.bottom() - 32.0
        } else {
            content.bottom() - 8.0
        };
        let dev_rect = RectF::from_ltrb(
            rx,
            content.y + 144.0,
            rx + rw,
            dev_bottom.max(content.y + 200.0),
        );
        draw_list.fill_rect(dev_rect, ColorToken::BackgroundCard);
        draw_list.stroke_rect(dev_rect, 1.0, ColorToken::Border);
        let row_h = 24.0;
        let vis = ((dev_rect.height - 4.0).max(0.0) / row_h).floor().max(1.0) as usize;
        let off = self
            .devices_scroll_offset
            .min(self.paired_devices.len().saturating_sub(vis));
        let has_scroll = self.paired_devices.len() > vis;
        let sb_w = if has_scroll { 8.0 } else { 0.0 };
        let inner_w = (dev_rect.width - sb_w - 12.0).max(80.0);

        draw_list.push_clip(dev_rect.inset(1.0, 1.0));
        for (i, dev) in self.paired_devices.iter().skip(off).take(vis).enumerate() {
            let actual = off + i;
            let dev_y = dev_rect.y + 2.0 + (i as f32) * row_h;
            draw_kv_row(
                draw_list,
                dev_rect.x + 6.0,
                dev_y + 2.0,
                (inner_w - 84.0).max(60.0),
                &dev.device_name,
                &dev.last_seen_ip,
            );
            render_action_button(
                format!("rem_revoke:{actual}"),
                "Revoke",
                ButtonVariant::Danger,
                RectF::new(dev_rect.x + 6.0 + inner_w - 76.0, dev_y + 1.0, 76.0, 21.0),
                palette,
                draw_list,
                &mut hits,
            );
        }
        draw_list.pop_clip();
        if has_scroll {
            draw_vertical_scrollbar(
                draw_list,
                RectF::from_ltrb(
                    dev_rect.right() - sb_w,
                    dev_rect.y + 1.0,
                    dev_rect.right() - 1.0,
                    dev_rect.bottom() - 1.0,
                ),
                self.paired_devices.len(),
                vis,
                off,
            );
        }

        if let Some(ref e) = self.error {
            draw_validation_banner(
                draw_list,
                RectF::new(x, content.bottom() - 26.0, w, 22.0),
                e,
                true,
            );
        } else if let Some(ref st) = self.status_message {
            draw_validation_banner(
                draw_list,
                RectF::new(x, content.bottom() - 26.0, w, 22.0),
                st,
                false,
            );
        }
        Ok(())
    }
}

fn build_qr_matrix(payload: &str) -> Vec<Vec<bool>> {
    if let Ok(qr) = QrCode::new(payload.as_bytes()) {
        let size = qr.width();
        (0..size)
            .map(|y| {
                (0..size)
                    .map(|x| qr[(x, y)] == qrcode::Color::Dark)
                    .collect()
            })
            .collect()
    } else if let Ok((width, flat)) = render_qr_matrix(payload)
        && width > 0
    {
        flat.chunks(width).map(|r| r.to_vec()).collect()
    } else {
        super::encode_qr_2d(payload)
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
    pub running: bool,
    pub active_request_id: Option<u64>,
    pub report: Option<NetworkDiagnosticsReport>,
    pub scroll_offset: usize,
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
        Self {
            adapters: Vec::new(),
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
            running: false,
            active_request_id: None,
            report: None,
            scroll_offset: 0,
        }
    }

    pub fn run_diagnostics_command(&mut self, request_id: u64) -> EngineCommand {
        self.running = true;
        self.active_request_id = Some(request_id);
        EngineCommand::RunNetworkDiagnostics { request_id }
    }

    pub fn apply_report(&mut self, request_id: u64, report: NetworkDiagnosticsReport) -> bool {
        if self.active_request_id.is_some() && self.active_request_id != Some(request_id) {
            return false;
        }
        self.running = false;
        self.active_request_id = None;
        self.dns_mode = report.dns_mode.clone();
        self.dns_endpoint = format!(
            "{} — {} ({} ms)",
            report.dns_provider,
            if report.dns_ok { "OK" } else { "FAIL" },
            report.dns_latency_ms
        );
        self.proxy_summary = report.proxy_mode.clone();
        self.bound_adapter = if report.bound_adapter.trim().is_empty() {
            "(Any / System Default Routing)".to_string()
        } else {
            report.bound_adapter.clone()
        };
        self.bridge_port = i32::from(report.bridge_port);
        self.bridge_listening = report.bridge_listening;
        self.adapters = report
            .adapters
            .iter()
            .map(|a| {
                let state = if a.is_up { "UP" } else { "DOWN" };
                let ips = if !a.ipv4_addrs.is_empty() {
                    a.ipv4_addrs.join(", ")
                } else if !a.ipv6_addrs.is_empty() {
                    a.ipv6_addrs.join(", ")
                } else {
                    "no IP".to_string()
                };
                format!("[{state}] {} ({ips})", a.display_label)
            })
            .collect();
        self.report = Some(report);
        self.scroll_offset = 0;
        true
    }

    pub fn scroll_by(&mut self, delta: isize) -> bool {
        let max_off = self.adapters.len().saturating_sub(6);
        let next = scroll_clamp(self.scroll_offset, max_off, delta);
        let changed = next != self.scroll_offset;
        self.scroll_offset = next;
        changed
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
            vec![
                Button::new(
                    "diag_run",
                    if self.running {
                        "Probing..."
                    } else {
                        "Run Diagnostics"
                    },
                    ButtonVariant::Primary,
                )
                .with_enabled(!self.running),
                Button::new("diag_close", "Close", ButtonVariant::Secondary),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 14.0;
        let w = content.width - 28.0;
        let mut y = content.y + 12.0;

        draw_kv_row(draw_list, x, y, w, "Bound Adapter:", &self.bound_adapter);
        y += 22.0;
        draw_kv_row(
            draw_list,
            x,
            y,
            w,
            "DNS Mode:",
            &format!("{} ({})", self.dns_mode, self.dns_endpoint),
        );
        y += 22.0;
        draw_kv_row(draw_list, x, y, w, "Proxy / VPN:", &self.proxy_summary);
        y += 22.0;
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
        y += 22.0;
        if let Some(ref rep) = self.report {
            draw_kv_row(
                draw_list,
                x,
                y,
                w,
                "LAN Web / CNL2:",
                &format!(
                    "Remote Web: {} (:{}) | Click'n'Load 2: {} (:{})",
                    if rep.remote_web_enabled { "On" } else { "Off" },
                    rep.remote_web_port,
                    if rep.cnl2_enabled { "On" } else { "Off" },
                    rep.cnl2_port
                ),
            );
            y += 22.0;
            if !rep.dns_detail.trim().is_empty() {
                draw_kv_row(draw_list, x, y, w, "DNS Probe Detail:", &rep.dns_detail);
                y += 22.0;
            }
        }
        y += 4.0;
        draw_kv_row(
            draw_list,
            x,
            y,
            w,
            "Live Network Adapters:",
            &format!("{} detected", self.adapters.len()),
        );
        y += 22.0;

        let list_rect = RectF::from_ltrb(x, y, x + w, (content.bottom() - 8.0).max(y + 50.0));
        draw_list.fill_rect(list_rect, ColorToken::BackgroundCard);
        draw_list.stroke_rect(list_rect, 1.0, ColorToken::Border);
        let row_h = 20.0;
        let vis = ((list_rect.height - 4.0).max(0.0) / row_h).floor().max(1.0) as usize;
        let off = self
            .scroll_offset
            .min(self.adapters.len().saturating_sub(vis));
        let has_scroll = self.adapters.len() > vis;
        let sb_w = if has_scroll { 8.0 } else { 0.0 };
        draw_list.push_clip(list_rect.inset(1.0, 1.0));
        if self.adapters.is_empty() {
            draw_list.draw_text(
                list_rect.inset(8.0, 8.0),
                if self.running {
                    "Running live DNS, port, and NIC diagnostics..."
                } else {
                    "Click 'Run Diagnostics' to probe live DNS, bridge, and network adapters."
                },
                TextDrawStyle::default().with_size(11.5),
                ColorToken::TextSecondary,
            );
        } else {
            for (i, line) in self.adapters.iter().skip(off).take(vis).enumerate() {
                let ry = list_rect.y + 2.0 + (i as f32) * row_h;
                draw_list.draw_text(
                    RectF::new(
                        list_rect.x + 8.0,
                        ry,
                        (list_rect.width - sb_w - 16.0).max(80.0),
                        row_h,
                    ),
                    line,
                    TextDrawStyle::default().with_size(11.5),
                    if line.starts_with("[UP]") {
                        ColorToken::AccentGreen
                    } else {
                        ColorToken::TextSecondary
                    },
                );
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
                self.adapters.len(),
                vis,
                off,
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct SpeedTestDialog {
    pub test_url_input: TextInput,
    pub connections: i32,
    pub running: bool,
    pub active_request_id: Option<u64>,
    pub last_download_mbps: Option<f64>,
    pub last_latency_ms: Option<u64>,
    pub server_label: String,
    pub status_text: String,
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
            active_request_id: None,
            last_download_mbps: None,
            last_latency_ms: None,
            server_label: String::new(),
            status_text: "Click 'Run Test' to benchmark download throughput and latency."
                .to_string(),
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

    pub fn start_test_command(&mut self, request_id: u64) -> Result<EngineCommand, String> {
        self.validate()?;
        self.running = true;
        self.active_request_id = Some(request_id);
        self.error = None;
        self.status_text = "Running live speed test...".to_string();
        Ok(EngineCommand::RunSpeedTest { request_id })
    }

    pub fn apply_test_completed(
        &mut self,
        request_id: u64,
        ok: bool,
        download_mbps: f64,
        latency_ms: u64,
        server_label: &str,
        error: Option<&str>,
    ) -> bool {
        if self.active_request_id.is_some() && self.active_request_id != Some(request_id) {
            return false;
        }
        self.running = false;
        self.active_request_id = None;
        self.server_label = server_label.to_string();
        if ok {
            self.last_download_mbps = Some(download_mbps);
            self.last_latency_ms = Some(latency_ms);
            let bps = (download_mbps * 1_000_000.0) / 8.0;
            self.sparkline.push_sample(bps);
            self.error = None;
            self.status_text = format!(
                "Completed: {:.2} Mbps ({:.2} MB/s) | Latency: {} ms | Server: {}",
                download_mbps,
                download_mbps / 8.0,
                latency_ms,
                server_label
            );
        } else {
            let msg = error.unwrap_or("Speed test failed").to_string();
            self.error = Some(msg.clone());
            self.status_text = msg;
        }
        true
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
                Button::new(
                    "spdt_start",
                    if self.running {
                        "Running..."
                    } else {
                        "Run Test"
                    },
                    ButtonVariant::Success,
                )
                .with_enabled(!self.running),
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
            RectF::new(x, content.y + 12.0, w, 26.0),
            palette,
            draw_list,
            &mut hits,
        );
        let speed_summary = match (self.last_download_mbps, self.last_latency_ms) {
            (Some(mbps), Some(lat)) => format!(
                "{mbps:.2} Mbps ({:.2} MB/s) | {lat} ms | {}",
                mbps / 8.0,
                self.server_label
            ),
            _ => self.status_text.clone(),
        };
        draw_kv_row(draw_list, x, content.y + 44.0, w, "Result:", &speed_summary);
        self.sparkline.build_draw_list(
            RectF::new(x, content.y + 72.0, w, (content.height - 116.0).max(80.0)),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum ChecksumToolTab {
    ChecksumVerifier = 0,
    SafeArchiveExtractor = 1,
}

type AsyncVerifyResult = Result<(Option<bool>, String), String>;

#[derive(Debug)]
pub struct ChecksumToolDialog {
    pub tabs: TabStrip,
    pub active_tab: ChecksumToolTab,
    pub file_path_input: TextInput,
    pub expected_digest_input: TextInput,
    pub algo_dropdown: Dropdown,
    pub result_text: String,
    pub verified: Option<bool>,
    pub verifying: bool,
    pub archive_path_input: TextInput,
    pub extract_dest_input: TextInput,
    pub archive_password_input: TextInput,
    pub subfolder_dropdown: Dropdown,
    pub delete_archive_after: Checkbox,
    pub extracting: bool,
    pub extract_request_id: Option<u64>,
    pub extract_status: String,
    pub error: Option<String>,
    verify_rx: Arc<Mutex<Option<mpsc::Receiver<AsyncVerifyResult>>>>,
}

impl Default for ChecksumToolDialog {
    fn default() -> Self {
        Self::new()
    }
}

impl ChecksumToolDialog {
    pub fn new() -> Self {
        let tabs = TabStrip::new(vec![
            TabItem::new("ck_tab_hash", "Checksum Verifier"),
            TabItem::new("ck_tab_extract", "Safe Archive Extractor"),
        ]);
        let algos = vec![
            "SHA-256".to_string(),
            "SHA-512".to_string(),
            "SHA-1".to_string(),
            "MD5".to_string(),
            "CRC32".to_string(),
        ];
        let subfolder_modes = vec![
            "Smart".to_string(),
            "Always".to_string(),
            "Never".to_string(),
        ];
        Self {
            tabs,
            active_tab: ChecksumToolTab::ChecksumVerifier,
            file_path_input: TextInput::new("ck_file").with_placeholder("Target file path"),
            expected_digest_input: TextInput::new("ck_expected")
                .with_placeholder("Optional expected hash (hex or algo:hex)"),
            algo_dropdown: Dropdown::new("ck_algo", algos),
            result_text: String::new(),
            verified: None,
            verifying: false,
            archive_path_input: TextInput::new("ck_arch_file")
                .with_placeholder("Archive path (.zip, .7z, .rar, .tar.gz)"),
            extract_dest_input: TextInput::new("ck_arch_dest")
                .with_placeholder("Destination folder (leave blank for archive folder)"),
            archive_password_input: TextInput::new("ck_arch_pass")
                .with_password_mode(true)
                .with_placeholder("Optional archive password"),
            subfolder_dropdown: Dropdown::new("ck_arch_sub", subfolder_modes),
            delete_archive_after: Checkbox::new(
                "ck_arch_del",
                "Delete archive after verified safe extraction",
                false,
            ),
            extracting: false,
            extract_request_id: None,
            extract_status:
                "Zip-Slip, symlink, reparse-point, and 200x zip-bomb protection active.".to_string(),
            error: None,
            verify_rx: Arc::new(Mutex::new(None)),
        }
    }

    pub fn select_tab(&mut self, tab: ChecksumToolTab) {
        self.active_tab = tab;
        let _ = self
            .tabs
            .select(tab as usize, RectF::new(0.0, 0.0, 620.0, 32.0));
    }

    pub fn open_extractor_mode(&mut self) {
        self.select_tab(ChecksumToolTab::SafeArchiveExtractor);
    }

    fn selected_algo(&self) -> ChecksumAlgo {
        match self.algo_dropdown.selected_index().unwrap_or(0) {
            1 => ChecksumAlgo::Sha512,
            2 => ChecksumAlgo::Sha1,
            3 => ChecksumAlgo::Md5,
            4 => ChecksumAlgo::Crc32,
            _ => ChecksumAlgo::Sha256,
        }
    }

    pub fn verify_file(&mut self) -> Result<String, String> {
        let path = self.file_path_input.text().trim().to_string();
        let exp = self.expected_digest_input.text().trim().to_string();
        let algo = self.selected_algo();
        match run_checksum_blocking(&path, &exp, algo) {
            Ok((verified, text)) => {
                self.verified = verified;
                self.result_text = text.clone();
                if verified == Some(false) {
                    Err(text)
                } else {
                    Ok(text)
                }
            }
            Err(err) => {
                self.verified = Some(false);
                self.result_text = err.clone();
                Err(err)
            }
        }
    }

    pub fn start_verify_async(&mut self) {
        if self.verifying {
            return;
        }
        let path = self.file_path_input.text().trim().to_string();
        let exp = self.expected_digest_input.text().trim().to_string();
        let algo = self.selected_algo();
        let (tx, rx) = mpsc::channel();
        if let Ok(mut guard) = self.verify_rx.lock() {
            *guard = Some(rx);
        }
        self.verifying = true;
        self.verified = None;
        self.result_text = format!(
            "Computing {} checksum in background...",
            algo.display_name()
        );
        let _ = std::thread::Builder::new()
            .name("mhs-checksum-tool".to_string())
            .spawn(move || {
                let res = run_checksum_blocking(&path, &exp, algo);
                let _ = tx.send(res);
            });
    }

    pub fn poll_verify_result(&mut self) -> bool {
        let received = {
            let Ok(mut guard) = self.verify_rx.lock() else {
                return false;
            };
            let Some(ref rx) = *guard else {
                return false;
            };
            match rx.try_recv() {
                Ok(res) => {
                    *guard = None;
                    Some(res)
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    *guard = None;
                    Some(Err("Checksum worker exited unexpectedly".to_string()))
                }
                Err(mpsc::TryRecvError::Empty) => None,
            }
        };
        let Some(outcome) = received else {
            return false;
        };
        self.verifying = false;
        match outcome {
            Ok((verified, text)) => {
                self.verified = verified;
                self.result_text = text;
            }
            Err(err) => {
                self.verified = Some(false);
                self.result_text = err;
            }
        }
        true
    }

    pub fn extract_archive_command(&mut self, request_id: u64) -> Result<EngineCommand, String> {
        let arch = self.archive_path_input.text().trim().to_string();
        let arch = if arch.is_empty() {
            self.file_path_input.text().trim().to_string()
        } else {
            arch
        };
        if arch.is_empty() || !Path::new(&arch).is_file() {
            let err = "Please select an existing archive file to extract.".to_string();
            self.extract_status = err.clone();
            self.error = Some(err.clone());
            return Err(err);
        }
        let dest_raw = self.extract_dest_input.text().trim();
        let dest_dir = if !dest_raw.is_empty() {
            dest_raw.to_string()
        } else {
            Path::new(&arch)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        let subfolder_mode = self
            .subfolder_dropdown
            .selected_text()
            .unwrap_or("Smart")
            .to_string();
        let password = (!self.archive_password_input.text().is_empty())
            .then(|| self.archive_password_input.text().to_string());
        self.extracting = true;
        self.extract_request_id = Some(request_id);
        self.error = None;
        self.extract_status =
            "Extracting archive safely (Zip-Slip & 200x Bomb protection active)...".to_string();
        Ok(EngineCommand::ExtractArchive {
            request_id,
            archive_path: arch,
            dest_dir,
            subfolder_mode,
            password,
            delete_archive: self.delete_archive_after.checked,
        })
    }

    pub fn apply_extract_completed(
        &mut self,
        request_id: u64,
        output_root: Option<&str>,
        extracted_files: usize,
        total_bytes: u64,
        error: Option<&str>,
    ) -> bool {
        if self.extract_request_id != Some(request_id) {
            return false;
        }
        self.extracting = false;
        self.extract_request_id = None;
        if let Some(err) = error {
            self.extract_status = format!("Archive extraction failed: {err}");
        } else {
            let root = output_root.unwrap_or("(destination)");
            self.extract_status = format!(
                "Extracted {extracted_files} file(s) ({}) safely to:\n{root}",
                format_bytes_compact(total_bytes as i64)
            );
        }
        true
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
        let footer = match self.active_tab {
            ChecksumToolTab::ChecksumVerifier => vec![
                Button::new(
                    "ck_run",
                    if self.verifying {
                        "Computing..."
                    } else {
                        "Compute / Verify"
                    },
                    ButtonVariant::Success,
                )
                .with_enabled(!self.verifying),
                Button::new("ck_close", "Close", ButtonVariant::Secondary),
            ],
            ChecksumToolTab::SafeArchiveExtractor => vec![
                Button::new(
                    "ck_extract",
                    if self.extracting {
                        "Extracting..."
                    } else {
                        "Safe Extract Archive"
                    },
                    ButtonVariant::Success,
                )
                .with_enabled(!self.extracting),
                Button::new("ck_close", "Close", ButtonVariant::Secondary),
            ],
        };
        let frame = ModalDialogFrame::new("Checksum Verifier & Safe Archive Extractor", footer);
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let tab_rect = RectF::new(content.x + 8.0, content.y + 4.0, content.width - 16.0, 32.0);
        render_tab_strip(&mut self.tabs, tab_rect, palette, draw_list, &mut hits)?;

        let x = content.x + 14.0;
        let w = content.width - 28.0;
        let mut y = tab_rect.bottom() + 12.0;

        match self.active_tab {
            ChecksumToolTab::ChecksumVerifier => {
                draw_field_label(draw_list, RectF::new(x, y, 96.0, 24.0), "Target File:");
                let browse_w = 84.0;
                let file_w = (w - 100.0 - browse_w - 6.0).max(120.0);
                render_text_input(
                    &self.file_path_input,
                    "ck_file",
                    RectF::new(x + 100.0, y, file_w, 24.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                render_action_button(
                    "ck_browse_file",
                    "Browse...",
                    ButtonVariant::Secondary,
                    RectF::new(x + 100.0 + file_w + 6.0, y, browse_w, 24.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                y += 32.0;

                let algo_rect = RectF::new(x, y, 136.0, 24.0);
                render_text_input(
                    &self.expected_digest_input,
                    "ck_expected",
                    RectF::new(x + 144.0, y, (w - 144.0).max(140.0), 24.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                y += 34.0;

                let out_rect =
                    RectF::from_ltrb(x, y, x + w, (content.bottom() - 10.0).max(y + 72.0));
                draw_list.fill_rounded_rect(out_rect, 6.0, ColorToken::BackgroundCard);
                draw_list.stroke_rounded_rect(
                    out_rect,
                    6.0,
                    1.0,
                    match self.verified {
                        Some(true) => ColorToken::AccentGreen,
                        Some(false) => ColorToken::AccentRed,
                        None => ColorToken::Border,
                    },
                );
                let display_text = if self.result_text.is_empty() {
                    "Select a file and click 'Compute / Verify' to calculate SHA-256 / SHA-512 / SHA-1 / MD5 / CRC32."
                } else {
                    &self.result_text
                };
                let wrapped = wrap_multiline_text(
                    display_text,
                    ((out_rect.width - 20.0) / 7.2).max(32.0) as usize,
                );
                draw_list.push_clip(out_rect.inset(4.0, 4.0));
                for (i, line) in wrapped.iter().enumerate() {
                    let ly = out_rect.y + 8.0 + (i as f32) * 18.0;
                    if ly + 18.0 > out_rect.bottom() {
                        break;
                    }
                    draw_list.draw_text(
                        RectF::new(out_rect.x + 10.0, ly, out_rect.width - 20.0, 18.0),
                        line,
                        TextDrawStyle::default().with_size(11.5).with_trim(false),
                        match self.verified {
                            Some(true) => ColorToken::AccentGreen,
                            Some(false) => ColorToken::AccentRed,
                            None => ColorToken::TextPrimary,
                        },
                    );
                }
                draw_list.pop_clip();

                render_dropdown(
                    &self.algo_dropdown,
                    "ck_algo",
                    algo_rect,
                    palette,
                    draw_list,
                    &mut hits,
                );
            }
            ChecksumToolTab::SafeArchiveExtractor => {
                let browse_w = 84.0;
                let inp_w = (w - 114.0 - browse_w - 6.0).max(120.0);

                draw_field_label(draw_list, RectF::new(x, y, 110.0, 24.0), "Archive File:");
                render_text_input(
                    &self.archive_path_input,
                    "ck_arch_file",
                    RectF::new(x + 114.0, y, inp_w, 24.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                render_action_button(
                    "ck_browse_arch",
                    "Browse...",
                    ButtonVariant::Secondary,
                    RectF::new(x + 114.0 + inp_w + 6.0, y, browse_w, 24.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                y += 30.0;

                draw_field_label(draw_list, RectF::new(x, y, 110.0, 24.0), "Destination:");
                render_text_input(
                    &self.extract_dest_input,
                    "ck_arch_dest",
                    RectF::new(x + 114.0, y, inp_w, 24.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                render_action_button(
                    "ck_browse_dest",
                    "Browse...",
                    ButtonVariant::Secondary,
                    RectF::new(x + 114.0 + inp_w + 6.0, y, browse_w, 24.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                y += 30.0;

                draw_field_label(
                    draw_list,
                    RectF::new(x, y, 110.0, 24.0),
                    "Subfolder / Pass:",
                );
                let sub_rect = RectF::new(x + 114.0, y, 130.0, 24.0);
                render_text_input(
                    &self.archive_password_input,
                    "ck_arch_pass",
                    RectF::new(x + 252.0, y, (w - 252.0).max(120.0), 24.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                y += 30.0;

                render_checkbox(
                    &self.delete_archive_after,
                    "ck_arch_del",
                    RectF::new(x, y, w, 22.0),
                    palette,
                    draw_list,
                    &mut hits,
                );
                y += 28.0;

                let st_rect =
                    RectF::from_ltrb(x, y, x + w, (content.bottom() - 10.0).max(y + 60.0));
                draw_list.fill_rounded_rect(st_rect, 6.0, ColorToken::BackgroundCard);
                draw_list.stroke_rounded_rect(st_rect, 6.0, 1.0, ColorToken::Border);
                let wrapped = wrap_multiline_text(
                    &self.extract_status,
                    ((st_rect.width - 20.0) / 7.2).max(32.0) as usize,
                );
                draw_list.push_clip(st_rect.inset(4.0, 4.0));
                for (i, line) in wrapped.iter().enumerate() {
                    let ly = st_rect.y + 8.0 + (i as f32) * 18.0;
                    if ly + 18.0 > st_rect.bottom() {
                        break;
                    }
                    draw_list.draw_text(
                        RectF::new(st_rect.x + 10.0, ly, st_rect.width - 20.0, 18.0),
                        line,
                        TextDrawStyle::default().with_size(11.5).with_trim(false),
                        if self.extract_status.starts_with("Archive extraction failed") {
                            ColorToken::AccentRed
                        } else if self.extract_status.starts_with("Extracted ") {
                            ColorToken::AccentGreen
                        } else {
                            ColorToken::TextPrimary
                        },
                    );
                }
                draw_list.pop_clip();

                render_dropdown(
                    &self.subfolder_dropdown,
                    "ck_arch_sub",
                    sub_rect,
                    palette,
                    draw_list,
                    &mut hits,
                );
            }
        }
        Ok(())
    }
}

fn run_checksum_blocking(
    path: &str,
    expected_raw: &str,
    selected_algo: ChecksumAlgo,
) -> AsyncVerifyResult {
    if path.is_empty() {
        return Err("File path is required".to_string());
    }
    let file = File::open(path).map_err(|e| format!("Cannot open {path}: {e}"))?;
    let exp = expected_raw.trim();
    if exp.is_empty() {
        let digest = compute_reader_checksum(file, selected_algo).map_err(|e| e.to_string())?;
        return Ok((
            None,
            format!(
                "File: {path}\nAlgorithm: {}\nDigest:\n{digest}",
                selected_algo.display_name()
            ),
        ));
    }
    let (algo, expected_hex) = if exp.contains(':') {
        let parsed = parse_expected_checksum(exp).map_err(|e| e.to_string())?;
        (parsed.algo, parsed.hex)
    } else {
        let clean = exp.to_ascii_lowercase();
        let expected_len = match selected_algo {
            ChecksumAlgo::Crc32 => 8,
            ChecksumAlgo::Md5 => 32,
            ChecksumAlgo::Sha1 => 40,
            ChecksumAlgo::Sha256 => 64,
            ChecksumAlgo::Sha512 => 128,
        };
        if clean.len() == expected_len && clean.chars().all(|c| c.is_ascii_hexdigit()) {
            (selected_algo, clean)
        } else {
            let parsed = parse_expected_checksum(exp).map_err(|e| e.to_string())?;
            (parsed.algo, parsed.hex)
        }
    };
    let digest = compute_reader_checksum(file, algo).map_err(|e| e.to_string())?;
    let ok = verify_hex_constant_time(&expected_hex, &digest);
    let text = if ok {
        format!(
            "MATCH VERIFIED ({})\nExpected: {expected_hex}\nActual:   {digest}",
            algo.display_name()
        )
    } else {
        format!(
            "MISMATCH ({})\nExpected: {expected_hex}\nActual:   {digest}",
            algo.display_name()
        )
    };
    Ok((Some(ok), text))
}

#[derive(Debug, Clone)]
pub struct CrashRecoveryDialog {
    pub unfinished_items: Vec<DownloadRowView>,
    pub crash_summary: String,
    pub dirty_marker_path: Option<String>,
    pub scroll_offset: usize,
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
            dirty_marker_path: None,
            scroll_offset: 0,
        }
    }

    pub fn with_summary(
        unfinished_items: Vec<DownloadRowView>,
        dirty_marker_path: String,
        summary: String,
    ) -> Self {
        let mut dlg = Self::new(unfinished_items);
        if !summary.trim().is_empty() {
            dlg.crash_summary = summary;
        }
        dlg.dirty_marker_path = (!dirty_marker_path.trim().is_empty()).then_some(dirty_marker_path);
        dlg
    }

    pub fn scroll_by(&mut self, delta: isize) -> bool {
        let max_off = self.unfinished_items.len().saturating_sub(8);
        let next = scroll_clamp(self.scroll_offset, max_off, delta);
        let changed = next != self.scroll_offset;
        self.scroll_offset = next;
        changed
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
            "Crash Recovery \u{2014} Unfinished Transfers",
            vec![
                Button::new("rec_resume", "Resume All", ButtonVariant::Success),
                Button::new("rec_dismiss", "Dismiss", ButtonVariant::Secondary),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 14.0;
        let w = content.width - 28.0;
        draw_list.draw_text(
            RectF::new(x, content.y + 12.0, w, 42.0),
            &self.crash_summary,
            TextDrawStyle::default()
                .with_size(12.0)
                .with_word_wrapping(true),
            ColorToken::TextPrimary,
        );
        let list_rect = RectF::from_ltrb(
            x,
            content.y + 60.0,
            x + w,
            (content.bottom() - 10.0).max(content.y + 120.0),
        );
        draw_list.fill_rect(list_rect, ColorToken::BackgroundCard);
        draw_list.stroke_rect(list_rect, 1.0, ColorToken::Border);
        let row_h = 20.0;
        let vis = ((list_rect.height - 4.0).max(0.0) / row_h).floor().max(1.0) as usize;
        let off = self
            .scroll_offset
            .min(self.unfinished_items.len().saturating_sub(vis));
        let has_scroll = self.unfinished_items.len() > vis;
        let sb_w = if has_scroll { 8.0 } else { 0.0 };
        let inner_w = (list_rect.width - sb_w - 12.0).max(80.0);
        draw_list.push_clip(list_rect.inset(1.0, 1.0));
        if self.unfinished_items.is_empty() {
            draw_list.draw_text(
                list_rect.inset(8.0, 8.0),
                "No unfinished downloads pending recovery.",
                TextDrawStyle::default().with_size(11.5),
                ColorToken::TextSecondary,
            );
        } else {
            for (i, item) in self.unfinished_items.iter().skip(off).take(vis).enumerate() {
                let ry = list_rect.y + 2.0 + (i as f32) * row_h;
                draw_kv_row(
                    draw_list,
                    list_rect.x + 6.0,
                    ry,
                    inner_w,
                    &item.file_name,
                    &format!(
                        "{:.1}% ({} / {}) — {}",
                        item.percent.clamp(0.0, 100.0),
                        format_bytes_compact(item.downloaded_bytes),
                        format_bytes_compact(item.total_bytes),
                        item.status_text
                    ),
                );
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
                self.unfinished_items.len(),
                vis,
                off,
            );
        }
        Ok(())
    }
}

fn scroll_clamp(cur: usize, max_off: usize, delta: isize) -> usize {
    if delta < 0 {
        cur.saturating_sub(delta.unsigned_abs()).min(max_off)
    } else {
        cur.saturating_add(delta as usize).min(max_off)
    }
}

fn wildcard_contains(haystack_lower: &str, pattern_lower: &str) -> bool {
    let trimmed = pattern_lower.trim().trim_matches('*');
    if trimmed.is_empty() {
        return true;
    }
    haystack_lower.contains(trimmed)
}

pub(crate) fn wrap_multiline_text(text: &str, max_chars_per_line: usize) -> Vec<String> {
    let cap = max_chars_per_line.max(16);
    let mut lines = Vec::new();
    for raw_line in text.replace("\r\n", "\n").split('\n') {
        if raw_line.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        for ch in raw_line.chars() {
            current.push(ch);
            if current.chars().count() >= cap {
                lines.push(std::mem::take(&mut current));
            }
        }
        if !current.is_empty() {
            lines.push(current);
        }
    }
    lines
}
