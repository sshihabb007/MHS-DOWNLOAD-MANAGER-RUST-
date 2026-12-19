use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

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
    Slider, TextDrawStyle, TextInput, ThemeColor,
};

use super::progress_dialog::{draw_vertical_scrollbar, kbps_to_log_slider, log_slider_to_kbps};
use super::{
    DialogHit, draw_field_label, draw_kv_row, draw_validation_banner, format_bytes_compact,
    render_action_button, render_checkbox, render_modal_frame_with_hits, render_slider,
    render_text_input, validate_download_url, validate_http_only_url,
};

pub const COMPLETION_SINGLE_WIDTH_DIP: f32 = 590.0;
pub const COMPLETION_SINGLE_HEIGHT_DIP: f32 = 285.0;
pub const COMPLETION_BATCH_WIDTH_DIP: f32 = 490.0;
pub const COMPLETION_BATCH_HEIGHT_DIP: f32 = 260.0;
pub const ABOUT_DIALOG_WIDTH_DIP: f32 = 660.0;
pub const ABOUT_DIALOG_HEIGHT_DIP: f32 = 556.0;
pub const QUICK_ADD_WIDTH_DIP: f32 = 480.0;
pub const QUICK_ADD_HEIGHT_DIP: f32 = 195.0;
pub const SPEED_LIMITER_WIDTH_DIP: f32 = 460.0;
pub const SPEED_LIMITER_HEIGHT_DIP: f32 = 225.0;
pub const DELETE_CONFIRM_WIDTH_DIP: f32 = 460.0;
pub const DELETE_CONFIRM_HEIGHT_DIP: f32 = 190.0;
pub const REGISTRATION_WIDTH_DIP: f32 = 560.0;
pub const REGISTRATION_HEIGHT_DIP: f32 = 320.0;
pub const TELL_A_FRIEND_WIDTH_DIP: f32 = 650.0;
pub const TELL_A_FRIEND_HEIGHT_DIP: f32 = 415.0;
pub const BROWSER_EXT_GUIDE_WIDTH_DIP: f32 = 600.0;
pub const BROWSER_EXT_GUIDE_HEIGHT_DIP: f32 = 360.0;
pub const CLI_MCP_HELP_WIDTH_DIP: f32 = 650.0;
pub const CLI_MCP_HELP_HEIGHT_DIP: f32 = 430.0;
pub const QUEUE_COUNTDOWN_WIDTH_DIP: f32 = 460.0;
pub const QUEUE_COUNTDOWN_HEIGHT_DIP: f32 = 205.0;

pub const DEVELOPER_NAME: &str = "Mehedi Hasan Shihab";
pub const DEVELOPER_ROLE_TITLE: &str =
    "Sr. Software Engineer  \u{2022}  Full-Stack Developer  \u{2022}  BERI";
pub const DEVELOPER_EDUCATION_BADGE: &str =
    "M.Sc. & B.Sc. in CSE (AIUB)  \u{2022}  5\u{00D7} Google Certified";
pub const DEVELOPER_LOCATION: &str = "Dhaka, Bangladesh";
pub const DEVELOPER_EXPERIENCE_SUMMARY: &str =
    "Sr. Software Engineer @ BERI  \u{2022}  Web Developer (Remote) @ MAC Technology Australia";
pub const DEVELOPER_PORTFOLIO_URL: &str = "https://sshihabb007.github.io/";
pub const DEVELOPER_GITHUB_URL: &str = "https://github.com/sshihabb007";
pub const DEVELOPER_LINKEDIN_URL: &str = "https://www.linkedin.com/in/mehedi-hasan-shihab";
pub const DEVELOPER_FACEBOOK_URL: &str = "https://www.facebook.com/sshihabb007/";
pub const DEVELOPER_EMAIL: &str = "sshihabb007@gmail.com";
pub const DEVELOPER_EMAIL_MAILTO: &str =
    "mailto:sshihabb007@gmail.com?subject=MHS%20Download%20Manager";
pub const DEVELOPER_ACCREDIBLE_URL: &str =
    "https://edu.google.accredible.com/profile/mehedihasanshihab922213/wallet";
pub const PROJECT_REPO_URL: &str = "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER";

type AsyncChecksumOutcome = Result<(Option<String>, String), String>;

#[derive(Debug, Clone)]
pub struct PropertiesDialog {
    pub download_id: String,
    pub file_name: String,
    pub save_directory: String,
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
    pub etag: String,
    pub etag_host: String,
    pub total_bytes: i64,
    pub downloaded_bytes: i64,
    pub resume_supported: bool,
    pub server_badge: String,
    pub is_archive: bool,
    pub checksum_pending: bool,
    pub extract_request_id: Option<u64>,
    pub validation_error: Option<String>,
    checksum_rx: Arc<Mutex<Option<mpsc::Receiver<AsyncChecksumOutcome>>>>,
}

impl PropertiesDialog {
    pub fn new(row: &DownloadRowView, cfg: &AppConfig) -> Self {
        let mut url_input = TextInput::new("props_url");
        url_input.set_text(&row.url);
        let mut referer_input =
            TextInput::new("props_referer").with_placeholder("Optional HTTP Referer URL");
        referer_input.set_text(&row.referer);
        let mut description_input =
            TextInput::new("props_desc").with_placeholder("Description / Notes");
        description_input.set_text(&row.description);
        let mut auth_user_input = TextInput::new("props_user").with_placeholder("Username");
        auth_user_input.set_text(&row.auth_user);
        let mut auth_pass_input = TextInput::new("props_pass")
            .with_password_mode(true)
            .with_placeholder("Password");
        auth_pass_input.set_text(&row.auth_password);
        let mut archive_pass_input = TextInput::new("props_arch_pass")
            .with_password_mode(true)
            .with_placeholder("Archive password");
        archive_pass_input.set_text(&row.archive_password);
        let mut expected_checksum_input =
            TextInput::new("props_expected").with_placeholder("sha256:... / md5:...");
        expected_checksum_input.set_text(&row.expected_checksum);

        let full_path = Path::new(&row.save_directory).join(&row.file_name);
        let server_badge = if row.server_country_code.is_empty() {
            row.server_ip.clone()
        } else {
            format!("[{}] {}", row.server_country_code, row.server_ip)
        };
        let is_archive = is_supported_archive_name(&row.file_name);
        Self {
            download_id: row.id.clone(),
            file_name: row.file_name.clone(),
            save_directory: row.save_directory.clone(),
            save_path: full_path.to_string_lossy().into_owned(),
            url_input,
            referer_input,
            expected_checksum_input,
            description_input,
            auth_user_input,
            auth_pass_input,
            archive_pass_input,
            max_connections: row
                .max_connections
                .clamp(1, cfg.max_allowed_connections_cap()),
            auto_extract: Checkbox::new(
                "props_auto_extract",
                "Auto-extract archive",
                row.auto_extract,
            ),
            bypass_debrid: Checkbox::new("props_bypass_debrid", "Bypass Debrid", row.bypass_debrid),
            is_private: Checkbox::new("props_private", "Private / Incognito", row.is_private),
            computed_sha256: row.sha256_hex.clone(),
            checksum_status: row.checksum_status.clone(),
            etag: row.etag.clone(),
            etag_host: row.etag_host.clone(),
            total_bytes: row.total_bytes,
            downloaded_bytes: row.downloaded_bytes,
            resume_supported: row.resume_supported,
            server_badge,
            is_archive,
            checksum_pending: false,
            extract_request_id: None,
            validation_error: None,
            checksum_rx: Arc::new(Mutex::new(None)),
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

    pub fn to_update_command(&mut self, cfg: &AppConfig) -> Result<EngineCommand, String> {
        self.validate(cfg)?;
        let url = validate_download_url(self.url_input.text())?;
        Ok(EngineCommand::UpdateDownloadProperties {
            id: self.download_id.clone(),
            url: Some(url),
            file_name: None,
            save_directory: None,
            category_name: None,
            queue_name: None,
            referer: Some(self.referer_input.text().trim().to_string()),
            description: Some(self.description_input.text().trim().to_string()),
            auth_user: Some(self.auth_user_input.text().trim().to_string()),
            auth_password: Some(self.auth_pass_input.text().to_string()),
            archive_password: Some(self.archive_pass_input.text().to_string()),
            expected_checksum: Some(self.expected_checksum_input.text().trim().to_string()),
            deferred_rename_target: None,
            max_connections: Some(self.max_connections),
            auto_extract: Some(self.auto_extract.checked),
            bypass_debrid: Some(self.bypass_debrid.checked),
            open_when_complete: None,
            exit_app_on_complete: None,
        })
    }

    pub fn extract_archive_command(
        &mut self,
        request_id: u64,
        cfg: &AppConfig,
    ) -> Result<EngineCommand, String> {
        let path = self.save_path.trim();
        if path.is_empty() || !Path::new(path).is_file() {
            let err = format!("Archive file not found on disk: {}", self.save_path);
            self.validation_error = Some(err.clone());
            return Err(err);
        }
        let dest_dir = if !self.save_directory.trim().is_empty() {
            self.save_directory.clone()
        } else {
            Path::new(path)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        let password = (!self.archive_pass_input.text().is_empty())
            .then(|| self.archive_pass_input.text().to_string());
        self.extract_request_id = Some(request_id);
        self.validation_error = None;
        self.checksum_status = "Extracting archive safely...".to_string();
        Ok(EngineCommand::ExtractArchive {
            request_id,
            archive_path: path.to_string(),
            dest_dir,
            subfolder_mode: if cfg.extract_subfolder_mode.trim().is_empty() {
                "Smart".to_string()
            } else {
                cfg.extract_subfolder_mode.clone()
            },
            password,
            delete_archive: false,
        })
    }

    pub fn apply_extract_completed(
        &mut self,
        request_id: u64,
        output_root: Option<&str>,
        error: Option<&str>,
    ) -> bool {
        if self.extract_request_id != Some(request_id) {
            return false;
        }
        self.extract_request_id = None;
        if let Some(err) = error {
            self.validation_error = Some(format!("Extract failed: {err}"));
            self.checksum_status.clear();
        } else {
            self.validation_error = None;
            let dest = output_root.unwrap_or(&self.save_directory);
            self.checksum_status = format!("Archive extracted safely to: {dest}");
        }
        true
    }

    pub fn start_verify_checksum_async(&mut self) {
        if self.checksum_pending {
            return;
        }
        let save_path = self.save_path.clone();
        let spec = self.expected_checksum_input.text().trim().to_string();
        let (tx, rx) = mpsc::channel();
        if let Ok(mut guard) = self.checksum_rx.lock() {
            *guard = Some(rx);
        }
        self.checksum_pending = true;
        self.validation_error = None;
        self.checksum_status = "Computing checksum in background...".to_string();
        let _ = std::thread::Builder::new()
            .name("mhs-props-checksum".to_string())
            .spawn(move || {
                let res = compute_or_verify_path(&save_path, &spec);
                let _ = tx.send(res);
            });
    }

    pub fn poll_checksum_result(&mut self) -> bool {
        let received = {
            let Ok(mut guard) = self.checksum_rx.lock() else {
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
        self.checksum_pending = false;
        match outcome {
            Ok((sha_opt, status)) => {
                if let Some(sha) = sha_opt {
                    self.computed_sha256 = sha;
                }
                self.checksum_status = status;
                self.validation_error = None;
            }
            Err(err) => {
                self.checksum_status = "Verification failed".to_string();
                self.validation_error = Some(err);
            }
        }
        true
    }

    pub fn verify_checksum_sync(&mut self) -> Result<String, String> {
        let spec = self.expected_checksum_input.text().trim().to_string();
        match compute_or_verify_path(&self.save_path, &spec) {
            Ok((sha_opt, status)) => {
                let digest = sha_opt.clone().unwrap_or_default();
                if let Some(sha) = sha_opt {
                    self.computed_sha256 = sha;
                }
                self.checksum_status = status;
                self.validation_error = None;
                Ok(digest)
            }
            Err(err) => {
                self.checksum_status = "Mismatch / Error".to_string();
                self.validation_error = Some(err.clone());
                Err(err)
            }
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
        let mut footer = vec![
            Button::new(
                "props_verify",
                if self.checksum_pending {
                    "Verifying..."
                } else {
                    "Verify Hash"
                },
                ButtonVariant::Secondary,
            )
            .with_enabled(!self.checksum_pending),
            Button::new("props_copy_hash", "Copy Hash", ButtonVariant::Secondary),
        ];
        if self.is_archive {
            footer.push(
                Button::new("props_extract", "Extract Archive", ButtonVariant::Primary)
                    .with_enabled(self.extract_request_id.is_none()),
            );
        }
        footer.push(Button::new("props_save", "Save", ButtonVariant::Success));
        footer.push(Button::new(
            "props_close",
            "Close",
            ButtonVariant::Secondary,
        ));

        let frame = ModalDialogFrame::new(
            format!("File Properties \u{2014} {}", self.file_name),
            footer,
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let mut y = content.y + 10.0;
        let x_lbl = content.x + 14.0;
        let x_val = content.x + 132.0;
        let w_val = (content.width - 146.0).max(160.0);
        let half_w = ((w_val - 8.0) * 0.5).max(80.0);
        let full_w = content.width - 28.0;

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
        y += 28.0;

        draw_field_label(draw_list, RectF::new(x_lbl, y, 114.0, 24.0), "Referer:");
        render_text_input(
            &self.referer_input,
            "props_referer",
            RectF::new(x_val, y, w_val, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 28.0;

        draw_field_label(draw_list, RectF::new(x_lbl, y, 114.0, 24.0), "Description:");
        render_text_input(
            &self.description_input,
            "props_desc",
            RectF::new(x_val, y, w_val, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 28.0;

        draw_field_label(
            draw_list,
            RectF::new(x_lbl, y, 114.0, 24.0),
            "Auth User / Pass:",
        );
        render_text_input(
            &self.auth_user_input,
            "props_user",
            RectF::new(x_val, y, half_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_text_input(
            &self.auth_pass_input,
            "props_pass",
            RectF::new(x_val + half_w + 8.0, y, half_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 28.0;

        draw_field_label(
            draw_list,
            RectF::new(x_lbl, y, 114.0, 24.0),
            "Archive Pass:",
        );
        let conn_w = 188.0;
        let arch_w = (w_val - conn_w - 8.0).max(100.0);
        render_text_input(
            &self.archive_pass_input,
            "props_arch_pass",
            RectF::new(x_val, y, arch_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        let conn_x = x_val + arch_w + 8.0;
        draw_list.draw_text(
            RectF::new(conn_x, y, 122.0, 24.0),
            &format!("Max Conns: {}", self.max_connections),
            TextDrawStyle::default()
                .with_size(11.5)
                .with_weight(600)
                .with_alignment(TextAlignment::Leading),
            ColorToken::TextSecondary,
        );
        render_action_button(
            "props_conn_dec",
            "-",
            ButtonVariant::Secondary,
            RectF::new(conn_x + 124.0, y + 1.0, 28.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "props_conn_inc",
            "+",
            ButtonVariant::Secondary,
            RectF::new(conn_x + 156.0, y + 1.0, 28.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 28.0;

        draw_kv_row(draw_list, x_lbl, y, full_w, "Saved As:", &self.save_path);
        y += 20.0;
        draw_kv_row(
            draw_list,
            x_lbl,
            y,
            full_w,
            "Size / Server:",
            &format!(
                "{} | Downloaded: {} | Resume: {} | {}",
                format_bytes_compact(self.total_bytes),
                format_bytes_compact(self.downloaded_bytes),
                if self.resume_supported { "Yes" } else { "No" },
                self.server_badge
            ),
        );
        y += 20.0;
        let etag_display = if self.etag.trim().is_empty() {
            "(none)".to_string()
        } else if self.etag_host.trim().is_empty() {
            self.etag.clone()
        } else {
            format!("{} ({})", self.etag, self.etag_host)
        };
        draw_kv_row(draw_list, x_lbl, y, full_w, "Server ETag:", &etag_display);
        y += 20.0;
        draw_kv_row(
            draw_list,
            x_lbl,
            y,
            full_w,
            "SHA-256:",
            if self.computed_sha256.is_empty() {
                "(computed on completion)"
            } else {
                &self.computed_sha256
            },
        );
        y += 24.0;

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

        let chk_w = ((full_w - 16.0) / 3.0).max(140.0);
        render_checkbox(
            &self.auto_extract,
            "props_auto_extract",
            RectF::new(x_lbl, y, chk_w, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_checkbox(
            &self.bypass_debrid,
            "props_bypass_debrid",
            RectF::new(x_lbl + chk_w + 8.0, y, chk_w, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_checkbox(
            &self.is_private,
            "props_private",
            RectF::new(x_lbl + (chk_w + 8.0) * 2.0, y, chk_w, 22.0),
            palette,
            draw_list,
            &mut hits,
        );

        if let Some(ref err) = self.validation_error {
            draw_validation_banner(
                draw_list,
                RectF::new(x_lbl, content.bottom() - 28.0, full_w, 22.0),
                err,
                true,
            );
        } else if !self.checksum_status.is_empty() {
            draw_validation_banner(
                draw_list,
                RectF::new(x_lbl, content.bottom() - 28.0, full_w, 22.0),
                &self.checksum_status,
                false,
            );
        }
        Ok(())
    }
}

fn compute_or_verify_path(save_path: &str, spec: &str) -> AsyncChecksumOutcome {
    let file = File::open(save_path).map_err(|e| format!("Cannot open {save_path}: {e}"))?;
    if spec.is_empty() {
        let hex = compute_reader_checksum(file, ChecksumAlgo::Sha256).map_err(|e| e.to_string())?;
        return Ok((Some(hex), "SHA-256 Computed".to_string()));
    }
    let parsed = parse_expected_checksum(spec).map_err(|e| e.to_string())?;
    let actual = compute_reader_checksum(file, parsed.algo).map_err(|e| e.to_string())?;
    let ok = verify_hex_constant_time(&parsed.hex, &actual);
    let sha_opt = (parsed.algo == ChecksumAlgo::Sha256).then(|| actual.clone());
    if ok {
        Ok((
            sha_opt,
            format!("Verified ({})", parsed.algo.display_name()),
        ))
    } else {
        Err(format!(
            "Checksum mismatch ({}): expected {}, got {actual}",
            parsed.algo.display_name(),
            parsed.hex
        ))
    }
}

fn is_supported_archive_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    [".zip", ".7z", ".rar", ".tar", ".gz", ".tgz", ".xz", ".bz2"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

#[derive(Debug, Clone)]
pub struct AboutDialog {
    pub version: String,
    pub author: String,
    pub role_title: String,
    pub education_badge: String,
    pub location: String,
    pub experience_summary: String,
    pub portfolio_url: String,
    pub github_url: String,
    pub linkedin_url: String,
    pub facebook_url: String,
    pub email: String,
    pub email_mailto: String,
    pub repo_url: String,
    pub accredible_url: String,
    pub license: String,
    pub theme_name: String,
    pub adapter_mode: String,
    pub bridge_port: i32,
    pub total_items: usize,
}

impl AboutDialog {
    pub fn new(cfg: &AppConfig, is_warp: bool, total_items: usize) -> Self {
        let slug = if cfg.update_repo_slug.trim().is_empty() {
            "sshihabb007/MHS-DOWNLOAD-MANAGER"
        } else {
            cfg.update_repo_slug.trim()
        };
        let repo_url = if slug.eq_ignore_ascii_case("sshihabb007/MHS-DOWNLOAD-MANAGER") {
            PROJECT_REPO_URL.to_string()
        } else {
            format!("https://github.com/{slug}")
        };
        Self {
            version: env!("CARGO_PKG_VERSION").to_string(),
            author: DEVELOPER_NAME.to_string(),
            role_title: DEVELOPER_ROLE_TITLE.to_string(),
            education_badge: DEVELOPER_EDUCATION_BADGE.to_string(),
            location: DEVELOPER_LOCATION.to_string(),
            experience_summary: DEVELOPER_EXPERIENCE_SUMMARY.to_string(),
            portfolio_url: DEVELOPER_PORTFOLIO_URL.to_string(),
            github_url: DEVELOPER_GITHUB_URL.to_string(),
            linkedin_url: DEVELOPER_LINKEDIN_URL.to_string(),
            facebook_url: DEVELOPER_FACEBOOK_URL.to_string(),
            email: DEVELOPER_EMAIL.to_string(),
            email_mailto: DEVELOPER_EMAIL_MAILTO.to_string(),
            repo_url,
            accredible_url: DEVELOPER_ACCREDIBLE_URL.to_string(),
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

    pub fn external_url_for_action(&self, action_id: &str) -> Option<&str> {
        match action_id {
            "about_portfolio" => Some(self.portfolio_url.as_str()),
            "about_github" => Some(self.github_url.as_str()),
            "about_linkedin" => Some(self.linkedin_url.as_str()),
            "about_facebook" => Some(self.facebook_url.as_str()),
            "about_email" => Some(self.email_mailto.as_str()),
            "about_repo" => Some(self.repo_url.as_str()),
            "about_accredible" => Some(self.accredible_url.as_str()),
            _ => None,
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
            format!(
                "About \u{2014} MHS Download Manager {} ({})",
                self.version, self.author
            ),
            vec![
                Button::new("about_portfolio", "Visit Portfolio", ButtonVariant::Primary)
                    .with_width(132.0),
                Button::new("about_github", "GitHub", ButtonVariant::Secondary).with_width(92.0),
                Button::new("about_linkedin", "LinkedIn", ButtonVariant::Secondary)
                    .with_width(96.0),
                Button::new("about_email", "Email Me", ButtonVariant::Secondary).with_width(98.0),
                Button::new("about_close", "Close", ButtonVariant::Secondary).with_width(92.0),
            ],
        )
        .with_preferred_size(ABOUT_DIALOG_WIDTH_DIP, ABOUT_DIALOG_HEIGHT_DIP);
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;

        let hero_h = 184.0f32.min((content.height * 0.40).max(140.0));
        let hero_rect = RectF::new(content.x, content.y, content.width, hero_h);
        draw_list.fill_rect(hero_rect, ColorToken::BackgroundSidebar);
        draw_list.draw_line(
            PointF::new(hero_rect.x, hero_rect.bottom()),
            PointF::new(hero_rect.right(), hero_rect.bottom()),
            1.0,
            ColorToken::Border,
        );

        let avatar_size = 94.0f32.min((hero_h - 84.0).max(60.0));
        let avatar_x = hero_rect.x + (hero_rect.width - avatar_size) * 0.5;
        let avatar_y = hero_rect.y + 12.0;
        let avatar_rect = RectF::new(avatar_x, avatar_y, avatar_size, avatar_size);
        let ring_rect = RectF::new(
            avatar_x - 2.0,
            avatar_y - 2.0,
            avatar_size + 4.0,
            avatar_size + 4.0,
        );
        draw_list.draw_author_avatar(avatar_rect);
        draw_list.stroke_rounded_rect(
            ring_rect,
            (avatar_size + 4.0) * 0.5,
            2.0,
            ColorToken::AccentPrimary,
        );
        super::record_action_hit(&mut hits, avatar_rect, "about_portfolio");

        let hero_text_x = hero_rect.x + 18.0;
        let hero_text_w = (hero_rect.width - 36.0).max(160.0);
        let name_y = avatar_rect.bottom() + 6.0;
        draw_list.draw_text(
            RectF::new(hero_text_x, name_y, hero_text_w, 24.0),
            &self.author,
            TextDrawStyle::default()
                .with_size(17.5)
                .with_weight(700)
                .with_alignment(TextAlignment::Center),
            ColorToken::TextPrimary,
        );
        draw_list.draw_text(
            RectF::new(hero_text_x, name_y + 25.0, hero_text_w, 20.0),
            &self.role_title,
            TextDrawStyle::default()
                .with_size(12.2)
                .with_weight(600)
                .with_alignment(TextAlignment::Center),
            ColorToken::AccentPrimary,
        );
        let cred_rect = RectF::new(hero_text_x, name_y + 46.0, hero_text_w, 18.0);
        draw_list.draw_text(
            cred_rect,
            &format!(
                "{}  \u{2022}  mdm.exe v{} (Rust x64)",
                self.education_badge, self.version
            ),
            TextDrawStyle::default()
                .with_size(11.0)
                .with_alignment(TextAlignment::Center),
            ColorToken::TextSecondary,
        );
        super::record_action_hit(&mut hits, cred_rect, "about_accredible");

        let card_x = content.x + 16.0;
        let card_y = hero_rect.bottom() + 10.0;
        let card_w = (content.width - 32.0).max(240.0);
        let card_h = (content.bottom() - card_y - 10.0).max(200.0);
        let card_rect = RectF::new(card_x, card_y, card_w, card_h);
        draw_list.fill_rounded_rect(card_rect, 10.0, ColorToken::BackgroundCard);
        draw_list.stroke_rounded_rect(card_rect, 10.0, 1.0, ColorToken::Border);

        let ix = card_rect.x + 16.0;
        let iw = (card_rect.width - 32.0).max(180.0);
        let label_w = 96.0;
        let val_x = ix + label_w + 6.0;
        let val_w = (iw - label_w - 6.0).max(120.0);

        draw_list.draw_text(
            RectF::new(ix, card_rect.y + 10.0, iw, 18.0),
            "DEVELOPER PROFILE & OFFICIAL LINKS",
            TextDrawStyle::default()
                .with_size(10.8)
                .with_weight(700)
                .with_alignment(TextAlignment::Leading),
            ColorToken::AccentPrimary,
        );

        let mut y = card_rect.y + 32.0;
        let step = 22.0;

        let draw_about_row = |dl: &mut DrawList,
                              hits_opt: &mut Option<&mut Vec<DialogHit>>,
                              row_y: f32,
                              label: &str,
                              value: &str,
                              action_id: Option<&str>,
                              bold_value: bool| {
            dl.draw_text(
                RectF::new(ix, row_y, label_w, 20.0),
                label,
                TextDrawStyle::default()
                    .with_size(11.8)
                    .with_weight(600)
                    .with_alignment(TextAlignment::Leading),
                ColorToken::TextSecondary,
            );
            let val_rect = RectF::new(val_x, row_y, val_w, 20.0);
            let is_link = action_id.is_some();
            dl.draw_text(
                val_rect,
                value,
                TextDrawStyle::default()
                    .with_size(11.8)
                    .with_weight(if is_link || bold_value { 600 } else { 400 })
                    .with_alignment(TextAlignment::Leading),
                if is_link {
                    ColorToken::AccentPrimary
                } else {
                    ColorToken::TextPrimary
                },
            );
            if let Some(aid) = action_id {
                super::record_action_hit(hits_opt, val_rect, aid);
            }
        };

        let dev_line = format!(
            "{}  (Software & Systems Engineer \u{00B7} {})",
            self.author, self.location
        );
        draw_about_row(draw_list, &mut hits, y, "Developer:", &dev_line, None, true);
        y += step;
        draw_about_row(
            draw_list,
            &mut hits,
            y,
            "Experience:",
            &self.experience_summary,
            None,
            false,
        );
        y += step;
        draw_about_row(
            draw_list,
            &mut hits,
            y,
            "Portfolio:",
            &self.portfolio_url,
            Some("about_portfolio"),
            false,
        );
        y += step;
        draw_about_row(
            draw_list,
            &mut hits,
            y,
            "GitHub:",
            &self.github_url,
            Some("about_github"),
            false,
        );
        y += step;
        draw_about_row(
            draw_list,
            &mut hits,
            y,
            "LinkedIn:",
            &self.linkedin_url,
            Some("about_linkedin"),
            false,
        );
        y += step;
        draw_about_row(
            draw_list,
            &mut hits,
            y,
            "Facebook:",
            &self.facebook_url,
            Some("about_facebook"),
            false,
        );
        y += step;
        draw_about_row(
            draw_list,
            &mut hits,
            y,
            "Email Me:",
            &self.email,
            Some("about_email"),
            false,
        );
        y += step;
        draw_about_row(
            draw_list,
            &mut hits,
            y,
            "Repository:",
            &self.repo_url,
            Some("about_repo"),
            false,
        );
        y += step + 4.0;

        draw_list.draw_line(
            PointF::new(ix, y),
            PointF::new(ix + iw, y),
            1.0,
            ColorToken::Border,
        );
        y += 6.0;

        draw_list.draw_text(
            RectF::new(ix, y, iw, 18.0),
            &format!(
                "Runtime: {}  \u{2022}  Theme: {}  \u{2022}  Bridge: 127.0.0.1:{} ({} items)",
                self.adapter_mode, self.theme_name, self.bridge_port, self.total_items
            ),
            TextDrawStyle::default()
                .with_size(10.6)
                .with_alignment(TextAlignment::Leading),
            ColorToken::TextSecondary,
        );
        y += 19.0;

        draw_list.draw_text(
            RectF::new(ix, y, iw, 18.0),
            &format!(
                "Copyright \u{00A9} 2026 {} (sshihabb007)  \u{2022}  {}",
                self.author, self.license
            ),
            TextDrawStyle::default()
                .with_size(10.6)
                .with_alignment(TextAlignment::Leading),
            ColorToken::TextSecondary,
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

        let categories = if cfg.categories.is_empty() {
            AppConfig::default_categories(base_dir)
        } else {
            cfg.categories.clone()
        };
        let ext = url::Url::parse(&url)
            .ok()
            .and_then(|u| {
                u.path_segments()
                    .and_then(|mut s| s.next_back())
                    .map(str::to_string)
            })
            .and_then(|seg| {
                Path::new(&seg)
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_string)
            })
            .unwrap_or_default();
        let matched = categories
            .iter()
            .find(|c| c.matches_extension(&ext))
            .or_else(|| categories.first());
        let category = matched.map(|c| c.name.clone());
        let save_directory = matched
            .map(|c| c.default_folder.as_str())
            .filter(|s| !s.trim().is_empty())
            .and_then(|d| normalize_safe_capture_save_directory(d, base_dir));

        let start_now = self.start_immediately.checked;
        Ok(EngineCommand::add_download(AddDownloadRequest {
            url,
            save_directory,
            category,
            start_immediately: start_now,
            open_progress_popup: start_now,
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
        )
        .with_preferred_size(QUICK_ADD_WIDTH_DIP, QUICK_ADD_HEIGHT_DIP);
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
        let safe_kbps = limit_kbps.clamp(16, 1_000_000);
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
                0.0,
                1.0,
                0.005,
                kbps_to_log_slider(safe_kbps),
            ),
            validation_error: None,
        }
    }

    pub fn set_from_slider_x(&mut self, rect: RectF, x: f32) -> i32 {
        let norm = self.slider.set_from_x(rect, x);
        let kbps = log_slider_to_kbps(norm);
        self.limit_input.set_text(kbps.to_string());
        self.validation_error = None;
        kbps
    }

    pub fn sync_slider_from_input(&mut self) {
        if let Ok(v) = self.limit_input.text().trim().parse::<i32>() {
            self.slider.set_value(kbps_to_log_slider(v));
        }
    }

    pub fn to_engine_command(&mut self) -> Result<EngineCommand, String> {
        let parsed = match self.limit_input.text().trim().parse::<i32>() {
            Ok(v) => v,
            Err(_) => {
                let err = "Speed limit must be an integer (16..=1,000,000 KB/s)".to_string();
                self.validation_error = Some(err.clone());
                return Err(err);
            }
        };
        if !(16..=1_000_000).contains(&parsed) {
            let err = "Speed limit must be in 16..=1,000,000 KB/s".to_string();
            self.validation_error = Some(err.clone());
            return Err(err);
        }
        self.slider.set_value(kbps_to_log_slider(parsed));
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
        )
        .with_preferred_size(SPEED_LIMITER_WIDTH_DIP, SPEED_LIMITER_HEIGHT_DIP);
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
        draw_list.draw_text(
            RectF::new(
                content.x + 14.0,
                content.y + 110.0,
                content.width - 28.0,
                18.0,
            ),
            "Logarithmic range: 16 KB/s .. 1,000,000 KB/s (1 GB/s)",
            TextDrawStyle::default().with_size(11.0),
            ColorToken::TextSecondary,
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
    pub scroll_offset: usize,
    pub last_visible_rows: usize,
    initial_dont_show: bool,
    initial_snooze: SnoozeChoice,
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
        let initial_dont_show = !cfg.show_download_complete_dialog;
        Self {
            standalone: false,
            files,
            dont_show_again: Checkbox::new(
                "comp_dont_show",
                "Don't show this dialog again",
                initial_dont_show,
            ),
            snooze,
            scroll_offset: 0,
            last_visible_rows: 4,
            initial_dont_show,
            initial_snooze: snooze,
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

    pub fn primary_file_path(&self) -> Option<PathBuf> {
        let first = self.files.first()?;
        Some(PathBuf::from(&first.save_directory).join(&first.file_name))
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

    pub fn build_snooze_config_if_changed(&mut self, cfg: &AppConfig) -> Option<EngineCommand> {
        let changed = self.dont_show_again.checked != self.initial_dont_show
            || self.snooze != self.initial_snooze
            || self.dont_show_again.checked
            || self.snooze != SnoozeChoice::NoSnooze;
        if !changed {
            return None;
        }
        let mut updated = cfg.clone();
        self.set_snooze(self.snooze, &mut updated);
        self.initial_dont_show = self.dont_show_again.checked;
        self.initial_snooze = self.snooze;
        Some(EngineCommand::update_config(updated))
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

    pub fn scroll_by(&mut self, delta_rows: isize) -> bool {
        let visible = self.last_visible_rows.max(1);
        if self.files.len() <= visible {
            self.scroll_offset = 0;
            return false;
        }
        let max_off = self.files.len().saturating_sub(visible);
        let next = if delta_rows < 0 {
            self.scroll_offset
                .saturating_sub(delta_rows.unsigned_abs())
                .min(max_off)
        } else {
            self.scroll_offset
                .saturating_add(delta_rows as usize)
                .min(max_off)
        };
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
        if self.standalone {
            return self.render_standalone_v124(bounds, palette, draw_list, hits);
        }
        let title = self.window_title();
        let is_single = self.files.len() <= 1;
        let mut buttons = Vec::new();
        if is_single {
            buttons.push(Button::new("comp_open", "Open", ButtonVariant::Success));
            buttons.push(Button::new(
                "comp_open_with",
                "Open With",
                ButtonVariant::Secondary,
            ));
        }
        buttons.push(Button::new(
            "comp_open_folder",
            "Open Folder",
            ButtonVariant::Secondary,
        ));
        buttons.push(Button::new("comp_close", "Close", ButtonVariant::Secondary));

        let (pref_w, pref_h) = self.preferred_window_size_dip();
        let frame = ModalDialogFrame::new(title, buttons).with_preferred_size(pref_w, pref_h);
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let mut y = content.y + 10.0;
        let x = content.x + 14.0;
        let w = content.width - 28.0;

        draw_list.draw_text(
            RectF::new(x, y, w, 22.0),
            &format!(
                "{} completed ({})",
                self.files.len().max(1),
                format_bytes_compact(self.total_bytes())
            ),
            TextDrawStyle::default().with_size(13.5).with_weight(700),
            ColorToken::AccentGreen,
        );
        y += 26.0;

        let list_bottom = (content.bottom() - 42.0).max(y + 40.0);
        if is_single {
            if let Some(first) = self.files.first() {
                let saved_as = PathBuf::from(&first.save_directory).join(&first.file_name);
                draw_kv_row(draw_list, x, y, w, "Address:", &first.url);
                y += 20.0;
                draw_kv_row(draw_list, x, y, w, "Save As:", &saved_as.to_string_lossy());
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
                if !first.sha256_hex.is_empty() {
                    draw_kv_row(draw_list, x, y, w, "SHA-256:", &first.sha256_hex);
                }
            }
        } else {
            let list_rect = RectF::from_ltrb(x, y, x + w, list_bottom);
            self.draw_batch_list(list_rect, draw_list);
        }

        render_checkbox(
            &self.dont_show_again,
            "comp_dont_show",
            RectF::new(x, content.bottom() - 32.0, 240.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        let snooze_lbl = snooze_button_label(self.snooze);
        render_action_button(
            "comp_snooze",
            snooze_lbl,
            ButtonVariant::Secondary,
            RectF::new(
                (content.right() - 196.0).max(x + 244.0),
                content.bottom() - 34.0,
                182.0,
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
        let mut y = content.y + 10.0;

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
            RectF::new(x, y, w, 22.0),
            &heading,
            TextDrawStyle::default().with_size(14.0).with_weight(700),
            ColorToken::AccentGreen,
        );
        y += 26.0;

        let opt_y = content.bottom() - 78.0;
        if is_single {
            if let Some(first) = self.files.first() {
                let saved_as = PathBuf::from(&first.save_directory).join(&first.file_name);
                draw_kv_row(draw_list, x, y, w, "Address:", &first.url);
                y += 19.0;
                draw_kv_row(draw_list, x, y, w, "Save As:", &saved_as.to_string_lossy());
                y += 19.0;
                draw_kv_row(
                    draw_list,
                    x,
                    y,
                    w,
                    "Size:",
                    &format_bytes_compact(first.downloaded_bytes),
                );
                y += 19.0;
                if !first.sha256_hex.is_empty() {
                    draw_kv_row(draw_list, x, y, w, "SHA-256:", &first.sha256_hex);
                }
            }
        } else {
            let list_rect = RectF::from_ltrb(x, y, x + w, (opt_y - 8.0).max(y + 40.0));
            self.draw_batch_list(list_rect, draw_list);
        }

        render_checkbox(
            &self.dont_show_again,
            "comp_dont_show",
            RectF::new(x, opt_y, 240.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        let snooze_lbl = snooze_button_label(self.snooze);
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

    fn draw_batch_list(&self, rect: RectF, draw_list: &mut DrawList) {
        draw_list.fill_rect(rect, ColorToken::BackgroundCard);
        draw_list.stroke_rect(rect, 1.0, ColorToken::Border);
        let row_h = 20.0;
        let vis = ((rect.height - 4.0).max(0.0) / row_h).floor().max(1.0) as usize;
        let max_off = self.files.len().saturating_sub(vis);
        let off = self.scroll_offset.min(max_off);
        let has_scroll = self.files.len() > vis;
        let sb_w = if has_scroll { 8.0 } else { 0.0 };
        let inner_w = (rect.width - sb_w - 12.0).max(80.0);
        draw_list.push_clip(rect.inset(1.0, 1.0));
        for (i, row) in self.files.iter().skip(off).take(vis).enumerate() {
            let ry = rect.y + 2.0 + (i as f32) * row_h;
            draw_kv_row(
                draw_list,
                rect.x + 6.0,
                ry,
                inner_w,
                &row.file_name,
                &format_bytes_compact(row.downloaded_bytes),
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
                self.files.len(),
                vis,
                off,
            );
        }
    }
}

fn snooze_button_label(snooze: SnoozeChoice) -> &'static str {
    match snooze {
        SnoozeChoice::NoSnooze => "Snooze: Off",
        SnoozeChoice::Snooze30Minutes => "Snooze: 30 min",
        SnoozeChoice::Snooze1Hour => "Snooze: 1 hour",
        SnoozeChoice::Snooze8Hours => "Snooze: 8 hours",
        SnoozeChoice::UntilRestart => "Snooze: Until Restart",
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
        )
        .with_preferred_size(DELETE_CONFIRM_WIDTH_DIP, DELETE_CONFIRM_HEIGHT_DIP);
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let msg = if self.items.len() == 1 {
            format!(
                "Are you sure you want to remove \"{}\" from the transfer list?",
                self.items[0].file_name
            )
        } else {
            format!(
                "Are you sure you want to remove {} selected transfers from the transfer list?",
                self.items.len()
            )
        };
        draw_list.draw_text(
            RectF::new(
                content.x + 14.0,
                content.y + 14.0,
                content.width - 28.0,
                34.0,
            ),
            &msg,
            TextDrawStyle::default()
                .with_size(12.5)
                .with_word_wrapping(true),
            ColorToken::TextPrimary,
        );
        let warn_rect = RectF::new(
            content.x + 14.0,
            content.y + 56.0,
            content.width - 28.0,
            32.0,
        );
        draw_list.fill_rounded_rect(
            warn_rect,
            5.0,
            ThemeColor::with_alpha(
                ColorToken::AccentRed,
                if self.also_delete_disk_files.checked {
                    0.22
                } else {
                    0.10
                },
            ),
        );
        draw_list.stroke_rounded_rect(warn_rect, 5.0, 1.0, ColorToken::AccentRed);
        let cb_rect = warn_rect.inset(8.0, 4.0);
        let mut bare_cb = self.also_delete_disk_files.clone();
        bare_cb.label.clear();
        bare_cb.build_draw_list(
            RectF::new(cb_rect.x, cb_rect.y, 22.0, cb_rect.height),
            palette,
            draw_list,
        );
        draw_list.draw_text(
            RectF::new(
                cb_rect.x + 24.0,
                cb_rect.y,
                (cb_rect.width - 24.0).max(80.0),
                cb_rect.height,
            ),
            &self.also_delete_disk_files.label,
            TextDrawStyle::default()
                .with_size(12.0)
                .with_weight(600)
                .with_alignment(TextAlignment::Leading),
            ColorToken::AccentRed,
        );
        super::record_hit(
            &mut hits,
            warn_rect,
            super::DialogHitTarget::Checkbox("del_disk"),
        );
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct RegistrationDialog {
    pub repo_url: String,
    pub license_url: String,
    pub version: String,
    pub username: String,
}

impl RegistrationDialog {
    pub fn new(cfg: &AppConfig) -> Self {
        let slug = if cfg.update_repo_slug.trim().is_empty() {
            "sshihabb007/MHS-DOWNLOAD-MANAGER"
        } else {
            cfg.update_repo_slug.trim()
        };
        let repo_url = format!("https://github.com/{slug}");
        let license_url = format!("{repo_url}/blob/main/LICENSE");
        let username = std::env::var("USERNAME")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Desktop User".to_string());
        Self {
            repo_url,
            license_url,
            version: env!("CARGO_PKG_VERSION").to_string(),
            username,
        }
    }

    pub fn check_updates_command(&self) -> EngineCommand {
        EngineCommand::TriggerUpdateCheck
    }

    pub fn force_check_updates_command(&self) -> EngineCommand {
        EngineCommand::CheckForUpdates { force: true }
    }

    pub fn external_url_for_action(&self, action_id: &str) -> Option<&str> {
        match action_id {
            "reg_license" => Some(self.license_url.as_str()),
            "reg_repo" => Some(self.repo_url.as_str()),
            _ => None,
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
            "Registration & Open-Source License",
            vec![
                Button::new("reg_license", "View MIT License", ButtonVariant::Secondary)
                    .with_width(134.0),
                Button::new("reg_upd", "Check for Updates", ButtonVariant::Primary)
                    .with_width(142.0),
                Button::new("reg_repo", "GitHub Repo", ButtonVariant::Secondary).with_width(108.0),
                Button::new("reg_close", "Close", ButtonVariant::Secondary).with_width(86.0),
            ],
        )
        .with_preferred_size(REGISTRATION_WIDTH_DIP, REGISTRATION_HEIGHT_DIP);
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 16.0;
        let w = (content.width - 32.0).max(200.0);
        let mut y = content.y + 12.0;

        draw_list.draw_text(
            RectF::new(x, y, w, 24.0),
            "\u{2714} REGISTERED \u{2014} FREE & OPEN-SOURCE MIT EDITION",
            TextDrawStyle::default()
                .with_size(13.5)
                .with_weight(700)
                .with_alignment(TextAlignment::Leading),
            ColorToken::AccentGreen,
        );
        y += 30.0;

        let card_rect = RectF::new(x, y, w, (content.bottom() - y - 10.0).max(130.0));
        draw_list.fill_rounded_rect(card_rect, 8.0, ColorToken::BackgroundCard);
        draw_list.stroke_rounded_rect(card_rect, 8.0, 1.0, ColorToken::Border);

        let ix = card_rect.x + 12.0;
        let iw = (card_rect.width - 24.0).max(160.0);
        let mut cy = card_rect.y + 10.0;
        draw_kv_row(
            draw_list,
            ix,
            cy,
            iw,
            "Product:",
            &format!("MHS Download Manager v{}", self.version),
        );
        cy += 22.0;
        draw_kv_row(
            draw_list,
            ix,
            cy,
            iw,
            "Licensed To:",
            &format!("{} (Unlimited Personal & Commercial Use)", self.username),
        );
        cy += 22.0;
        draw_kv_row(
            draw_list,
            ix,
            cy,
            iw,
            "Edition / Key:",
            "MIT Open-Source Perpetual License \u{2014} No Trial Limits",
        );
        cy += 22.0;
        draw_kv_row(draw_list, ix, cy, iw, "Author:", DEVELOPER_NAME);
        cy += 22.0;
        draw_kv_row(draw_list, ix, cy, iw, "Repository:", &self.repo_url);
        cy += 26.0;
        draw_list.draw_text(
            RectF::new(ix, cy, iw, 34.0),
            "All features \u{2014} Multi-Segment Acceleration, YouTube 4K/8K, BitTorrent, Scheduler & Queues, Browser Integration, and Auto-Updates \u{2014} are permanently unlocked.",
            TextDrawStyle::default()
                .with_size(11.0)
                .with_word_wrapping(true),
            ColorToken::TextSecondary,
        );
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct TellAFriendDialog {
    pub release_url: String,
    pub repo_url: String,
    pub invite_message: String,
    pub release_url_input: TextInput,
    pub invite_message_input: TextInput,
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
        let repo_url = format!("https://github.com/{slug}");
        let release_url = format!("{repo_url}/releases/latest");
        let invite_message = format!(
            "Hey! Check out MHS Download Manager (v{}) \u{2014} a super-fast free & open-source Windows download accelerator with multi-segment HTTP/HTTPS/FTP, YouTube 4K/8K, BitTorrent/Magnet, Scheduler & Queues, Browser Extension, and LAN Remote QR:\n{}",
            env!("CARGO_PKG_VERSION"),
            release_url
        );
        let mut release_url_input = TextInput::new("tell_url");
        release_url_input.set_text(&release_url);
        release_url_input.set_read_only(true);
        let mut invite_message_input = TextInput::new("tell_msg").with_multiline(true);
        invite_message_input.set_text(&invite_message);

        let qr_matrix = super::encode_qr_2d(&release_url);
        Self {
            release_url,
            repo_url,
            invite_message,
            release_url_input,
            invite_message_input,
            qr_matrix,
            last_copied: None,
        }
    }

    pub fn copy_link(&mut self, clipboard: &mut dyn ClipboardBackend) -> bool {
        if clipboard.set_text(&self.release_url) {
            self.last_copied = Some("Copied release download URL to clipboard!".to_string());
            true
        } else {
            false
        }
    }

    pub fn copy_message(&mut self, clipboard: &mut dyn ClipboardBackend) -> bool {
        let msg = self.invite_message_input.text();
        let text = if msg.trim().is_empty() {
            self.invite_message.as_str()
        } else {
            msg
        };
        if clipboard.set_text(text) {
            self.last_copied = Some("Copied invite message to clipboard!".to_string());
            true
        } else {
            false
        }
    }

    pub fn external_url_for_action(&self, action_id: &str) -> Option<String> {
        let msg = if self.invite_message_input.text().trim().is_empty() {
            self.invite_message.as_str()
        } else {
            self.invite_message_input.text()
        };
        match action_id {
            "tell_email" => Some(format!(
                "mailto:?subject={}&body={}",
                percent_encode_query("Check out MHS Download Manager"),
                percent_encode_query(msg),
            )),
            "tell_x" => Some(format!(
                "https://twitter.com/intent/tweet?text={}&url={}",
                percent_encode_query(
                    "MHS Download Manager — Free & Open-Source Windows Download Accelerator!"
                ),
                percent_encode_query(&self.release_url),
            )),
            "tell_wa" => Some(format!("https://wa.me/?text={}", percent_encode_query(msg))),
            "tell_tg" => Some(format!(
                "https://t.me/share/url?url={}&text={}",
                percent_encode_query(&self.release_url),
                percent_encode_query("MHS Download Manager — Fast Windows Download Accelerator"),
            )),
            "tell_li" => Some(format!(
                "https://www.linkedin.com/sharing/share-offsite/?url={}",
                percent_encode_query(&self.release_url),
            )),
            "tell_star" => Some(self.repo_url.clone()),
            _ => None,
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
            "Tell a Friend \u{2014} Share MHS Download Manager",
            vec![
                Button::new("tell_li", "Share on LinkedIn", ButtonVariant::Secondary)
                    .with_width(136.0),
                Button::new(
                    "tell_star",
                    "\u{2605} Star on GitHub",
                    ButtonVariant::Secondary,
                )
                .with_width(134.0),
                Button::new("tell_copy", "Copy Link", ButtonVariant::Primary).with_width(102.0),
                Button::new("tell_copy_msg", "Copy Msg", ButtonVariant::Success).with_width(98.0),
                Button::new("tell_close", "Close", ButtonVariant::Secondary).with_width(86.0),
            ],
        )
        .with_preferred_size(TELL_A_FRIEND_WIDTH_DIP, TELL_A_FRIEND_HEIGHT_DIP);
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 16.0;
        let w = (content.width - 32.0).max(200.0);
        let mut y = content.y + 10.0;

        draw_list.draw_text(
            RectF::new(x, y, w, 22.0),
            "Share MHS Download Manager with a Friend",
            TextDrawStyle::default().with_size(14.0).with_weight(700),
            ColorToken::TextPrimary,
        );
        y += 22.0;
        draw_list.draw_text(
            RectF::new(x, y, w, 18.0),
            "Scan the QR code, copy the direct installer link, or share via Email, X, WhatsApp, Telegram, or LinkedIn.",
            TextDrawStyle::default().with_size(11.0),
            ColorToken::TextSecondary,
        );
        y += 24.0;

        let qr_size = 158.0;
        super::draw_qr_matrix_box(
            draw_list,
            RectF::new(x, y, qr_size, qr_size),
            &self.qr_matrix,
        );

        let rx = x + qr_size + 14.0;
        let rw = (w - qr_size - 14.0).max(160.0);
        draw_field_label(
            draw_list,
            RectF::new(rx, y, rw, 18.0),
            "Latest Installer Release URL:",
        );
        render_text_input(
            &self.release_url_input,
            "tell_url",
            RectF::new(rx, y + 20.0, rw, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        draw_field_label(
            draw_list,
            RectF::new(rx, y + 50.0, rw, 18.0),
            "Invite Message (editable):",
        );
        render_text_input(
            &self.invite_message_input,
            "tell_msg",
            RectF::new(rx, y + 70.0, rw, 88.0),
            palette,
            draw_list,
            &mut hits,
        );

        let share_y = y + qr_size + 12.0;
        let share_gap = 8.0;
        let share_w = ((w - share_gap * 3.0) / 4.0).max(80.0);
        for (idx, (id, lbl)) in [
            ("tell_email", "Email"),
            ("tell_x", "X / Twitter"),
            ("tell_wa", "WhatsApp"),
            ("tell_tg", "Telegram"),
        ]
        .into_iter()
        .enumerate()
        {
            render_action_button(
                id,
                lbl,
                ButtonVariant::Secondary,
                RectF::new(
                    x + (idx as f32) * (share_w + share_gap),
                    share_y,
                    share_w,
                    28.0,
                ),
                palette,
                draw_list,
                &mut hits,
            );
        }

        if let Some(ref msg) = self.last_copied {
            draw_validation_banner(
                draw_list,
                RectF::new(x, content.bottom() - 28.0, w, 22.0),
                msg,
                false,
            );
        }
        Ok(())
    }
}

fn percent_encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push('%');
                let hi = (b >> 4) & 0x0F;
                let lo = b & 0x0F;
                out.push(
                    char::from_digit(hi as u32, 16)
                        .unwrap_or('0')
                        .to_ascii_uppercase(),
                );
                out.push(
                    char::from_digit(lo as u32, 16)
                        .unwrap_or('0')
                        .to_ascii_uppercase(),
                );
            }
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct BrowserExtensionGuideDialog {
    pub extension_dir: String,
    pub status_message: Option<String>,
}

impl BrowserExtensionGuideDialog {
    pub fn new(base_dir: Option<&Path>) -> Self {
        let resolved = resolve_extension_directory(base_dir);
        Self {
            extension_dir: resolved.to_string_lossy().into_owned(),
            status_message: None,
        }
    }

    pub fn extension_dir_path(&self) -> PathBuf {
        PathBuf::from(&self.extension_dir)
    }

    pub fn copy_path(&mut self, clipboard: &mut dyn ClipboardBackend) -> bool {
        if clipboard.set_text(&self.extension_dir) {
            self.status_message = Some("Copied extension folder path to clipboard!".to_string());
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
            "Browser Extension Setup Guide (Manifest V3)",
            vec![
                Button::new(
                    "ext_open_folder",
                    "Open Extension Folder",
                    ButtonVariant::Primary,
                )
                .with_width(166.0),
                Button::new("ext_copy_path", "Copy Path", ButtonVariant::Secondary)
                    .with_width(102.0),
                Button::new("ext_close", "Close", ButtonVariant::Secondary).with_width(88.0),
            ],
        )
        .with_preferred_size(BROWSER_EXT_GUIDE_WIDTH_DIP, BROWSER_EXT_GUIDE_HEIGHT_DIP);
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 16.0;
        let w = (content.width - 32.0).max(200.0);
        let mut y = content.y + 12.0;

        draw_list.draw_text(
            RectF::new(x, y, w, 24.0),
            "MHS Download Manager Integration Module (Chrome / Brave / Edge / Opera)",
            TextDrawStyle::default().with_size(13.5).with_weight(700),
            ColorToken::AccentPrimary,
        );
        y += 30.0;

        let card = RectF::new(x, y, w, (content.bottom() - y - 34.0).max(140.0));
        draw_list.fill_rounded_rect(card, 8.0, ColorToken::BackgroundCard);
        draw_list.stroke_rounded_rect(card, 8.0, 1.0, ColorToken::Border);

        let steps = [
            "1. Open chrome://extensions, brave://extensions, or edge://extensions in your browser.",
            "2. Enable 'Developer mode' in the top-right corner of the Extensions page.",
            "3. Click 'Load unpacked' and select the extension folder shown below:",
            &self.extension_dir,
            "4. Verify the MHS badge turns green (local bridge active on 127.0.0.1).",
            "5. Optional: open Options -> Downloads -> Register Native Host with your Extension ID.",
        ];
        let mut sy = card.y + 12.0;
        for (idx, line) in steps.iter().enumerate() {
            let is_path = idx == 3;
            draw_list.draw_text(
                RectF::new(
                    card.x + 12.0,
                    sy,
                    card.width - 24.0,
                    if is_path { 26.0 } else { 24.0 },
                ),
                line,
                TextDrawStyle::default()
                    .with_size(if is_path { 11.5 } else { 12.0 })
                    .with_weight(if is_path { 700 } else { 400 })
                    .with_word_wrapping(true),
                if is_path {
                    ColorToken::AccentCyan
                } else {
                    ColorToken::TextPrimary
                },
            );
            sy += if is_path { 30.0 } else { 26.0 };
        }

        if let Some(ref st) = self.status_message {
            draw_validation_banner(
                draw_list,
                RectF::new(x, content.bottom() - 28.0, w, 22.0),
                st,
                false,
            );
        }
        Ok(())
    }
}

fn resolve_extension_directory(base_dir: Option<&Path>) -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        let beside = exe_dir.join("extension");
        if beside.is_dir() {
            return beside;
        }
        let parent_ext = exe_dir.join("..").join("extension");
        if parent_ext.is_dir() {
            return parent_ext;
        }
    }
    if let Some(dir) = base_dir {
        let candidate = dir.join("extension");
        if candidate.is_dir() {
            return candidate;
        }
    }
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|p| p.join("extension")))
        .unwrap_or_else(|| PathBuf::from("extension"))
}

#[derive(Debug, Clone)]
pub struct CliMcpHelpDialog {
    pub help_text: String,
    pub scroll_offset: usize,
    pub last_copied: Option<String>,
}

impl Default for CliMcpHelpDialog {
    fn default() -> Self {
        Self::new()
    }
}

impl CliMcpHelpDialog {
    pub fn new() -> Self {
        let help_text = concat!(
            "MHS Download Manager Command-Line, Auto-Updater & MCP Switches:\n\n",
            "IDM-Compatible Switches:\n",
            "  mdm.exe /d <URL> [/p Path] [/f FileName] [/n] [/q] [/a] [/s]\n\n",
            "Subcommands & Automation:\n",
            "  mdm.exe --cli list | add <url> | pause <id> | resume <id> | cancel <id>\n",
            "  mdm.exe --cli check-update [--json]     Check GitHub Releases for updates\n",
            "  mdm.exe --cli update [--verify-only]    Verify SHA256SUMS.txt & install update\n",
            "  mdm.exe --cli pair                      Print LAN Web UI URL, PIN & QR code\n",
            "  mdm.exe --mcp                           Start JSON-RPC 2.0 MCP server (16 tools)\n",
            "  mdm.exe --headless                      Run daemon + browser bridge without GUI\n\n",
            "Bridge & Security Notes:\n",
            "  - Browser extension bridge listens on 127.0.0.1 with HMAC/token auth.\n",
            "  - LAN Remote Web UI binds only when explicitly enabled in LAN Remote QR Pairing."
        )
        .to_string();
        Self {
            help_text,
            scroll_offset: 0,
            last_copied: None,
        }
    }

    pub fn copy_all(&mut self, clipboard: &mut dyn ClipboardBackend) -> bool {
        if clipboard.set_text(&self.help_text) {
            self.last_copied = Some("Copied CLI & MCP reference to clipboard!".to_string());
            true
        } else {
            false
        }
    }

    pub fn scroll_by(&mut self, delta: isize) -> bool {
        let total = self.help_text.lines().count();
        let max_off = total.saturating_sub(12);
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
            "Command-Line & MCP Automation Help",
            vec![
                Button::new("cli_copy", "Copy Reference", ButtonVariant::Primary).with_width(132.0),
                Button::new("cli_close", "Close", ButtonVariant::Secondary).with_width(92.0),
            ],
        )
        .with_preferred_size(CLI_MCP_HELP_WIDTH_DIP, CLI_MCP_HELP_HEIGHT_DIP);
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 14.0;
        let w = (content.width - 28.0).max(200.0);
        let box_rect = RectF::new(
            x,
            content.y + 12.0,
            w,
            (content.height
                - if self.last_copied.is_some() {
                    46.0
                } else {
                    24.0
                })
            .max(120.0),
        );
        draw_list.fill_rounded_rect(box_rect, 6.0, ColorToken::BackgroundCard);
        draw_list.stroke_rounded_rect(box_rect, 6.0, 1.0, ColorToken::Border);

        let lines: Vec<&str> = self.help_text.lines().collect();
        let line_h = 19.0;
        let visible = ((box_rect.height - 14.0).max(0.0) / line_h)
            .floor()
            .max(1.0) as usize;
        let max_off = lines.len().saturating_sub(visible);
        let off = self.scroll_offset.min(max_off);
        let has_scroll = lines.len() > visible;
        let sb_w = if has_scroll { 8.0 } else { 0.0 };

        draw_list.push_clip(box_rect.inset(2.0, 2.0));
        for (i, line) in lines.iter().skip(off).take(visible).enumerate() {
            let ly = box_rect.y + 8.0 + (i as f32) * line_h;
            let is_heading = line.ends_with(':');
            let is_cmd = line.trim_start().starts_with("mdm.exe");
            draw_list.draw_text(
                RectF::new(
                    box_rect.x + 10.0,
                    ly,
                    (box_rect.width - 20.0 - sb_w).max(80.0),
                    line_h,
                ),
                line,
                TextDrawStyle::default()
                    .with_size(11.5)
                    .with_weight(if is_heading { 700 } else { 400 }),
                if is_heading {
                    ColorToken::AccentPrimary
                } else if is_cmd {
                    ColorToken::AccentCyan
                } else {
                    ColorToken::TextPrimary
                },
            );
        }
        draw_list.pop_clip();
        if has_scroll {
            draw_vertical_scrollbar(
                draw_list,
                RectF::from_ltrb(
                    box_rect.right() - sb_w - 1.0,
                    box_rect.y + 2.0,
                    box_rect.right() - 2.0,
                    box_rect.bottom() - 2.0,
                ),
                lines.len(),
                visible,
                off,
            );
        }
        if let Some(ref msg) = self.last_copied {
            draw_validation_banner(
                draw_list,
                RectF::new(x, content.bottom() - 28.0, w, 22.0),
                msg,
                false,
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct QueueCountdownDialog {
    pub queue_name: String,
    pub power_action: String,
    pub run_command_when_done: Option<String>,
    pub exit_app_when_done: bool,
    pub hang_up_when_done: bool,
    pub total_seconds: u32,
    pub seconds_remaining: u32,
    pub execute_command: Option<EngineCommand>,
    started_at: Instant,
}

impl QueueCountdownDialog {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        queue_name: String,
        power_action: String,
        run_command_when_done: Option<String>,
        exit_app_when_done: bool,
        hang_up_when_done: bool,
        countdown_secs: u32,
        execute_command: Option<EngineCommand>,
    ) -> Self {
        let total = countdown_secs.clamp(1, 300);
        Self {
            queue_name,
            power_action,
            run_command_when_done,
            exit_app_when_done,
            hang_up_when_done,
            total_seconds: total,
            seconds_remaining: total,
            execute_command,
            started_at: Instant::now(),
        }
    }

    pub fn tick_now(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.started_at).as_secs() as u32;
        let next = self.total_seconds.saturating_sub(elapsed);
        if next != self.seconds_remaining {
            self.seconds_remaining = next;
            true
        } else {
            false
        }
    }

    pub fn is_expired(&self) -> bool {
        self.seconds_remaining == 0
    }

    pub fn take_execute_command(&mut self) -> Option<EngineCommand> {
        self.execute_command.take()
    }

    pub fn action_summary(&self) -> String {
        let mut parts = Vec::new();
        if !self.power_action.trim().is_empty() && !self.power_action.eq_ignore_ascii_case("None") {
            parts.push(self.power_action.clone());
        }
        if self.hang_up_when_done {
            parts.push("Hang Up".to_string());
        }
        if self
            .run_command_when_done
            .as_deref()
            .is_some_and(|c| !c.trim().is_empty())
        {
            parts.push("Run Command".to_string());
        }
        if self.exit_app_when_done {
            parts.push("Exit App".to_string());
        }
        if parts.is_empty() {
            "Complete".to_string()
        } else {
            parts.join(" + ")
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
        let primary_label = if !self.power_action.trim().is_empty()
            && !self.power_action.eq_ignore_ascii_case("None")
        {
            format!("{} Now", self.power_action)
        } else {
            "Execute Now".to_string()
        };
        let frame = ModalDialogFrame::new(
            "Queue Post-Completion Action",
            vec![
                Button::new("qcd_now", primary_label, ButtonVariant::Danger).with_width(136.0),
                Button::new("qcd_cancel", "Cancel Action", ButtonVariant::Secondary)
                    .with_width(126.0),
            ],
        )
        .with_preferred_size(QUEUE_COUNTDOWN_WIDTH_DIP, QUEUE_COUNTDOWN_HEIGHT_DIP);
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 16.0;
        let w = (content.width - 32.0).max(160.0);

        let msg = format!(
            "Queue \"{}\" has finished all downloads.\nSystem action [{}] will execute in {} second(s) unless canceled.",
            self.queue_name,
            self.action_summary(),
            self.seconds_remaining,
        );
        draw_list.draw_text(
            RectF::new(x, content.y + 14.0, w, 54.0),
            &msg,
            TextDrawStyle::default()
                .with_size(12.5)
                .with_weight(600)
                .with_word_wrapping(true),
            ColorToken::TextPrimary,
        );

        let bar_rect = RectF::new(x, content.y + 78.0, w, 14.0);
        draw_list.fill_rounded_rect(bar_rect, 4.0, ColorToken::ProgressBarTrack);
        let frac = if self.total_seconds > 0 {
            (self.seconds_remaining as f32 / self.total_seconds as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let fill_w = bar_rect.width * frac;
        if fill_w > 0.0 {
            draw_list.fill_rounded_rect(
                RectF::new(bar_rect.x, bar_rect.y, fill_w, bar_rect.height),
                4.0,
                ColorToken::AccentRed,
            );
        }
        draw_list.stroke_rounded_rect(bar_rect, 4.0, 1.0, ColorToken::Border);
        Ok(())
    }
}
