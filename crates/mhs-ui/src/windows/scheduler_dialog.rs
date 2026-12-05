use mhs_app::{DownloadRowView, EngineCommand};
use mhs_core::error::MhsResult;
use mhs_core::models::{AppConfig, QueueConfig};

use crate::theme_runtime::{ColorToken, ThemePaletteRuntime};
use crate::widgets::{
    Button, ButtonVariant, Checkbox, DrawList, Dropdown, ModalDialogFrame, RectF, TextDrawStyle,
    TextInput,
};

use super::{
    DialogHit, draw_field_label, draw_kv_row, draw_validation_banner, format_bytes_compact,
    record_action_hit, render_action_button, render_checkbox, render_dropdown,
    render_modal_frame_with_hits, render_text_input, validate_hhmm, validate_yyyy_mm_dd,
};

pub const WEEKDAY_NAMES: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

#[derive(Debug, Clone)]
pub struct SchedulerDialog {
    pub queues: Vec<QueueConfig>,
    pub selected_queue_index: usize,
    pub enable_start: Checkbox,
    pub start_time_input: TextInput,
    pub enable_stop: Checkbox,
    pub stop_time_input: TextInput,
    pub once_date_input: TextInput,
    pub day_checks: [bool; 7],
    pub start_on_startup: Checkbox,
    pub max_concurrent: i32,
    pub retries_per_file: i32,
    pub periodic_sync: Checkbox,
    pub periodic_sync_minutes: i32,
    pub quota_megabytes: i32,
    pub exit_when_done: Checkbox,
    pub hang_up_when_done: Checkbox,
    pub run_command_input: TextInput,
    pub power_action_dropdown: Dropdown,
    pub queue_items: Vec<DownloadRowView>,
    pub selected_item_index: Option<usize>,
    pub validation_error: Option<String>,
}

impl SchedulerDialog {
    pub fn new(cfg: &AppConfig, items: &[DownloadRowView]) -> Self {
        let queues = if cfg.queues.is_empty() {
            AppConfig::default_queues()
        } else {
            cfg.queues.clone()
        };
        let power_opts = vec![
            "None".to_string(),
            "Sleep".to_string(),
            "Hibernate".to_string(),
            "Shutdown".to_string(),
        ];
        let mut dlg = Self {
            queues,
            selected_queue_index: 0,
            enable_start: Checkbox::new("sch_en_start", "Start queue at (HH:mm)", false),
            start_time_input: TextInput::new("sch_start_hhmm"),
            enable_stop: Checkbox::new("sch_en_stop", "Stop queue at (HH:mm)", false),
            stop_time_input: TextInput::new("sch_stop_hhmm"),
            once_date_input: TextInput::new("sch_once_date").with_placeholder("YYYY-MM-DD"),
            day_checks: [true; 7],
            start_on_startup: Checkbox::new("sch_startup", "Start on app launch", false),
            max_concurrent: 4,
            retries_per_file: 3,
            periodic_sync: Checkbox::new("sch_psync", "Periodic sync check", false),
            periodic_sync_minutes: 120,
            quota_megabytes: 0,
            exit_when_done: Checkbox::new("sch_exit_done", "Exit app when done", false),
            hang_up_when_done: Checkbox::new(
                "sch_hangup",
                "Disconnect Dial-Up/VPN when done",
                cfg.hang_up_when_done,
            ),
            run_command_input: TextInput::new("sch_run_cmd").with_placeholder("Optional command"),
            power_action_dropdown: Dropdown::new("sch_power", power_opts),
            queue_items: Vec::new(),
            selected_item_index: None,
            validation_error: None,
        };
        dlg.load_selected_queue(items);
        dlg
    }

    pub fn load_selected_queue(&mut self, all_items: &[DownloadRowView]) {
        let Some(q) = self.queues.get(self.selected_queue_index).cloned() else {
            return;
        };
        self.enable_start.checked = q.enable_scheduled_start;
        self.start_time_input.set_text(&q.start_time_hhmm);
        self.enable_stop.checked = q.enable_scheduled_stop;
        self.stop_time_input.set_text(&q.stop_time_hhmm);
        self.once_date_input.set_text(&q.once_at_date_yyyy_mm_dd);
        for (idx, day) in WEEKDAY_NAMES.iter().enumerate() {
            self.day_checks[idx] = q
                .active_days_csv
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case(day));
        }
        self.start_on_startup.checked = q.start_on_startup;
        self.max_concurrent = q.max_concurrent_files.clamp(1, 16);
        self.retries_per_file = q.retries_per_file.clamp(0, 99);
        self.periodic_sync.checked = q.enable_periodic_sync;
        self.periodic_sync_minutes = q.periodic_sync_minutes.clamp(5, 10_080);
        self.quota_megabytes = q.quota_megabytes.max(0);
        self.exit_when_done.checked = q.exit_app_when_done;
        self.run_command_input.set_text(&q.run_command_when_done);
        let p_idx = match q
            .system_power_action_when_done
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "sleep" => 1,
            "hibernate" => 2,
            "shutdown" => 3,
            _ => 0,
        };
        self.power_action_dropdown.select(Some(p_idx));

        self.queue_items = all_items
            .iter()
            .filter(|it| it.queue_name.eq_ignore_ascii_case(&q.queue_name))
            .cloned()
            .collect();
        self.selected_item_index = (!self.queue_items.is_empty()).then_some(0);
    }

    pub fn add_queue(&mut self, name: &str) -> Result<(), String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err("Queue name cannot be empty".to_string());
        }
        if self
            .queues
            .iter()
            .any(|q| q.queue_name.eq_ignore_ascii_case(trimmed))
        {
            return Err(format!("Queue \"{trimmed}\" already exists"));
        }
        self.queues.push(QueueConfig {
            queue_name: trimmed.to_string(),
            ..Default::default()
        });
        self.selected_queue_index = self.queues.len() - 1;
        Ok(())
    }

    pub fn delete_selected_queue(&mut self) -> Result<(), String> {
        let Some(q) = self.queues.get(self.selected_queue_index) else {
            return Err("No queue selected".to_string());
        };
        if q.queue_name.eq_ignore_ascii_case("Main Download Queue")
            || q.queue_name.eq_ignore_ascii_case("Synchronization Queue")
        {
            return Err("Built-in queues cannot be deleted".to_string());
        }
        self.queues.remove(self.selected_queue_index);
        self.selected_queue_index = self.selected_queue_index.saturating_sub(1);
        Ok(())
    }

    pub fn move_item_up(&mut self, idx: usize) -> bool {
        if idx > 0 && idx < self.queue_items.len() {
            self.queue_items.swap(idx, idx - 1);
            self.selected_item_index = Some(idx - 1);
            true
        } else {
            false
        }
    }

    pub fn move_item_down(&mut self, idx: usize) -> bool {
        if idx + 1 < self.queue_items.len() {
            self.queue_items.swap(idx, idx + 1);
            self.selected_item_index = Some(idx + 1);
            true
        } else {
            false
        }
    }

    pub fn validate_selected(&mut self) -> Result<(String, String, String), String> {
        let start = validate_hhmm(self.start_time_input.text()).inspect_err(|e| {
            self.validation_error = Some(e.clone());
        })?;
        let stop = validate_hhmm(self.stop_time_input.text()).inspect_err(|e| {
            self.validation_error = Some(e.clone());
        })?;
        let once = validate_yyyy_mm_dd(self.once_date_input.text()).inspect_err(|e| {
            self.validation_error = Some(e.clone());
        })?;
        if !(1..=16).contains(&self.max_concurrent) {
            let err = "Max concurrent files must be 1..=16".to_string();
            self.validation_error = Some(err.clone());
            return Err(err);
        }
        if !(0..=99).contains(&self.retries_per_file) {
            let err = "Retries per file must be 0..=99".to_string();
            self.validation_error = Some(err.clone());
            return Err(err);
        }
        self.validation_error = None;
        Ok((start, stop, once))
    }

    pub fn apply_to_config(&mut self, cfg: &mut AppConfig) -> Result<EngineCommand, String> {
        let (start, stop, once) = self.validate_selected()?;
        if let Some(q) = self.queues.get_mut(self.selected_queue_index) {
            q.enable_scheduled_start = self.enable_start.checked;
            q.start_time_hhmm = start;
            q.enable_scheduled_stop = self.enable_stop.checked;
            q.stop_time_hhmm = stop;
            q.once_at_date_yyyy_mm_dd = once;
            let days: Vec<&str> = WEEKDAY_NAMES
                .iter()
                .enumerate()
                .filter_map(|(i, d)| self.day_checks[i].then_some(*d))
                .collect();
            q.active_days_csv = days.join(",");
            q.start_on_startup = self.start_on_startup.checked;
            q.max_concurrent_files = self.max_concurrent;
            q.retries_per_file = self.retries_per_file;
            q.enable_periodic_sync = self.periodic_sync.checked;
            q.periodic_sync_minutes = self.periodic_sync_minutes.clamp(5, 10_080);
            q.quota_megabytes = self.quota_megabytes.max(0);
            q.exit_app_when_done = self.exit_when_done.checked;
            q.run_command_when_done = self.run_command_input.text().trim().to_string();
            q.system_power_action_when_done = self
                .power_action_dropdown
                .selected_text()
                .unwrap_or("None")
                .to_string();
        }
        cfg.queues = self.queues.clone();
        cfg.hang_up_when_done = self.hang_up_when_done.checked;
        Ok(EngineCommand::update_config(cfg.clone()))
    }

    pub fn start_selected_queue_command(&self) -> Option<EngineCommand> {
        self.queues
            .get(self.selected_queue_index)
            .map(|q| EngineCommand::StartQueue {
                queue_name: q.queue_name.clone(),
            })
    }

    pub fn stop_selected_queue_command(&self) -> Option<EngineCommand> {
        self.queues
            .get(self.selected_queue_index)
            .map(|q| EngineCommand::StopQueue {
                queue_name: q.queue_name.clone(),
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
            "Scheduler & Queues",
            vec![
                Button::new("sch_start", "Start Now", ButtonVariant::Secondary),
                Button::new("sch_stop", "Stop Queue", ButtonVariant::Secondary),
                Button::new("sch_apply", "Apply", ButtonVariant::Success),
                Button::new("sch_close", "Close", ButtonVariant::Secondary),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let left_w = 200.0;
        let left = RectF::new(
            content.x + 12.0,
            content.y + 10.0,
            left_w,
            content.height - 20.0,
        );
        let right = RectF::from_ltrb(
            left.right() + 14.0,
            left.y,
            content.right() - 12.0,
            left.bottom(),
        );

        draw_list.fill_rounded_rect(left, 6.0, ColorToken::BackgroundCard);
        draw_list.stroke_rounded_rect(left, 6.0, 1.0, ColorToken::Border);
        let mut qy = left.y + 8.0;
        for (idx, q) in self.queues.iter().enumerate() {
            let row = RectF::new(left.x + 6.0, qy, left.width - 12.0, 26.0);
            if idx == self.selected_queue_index {
                draw_list.fill_rounded_rect(row, 4.0, ColorToken::AccentPrimary);
            }
            draw_list.draw_text(
                row.inset(8.0, 0.0),
                &q.queue_name,
                TextDrawStyle::default().with_size(12.0),
                if idx == self.selected_queue_index {
                    ColorToken::CloseTextHot
                } else {
                    ColorToken::TextPrimary
                },
            );
            record_action_hit(&mut hits, row, format!("sch_q:{idx}"));
            qy += 30.0;
        }

        let mut y = right.y;
        render_checkbox(
            &self.enable_start,
            "sch_en_start",
            RectF::new(right.x, y, 180.0, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_text_input(
            &self.start_time_input,
            "sch_start_hhmm",
            RectF::new(right.x + 188.0, y, 80.0, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        draw_field_label(
            draw_list,
            RectF::new(right.x + 280.0, y, 80.0, 24.0),
            "Once Date:",
        );
        render_text_input(
            &self.once_date_input,
            "sch_once_date",
            RectF::new(right.x + 360.0, y, (right.width - 360.0).max(80.0), 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 30.0;

        render_checkbox(
            &self.enable_stop,
            "sch_en_stop",
            RectF::new(right.x, y, 180.0, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_text_input(
            &self.stop_time_input,
            "sch_stop_hhmm",
            RectF::new(right.x + 188.0, y, 80.0, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_checkbox(
            &self.start_on_startup,
            "sch_startup",
            RectF::new(right.x + 280.0, y, (right.width - 280.0).max(120.0), 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 30.0;

        let day_w = ((right.width - 24.0) / 7.0).clamp(36.0, 56.0);
        for (idx, day) in WEEKDAY_NAMES.iter().enumerate() {
            render_action_button(
                format!("sch_day:{idx}"),
                day,
                if self.day_checks[idx] {
                    ButtonVariant::Primary
                } else {
                    ButtonVariant::Secondary
                },
                RectF::new(right.x + (idx as f32) * (day_w + 4.0), y, day_w, 22.0),
                palette,
                draw_list,
                &mut hits,
            );
        }
        y += 28.0;
        draw_kv_row(
            draw_list,
            right.x,
            y,
            right.width - 70.0,
            "Concurrency / Retries:",
            &format!(
                "{} files | {} retries | Quota {} MB",
                self.max_concurrent, self.retries_per_file, self.quota_megabytes
            ),
        );
        render_action_button(
            "sch_conc_dec",
            "-",
            ButtonVariant::Secondary,
            RectF::new(right.right() - 62.0, y, 28.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "sch_conc_inc",
            "+",
            ButtonVariant::Secondary,
            RectF::new(right.right() - 30.0, y, 28.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 26.0;
        draw_field_label(
            draw_list,
            RectF::new(right.x, y, 130.0, 24.0),
            "Power on Done:",
        );
        let power_rect = RectF::new(right.x + 136.0, y, 150.0, 24.0);
        y += 34.0;

        draw_kv_row(
            draw_list,
            right.x,
            y,
            right.width - 110.0,
            "Files in Queue:",
            &format!("{} items", self.queue_items.len()),
        );
        render_action_button(
            "sch_item_up",
            "Up",
            ButtonVariant::Secondary,
            RectF::new(right.right() - 102.0, y, 48.0, 20.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "sch_item_down",
            "Down",
            ButtonVariant::Secondary,
            RectF::new(right.right() - 50.0, y, 48.0, 20.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 24.0;
        for (idx, item) in self.queue_items.iter().take(5).enumerate() {
            let item_rect = RectF::new(right.x, y, right.width, 20.0);
            if self.selected_item_index == Some(idx) {
                draw_list.fill_rounded_rect(item_rect, 3.0, ColorToken::CaptionButtonHover);
            }
            draw_kv_row(
                draw_list,
                right.x,
                y,
                right.width,
                &item.file_name,
                &format!(
                    "{} ({})",
                    format_bytes_compact(item.total_bytes),
                    item.status_text
                ),
            );
            record_action_hit(&mut hits, item_rect, format!("sch_item:{idx}"));
            y += 20.0;
        }

        // Paint dropdown last so open menu renders cleanly over queue list.
        render_dropdown(
            &self.power_action_dropdown,
            "sch_power",
            power_rect,
            palette,
            draw_list,
            &mut hits,
        );

        if let Some(ref e) = self.validation_error {
            draw_validation_banner(
                draw_list,
                RectF::new(right.x, right.bottom() - 26.0, right.width, 22.0),
                e,
                true,
            );
        }
        Ok(())
    }
}
