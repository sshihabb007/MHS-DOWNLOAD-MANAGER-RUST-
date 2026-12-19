use mhs_app::{
    EngineCommand, InstallMode, UpdateCheckResult, UpdateInstallState, UpdateStatusView,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoUpdaterStage {
    Checking,
    UpdateAvailable,
    Downloading {
        bytes_received: u64,
        total_bytes: u64,
    },
    VerifyingSha256,
    ReadyToRestart,
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct AutoUpdaterDialog {
    pub update_info: UpdateCheckResult,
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
            stage,
            progress_percent: 0.0,
            status_text,
            notes_scroll_offset: 0,
        }
    }

    pub fn apply_update_status(&mut self, status: &UpdateStatusView) {
        if let Some(ref res) = status.latest_result {
            let preserve_active_install = matches!(
                self.stage,
                AutoUpdaterStage::Downloading { .. }
                    | AutoUpdaterStage::VerifyingSha256
                    | AutoUpdaterStage::ReadyToRestart
            );
            if !preserve_active_install
                && (matches!(self.stage, AutoUpdaterStage::Checking) || &self.update_info != res)
            {
                *self = Self::new(res.clone());
            }
        }
        match &status.install_state {
            UpdateInstallState::Idle => {
                if status.checking {
                    self.stage = AutoUpdaterStage::Checking;
                    self.progress_percent = 0.0;
                    self.status_text = "Checking GitHub Releases for updates...".to_string();
                } else if let Some(ref err) = status.last_error {
                    self.stage = AutoUpdaterStage::Failed(err.clone());
                    self.status_text = err.clone();
                } else if let Some(ref res) = status.latest_result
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
                        "Downloading v{} ({} / {})...",
                        self.update_info.latest_version,
                        format_bytes_compact(*bytes_received as i64),
                        format_bytes_compact(*total_bytes as i64)
                    )
                } else {
                    format!(
                        "Downloading v{} ({})...",
                        self.update_info.latest_version,
                        format_bytes_compact(*bytes_received as i64)
                    )
                };
            }
            UpdateInstallState::VerifyingSha256 => {
                self.stage = AutoUpdaterStage::VerifyingSha256;
                self.progress_percent = 100.0;
                self.status_text =
                    "Verifying SHA-256 checksum and pinning verified package...".to_string();
            }
            UpdateInstallState::ReadyToRestart => {
                self.stage = AutoUpdaterStage::ReadyToRestart;
                self.progress_percent = 100.0;
                self.status_text =
                    "Verified update launched. Restarting MHS Download Manager...".to_string();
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
            self.status_text =
                "Verifying SHA-256 checksum and pinning verified package...".to_string();
        } else if lower.contains("restart") || lower.contains("ready") {
            self.stage = AutoUpdaterStage::ReadyToRestart;
            self.progress_percent = 100.0;
            self.status_text =
                "Verified update launched. Restarting MHS Download Manager...".to_string();
        } else {
            self.set_progress(bytes_received, total_bytes);
            self.status_text = if total_bytes > 0 {
                format!(
                    "Downloading v{} ({} / {})...",
                    self.update_info.latest_version,
                    format_bytes_compact(bytes_received as i64),
                    format_bytes_compact(total_bytes as i64)
                )
            } else {
                format!(
                    "Downloading v{} ({})...",
                    self.update_info.latest_version,
                    format_bytes_compact(bytes_received as i64)
                )
            };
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
        self.status_text = format!(
            "Downloading v{} from GitHub Releases...",
            self.update_info.latest_version
        );
    }

    pub fn is_downloading(&self) -> bool {
        matches!(self.stage, AutoUpdaterStage::Downloading { .. })
    }

    pub fn cancel_or_close_command(&mut self) -> Option<EngineCommand> {
        if self.is_downloading() {
            self.stage = AutoUpdaterStage::UpdateAvailable;
            self.progress_percent = 0.0;
            self.status_text = "Update download cancelled.".to_string();
            Some(EngineCommand::CancelUpdate)
        } else {
            None
        }
    }

    pub fn recheck_command(&mut self) -> EngineCommand {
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
            Some("https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER/releases/latest")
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
            AutoUpdaterStage::VerifyingSha256 | AutoUpdaterStage::ReadyToRestart
        );
        let downloading = self.is_downloading();
        let can_install = self.update_info.update_available
            && matches!(
                self.stage,
                AutoUpdaterStage::UpdateAvailable | AutoUpdaterStage::Failed(_)
            );
        let skip_enabled = !downloading
            && !busy_finalizing
            && !(matches!(self.stage, AutoUpdaterStage::UpdateAvailable)
                && !self.update_info.update_available);
        let later_label = if downloading {
            "Cancel Download"
        } else if self.update_info.update_available {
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
        buttons.push(
            Button::new(
                "upd_now",
                if downloading {
                    "Downloading..."
                } else if busy_finalizing {
                    "Installing..."
                } else {
                    "Install & Restart"
                },
                ButtonVariant::Success,
            )
            .with_enabled(can_install),
        );

        let title = match &self.stage {
            AutoUpdaterStage::Checking => "Checking for Updates \u{2014} MHS Download Manager",
            AutoUpdaterStage::Failed(_) => "Update Check Issue \u{2014} MHS Download Manager",
            _ if self.update_info.update_available => {
                "Software Update Available \u{2014} MHS Download Manager"
            }
            _ => "Software Up to Date \u{2014} MHS Download Manager",
        };
        let frame = ModalDialogFrame::new(title, buttons);
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 14.0;
        let w = content.width - 28.0;
        let mut y = content.y + 10.0;

        let banner_rect = RectF::new(x, y, w, 34.0);
        let banner_tok = match &self.stage {
            AutoUpdaterStage::Failed(_) => ColorToken::AccentRed,
            AutoUpdaterStage::ReadyToRestart => ColorToken::AccentGreen,
            _ if self.update_info.update_available => ColorToken::AccentPrimary,
            _ => ColorToken::AccentCyan,
        };
        draw_list.fill_rounded_rect(banner_rect, 6.0, ThemeColor::with_alpha(banner_tok, 0.14));
        draw_list.stroke_rounded_rect(banner_rect, 6.0, 1.0, banner_tok);
        let banner_msg = match &self.stage {
            AutoUpdaterStage::Checking => "Contacting GitHub Releases...".to_string(),
            AutoUpdaterStage::Failed(_) => {
                "Unable to complete update check or install.".to_string()
            }
            _ if self.update_info.update_available => format!(
                "New release {} is available (you are running v{})",
                if self.update_info.release_title.trim().is_empty() {
                    format!("v{}", self.update_info.latest_version)
                } else {
                    self.update_info.release_title.clone()
                },
                self.update_info.current_version
            ),
            _ => format!(
                "You are running the latest release (v{}).",
                self.update_info.current_version
            ),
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
            &format!(
                "v{} -> v{}",
                self.update_info.current_version, self.update_info.latest_version
            ),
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
                ColorToken::AccentGreen,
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
                _ => ColorToken::TextSecondary,
            },
        );
        Ok(())
    }
}
