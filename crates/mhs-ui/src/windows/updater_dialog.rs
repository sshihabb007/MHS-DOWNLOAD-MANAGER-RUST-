use mhs_app::{
    EngineCommand, InstallMode, ReleaseCatalogEntry, UpdateCheckResult, UpdateInstallState,
    UpdateStatusView, VersionSwitchDirection, normalize_version_string,
};
use mhs_core::error::MhsResult;
use mhs_core::models::AppConfig;

use crate::font_cache::TextAlignment;
use crate::theme_runtime::{ColorToken, ThemePaletteRuntime};
use crate::widgets::{
    Button, ButtonVariant, DrawList, ModalDialogFrame, RectF, TextDrawStyle, ThemeColor,
};

use super::progress_dialog::draw_vertical_scrollbar;
use super::rss_pairing_utils::wrap_multiline_text;
use super::{
    DialogHit, draw_kv_row, format_bytes_compact, render_action_button,
    render_modal_frame_with_hits,
};

const FALLBACK_GITHUB_RELEASES_URL: &str =
    "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoUpdaterStage {
    Checking,
    UpdateAvailable,
    Downloading {
        bytes_received: u64,
        total_bytes: u64,
    },
    VerifyingSha256,
    Swapping,
    ReadyToRestart,
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct AutoUpdaterDialog {
    pub update_info: UpdateCheckResult,
    pub direction: VersionSwitchDirection,
    pub explicit_switch_tag: Option<String>,
    pub stage: AutoUpdaterStage,
    pub progress_percent: f32,
    pub status_text: String,
    pub notes_scroll_offset: usize,
}

impl AutoUpdaterDialog {
    pub fn checking() -> Self {
        let ver = env!("CARGO_PKG_VERSION").to_string();
        Self {
            update_info: UpdateCheckResult {
                ok: true,
                update_available: false,
                current_version: ver.clone(),
                latest_version: ver.clone(),
                tag_name: format!("v{ver}"),
                release_title: format!("v{ver}"),
                ..Default::default()
            },
            direction: VersionSwitchDirection::Upgrade,
            explicit_switch_tag: None,
            stage: AutoUpdaterStage::Checking,
            progress_percent: 0.0,
            status_text: "Checking GitHub Releases for updates...".to_string(),
            notes_scroll_offset: 0,
        }
    }

    pub fn new(update_info: UpdateCheckResult) -> Self {
        let (stage, status_text) = if !update_info.ok {
            let err = if update_info.error_message.trim().is_empty() {
                "Update check failed.".to_string()
            } else {
                update_info.error_message.clone()
            };
            (AutoUpdaterStage::Failed(err.clone()), err)
        } else if !update_info.update_available {
            (
                AutoUpdaterStage::UpdateAvailable,
                format!(
                    "Already running the latest version (v{}).",
                    update_info.current_version
                ),
            )
        } else {
            let sha_note = if update_info.sha256_sums_asset.is_some() {
                "SHA256SUMS.txt verification ready before restart."
            } else {
                "Ready to download and verify release package."
            };
            (AutoUpdaterStage::UpdateAvailable, sha_note.to_string())
        };
        Self {
            update_info,
            direction: VersionSwitchDirection::Upgrade,
            explicit_switch_tag: None,
            stage,
            progress_percent: 0.0,
            status_text,
            notes_scroll_offset: 0,
        }
    }

    pub fn for_version_switch(
        tag_name: &str,
        current_version: &str,
        direction: VersionSwitchDirection,
        install_mode: InstallMode,
        entry: Option<&ReleaseCatalogEntry>,
    ) -> Self {
        let cur_norm = normalize_version_string(if current_version.trim().is_empty() {
            env!("CARGO_PKG_VERSION")
        } else {
            current_version
        });
        let update_info = if let Some(rel) = entry {
            let mut info = rel.to_update_check_result(&cur_norm);
            info.ok = true;
            info.update_available = true;
            info.install_mode = rel.install_mode;
            info
        } else {
            let target_ver = normalize_version_string(tag_name);
            let clean_tag = if tag_name.trim().is_empty() {
                format!("v{target_ver}")
            } else {
                tag_name.trim().to_string()
            };
            UpdateCheckResult {
                ok: true,
                update_available: true,
                current_version: cur_norm,
                latest_version: target_ver,
                tag_name: clean_tag.clone(),
                release_title: clean_tag,
                html_url: FALLBACK_GITHUB_RELEASES_URL.to_string(),
                install_mode,
                ..Default::default()
            }
        };
        let total_bytes = update_info
            .primary_asset
            .as_ref()
            .and_then(|a| u64::try_from(a.size).ok())
            .unwrap_or(0);
        let explicit_tag = if update_info.tag_name.trim().is_empty() {
            format!("v{}", update_info.latest_version)
        } else {
            update_info.tag_name.clone()
        };
        let status_text = format!("Downloading v{}...", update_info.latest_version);
        Self {
            update_info,
            direction,
            explicit_switch_tag: Some(explicit_tag),
            stage: AutoUpdaterStage::Downloading {
                bytes_received: 0,
                total_bytes,
            },
            progress_percent: 0.0,
            status_text,
            notes_scroll_offset: 0,
        }
    }

    pub fn apply_update_status(&mut self, status: &UpdateStatusView) {
        if let Some(dir) = status.target_direction {
            self.direction = dir;
        }
        let target_ver_override = status
            .target_version
            .as_deref()
            .map(normalize_version_string)
            .filter(|v| !v.is_empty());

        let is_explicit_switch = self.explicit_switch_tag.is_some()
            || self.direction != VersionSwitchDirection::Upgrade
            || target_ver_override.is_some();

        if let Some(ref target_ver) = target_ver_override {
            if self.update_info.latest_version != *target_ver {
                if let Some(rel) = status.available_releases.iter().find(|r| {
                    normalize_version_string(&r.version).eq_ignore_ascii_case(target_ver)
                        || normalize_version_string(&r.tag_name).eq_ignore_ascii_case(target_ver)
                }) {
                    let cur = if status.current_version.trim().is_empty() {
                        env!("CARGO_PKG_VERSION")
                    } else {
                        status.current_version.as_str()
                    };
                    let mut info = rel.to_update_check_result(cur);
                    info.ok = true;
                    info.update_available = true;
                    self.update_info = info;
                } else {
                    self.update_info.latest_version = target_ver.clone();
                    self.update_info.tag_name = format!("v{target_ver}");
                    self.update_info.update_available = true;
                }
            }
        } else if let Some(ref res) = status.latest_result {
            let preserve_active_install = matches!(
                self.stage,
                AutoUpdaterStage::Downloading { .. }
                    | AutoUpdaterStage::VerifyingSha256
                    | AutoUpdaterStage::Swapping
                    | AutoUpdaterStage::ReadyToRestart
            );
            if !preserve_active_install
                && !is_explicit_switch
                && (matches!(self.stage, AutoUpdaterStage::Checking) || &self.update_info != res)
            {
                *self = Self::new(res.clone());
            }
        }

        let target_display = self.target_version_display();
        match &status.install_state {
            UpdateInstallState::Idle => {
                if status.checking {
                    self.stage = AutoUpdaterStage::Checking;
                    self.progress_percent = 0.0;
                    self.status_text = "Checking GitHub Releases for updates...".to_string();
                } else if let Some(ref err) = status.last_error {
                    self.stage = AutoUpdaterStage::Failed(err.clone());
                    self.status_text = err.clone();
                } else if !is_explicit_switch
                    && let Some(ref res) = status.latest_result
                    && !res.update_available
                    && matches!(self.stage, AutoUpdaterStage::Downloading { .. })
                {
                    *self = Self::new(res.clone());
                }
            }
            UpdateInstallState::Downloading {
                bytes_received,
                total_bytes,
            } => {
                self.set_progress(*bytes_received, *total_bytes);
                self.status_text = if *total_bytes > 0 {
                    format!(
                        "Downloading v{target_display} ({} / {})...",
                        format_bytes_compact(*bytes_received as i64),
                        format_bytes_compact(*total_bytes as i64)
                    )
                } else if *bytes_received > 0 {
                    format!(
                        "Downloading v{target_display} ({})...",
                        format_bytes_compact(*bytes_received as i64)
                    )
                } else {
                    format!("Downloading v{target_display}...")
                };
            }
            UpdateInstallState::VerifyingSha256 => {
                self.stage = AutoUpdaterStage::VerifyingSha256;
                self.progress_percent = 100.0;
                self.status_text = "Verifying SHA-256...".to_string();
            }
            UpdateInstallState::Swapping => {
                self.stage = AutoUpdaterStage::Swapping;
                self.progress_percent = 100.0;
                self.status_text = "Swapping & Cleaning Old Files...".to_string();
            }
            UpdateInstallState::ReadyToRestart => {
                self.stage = AutoUpdaterStage::ReadyToRestart;
                self.progress_percent = 100.0;
                self.status_text = "Restarting...".to_string();
            }
            UpdateInstallState::Failed(err) => {
                self.stage = AutoUpdaterStage::Failed(err.clone());
                self.status_text = err.clone();
            }
        }
    }

    pub fn apply_download_progress(&mut self, bytes_received: u64, total_bytes: u64, stage: &str) {
        let lower = stage.trim().to_ascii_lowercase();
        if lower.contains("verif") {
            self.stage = AutoUpdaterStage::VerifyingSha256;
            self.progress_percent = 100.0;
            self.status_text = "Verifying SHA-256...".to_string();
        } else if lower.contains("swap") || lower.contains("clean") {
            self.stage = AutoUpdaterStage::Swapping;
            self.progress_percent = 100.0;
            self.status_text = "Swapping & Cleaning Old Files...".to_string();
        } else if lower.contains("restart") || lower.contains("ready") {
            self.stage = AutoUpdaterStage::ReadyToRestart;
            self.progress_percent = 100.0;
            self.status_text = "Restarting...".to_string();
        } else {
            let target_display = self.target_version_display();
            self.set_progress(bytes_received, total_bytes);
            self.status_text = if total_bytes > 0 {
                format!(
                    "Downloading v{target_display} ({} / {})...",
                    format_bytes_compact(bytes_received as i64),
                    format_bytes_compact(total_bytes as i64)
                )
            } else if bytes_received > 0 {
                format!(
                    "Downloading v{target_display} ({})...",
                    format_bytes_compact(bytes_received as i64)
                )
            } else {
                format!("Downloading v{target_display}...")
            };
        }
    }

    fn target_version_display(&self) -> String {
        let ver = normalize_version_string(&self.update_info.latest_version);
        if !ver.is_empty() {
            ver
        } else {
            normalize_version_string(&self.update_info.tag_name)
        }
    }

    pub fn start_install_and_restart(&mut self) {
        let total = self
            .update_info
            .primary_asset
            .as_ref()
            .and_then(|a| u64::try_from(a.size).ok())
            .unwrap_or(0);
        self.stage = AutoUpdaterStage::Downloading {
            bytes_received: 0,
            total_bytes: total,
        };
        self.status_text = format!("Downloading v{}...", self.target_version_display());
    }

    pub fn is_downloading(&self) -> bool {
        matches!(self.stage, AutoUpdaterStage::Downloading { .. })
    }

    pub fn cancel_or_close_command(&mut self) -> Option<EngineCommand> {
        if self.is_downloading() {
            self.stage = AutoUpdaterStage::UpdateAvailable;
            self.progress_percent = 0.0;
            self.status_text = match self.direction {
                VersionSwitchDirection::Upgrade => "Update download cancelled.".to_string(),
                VersionSwitchDirection::Rollback => "Version rollback cancelled.".to_string(),
                VersionSwitchDirection::Reinstall => "Version reinstall cancelled.".to_string(),
            };
            Some(EngineCommand::CancelUpdate)
        } else {
            None
        }
    }

    pub fn recheck_command(&mut self) -> EngineCommand {
        self.direction = VersionSwitchDirection::Upgrade;
        self.explicit_switch_tag = None;
        self.stage = AutoUpdaterStage::Checking;
        self.progress_percent = 0.0;
        self.status_text = "Checking GitHub Releases for updates...".to_string();
        EngineCommand::CheckForUpdates { force: true }
    }

    pub fn github_release_url(&self) -> Option<&str> {
        let u = self.update_info.html_url.trim();
        if !u.is_empty() {
            Some(u)
        } else {
            Some(FALLBACK_GITHUB_RELEASES_URL)
        }
    }

    pub fn scroll_notes(&mut self, delta: isize) -> bool {
        let notes = if self.update_info.release_notes.trim().is_empty() {
            "Verified GitHub Release package."
        } else {
            self.update_info.release_notes.as_str()
        };
        let total = wrap_multiline_text(notes, 72).len();
        let max_off = total.saturating_sub(6);
        let next = if delta < 0 {
            self.notes_scroll_offset
                .saturating_sub(delta.unsigned_abs())
                .min(max_off)
        } else {
            self.notes_scroll_offset
                .saturating_add(delta as usize)
                .min(max_off)
        };
        let changed = next != self.notes_scroll_offset;
        self.notes_scroll_offset = next;
        changed
    }

    pub fn set_progress(&mut self, bytes_received: u64, total_bytes: u64) {
        self.progress_percent = if total_bytes > 0 {
            ((bytes_received as f64 / total_bytes as f64) * 100.0).clamp(0.0, 100.0) as f32
        } else {
            50.0
        };
        self.stage = AutoUpdaterStage::Downloading {
            bytes_received,
            total_bytes,
        };
    }

    pub fn skip_this_version(&self, cfg: &mut AppConfig) -> EngineCommand {
        cfg.skipped_update_version = self.update_info.latest_version.clone();
        EngineCommand::update_config(cfg.clone())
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
        let busy_finalizing = matches!(
            self.stage,
            AutoUpdaterStage::VerifyingSha256
                | AutoUpdaterStage::Swapping
                | AutoUpdaterStage::ReadyToRestart
        );
        let downloading = self.is_downloading();
        let is_active_switch = downloading || busy_finalizing;
        let target_ver = self.target_version_display();
        let can_install = self.update_info.update_available
            && matches!(
                self.stage,
                AutoUpdaterStage::UpdateAvailable | AutoUpdaterStage::Failed(_)
            );
        let skip_enabled = self.direction == VersionSwitchDirection::Upgrade
            && !downloading
            && !busy_finalizing
            && !(matches!(self.stage, AutoUpdaterStage::UpdateAvailable)
                && !self.update_info.update_available);
        let later_label = if downloading {
            "Cancel Download"
        } else if self.update_info.update_available
            && self.direction == VersionSwitchDirection::Upgrade
        {
            "Remind Later"
        } else {
            "Close"
        };

        let mut buttons = vec![
            Button::new("upd_skip", "Skip Version", ButtonVariant::Secondary)
                .with_enabled(skip_enabled),
            Button::new("upd_later", later_label, ButtonVariant::Secondary)
                .with_enabled(!busy_finalizing),
        ];
        if !can_install && !downloading && !busy_finalizing {
            buttons.push(
                Button::new("upd_recheck", "Re-check Now", ButtonVariant::Primary)
                    .with_enabled(!matches!(self.stage, AutoUpdaterStage::Checking)),
            );
        }
        let primary_label = match &self.stage {
            AutoUpdaterStage::Downloading { .. } => "Downloading...",
            AutoUpdaterStage::VerifyingSha256 => "Verifying...",
            AutoUpdaterStage::Swapping => "Swapping...",
            AutoUpdaterStage::ReadyToRestart => "Restarting...",
            _ => match self.direction {
                VersionSwitchDirection::Upgrade => "Install & Restart",
                VersionSwitchDirection::Rollback => "Rollback & Restart",
                VersionSwitchDirection::Reinstall => "Reinstall & Restart",
            },
        };
        let primary_variant = match self.direction {
            VersionSwitchDirection::Upgrade => ButtonVariant::Success,
            VersionSwitchDirection::Rollback => ButtonVariant::Danger,
            VersionSwitchDirection::Reinstall => ButtonVariant::Primary,
        };
        buttons
            .push(Button::new("upd_now", primary_label, primary_variant).with_enabled(can_install));

        let title = match (&self.stage, self.direction) {
            (AutoUpdaterStage::Checking, _) => {
                "Checking for Updates \u{2014} MHS Download Manager".to_string()
            }
            (AutoUpdaterStage::Failed(_), VersionSwitchDirection::Rollback) => {
                "Version Rollback Issue \u{2014} MHS Download Manager".to_string()
            }
            (AutoUpdaterStage::Failed(_), VersionSwitchDirection::Reinstall) => {
                "Reinstall Version Issue \u{2014} MHS Download Manager".to_string()
            }
            (AutoUpdaterStage::Failed(_), VersionSwitchDirection::Upgrade) => {
                "Update Check Issue \u{2014} MHS Download Manager".to_string()
            }
            (_, VersionSwitchDirection::Rollback) => {
                if is_active_switch {
                    format!("Version Rollback \u{2014} Rolling Back to v{target_ver}")
                } else {
                    "Version Rollback \u{2014} MHS Download Manager".to_string()
                }
            }
            (_, VersionSwitchDirection::Reinstall) => {
                if is_active_switch {
                    format!("Reinstall Version \u{2014} Reinstalling v{target_ver}")
                } else {
                    "Reinstall Version \u{2014} MHS Download Manager".to_string()
                }
            }
            (_, VersionSwitchDirection::Upgrade) => {
                if is_active_switch {
                    format!("Software Update \u{2014} Updating to v{target_ver}")
                } else if self.update_info.update_available {
                    "Software Update Available \u{2014} MHS Download Manager".to_string()
                } else {
                    "Software Up to Date \u{2014} MHS Download Manager".to_string()
                }
            }
        };
        let frame = ModalDialogFrame::new(&title, buttons);
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 14.0;
        let w = content.width - 28.0;
        let mut y = content.y + 10.0;

        let banner_rect = RectF::new(x, y, w, 34.0);
        let banner_tok = match (&self.stage, self.direction) {
            (AutoUpdaterStage::Failed(_), _) => ColorToken::AccentRed,
            (AutoUpdaterStage::ReadyToRestart, _) => ColorToken::AccentGreen,
            (_, VersionSwitchDirection::Rollback) => ColorToken::AccentAmber,
            (_, VersionSwitchDirection::Reinstall) => ColorToken::AccentCyan,
            _ if self.update_info.update_available => ColorToken::AccentPrimary,
            _ => ColorToken::AccentCyan,
        };
        draw_list.fill_rounded_rect(banner_rect, 6.0, ThemeColor::with_alpha(banner_tok, 0.14));
        draw_list.stroke_rounded_rect(banner_rect, 6.0, 1.0, banner_tok);
        let banner_msg = match (&self.stage, self.direction) {
            (AutoUpdaterStage::Checking, _) => "Contacting GitHub Releases...".to_string(),
            (AutoUpdaterStage::Failed(_), VersionSwitchDirection::Rollback) => {
                format!("Unable to roll back to v{target_ver}.")
            }
            (AutoUpdaterStage::Failed(_), VersionSwitchDirection::Reinstall) => {
                format!("Unable to reinstall v{target_ver}.")
            }
            (AutoUpdaterStage::Failed(_), VersionSwitchDirection::Upgrade) => {
                "Unable to complete update check or install.".to_string()
            }
            (_, VersionSwitchDirection::Rollback) => {
                if is_active_switch {
                    format!(
                        "Rolling Back to v{target_ver} (from v{})",
                        self.update_info.current_version
                    )
                } else {
                    format!(
                        "Version Rollback to v{target_ver} ready (currently v{})",
                        self.update_info.current_version
                    )
                }
            }
            (_, VersionSwitchDirection::Reinstall) => {
                if is_active_switch {
                    format!("Reinstalling v{target_ver}")
                } else {
                    format!("Reinstall v{target_ver} ready")
                }
            }
            (_, VersionSwitchDirection::Upgrade) => {
                if is_active_switch {
                    format!(
                        "Updating to v{target_ver} (from v{})",
                        self.update_info.current_version
                    )
                } else if self.update_info.update_available {
                    format!(
                        "New release {} is available (you are running v{})",
                        if self.update_info.release_title.trim().is_empty() {
                            format!("v{target_ver}")
                        } else {
                            self.update_info.release_title.clone()
                        },
                        self.update_info.current_version
                    )
                } else {
                    format!(
                        "You are running the latest release (v{}).",
                        self.update_info.current_version
                    )
                }
            }
        };
        draw_list.draw_text(
            RectF::new(
                banner_rect.x + 10.0,
                banner_rect.y,
                (banner_rect.width - 168.0).max(120.0),
                banner_rect.height,
            ),
            &banner_msg,
            TextDrawStyle::default()
                .with_size(12.0)
                .with_weight(700)
                .with_alignment(TextAlignment::Leading),
            banner_tok,
        );
        render_action_button(
            "upd_open_github",
            "GitHub Release",
            ButtonVariant::Secondary,
            RectF::new(
                banner_rect.right() - 146.0,
                banner_rect.y + 5.0,
                138.0,
                24.0,
            ),
            palette,
            draw_list,
            &mut hits,
        );
        y += 42.0;

        draw_kv_row(
            draw_list,
            x,
            y,
            w,
            "Version:",
            &format!("v{} -> v{target_ver}", self.update_info.current_version),
        );
        y += 20.0;

        let asset_size = self
            .update_info
            .primary_asset
            .as_ref()
            .map_or(0, |a| a.size);
        let mode_label = match self.update_info.install_mode {
            InstallMode::Portable => "Portable Standalone (.exe / .zip)",
            InstallMode::InstalledSetup => "Windows Setup Installer (.exe)",
        };
        draw_kv_row(
            draw_list,
            x,
            y,
            w,
            "Package Mode:",
            &format!("{mode_label} ({})", format_bytes_compact(asset_size)),
        );
        y += 24.0;

        let notes_rect = RectF::new(x, y, w, (content.bottom() - y - 56.0).max(80.0));
        draw_list.fill_rounded_rect(notes_rect, 6.0, ColorToken::BackgroundCard);
        draw_list.stroke_rounded_rect(notes_rect, 6.0, 1.0, ColorToken::Border);

        let raw_notes = if self.update_info.release_notes.trim().is_empty() {
            "Verified GitHub Release package."
        } else {
            self.update_info.release_notes.as_str()
        };
        let wrap_cols = ((notes_rect.width - 28.0) / 6.8).max(28.0) as usize;
        let wrapped = wrap_multiline_text(raw_notes, wrap_cols);
        let line_h = 18.0;
        let vis = ((notes_rect.height - 12.0).max(0.0) / line_h)
            .floor()
            .max(1.0) as usize;
        let off = self
            .notes_scroll_offset
            .min(wrapped.len().saturating_sub(vis));
        let has_scroll = wrapped.len() > vis;
        let sb_w = if has_scroll { 8.0 } else { 0.0 };

        draw_list.push_clip(notes_rect.inset(2.0, 2.0));
        for (i, line) in wrapped.iter().skip(off).take(vis).enumerate() {
            let ly = notes_rect.y + 6.0 + (i as f32) * line_h;
            draw_list.draw_text(
                RectF::new(
                    notes_rect.x + 8.0,
                    ly,
                    (notes_rect.width - 16.0 - sb_w).max(80.0),
                    line_h,
                ),
                line,
                TextDrawStyle::default()
                    .with_size(11.5)
                    .with_trim(false)
                    .with_alignment(TextAlignment::Leading),
                ColorToken::TextPrimary,
            );
        }
        draw_list.pop_clip();
        if has_scroll {
            draw_vertical_scrollbar(
                draw_list,
                RectF::from_ltrb(
                    notes_rect.right() - sb_w - 1.0,
                    notes_rect.y + 2.0,
                    notes_rect.right() - 2.0,
                    notes_rect.bottom() - 2.0,
                ),
                wrapped.len(),
                vis,
                off,
            );
        }

        let bar_y = notes_rect.bottom() + 10.0;
        let bar_rect = RectF::new(x, bar_y, w, 16.0);
        draw_list.fill_rounded_rect(bar_rect, 4.0, ColorToken::BackgroundCard);
        let fill_w = bar_rect.width * (self.progress_percent / 100.0).clamp(0.0, 1.0);
        if fill_w > 0.0 {
            draw_list.fill_rounded_rect(
                RectF::new(bar_rect.x, bar_rect.y, fill_w, bar_rect.height),
                4.0,
                match self.direction {
                    VersionSwitchDirection::Rollback => ColorToken::AccentAmber,
                    VersionSwitchDirection::Reinstall => ColorToken::AccentCyan,
                    VersionSwitchDirection::Upgrade => ColorToken::AccentGreen,
                },
            );
        }
        draw_list.stroke_rounded_rect(bar_rect, 4.0, 1.0, ColorToken::Border);

        draw_list.draw_text(
            RectF::new(x, bar_rect.bottom() + 6.0, w, 20.0),
            &self.status_text,
            TextDrawStyle::default().with_size(11.5),
            match &self.stage {
                AutoUpdaterStage::Failed(_) => ColorToken::AccentRed,
                AutoUpdaterStage::ReadyToRestart => ColorToken::AccentGreen,
                AutoUpdaterStage::Swapping => ColorToken::AccentAmber,
                _ => ColorToken::TextSecondary,
            },
        );
        Ok(())
    }
}
