use mhs_app::{EngineCommand, UpdateCheckResult, UpdateInstallState, UpdateStatusView};
use mhs_core::error::MhsResult;
use mhs_core::models::AppConfig;

use crate::theme_runtime::{ColorToken, ThemePaletteRuntime};
use crate::widgets::{Button, ButtonVariant, DrawList, ModalDialogFrame, RectF, TextDrawStyle};

use super::{DialogHit, draw_kv_row, format_bytes_compact, render_modal_frame_with_hits};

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
        let frame = ModalDialogFrame::new(
            "Software Update Available — MHS Download Manager",
            vec![
                Button::new("upd_skip", "Skip Version", ButtonVariant::Secondary),
                Button::new("upd_later", "Remind Later", ButtonVariant::Secondary),
                Button::new("upd_now", "Install & Restart", ButtonVariant::Success),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 14.0;
        let w = content.width - 28.0;
        let mut y = content.y + 12.0;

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
        y += 22.0;

        let asset_size = self
            .update_info
            .primary_asset
            .as_ref()
            .map_or(0, |a| a.size);
        draw_kv_row(
            draw_list,
            x,
            y,
            w,
            "Package:",
            &format!(
                "{:?} ({})",
                self.update_info.install_mode,
                format_bytes_compact(asset_size)
            ),
        );
        y += 26.0;

        let notes_rect = RectF::new(x, y, w, (content.height - 130.0).max(80.0));
        draw_list.fill_rounded_rect(notes_rect, 6.0, ColorToken::BackgroundCard);
        draw_list.stroke_rounded_rect(notes_rect, 6.0, 1.0, ColorToken::Border);
        draw_list.draw_text(
            notes_rect.inset(8.0, 6.0),
            if self.update_info.release_notes.is_empty() {
                "Verified GitHub Release package."
            } else {
                &self.update_info.release_notes
            },
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );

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
