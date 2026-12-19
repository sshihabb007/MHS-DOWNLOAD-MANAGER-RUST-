use std::path::{Path, PathBuf};

use mhs_app::{
    AddDownloadRequest, DownloadRowView, EngineCommand, normalize_safe_capture_save_directory,
};
use mhs_core::error::MhsResult;
use mhs_core::models::{AppConfig, CategoryRule, DownloadStatus};
use mhs_core::path_safety::sanitize_file_name;

use crate::chrome_window::DEFAULT_CAPTION_HEIGHT_DIP;
use crate::font_cache::TextAlignment;
use crate::theme_runtime::{ColorToken, ThemePaletteRuntime};
use crate::widgets::{
    Button, ButtonVariant, Checkbox, DrawList, Dropdown, ModalDialogFrame, PointF, RectF,
    TextDrawStyle, TextInput, ThemeColor,
};

use super::{
    DialogHit, default_store_base_dir, draw_field_label, draw_validation_banner,
    format_bytes_compact, render_action_button, render_checkbox, render_dropdown,
    render_modal_frame_with_hits, render_text_input, validate_download_url, validate_http_only_url,
};

pub const FILE_INFO_WINDOW_WIDTH_DIP: f32 = 626.0;
pub const FILE_INFO_WINDOW_HEIGHT_DIP: f32 = 402.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddDownloadMode {
    AddUrl,
    EditDownload { id: String },
    FileInfoCapture,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DuplicateCheckResult {
    None,
    DuplicateActive {
        existing_id: String,
        file_name: String,
    },
    DuplicateCompleted {
        existing_id: String,
        file_name: String,
    },
    FileExistsOnDisk {
        full_path: PathBuf,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DuplicateResolution {
    #[default]
    None,
    Overwrite,
    RenameUnique,
}

#[derive(Debug, Clone)]
pub struct AddDownloadDialog {
    pub mode: AddDownloadMode,
    pub standalone: bool,
    pub url_input: TextInput,
    pub referer_input: TextInput,
    pub save_dir_input: TextInput,
    pub file_name_input: TextInput,
    pub description_input: TextInput,
    pub expected_checksum_input: TextInput,
    pub deferred_rename_input: TextInput,
    pub user_agent_input: TextInput,
    pub cookies_input: TextInput,
    pub proxy_override_input: TextInput,
    pub category_dropdown: Dropdown,
    pub queue_dropdown: Dropdown,
    pub max_connections: i32,
    pub use_auth: Checkbox,
    pub auth_user_input: TextInput,
    pub auth_pass_input: TextInput,
    pub scheduler_queued: Checkbox,
    pub incognito: Checkbox,
    pub auto_extract: Checkbox,
    pub bypass_debrid: Checkbox,
    pub remember_category_folder: Checkbox,
    pub validation_error: Option<String>,
    pub duplicate_notice: Option<String>,
    pub pending_duplicate: Option<DuplicateCheckResult>,
    pub duplicate_resolution: DuplicateResolution,
    pub preserved_capture: Option<AddDownloadRequest>,
    pub probe_request_id: Option<u64>,
    pub probing: bool,
    pub resume_supported: Option<bool>,
    pub total_bytes: i64,
    pub size_resume_badge: String,
    pub server_ip: String,
    pub server_country_code: String,
    pub is_hls_or_mux: bool,
    pub quality_badge: String,
    category_names: Vec<String>,
    queue_names: Vec<String>,
    store_base_dir: PathBuf,
    filename_manually_edited: bool,
    save_dir_manually_edited: bool,
}

impl AddDownloadDialog {
    pub fn new_add(cfg: &AppConfig, initial_url: Option<&str>, downloads_root: &Path) -> Self {
        let categories = effective_categories(cfg, downloads_root);
        let category_names: Vec<String> = categories.iter().map(|c| c.name.clone()).collect();
        let queue_names = effective_queue_names(cfg);

        let mut url_input =
            TextInput::new("add_url").with_placeholder("https://example.com/file.zip");
        if let Some(u) = initial_url {
            url_input.set_text(u);
        }

        let mut file_name_input = TextInput::new("add_filename").with_placeholder("download.bin");
        let inferred_name = initial_url
            .map(infer_filename_from_url)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "download.bin".to_string());
        file_name_input.set_text(&inferred_name);

        let default_dir_str = downloads_root.to_string_lossy().into_owned();
        let mut save_dir_input =
            TextInput::new("add_savedir").with_placeholder(default_dir_str.as_str());
        save_dir_input.set_text(default_dir_str);

        let mut user_agent_input = TextInput::new("add_ua");
        user_agent_input.set_text(&cfg.default_user_agent);

        let is_hls_or_mux = initial_url.is_some_and(is_hls_url);

        let mut dlg = Self {
            mode: AddDownloadMode::AddUrl,
            standalone: false,
            url_input,
            referer_input: TextInput::new("add_referer")
                .with_placeholder("Optional HTTP Referer URL"),
            save_dir_input,
            file_name_input,
            description_input: TextInput::new("add_desc").with_placeholder("Description / Notes"),
            expected_checksum_input: TextInput::new("add_checksum")
                .with_placeholder("Optional sha256:... / md5:..."),
            deferred_rename_input: TextInput::new("add_rename")
                .with_placeholder("Optional rename after completion"),
            user_agent_input,
            cookies_input: TextInput::new("add_cookies").with_placeholder("Optional Cookie header"),
            proxy_override_input: TextInput::new("add_proxy")
                .with_placeholder("Optional proxy override host:port"),
            category_dropdown: Dropdown::new("add_category", category_names.clone()),
            queue_dropdown: Dropdown::new("add_queue", queue_names.clone()),
            max_connections: cfg
                .default_max_connections
                .clamp(1, cfg.max_allowed_connections_cap()),
            use_auth: Checkbox::new("add_use_auth", "Use HTTP Basic Auth", false),
            auth_user_input: TextInput::new("add_auth_user").with_placeholder("Username"),
            auth_pass_input: TextInput::new("add_auth_pass")
                .with_password_mode(true)
                .with_placeholder("Password"),
            scheduler_queued: Checkbox::new(
                "add_queued",
                "Add to Scheduler Queue (start later)",
                false,
            ),
            incognito: Checkbox::new(
                "add_incognito",
                "Private / Incognito (strip cookies & history)",
                cfg.keep_private_downloads,
            ),
            auto_extract: Checkbox::new(
                "add_auto_extract",
                "Auto-extract archive on completion",
                cfg.auto_extract_archives,
            ),
            bypass_debrid: Checkbox::new("add_bypass_debrid", "Bypass Debrid", false),
            remember_category_folder: Checkbox::new(
                "add_remember_cat",
                "Change folder for \"General\" category on last selected",
                true,
            ),
            validation_error: None,
            duplicate_notice: None,
            pending_duplicate: None,
            duplicate_resolution: DuplicateResolution::None,
            preserved_capture: None,
            probe_request_id: None,
            probing: false,
            resume_supported: None,
            total_bytes: -1,
            size_resume_badge: "Size: Unknown   |   Resume capability: Unknown".to_string(),
            server_ip: String::new(),
            server_country_code: String::new(),
            is_hls_or_mux,
            quality_badge: String::new(),
            category_names,
            queue_names,
            store_base_dir: default_store_base_dir(),
            filename_manually_edited: false,
            save_dir_manually_edited: false,
        };
        dlg.url_input.set_focused(true);
        dlg.auto_match_category_and_path(cfg, downloads_root);
        dlg.refresh_size_resume_badge();
        dlg
    }

    /// Builds a standalone v1.2.4 `Download File Info` dialog (`626×402`) preserving all
    /// browser-extension capture metadata (cookies, headers, companion audio, quality label).
    pub fn from_capture_request(
        cfg: &AppConfig,
        req: &AddDownloadRequest,
        default_dir: &Path,
        probe_request_id: u64,
    ) -> Self {
        let mut dlg = Self::new_add(cfg, Some(req.url.trim()), default_dir);
        dlg.mode = AddDownloadMode::FileInfoCapture;
        dlg.standalone = true;
        dlg.preserved_capture = Some(req.clone());
        dlg.url_input.set_read_only(true);

        let resolved_name = resolve_capture_filename(req);
        if !resolved_name.is_empty() {
            dlg.file_name_input.set_text(&resolved_name);
        }

        if let Some(ref cat) = req.category
            && let Some(idx) = dlg
                .category_names
                .iter()
                .position(|c| c.eq_ignore_ascii_case(cat.trim()))
        {
            dlg.category_dropdown.select(Some(idx));
            let matched_label = dlg.selected_category().to_string();
            dlg.remember_category_folder.label =
                format!("Change folder for \"{matched_label}\" category on last selected");
        } else {
            dlg.auto_match_category_and_path(cfg, default_dir);
        }

        if let Some(ref dir) = req.save_directory
            && !dir.trim().is_empty()
        {
            dlg.apply_cli_overrides(Some(dir.trim()), None);
        }

        if let Some(ref q) = req.queue
            && let Some(q_idx) = dlg
                .queue_names
                .iter()
                .position(|name| name.eq_ignore_ascii_case(q.trim()))
        {
            dlg.queue_dropdown.select(Some(q_idx));
        }
        dlg.scheduler_queued.checked = !req.start_immediately;

        if let Some(ref referer) = req.referer
            && !referer.trim().is_empty()
        {
            dlg.referer_input.set_text(referer.trim());
        }
        if let Some(ref ua) = req.user_agent
            && !ua.trim().is_empty()
        {
            dlg.user_agent_input.set_text(ua.trim());
        }
        if let Some(ref cookies) = req.cookies
            && !cookies.trim().is_empty()
        {
            dlg.cookies_input.set_text(cookies.trim());
        }
        if let Some(ref proxy) = req.proxy_override
            && !proxy.trim().is_empty()
        {
            dlg.proxy_override_input.set_text(proxy.trim());
        }
        if let Some(ref cksum) = req.expected_checksum
            && !cksum.trim().is_empty()
        {
            dlg.expected_checksum_input.set_text(cksum.trim());
        }
        if let Some(ref def_ren) = req.deferred_rename
            && !def_ren.trim().is_empty()
        {
            dlg.deferred_rename_input.set_text(def_ren.trim());
        }
        if let Some(ref explicit_desc) = req.description
            && !explicit_desc.trim().is_empty()
        {
            dlg.description_input.set_text(explicit_desc.trim());
        } else if let Some(ref title) = req.tab_title
            && !title.trim().is_empty()
        {
            let mut desc = title.trim().to_string();
            if let Some(ref ql) = req.quality_label
                && !ql.trim().is_empty()
            {
                desc = format!("{desc} [{}]", ql.trim());
            }
            dlg.description_input.set_text(desc);
        } else if let Some(ref ql) = req.quality_label
            && !ql.trim().is_empty()
        {
            dlg.description_input
                .set_text(format!("Quality: {}", ql.trim()));
        }
        if let Some(ref u) = req.auth_user
            && !u.trim().is_empty()
        {
            dlg.use_auth.checked = true;
            dlg.auth_user_input.set_text(u.trim());
        }
        if let Some(ref p) = req.auth_password
            && !p.is_empty()
        {
            dlg.use_auth.checked = true;
            dlg.auth_pass_input.set_text(p);
        }
        if let Some(conns) = req.max_connections
            && conns > 0
        {
            dlg.max_connections = conns.clamp(1, cfg.max_allowed_connections_cap());
        }
        if let Some(ae) = req.auto_extract {
            dlg.auto_extract.checked = ae;
        }
        dlg.bypass_debrid.checked = req.bypass_debrid;
        dlg.incognito.checked = req.incognito || cfg.keep_private_downloads;
        dlg.is_hls_or_mux = is_hls_url(req.url.trim())
            || req
                .mime_type
                .as_deref()
                .is_some_and(|m| m.to_ascii_lowercase().contains("mpegurl"))
            || req
                .audio_url
                .as_deref()
                .is_some_and(|a| !a.trim().is_empty());
        if let Some(ref ql) = req.quality_label
            && !ql.trim().is_empty()
        {
            dlg.quality_badge = ql.trim().to_string();
        }

        let video_bytes = req.file_size.unwrap_or(-1);
        let audio_bytes = req.audio_size.unwrap_or(0).max(0);
        let total_bytes = if video_bytes > 0 {
            video_bytes.saturating_add(audio_bytes)
        } else {
            -1
        };
        let lower_url = req.url.trim().to_ascii_lowercase();
        let can_probe = lower_url.starts_with("http://") || lower_url.starts_with("https://");
        dlg.probe_request_id = (probe_request_id > 0).then_some(probe_request_id);
        dlg.probing = can_probe && (video_bytes <= 0 || probe_request_id > 0);
        dlg.resume_supported = req.resume_supported;
        dlg.total_bytes = total_bytes;
        dlg.url_input.set_focused(false);
        dlg.file_name_input.set_focused(true);
        dlg.refresh_size_resume_badge();
        dlg
    }

    pub fn try_autofill_from_clipboard(
        &mut self,
        clip_text: &str,
        cfg: &AppConfig,
        downloads_root: &Path,
    ) -> bool {
        if self.mode != AddDownloadMode::AddUrl || !self.url_input.text().trim().is_empty() {
            return false;
        }
        let first_line = clip_text.lines().next().unwrap_or("").trim();
        if first_line.is_empty() || validate_download_url(first_line).is_err() {
            return false;
        }
        self.url_input.set_text(first_line);
        self.filename_manually_edited = false;
        self.save_dir_manually_edited = false;
        self.is_hls_or_mux = is_hls_url(first_line);
        self.auto_match_category_and_path(cfg, downloads_root);
        self.refresh_size_resume_badge();
        true
    }

    pub fn on_url_or_filename_edited(&mut self, cfg: &AppConfig, downloads_root: &Path) {
        self.pending_duplicate = None;
        self.duplicate_resolution = DuplicateResolution::None;
        self.duplicate_notice = None;
        self.is_hls_or_mux = is_hls_url(self.url_input.text().trim())
            || self
                .preserved_capture
                .as_ref()
                .and_then(|c| c.audio_url.as_deref())
                .is_some_and(|a| !a.trim().is_empty());

        if matches!(self.mode, AddDownloadMode::EditDownload { .. }) {
            return;
        }
        if self.file_name_input.focused() {
            self.filename_manually_edited = !self.file_name_input.text().trim().is_empty();
        }
        if self.save_dir_input.focused() {
            self.save_dir_manually_edited = !self.save_dir_input.text().trim().is_empty();
        }
        if self.url_input.focused() && !self.filename_manually_edited {
            let inferred = infer_filename_from_url(self.url_input.text());
            if !inferred.is_empty() {
                self.file_name_input.set_text(sanitize_file_name(&inferred));
            }
        }
        self.rematch_category_respecting_manual(cfg, downloads_root);
        self.refresh_size_resume_badge();
    }

    pub fn is_magnet_source(&self) -> bool {
        self.url_input
            .text()
            .trim()
            .to_ascii_lowercase()
            .starts_with("magnet:?")
    }

    pub fn probe_command(&mut self, request_id: u64) -> Option<EngineCommand> {
        let url = self.url_input.text().trim().to_string();
        let lower = url.to_ascii_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://")) {
            return None;
        }
        self.probe_request_id = Some(request_id);
        self.probing = true;
        self.refresh_size_resume_badge();
        Some(EngineCommand::ProbeCaptureUrl {
            request_id,
            url,
            referer: self.referer_input.text().trim().to_string(),
            cookies: if self.incognito.checked {
                String::new()
            } else {
                self.cookies_input.text().trim().to_string()
            },
            user_agent: self.user_agent_input.text().trim().to_string(),
            origin: self
                .preserved_capture
                .as_ref()
                .and_then(|c| c.origin.clone())
                .unwrap_or_default(),
            omit_cookies: self.incognito.checked,
        })
    }

    /// Applies an asynchronous [`UiEvent::ProbeUrlResult`] matching `probe_request_id`.
    pub fn apply_probe_result(
        &mut self,
        request_id: u64,
        total_bytes: i64,
        resume_supported: bool,
        suggested_file_name: Option<&str>,
        error: Option<&str>,
    ) -> bool {
        if self.probe_request_id != Some(request_id) {
            return false;
        }
        self.probing = false;
        if error.is_none() {
            self.resume_supported = Some(resume_supported);
            let audio_bytes = self
                .preserved_capture
                .as_ref()
                .and_then(|c| c.audio_size)
                .unwrap_or(0)
                .max(0);
            if total_bytes > 0 {
                if let Some(ref mut cap) = self.preserved_capture {
                    cap.file_size = Some(total_bytes);
                }
                self.total_bytes = total_bytes.saturating_add(audio_bytes);
            }
            if let Some(suggested) = suggested_file_name.map(str::trim).filter(|s| !s.is_empty())
                && is_generic_capture_filename(self.file_name_input.text())
            {
                let safe = sanitize_file_name(suggested);
                if !safe.is_empty() {
                    self.file_name_input.set_text(&safe);
                }
            }
        }
        self.refresh_size_resume_badge();
        true
    }

    pub fn refresh_size_resume_badge(&mut self) {
        let size_text = if self.total_bytes > 0 {
            let audio_sz = self
                .preserved_capture
                .as_ref()
                .and_then(|c| c.audio_size)
                .unwrap_or(0)
                .max(0);
            if audio_sz > 0 {
                let video_sz = (self.total_bytes - audio_sz).max(0);
                format!(
                    "{} ({} + {} audio)",
                    format_bytes_compact(self.total_bytes),
                    format_bytes_compact(video_sz),
                    format_bytes_compact(audio_sz),
                )
            } else {
                format_bytes_compact(self.total_bytes)
            }
        } else if self.probing {
            "Probing...".to_string()
        } else {
            "Unknown".to_string()
        };

        let resume_text = match self.resume_supported {
            Some(true) => "Yes",
            Some(false) => "No",
            None if self.probing => "Probing...",
            None => "Unknown",
        };
        let mut badge = format!("Size: {size_text}   |   Resume capability: {resume_text}");
        if self.is_hls_or_mux {
            let tag = if !self.quality_badge.is_empty() {
                format!("HLS/MUX {}", self.quality_badge)
            } else {
                "HLS/MUX".to_string()
            };
            badge.push_str(&format!("   [{tag}]"));
        } else if !self.quality_badge.is_empty() {
            badge.push_str(&format!("   [{}]", self.quality_badge));
        }
        let cc = self.server_country_code.trim();
        let ip = self.server_ip.trim();
        if !cc.is_empty() {
            badge.push_str(&format!("   [{cc}]"));
        } else if !ip.is_empty() {
            badge.push_str(&format!("   [{ip}]"));
        }
        self.size_resume_badge = badge;
    }

    /// Returns a cloned [`AppConfig`] updating the selected category's `default_folder` when
    /// `remember_category_folder` is enabled and the path safely changed.
    pub fn maybe_updated_category_config(
        &self,
        cfg: &AppConfig,
        base_dir: &Path,
    ) -> Option<AppConfig> {
        if !self.remember_category_folder.checked {
            return None;
        }
        let raw_dir = self.save_dir_input.text().trim();
        if raw_dir.is_empty() {
            return None;
        }
        let safe_dir = normalize_safe_capture_save_directory(raw_dir, base_dir)?;
        let selected_cat = self.selected_category();
        let mut next = cfg.clone();
        if let Some(rule) = next
            .categories
            .iter_mut()
            .find(|c| c.name.eq_ignore_ascii_case(selected_cat))
            && !rule.default_folder.eq_ignore_ascii_case(&safe_dir)
        {
            rule.default_folder = safe_dir;
            return Some(next);
        }
        None
    }

    pub fn update_remember_folder_label(&mut self) {
        let cat = self.selected_category().to_string();
        self.remember_category_folder.label =
            format!("Change folder for \"{cat}\" category on last selected");
    }

    pub fn set_store_base_dir(&mut self, dir: PathBuf) {
        self.store_base_dir = dir;
    }

    pub fn apply_cli_overrides(&mut self, save_dir: Option<&str>, file_name: Option<&str>) {
        if let Some(name) = file_name.map(str::trim).filter(|s| !s.is_empty()) {
            self.file_name_input.set_text(name);
            self.filename_manually_edited = true;
        }
        if let Some(dir) = save_dir.map(str::trim).filter(|s| !s.is_empty()) {
            self.save_dir_manually_edited = true;
            match normalize_safe_capture_save_directory(dir, &self.store_base_dir) {
                Some(safe) => {
                    self.save_dir_input.set_text(&safe);
                    self.validation_error = None;
                }
                None => {
                    self.save_dir_input.set_text(dir);
                    self.validation_error = Some(format!(
                        "Save directory \"{dir}\" is invalid, unsafe, or protected"
                    ));
                }
            }
        }
    }

    pub fn new_edit(item: &DownloadRowView, cfg: &AppConfig) -> Self {
        let base_dir = PathBuf::from(&item.save_directory);
        let mut dlg = Self::new_add(cfg, Some(&item.url), &base_dir);
        dlg.mode = AddDownloadMode::EditDownload {
            id: item.id.clone(),
        };
        dlg.file_name_input.set_text(&item.file_name);
        dlg.save_dir_input.set_text(&item.save_directory);
        dlg.referer_input.set_text(&item.referer);
        dlg.description_input.set_text(&item.description);
        dlg.expected_checksum_input
            .set_text(&item.expected_checksum);
        dlg.deferred_rename_input
            .set_text(&item.deferred_rename_target);
        dlg.max_connections = item
            .max_connections
            .clamp(1, cfg.max_allowed_connections_cap());
        dlg.incognito.checked = item.is_private;
        dlg.auto_extract.checked = item.auto_extract;
        dlg.bypass_debrid.checked = item.bypass_debrid;
        if !item.auth_user.trim().is_empty() || !item.auth_password.is_empty() {
            dlg.use_auth.checked = true;
            dlg.auth_user_input.set_text(&item.auth_user);
            dlg.auth_pass_input.set_text(&item.auth_password);
        }
        dlg.total_bytes = item.total_bytes;
        dlg.resume_supported = Some(item.resume_supported);
        dlg.server_ip = item.server_ip.clone();
        dlg.server_country_code = item.server_country_code.clone();
        dlg.is_hls_or_mux = item.is_hls || is_hls_url(&item.url);
        dlg.filename_manually_edited = true;
        dlg.save_dir_manually_edited = true;
        if let Some(cat_idx) = dlg
            .category_names
            .iter()
            .position(|c| c.eq_ignore_ascii_case(&item.category_name))
        {
            dlg.category_dropdown.select(Some(cat_idx));
        }
        if let Some(q_idx) = dlg
            .queue_names
            .iter()
            .position(|q| q.eq_ignore_ascii_case(&item.queue_name))
        {
            dlg.queue_dropdown.select(Some(q_idx));
        }
        dlg.update_remember_folder_label();
        dlg.refresh_size_resume_badge();
        dlg
    }

    pub fn selected_category(&self) -> &str {
        self.category_dropdown.selected_text().unwrap_or("General")
    }

    pub fn selected_queue(&self) -> Option<&str> {
        let sel = self.queue_dropdown.selected_text()?;
        if sel == "(Direct)" || sel.trim().is_empty() {
            None
        } else {
            Some(sel)
        }
    }

    pub fn auto_match_category_and_path(&mut self, cfg: &AppConfig, base_dir: &Path) {
        let url_name = infer_filename_from_url(self.url_input.text());
        if !url_name.is_empty()
            && (self.file_name_input.text().is_empty()
                || self.file_name_input.text() == "download.bin")
        {
            self.file_name_input.set_text(&url_name);
        }
        self.save_dir_manually_edited = false;
        self.rematch_category_respecting_manual(cfg, base_dir);
    }

    fn rematch_category_respecting_manual(&mut self, cfg: &AppConfig, base_dir: &Path) {
        let categories = effective_categories(cfg, base_dir);
        let probe_name = if self.is_magnet_source() {
            "download.torrent"
        } else {
            self.file_name_input.text()
        };
        let ext = Path::new(probe_name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");

        let matched = categories
            .iter()
            .find(|c| c.matches_extension(ext))
            .or_else(|| categories.first())
            .cloned();

        if let Some(rule) = matched {
            if let Some(idx) = self
                .category_names
                .iter()
                .position(|n| n.eq_ignore_ascii_case(&rule.name))
            {
                self.category_dropdown.select(Some(idx));
            }
            self.remember_category_folder.checked = rule.remember_last_save_path;
            self.remember_category_folder.label = format!(
                "Change folder for \"{}\" category on last selected",
                rule.name
            );
            if !self.save_dir_manually_edited {
                let raw_folder = rule.default_folder.trim();
                if !raw_folder.is_empty()
                    && let Some(normalized) =
                        normalize_safe_capture_save_directory(raw_folder, &self.store_base_dir)
                {
                    self.save_dir_input.set_text(&normalized);
                }
            }
        }
    }

    pub fn check_duplicate(&mut self, items: &[DownloadRowView]) -> DuplicateCheckResult {
        let needle = self.url_input.text().trim();
        if let Some(existing) = items
            .iter()
            .find(|it| !needle.is_empty() && it.url.trim().eq_ignore_ascii_case(needle))
        {
            let res = if existing.status == DownloadStatus::Completed {
                DuplicateCheckResult::DuplicateCompleted {
                    existing_id: existing.id.clone(),
                    file_name: existing.file_name.clone(),
                }
            } else {
                DuplicateCheckResult::DuplicateActive {
                    existing_id: existing.id.clone(),
                    file_name: existing.file_name.clone(),
                }
            };
            self.duplicate_notice = Some(format!("Duplicate URL matches {}", existing.file_name));
            return res;
        }

        let dir = self.save_dir_input.text().trim();
        let file = self.file_name_input.text().trim();
        if !dir.is_empty() && !file.is_empty() {
            let full = Path::new(dir).join(file);
            if full.exists() {
                self.duplicate_notice = Some(format!("File already exists: {}", full.display()));
                return DuplicateCheckResult::FileExistsOnDisk { full_path: full };
            }
        }
        self.duplicate_notice = None;
        DuplicateCheckResult::None
    }

    pub fn has_pending_duplicate(&self) -> bool {
        self.pending_duplicate.is_some()
    }

    pub fn prepare_submit_with_duplicate_check(
        &mut self,
        items: &[DownloadRowView],
        cfg: &AppConfig,
    ) -> Option<DuplicateCheckResult> {
        if matches!(self.mode, AddDownloadMode::EditDownload { .. })
            || self.duplicate_resolution != DuplicateResolution::None
        {
            return None;
        }
        let dup = self.check_duplicate(items);
        match dup {
            DuplicateCheckResult::None => None,
            DuplicateCheckResult::FileExistsOnDisk { .. } => {
                if cfg.duplicate_file_mode == 0 {
                    self.resolve_duplicate_unique();
                    None
                } else if cfg.duplicate_file_mode == 1 {
                    self.resolve_duplicate_overwrite();
                    None
                } else {
                    self.pending_duplicate = Some(dup.clone());
                    Some(dup)
                }
            }
            DuplicateCheckResult::DuplicateActive { .. }
            | DuplicateCheckResult::DuplicateCompleted { .. } => {
                self.pending_duplicate = Some(dup.clone());
                Some(dup)
            }
        }
    }

    pub fn resolve_duplicate_overwrite(&mut self) {
        self.duplicate_resolution = DuplicateResolution::Overwrite;
        self.pending_duplicate = None;
        self.duplicate_notice = Some("Overwrite confirmed for existing target.".to_string());
    }

    pub fn resolve_duplicate_unique(&mut self) {
        let dir = self.save_dir_input.text().trim().to_string();
        let cur_name = self.file_name_input.text().trim().to_string();
        let unique = generate_unique_filename(&dir, &cur_name);
        self.file_name_input.set_text(&unique);
        self.filename_manually_edited = true;
        self.duplicate_resolution = DuplicateResolution::RenameUnique;
        self.pending_duplicate = None;
        self.duplicate_notice = Some(format!("Renamed to unique file: {unique}"));
    }

    pub fn cancel_duplicate_prompt(&mut self) {
        self.pending_duplicate = None;
        self.duplicate_resolution = DuplicateResolution::None;
    }

    pub fn validate(&mut self, cfg: &AppConfig) -> Result<(), String> {
        if let Err(err) = validate_download_url(self.url_input.text()) {
            self.validation_error = Some(err.clone());
            return Err(err);
        }
        let referer = self.referer_input.text().trim();
        if !referer.is_empty()
            && let Err(err) = validate_http_only_url(referer)
        {
            self.validation_error = Some(format!("Referer: {err}"));
            return Err(err);
        }
        let cap = cfg.max_allowed_connections_cap();
        if self.max_connections < 1 || self.max_connections > cap {
            let msg = format!("Max connections must be in 1..={cap}");
            self.validation_error = Some(msg.clone());
            return Err(msg);
        }
        let proxy_ov = self.proxy_override_input.text().trim();
        if !proxy_ov.is_empty() && !proxy_ov.contains(':') {
            let msg = "Proxy override must be host:port".to_string();
            self.validation_error = Some(msg.clone());
            return Err(msg);
        }
        let raw_dir = self.save_dir_input.text().trim();
        if !raw_dir.is_empty()
            && normalize_safe_capture_save_directory(raw_dir, &self.store_base_dir).is_none()
        {
            let msg = format!("Save directory \"{raw_dir}\" is invalid, unsafe, or protected");
            self.validation_error = Some(msg.clone());
            return Err(msg);
        }
        self.validation_error = None;
        Ok(())
    }

    pub fn to_engine_command(
        &mut self,
        start_immediately: bool,
        cfg: &AppConfig,
        base_dir: &Path,
    ) -> Result<EngineCommand, String> {
        self.store_base_dir = base_dir.to_path_buf();
        self.validate(cfg)?;
        let validated_url = validate_download_url(self.url_input.text())?;
        let referer = non_empty_trimmed(self.referer_input.text());
        let base = self.preserved_capture.clone().unwrap_or_default();
        let omit_cookies = self.incognito.checked || base.omit_cookies;
        let cookies = if omit_cookies {
            None
        } else {
            non_empty_trimmed(self.cookies_input.text()).or(base.cookies)
        };

        if let AddDownloadMode::EditDownload { ref id } = self.mode {
            let resume_now = start_immediately && !self.scheduler_queued.checked;
            return Ok(EngineCommand::RefreshDownloadAddress {
                id: id.clone(),
                new_url: validated_url,
                new_referer: referer,
                new_cookies: cookies,
                resume_now,
            });
        }

        let raw_dir = self.save_dir_input.text().trim();
        let safe_dir = if raw_dir.is_empty() {
            None
        } else {
            match normalize_safe_capture_save_directory(raw_dir, base_dir) {
                Some(safe) => Some(safe),
                None => {
                    let msg =
                        format!("Save directory \"{raw_dir}\" is invalid, unsafe, or protected");
                    self.validation_error = Some(msg.clone());
                    return Err(msg);
                }
            }
        };

        let file_name = non_empty_trimmed(self.file_name_input.text());
        let ua = non_empty_trimmed(self.user_agent_input.text());
        let description = non_empty_trimmed(self.description_input.text()).or(base.description);
        let proxy_override =
            non_empty_trimmed(self.proxy_override_input.text()).or(base.proxy_override);
        let expected_checksum =
            non_empty_trimmed(self.expected_checksum_input.text()).or(base.expected_checksum);
        let deferred_rename =
            non_empty_trimmed(self.deferred_rename_input.text()).or(base.deferred_rename);
        let auth_user = if self.use_auth.checked {
            non_empty_trimmed(self.auth_user_input.text()).or(base.auth_user)
        } else {
            base.auth_user
        };
        let auth_password = if self.use_auth.checked {
            non_empty_trimmed(self.auth_pass_input.text()).or(base.auth_password)
        } else {
            base.auth_password
        };

        let will_start = start_immediately && !self.scheduler_queued.checked;
        let queue = if let Some(q) = self.selected_queue() {
            Some(q.to_string())
        } else if !will_start {
            Some("Main Download Queue".to_string())
        } else {
            None
        };

        let resolved_file_size = match base.file_size {
            Some(sz) if sz > 0 => Some(sz),
            _ if self.total_bytes > 0 => {
                let audio = base.audio_size.unwrap_or(0).max(0);
                let video_only = self.total_bytes.saturating_sub(audio);
                (video_only > 0).then_some(video_only)
            }
            other => other,
        };

        Ok(EngineCommand::add_download(AddDownloadRequest {
            url: validated_url,
            file_name: file_name.or(base.file_name),
            save_directory: safe_dir,
            category: Some(self.selected_category().to_string()),
            queue,
            referer: referer.or(base.referer),
            cookies,
            user_agent: ua.or(base.user_agent),
            origin: base.origin,
            omit_cookies,
            mime_type: base.mime_type,
            file_size: resolved_file_size,
            tab_title: base.tab_title,
            audio_url: base.audio_url,
            audio_size: base.audio_size,
            tab_id: base.tab_id,
            quality_label: base.quality_label,
            post_body: base.post_body,
            expected_checksum,
            deferred_rename,
            incognito: self.incognito.checked,
            kind: base.kind,
            format_selector: base.format_selector,
            audio_only: base.audio_only,
            limit_kb: base.limit_kb,
            start_immediately: will_start,
            silent_mode: false,
            open_progress_popup: will_start,
            exit_when_done: base.exit_when_done,
            keep_seeding: base.keep_seeding,
            sequential: base.sequential,
            create_subfolder: base.create_subfolder,
            selected_torrent_files: base.selected_torrent_files,
            auto_extract: Some(self.auto_extract.checked),
            archive_password: base.archive_password,
            auth_user,
            auth_password,
            max_connections: Some(self.max_connections),
            resume_supported: self.resume_supported.or(base.resume_supported),
            description,
            bypass_debrid: self.bypass_debrid.checked || base.bypass_debrid,
            proxy_override,
            use_debrid_for_torrent: base.use_debrid_for_torrent,
            subtitle_languages: base.subtitle_languages,
            embed_subtitles: base.embed_subtitles,
            embed_chapters: base.embed_chapters,
            audio_extract_format: base.audio_extract_format,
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
        if self.standalone || self.mode == AddDownloadMode::FileInfoCapture {
            return self.render_file_info_v124(bounds, palette, draw_list, hits);
        }
        let is_edit = matches!(self.mode, AddDownloadMode::EditDownload { .. });
        let title = match &self.mode {
            AddDownloadMode::AddUrl => "Add New Download",
            AddDownloadMode::EditDownload { .. } => "Refresh Download Address",
            AddDownloadMode::FileInfoCapture => "Download File Info",
        };
        let frame = ModalDialogFrame::new(
            title,
            vec![
                Button::new(
                    "add_queue",
                    if is_edit {
                        "Save Address"
                    } else {
                        "Add to Queue"
                    },
                    ButtonVariant::Secondary,
                ),
                Button::new(
                    "add_start",
                    if is_edit {
                        "Refresh & Resume"
                    } else {
                        "Start Download"
                    },
                    ButtonVariant::Success,
                ),
                Button::new("add_cancel", "Cancel", ButtonVariant::Secondary),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x_lbl = content.x + 14.0;
        let x_val = content.x + 136.0;
        let w_val = (content.width - 150.0).max(160.0);
        let half_w = ((w_val - 8.0) * 0.5).max(80.0);
        let mut y = content.y + 10.0;

        draw_field_label(
            draw_list,
            RectF::new(x_lbl, y, 118.0, 24.0),
            "Address (URL):",
        );
        let probe_w = 74.0;
        let url_w = (w_val - probe_w - 6.0).max(120.0);
        render_text_input(
            &self.url_input,
            "add_url",
            RectF::new(x_val, y, url_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "add_probe",
            if self.probing { "..." } else { "Probe" },
            ButtonVariant::Secondary,
            RectF::new(x_val + url_w + 6.0, y, probe_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 30.0;

        draw_field_label(
            draw_list,
            RectF::new(x_lbl, y, 118.0, 24.0),
            "Save Directory:",
        );
        let browse_w = 82.0;
        let dir_w = (w_val - browse_w - 6.0).max(120.0);
        render_text_input(
            &self.save_dir_input,
            "add_savedir",
            RectF::new(x_val, y, dir_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "add_browse",
            "Browse...",
            ButtonVariant::Secondary,
            RectF::new(x_val + dir_w + 6.0, y, browse_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 30.0;

        draw_field_label(
            draw_list,
            RectF::new(x_lbl, y, 118.0, 24.0),
            "File / Rename:",
        );
        render_text_input(
            &self.file_name_input,
            "add_filename",
            RectF::new(x_val, y, half_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_text_input(
            &self.deferred_rename_input,
            "add_rename",
            RectF::new(x_val + half_w + 8.0, y, half_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 30.0;

        draw_field_label(
            draw_list,
            RectF::new(x_lbl, y, 118.0, 24.0),
            "Category / Queue:",
        );
        let cat_rect = RectF::new(x_val, y, half_w, 24.0);
        let queue_rect = RectF::new(x_val + half_w + 8.0, y, half_w, 24.0);
        y += 30.0;

        draw_field_label(draw_list, RectF::new(x_lbl, y, 118.0, 24.0), "Description:");
        render_text_input(
            &self.description_input,
            "add_desc",
            RectF::new(x_val, y, w_val, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 30.0;

        draw_field_label(
            draw_list,
            RectF::new(x_lbl, y, 118.0, 24.0),
            "Referer / Proxy:",
        );
        render_text_input(
            &self.referer_input,
            "add_referer",
            RectF::new(x_val, y, half_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_text_input(
            &self.proxy_override_input,
            "add_proxy",
            RectF::new(x_val + half_w + 8.0, y, half_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 30.0;

        draw_field_label(
            draw_list,
            RectF::new(x_lbl, y, 118.0, 24.0),
            "Cookies / Hash:",
        );
        render_text_input(
            &self.cookies_input,
            "add_cookies",
            RectF::new(x_val, y, half_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_text_input(
            &self.expected_checksum_input,
            "add_checksum",
            RectF::new(x_val + half_w + 8.0, y, half_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 30.0;

        let badge_rect = RectF::new(x_lbl, y, content.width - 28.0, 24.0);
        draw_list.fill_rounded_rect(badge_rect, 4.0, ColorToken::BackgroundCard);
        draw_list.stroke_rounded_rect(badge_rect, 4.0, 1.0, ColorToken::Border);
        draw_list.draw_text(
            badge_rect.inset(8.0, 0.0),
            &self.size_resume_badge,
            TextDrawStyle::default()
                .with_size(11.0)
                .with_weight(600)
                .with_alignment(TextAlignment::Leading),
            if self.probing {
                ColorToken::AccentCyan
            } else if self.resume_supported == Some(true) {
                ColorToken::AccentGreen
            } else {
                ColorToken::TextSecondary
            },
        );
        y += 28.0;

        render_checkbox(
            &self.use_auth,
            "add_use_auth",
            RectF::new(x_lbl, y, 180.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        draw_list.draw_text(
            RectF::new(x_lbl + 190.0, y, 150.0, 22.0),
            &format!("Max Connections: {}", self.max_connections),
            TextDrawStyle::default()
                .with_size(12.0)
                .with_alignment(TextAlignment::Leading),
            ColorToken::TextSecondary,
        );
        render_action_button(
            "add_conn_dec",
            "-",
            ButtonVariant::Secondary,
            RectF::new(x_lbl + 344.0, y, 28.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "add_conn_inc",
            "+",
            ButtonVariant::Secondary,
            RectF::new(x_lbl + 378.0, y, 28.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 26.0;

        if self.use_auth.checked {
            render_text_input(
                &self.auth_user_input,
                "add_auth_user",
                RectF::new(x_val, y, half_w, 24.0),
                palette,
                draw_list,
                &mut hits,
            );
            render_text_input(
                &self.auth_pass_input,
                "add_auth_pass",
                RectF::new(x_val + half_w + 8.0, y, half_w, 24.0),
                palette,
                draw_list,
                &mut hits,
            );
            y += 28.0;
        }

        render_checkbox(
            &self.scheduler_queued,
            "add_queued",
            RectF::new(x_lbl, y, 260.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_checkbox(
            &self.incognito,
            "add_incognito",
            RectF::new(x_lbl + 270.0, y, 270.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 24.0;

        render_checkbox(
            &self.auto_extract,
            "add_auto_extract",
            RectF::new(x_lbl, y, 260.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_checkbox(
            &self.bypass_debrid,
            "add_bypass_debrid",
            RectF::new(x_lbl + 270.0, y, 270.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );

        render_dropdown(
            &self.category_dropdown,
            "add_category",
            cat_rect,
            palette,
            draw_list,
            &mut hits,
        );
        render_dropdown(
            &self.queue_dropdown,
            "add_queue",
            queue_rect,
            palette,
            draw_list,
            &mut hits,
        );

        let banner_rect = RectF::new(x_lbl, content.bottom() - 32.0, content.width - 28.0, 26.0);
        if self.pending_duplicate.is_some() {
            self.draw_duplicate_prompt_strip(banner_rect, palette, draw_list, &mut hits);
        } else if let Some(ref msg) = self.validation_error {
            draw_validation_banner(draw_list, banner_rect, msg, true);
        } else if let Some(ref dup) = self.duplicate_notice {
            draw_validation_banner(draw_list, banner_rect, dup, false);
        }

        Ok(())
    }

    /// Exact v1.2.4 `MehediDownloadFileInfoForm` layout (`626×402`).
    fn render_file_info_v124(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        mut hits: Option<&mut Vec<DialogHit>>,
    ) -> MhsResult<()> {
        let content = if self.standalone {
            let top = bounds.y + DEFAULT_CAPTION_HEIGHT_DIP;
            RectF::from_ltrb(
                bounds.x + 1.0,
                top,
                bounds.right() - 1.0,
                bounds.bottom() - 1.0,
            )
        } else {
            let frame = ModalDialogFrame::new(
                "Download File Info",
                vec![
                    Button::new("add_later", "Download Later", ButtonVariant::Secondary)
                        .with_width(138.0),
                    Button::new("add_start", "Start Download", ButtonVariant::Success)
                        .with_width(155.0),
                    Button::new("add_cancel", "Cancel", ButtonVariant::Secondary).with_width(110.0),
                ],
            );
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?.0
        };

        let x_lbl = content.x + 16.0;
        let x_val = content.x + 124.0;
        let w_val = (content.right() - 16.0 - x_val).max(180.0);
        let half_w = ((w_val - 8.0) * 0.5).max(80.0);
        let mut y = content.y + 10.0;

        draw_field_label(draw_list, RectF::new(x_lbl, y, 102.0, 24.0), "URL:");
        render_text_input(
            &self.url_input,
            "add_url",
            RectF::new(x_val, y, w_val, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 30.0;

        draw_field_label(draw_list, RectF::new(x_lbl, y, 102.0, 24.0), "File Name:");
        render_text_input(
            &self.file_name_input,
            "add_filename",
            RectF::new(x_val, y, w_val, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 30.0;

        draw_field_label(draw_list, RectF::new(x_lbl, y, 102.0, 24.0), "Save As:");
        let browse_w = 82.0;
        let dir_w = (w_val - browse_w - 8.0).max(120.0);
        render_text_input(
            &self.save_dir_input,
            "add_savedir",
            RectF::new(x_val, y, dir_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "add_browse",
            "Browse...",
            ButtonVariant::Secondary,
            RectF::new(x_val + dir_w + 8.0, y, browse_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 30.0;

        draw_field_label(draw_list, RectF::new(x_lbl, y, 102.0, 24.0), "Category:");
        let cat_rect = RectF::new(x_val, y, half_w, 24.0);
        let queue_rect = RectF::new(x_val + half_w + 8.0, y, half_w, 24.0);
        y += 28.0;

        render_checkbox(
            &self.remember_category_folder,
            "add_remember_cat",
            RectF::new(x_val, y, w_val, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 26.0;

        let info_rect = RectF::new(x_lbl, y, (content.right() - 16.0 - x_lbl).max(200.0), 34.0);
        draw_list.fill_rounded_rect(info_rect, 5.0, ColorToken::BackgroundCard);
        draw_list.stroke_rounded_rect(info_rect, 5.0, 1.0, ColorToken::Border);
        draw_list.draw_text(
            RectF::new(
                info_rect.x + 10.0,
                info_rect.y,
                (info_rect.width - 178.0).max(120.0),
                info_rect.height,
            ),
            &self.size_resume_badge,
            TextDrawStyle::default()
                .with_size(11.0)
                .with_weight(600)
                .with_alignment(TextAlignment::Leading),
            if self.probing {
                ColorToken::AccentCyan
            } else if self.resume_supported == Some(true) {
                ColorToken::AccentGreen
            } else {
                ColorToken::TextPrimary
            },
        );
        draw_list.draw_text(
            RectF::new(
                info_rect.right() - 164.0,
                info_rect.y,
                92.0,
                info_rect.height,
            ),
            &format!("Conns: {}", self.max_connections),
            TextDrawStyle::default()
                .with_size(11.5)
                .with_alignment(TextAlignment::Trailing),
            ColorToken::TextSecondary,
        );
        render_action_button(
            "add_conn_dec",
            "-",
            ButtonVariant::Secondary,
            RectF::new(info_rect.right() - 64.0, info_rect.y + 6.0, 26.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "add_conn_inc",
            "+",
            ButtonVariant::Secondary,
            RectF::new(info_rect.right() - 34.0, info_rect.y + 6.0, 26.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 40.0;

        draw_field_label(draw_list, RectF::new(x_lbl, y, 102.0, 24.0), "Description:");
        render_text_input(
            &self.description_input,
            "add_desc",
            RectF::new(x_val, y, w_val, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 29.0;

        draw_field_label(
            draw_list,
            RectF::new(x_lbl, y, 102.0, 24.0),
            "Referer / Hash:",
        );
        render_text_input(
            &self.referer_input,
            "add_referer",
            RectF::new(x_val, y, half_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_text_input(
            &self.expected_checksum_input,
            "add_checksum",
            RectF::new(x_val + half_w + 8.0, y, half_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 28.0;

        let chk_w = ((info_rect.width - 12.0) / 3.0).max(120.0);
        render_checkbox(
            &self.incognito,
            "add_incognito",
            RectF::new(x_lbl, y, chk_w, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_checkbox(
            &self.auto_extract,
            "add_auto_extract",
            RectF::new(x_lbl + chk_w + 6.0, y, chk_w, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_checkbox(
            &self.bypass_debrid,
            "add_bypass_debrid",
            RectF::new(x_lbl + (chk_w + 6.0) * 2.0, y, chk_w, 22.0),
            palette,
            draw_list,
            &mut hits,
        );

        let banner_y = if self.standalone {
            content.bottom() - 72.0
        } else {
            content.bottom() - 28.0
        };
        let banner_rect = RectF::new(x_lbl, banner_y, info_rect.width, 24.0);
        if self.pending_duplicate.is_some() {
            self.draw_duplicate_prompt_strip(banner_rect, palette, draw_list, &mut hits);
        } else if let Some(ref msg) = self.validation_error {
            draw_validation_banner(draw_list, banner_rect, msg, true);
        } else if let Some(ref dup) = self.duplicate_notice {
            draw_validation_banner(draw_list, banner_rect, dup, false);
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
            let cancel_rect = RectF::new(content.right() - 126.0, btn_y, 110.0, 32.0);
            let start_rect = RectF::new(cancel_rect.x - 12.0 - 155.0, btn_y, 155.0, 32.0);
            let later_rect = RectF::new(start_rect.x - 10.0 - 138.0, btn_y, 138.0, 32.0);

            for (id, label, variant, rect) in [
                (
                    "add_later",
                    "Download Later",
                    ButtonVariant::Secondary,
                    later_rect,
                ),
                (
                    "add_start",
                    "Start Download",
                    ButtonVariant::Success,
                    start_rect,
                ),
                (
                    "add_cancel",
                    "Cancel",
                    ButtonVariant::Secondary,
                    cancel_rect,
                ),
            ] {
                let btn = Button::new(id, label, variant);
                btn.build_draw_list(rect, palette, draw_list);
                super::record_hit(
                    &mut hits,
                    rect,
                    super::DialogHitTarget::FooterButton(id.to_string()),
                );
            }
        }

        render_dropdown(
            &self.category_dropdown,
            "add_category",
            cat_rect,
            palette,
            draw_list,
            &mut hits,
        );
        render_dropdown(
            &self.queue_dropdown,
            "add_queue",
            queue_rect,
            palette,
            draw_list,
            &mut hits,
        );

        Ok(())
    }

    fn draw_duplicate_prompt_strip(
        &self,
        rect: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        hits: &mut Option<&mut Vec<DialogHit>>,
    ) {
        draw_list.fill_rounded_rect(
            rect,
            5.0,
            ThemeColor::with_alpha(ColorToken::AccentAmber, 0.16),
        );
        draw_list.stroke_rounded_rect(rect, 5.0, 1.0, ColorToken::AccentAmber);
        let msg = self
            .duplicate_notice
            .as_deref()
            .unwrap_or("Duplicate detected");
        let btns_w = 248.0;
        draw_list.draw_text(
            RectF::new(
                rect.x + 8.0,
                rect.y,
                (rect.width - btns_w - 14.0).max(80.0),
                rect.height,
            ),
            msg,
            TextDrawStyle::default()
                .with_size(11.0)
                .with_weight(600)
                .with_alignment(TextAlignment::Leading),
            ColorToken::AccentAmber,
        );
        let bx = (rect.right() - btns_w - 4.0).max(rect.x + 80.0);
        let by = rect.y + 2.0;
        let bh = (rect.height - 4.0).max(18.0);
        render_action_button(
            "add_dup_overwrite",
            "Overwrite",
            ButtonVariant::Danger,
            RectF::new(bx, by, 76.0, bh),
            palette,
            draw_list,
            hits,
        );
        render_action_button(
            "add_dup_unique",
            "Unique Name",
            ButtonVariant::Primary,
            RectF::new(bx + 80.0, by, 96.0, bh),
            palette,
            draw_list,
            hits,
        );
        render_action_button(
            "add_dup_cancel",
            "Cancel",
            ButtonVariant::Secondary,
            RectF::new(bx + 180.0, by, 66.0, bh),
            palette,
            draw_list,
            hits,
        );
    }
}

fn generate_unique_filename(dir: &str, name: &str) -> String {
    let clean = sanitize_file_name(name.trim());
    let base_name = if clean.is_empty() {
        "download.bin".to_string()
    } else {
        clean
    };
    let p = Path::new(&base_name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(&base_name);
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
    for n in 1..=9999u32 {
        let candidate = if ext.is_empty() {
            format!("{stem} ({n})")
        } else {
            format!("{stem} ({n}).{ext}")
        };
        if dir.is_empty() || !Path::new(dir).join(&candidate).exists() {
            return candidate;
        }
    }
    format!("{stem}_copy.{ext}")
}

fn is_hls_url(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    let without_query = lower.split('?').next().unwrap_or(&lower);
    without_query.ends_with(".m3u8")
        || without_query.ends_with(".mpd")
        || lower.contains("format=m3u8")
        || lower.contains("hls")
}

fn is_generic_capture_filename(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower == "download.bin"
        || lower == "videoplayback"
        || lower.starts_with("videoplayback.")
        || lower == "file"
        || lower == "index.html"
}

fn resolve_capture_filename(req: &AddDownloadRequest) -> String {
    if let Some(ref raw) = req.file_name {
        let safe = sanitize_file_name(raw.trim());
        if !safe.is_empty() && !is_generic_capture_filename(&safe) {
            return safe;
        }
    }

    let url_lower = req.url.trim().to_ascii_lowercase();
    let is_googlevideo = url_lower.contains("googlevideo.com/videoplayback");
    if let Some(ref title) = req.tab_title {
        let clean_title = sanitize_file_name(title.trim());
        if !clean_title.is_empty() && (is_googlevideo || req.quality_label.is_some()) {
            let ext = infer_ext_from_mime_or_url(req.mime_type.as_deref(), req.url.trim());
            let mut base = clean_title;
            if let Some(ref ql) = req.quality_label {
                let qt = sanitize_file_name(ql.trim());
                if !qt.is_empty() {
                    base = format!("{base} [{qt}]");
                }
            }
            return if Path::new(&base).extension().is_some() {
                base
            } else {
                format!("{base}.{ext}")
            };
        }
    }

    let inferred = infer_filename_from_url(req.url.trim());
    if !inferred.is_empty() {
        sanitize_file_name(&inferred)
    } else {
        String::new()
    }
}

fn infer_ext_from_mime_or_url(mime: Option<&str>, url: &str) -> &'static str {
    if let Some(m) = mime {
        let lower = m.to_ascii_lowercase();
        if lower.contains("webm") {
            return "webm";
        }
        if lower.contains("audio/mp4") || lower.contains("m4a") {
            return "m4a";
        }
        if lower.contains("mpegurl") || lower.contains("m3u8") {
            return "mp4";
        }
        if lower.contains("mp4") {
            return "mp4";
        }
        if lower.contains("x-matroska") || lower.contains("mkv") {
            return "mkv";
        }
    }
    let u = url.to_ascii_lowercase();
    if u.contains("mime=video%2fwebm") || u.contains("mime=video/webm") {
        "webm"
    } else if u.contains("mime=audio%2fmp4") || u.contains("mime=audio/mp4") {
        "m4a"
    } else {
        "mp4"
    }
}

fn effective_categories(cfg: &AppConfig, downloads_root: &Path) -> Vec<CategoryRule> {
    if cfg.categories.is_empty() {
        AppConfig::default_categories(downloads_root)
    } else {
        cfg.categories.clone()
    }
}

fn effective_queue_names(cfg: &AppConfig) -> Vec<String> {
    let mut names = vec!["(Direct)".to_string()];
    let queues = if cfg.queues.is_empty() {
        AppConfig::default_queues()
    } else {
        cfg.queues.clone()
    };
    for q in queues {
        if !names.iter().any(|n| n.eq_ignore_ascii_case(&q.queue_name)) {
            names.push(q.queue_name);
        }
    }
    names
}

fn infer_filename_from_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(parsed) = url::Url::parse(trimmed)
        && let Some(seg) = parsed.path_segments().and_then(|mut s| s.next_back())
        && !seg.is_empty()
    {
        return seg.to_string();
    }
    String::new()
}

fn non_empty_trimmed(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}
