use mhs_app::{DownloadRowView, EngineCommand, QueueSummaryView};
use mhs_core::error::MhsResult;
use mhs_core::models::{AppConfig, QueueConfig};

use crate::theme_runtime::{ColorToken, ThemePaletteRuntime};
use crate::widgets::{
    Button, ButtonVariant, Checkbox, DrawList, Dropdown, ModalDialogFrame, RectF, TextDrawStyle,
    TextInput,
};

use super::progress_dialog::draw_vertical_scrollbar;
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
    pub new_queue_name_input: TextInput,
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
    pub periodic_sync_min_input: TextInput,
    pub quota_megabytes: i32,
    pub quota_mb_input: TextInput,
    pub exit_when_done: Checkbox,
    pub hang_up_when_done: Checkbox,
    pub run_command_input: TextInput,
    pub power_action_dropdown: Dropdown,
    pub queue_items: Vec<DownloadRowView>,
    pub selected_item_index: Option<usize>,
    pub running_queues: Vec<String>,
    pub items_scroll_offset: usize,
    pub last_visible_items: usize,
    pub validation_error: Option<String>,
    all_items: Vec<DownloadRowView>,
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
            "Restart".to_string(),
            "LogOff".to_string(),
        ];
        let mut dlg = Self {
            queues,
            selected_queue_index: 0,
            new_queue_name_input: TextInput::new("sch_new_q_name")
                .with_placeholder("New queue name"),
            enable_start: Checkbox::new("sch_en_start", "Start queue at (HH:mm)", false),
            start_time_input: TextInput::new("sch_start_hhmm"),
            enable_stop: Checkbox::new("sch_en_stop", "Stop queue at (HH:mm)", false),
            stop_time_input: TextInput::new("sch_stop_hhmm"),
            once_date_input: TextInput::new("sch_once_date")
                .with_placeholder("Optional YYYY-MM-DD"),
            day_checks: [true; 7],
            start_on_startup: Checkbox::new("sch_startup", "Start on app launch", false),
            max_concurrent: 4,
            retries_per_file: 3,
            periodic_sync: Checkbox::new("sch_psync", "Periodic sync (min):", false),
            periodic_sync_minutes: 120,
            periodic_sync_min_input: TextInput::new("sch_psync_min").with_placeholder("120"),
            quota_megabytes: 0,
            quota_mb_input: TextInput::new("sch_quota_mb").with_placeholder("0 = unlimited"),
            exit_when_done: Checkbox::new("sch_exit_done", "Exit app when done", false),
            hang_up_when_done: Checkbox::new(
                "sch_hangup",
                "Disconnect Dial-Up/VPN",
                cfg.hang_up_when_done,
            ),
            run_command_input: TextInput::new("sch_run_cmd")
                .with_placeholder("Optional shell command when queue finishes"),
            power_action_dropdown: Dropdown::new("sch_power", power_opts),
            queue_items: Vec::new(),
            selected_item_index: None,
            running_queues: Vec::new(),
            items_scroll_offset: 0,
            last_visible_items: 5,
            validation_error: None,
            all_items: items.to_vec(),
        };
        dlg.load_selected_queue(items);
        dlg
    }

    pub fn sync_from_snapshot(&mut self, items: &[DownloadRowView], queues: &[QueueSummaryView]) {
        self.all_items = items.to_vec();
        self.running_queues = queues
            .iter()
            .filter(|q| q.is_running)
            .map(|q| q.queue_name.clone())
            .collect();
        if let Some(q) = self.queues.get(self.selected_queue_index) {
            let prev_id = self
                .selected_item_index
                .and_then(|i| self.queue_items.get(i))
                .map(|r| r.id.clone());
            self.queue_items = self
                .all_items
                .iter()
                .filter(|it| it.queue_name.eq_ignore_ascii_case(&q.queue_name))
                .cloned()
                .collect();
            self.selected_item_index = prev_id
                .and_then(|id| self.queue_items.iter().position(|r| r.id == id))
                .or_else(|| (!self.queue_items.is_empty()).then_some(0));
        }
    }

    pub fn is_queue_running(&self, queue_name: &str) -> bool {
        self.running_queues
            .iter()
            .any(|name| name.eq_ignore_ascii_case(queue_name))
    }

    pub fn commit_current_queue_to_draft(&mut self) {
        let Some(q) = self.queues.get_mut(self.selected_queue_index) else {
            return;
        };
        q.enable_scheduled_start = self.enable_start.checked;
        if let Ok(hhmm) = validate_hhmm(self.start_time_input.text()) {
            q.start_time_hhmm = hhmm;
        }
        q.enable_scheduled_stop = self.enable_stop.checked;
        if let Ok(hhmm) = validate_hhmm(self.stop_time_input.text()) {
            q.stop_time_hhmm = hhmm;
        }
        let once_raw = self.once_date_input.text().trim();
        if once_raw.is_empty() {
            q.once_at_date_yyyy_mm_dd.clear();
        } else if let Ok(d) = validate_yyyy_mm_dd(once_raw) {
            q.once_at_date_yyyy_mm_dd = d;
        }
        let days: Vec<&str> = WEEKDAY_NAMES
            .iter()
            .enumerate()
            .filter_map(|(i, d)| self.day_checks[i].then_some(*d))
            .collect();
        q.active_days_csv = days.join(",");
        q.start_on_startup = self.start_on_startup.checked;
        q.max_concurrent_files = self.max_concurrent.clamp(1, 16);
        q.retries_per_file = self.retries_per_file.clamp(0, 99);
        q.enable_periodic_sync = self.periodic_sync.checked;
        if let Ok(mins) = self.periodic_sync_min_input.text().trim().parse::<i32>() {
            self.periodic_sync_minutes = mins.clamp(5, 10_080);
        }
        q.periodic_sync_minutes = self.periodic_sync_minutes.clamp(5, 10_080);
        if let Ok(mb) = self.quota_mb_input.text().trim().parse::<i32>() {
            self.quota_megabytes = mb.max(0);
        }
        q.quota_megabytes = self.quota_megabytes.max(0);
        q.exit_app_when_done = self.exit_when_done.checked;
        q.run_command_when_done = self.run_command_input.text().trim().to_string();
        q.system_power_action_when_done = self
            .power_action_dropdown
            .selected_text()
            .unwrap_or("None")
            .to_string();
    }

    pub fn select_queue(&mut self, idx: usize) -> bool {
        if idx >= self.queues.len() {
            return false;
        }
        if idx == self.selected_queue_index {
            return false;
        }
        self.commit_current_queue_to_draft();
        self.selected_queue_index = idx;
        self.items_scroll_offset = 0;
        let cached = self.all_items.clone();
        self.load_selected_queue(&cached);
        true
    }

    pub fn load_selected_queue(&mut self, all_items: &[DownloadRowView]) {
        if !all_items.is_empty() {
            self.all_items = all_items.to_vec();
        }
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
        self.periodic_sync_min_input
            .set_text(self.periodic_sync_minutes.to_string());
        self.quota_megabytes = q.quota_megabytes.max(0);
        self.quota_mb_input
            .set_text(self.quota_megabytes.to_string());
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
            "restart" => 4,
            "logoff" => 5,
            _ => 0,
        };
        self.power_action_dropdown.select(Some(p_idx));

        self.queue_items = self
            .all_items
            .iter()
            .filter(|it| it.queue_name.eq_ignore_ascii_case(&q.queue_name))
            .cloned()
            .collect();
        self.items_scroll_offset = 0;
        self.selected_item_index = (!self.queue_items.is_empty()).then_some(0);
    }

    pub fn add_queue(&mut self, name: &str) -> Result<(), String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            let err = "Queue name cannot be empty".to_string();
            self.validation_error = Some(err.clone());
            return Err(err);
        }
        if self
            .queues
            .iter()
            .any(|q| q.queue_name.eq_ignore_ascii_case(trimmed))
        {
            let err = format!("Queue \"{trimmed}\" already exists");
            self.validation_error = Some(err.clone());
            return Err(err);
        }
        self.commit_current_queue_to_draft();
        self.queues.push(QueueConfig {
            queue_name: trimmed.to_string(),
            ..Default::default()
        });
        self.selected_queue_index = self.queues.len() - 1;
        let cached = self.all_items.clone();
        self.load_selected_queue(&cached);
        self.validation_error = None;
        Ok(())
    }

    pub fn add_queue_from_input(&mut self) -> Result<(), String> {
        let name = self.new_queue_name_input.text().to_string();
        self.add_queue(&name)?;
        self.new_queue_name_input.set_text("");
        Ok(())
    }

    pub fn delete_selected_queue(&mut self) -> Result<(), String> {
        let Some(q) = self.queues.get(self.selected_queue_index) else {
            let err = "No queue selected".to_string();
            self.validation_error = Some(err.clone());
            return Err(err);
        };
        if q.queue_name.eq_ignore_ascii_case("Main Download Queue")
            || q.queue_name.eq_ignore_ascii_case("Synchronization Queue")
        {
            let err = "Built-in queues cannot be deleted".to_string();
            self.validation_error = Some(err.clone());
            return Err(err);
        }
        self.queues.remove(self.selected_queue_index);
        self.selected_queue_index = self.selected_queue_index.saturating_sub(1);
        let cached = self.all_items.clone();
        self.load_selected_queue(&cached);
        self.validation_error = None;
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

    pub fn move_selected_item_up_command(&mut self) -> Option<EngineCommand> {
        let idx = self.selected_item_index?;
        let id = self.queue_items.get(idx)?.id.clone();
        if self.move_item_up(idx) {
            Some(EngineCommand::MoveQueueItemOrder { id, delta: -1 })
        } else {
            None
        }
    }

    pub fn move_selected_item_down_command(&mut self) -> Option<EngineCommand> {
        let idx = self.selected_item_index?;
        let id = self.queue_items.get(idx)?.id.clone();
        if self.move_item_down(idx) {
            Some(EngineCommand::MoveQueueItemOrder { id, delta: 1 })
        } else {
            None
        }
    }

    pub fn remove_selected_item_command(&mut self) -> Option<EngineCommand> {
        let idx = self.selected_item_index?;
        if idx >= self.queue_items.len() {
            return None;
        }
        let removed = self.queue_items.remove(idx);
        if let Some(it) = self.all_items.iter_mut().find(|r| r.id == removed.id) {
            it.queue_name.clear();
        }
        self.selected_item_index = if self.queue_items.is_empty() {
            None
        } else {
            Some(idx.min(self.queue_items.len() - 1))
        };
        Some(EngineCommand::AssignQueue {
            id: removed.id,
            queue_name: String::new(),
        })
    }

    pub fn scroll_items(&mut self, delta: isize) -> bool {
        let vis = self.last_visible_items.max(1);
        if self.queue_items.len() <= vis {
            self.items_scroll_offset = 0;
            return false;
        }
        let max_off = self.queue_items.len().saturating_sub(vis);
        let next = if delta < 0 {
            self.items_scroll_offset
                .saturating_sub(delta.unsigned_abs())
                .min(max_off)
        } else {
            self.items_scroll_offset
                .saturating_add(delta as usize)
                .min(max_off)
        };
        let changed = next != self.items_scroll_offset;
        self.items_scroll_offset = next;
        changed
    }

    pub fn validate_selected(&mut self) -> Result<(String, String, String), String> {
        let start_raw = self.start_time_input.text().trim();
        let start = if start_raw.is_empty() && !self.enable_start.checked {
            "00:00".to_string()
        } else {
            validate_hhmm(start_raw).inspect_err(|e| {
                self.validation_error = Some(e.clone());
            })?
        };
        let stop_raw = self.stop_time_input.text().trim();
        let stop = if stop_raw.is_empty() && !self.enable_stop.checked {
            "06:00".to_string()
        } else {
            validate_hhmm(stop_raw).inspect_err(|e| {
                self.validation_error = Some(e.clone());
            })?
        };
        let once_raw = self.once_date_input.text().trim();
        let once = if once_raw.is_empty() {
            String::new()
        } else {
            validate_yyyy_mm_dd(once_raw).inspect_err(|e| {
                self.validation_error = Some(e.clone());
            })?
        };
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
        let psync_raw = self.periodic_sync_min_input.text().trim();
        if !psync_raw.is_empty() {
            match psync_raw.parse::<i32>() {
                Ok(v) if (5..=10_080).contains(&v) => self.periodic_sync_minutes = v,
                _ => {
                    let err = "Periodic sync interval must be 5..=10080 minutes".to_string();
                    self.validation_error = Some(err.clone());
                    return Err(err);
                }
            }
        }
        let quota_raw = self.quota_mb_input.text().trim();
        if !quota_raw.is_empty() {
            match quota_raw.parse::<i32>() {
                Ok(v) if v >= 0 => self.quota_megabytes = v,
                _ => {
                    let err = "Queue quota (MB) must be >= 0".to_string();
                    self.validation_error = Some(err.clone());
                    return Err(err);
                }
            }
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

    pub fn start_with_autosave(
        &mut self,
        cfg: &mut AppConfig,
    ) -> Result<Vec<EngineCommand>, String> {
        let mut cmds = vec![self.apply_to_config(cfg)?];
        if let Some(cmd) = self.start_selected_queue_command() {
            cmds.push(cmd);
        }
        Ok(cmds)
    }

    pub fn stop_with_autosave(
        &mut self,
        cfg: &mut AppConfig,
    ) -> Result<Vec<EngineCommand>, String> {
        let mut cmds = vec![self.apply_to_config(cfg)?];
        if let Some(cmd) = self.stop_selected_queue_command() {
            cmds.push(cmd);
        }
        Ok(cmds)
    }

    pub fn close_autosave_command(&mut self, cfg: &mut AppConfig) -> Option<EngineCommand> {
        self.apply_to_config(cfg).ok()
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
        let left_w = 210.0;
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
        let q_list_bottom = left.bottom() - 66.0;
        let mut qy = left.y + 8.0;
        for (idx, q) in self.queues.iter().enumerate() {
            if qy + 26.0 > q_list_bottom {
                break;
            }
            let row = RectF::new(left.x + 6.0, qy, left.width - 12.0, 26.0);
            if idx == self.selected_queue_index {
                draw_list.fill_rounded_rect(row, 4.0, ColorToken::AccentPrimary);
            }
            let running = self.is_queue_running(&q.queue_name);
            let label = if running {
                format!("{} (Running)", q.queue_name)
            } else {
                q.queue_name.clone()
            };
            draw_list.draw_text(
                row.inset(8.0, 0.0),
                &label,
                TextDrawStyle::default().with_size(11.5).with_weight(
                    if running || idx == self.selected_queue_index {
                        600
                    } else {
                        400
                    },
                ),
                if idx == self.selected_queue_index {
                    ColorToken::CloseTextHot
                } else if running {
                    ColorToken::AccentGreen
                } else {
                    ColorToken::TextPrimary
                },
            );
            record_action_hit(&mut hits, row, format!("sch_q:{idx}"));
            qy += 28.0;
        }

        render_text_input(
            &self.new_queue_name_input,
            "sch_new_q_name",
            RectF::new(left.x + 6.0, left.bottom() - 60.0, left.width - 12.0, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        let q_btn_w = ((left.width - 18.0) * 0.5).max(60.0);
        render_action_button(
            "sch_add_q",
            "+ Add Queue",
            ButtonVariant::Secondary,
            RectF::new(left.x + 6.0, left.bottom() - 30.0, q_btn_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "sch_del_q",
            "Delete Queue",
            ButtonVariant::Danger,
            RectF::new(left.x + 12.0 + q_btn_w, left.bottom() - 30.0, q_btn_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );

        let mut y = right.y;
        render_checkbox(
            &self.enable_start,
            "sch_en_start",
            RectF::new(right.x, y, 174.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_text_input(
            &self.start_time_input,
            "sch_start_hhmm",
            RectF::new(right.x + 178.0, y, 66.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        draw_field_label(
            draw_list,
            RectF::new(right.x + 252.0, y, 74.0, 22.0),
            "Once Date:",
        );
        render_text_input(
            &self.once_date_input,
            "sch_once_date",
            RectF::new(right.x + 328.0, y, (right.width - 328.0).max(80.0), 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 27.0;

        render_checkbox(
            &self.enable_stop,
            "sch_en_stop",
            RectF::new(right.x, y, 174.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_text_input(
            &self.stop_time_input,
            "sch_stop_hhmm",
            RectF::new(right.x + 178.0, y, 66.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_checkbox(
            &self.start_on_startup,
            "sch_startup",
            RectF::new(right.x + 252.0, y, (right.width - 252.0).max(120.0), 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 27.0;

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
        y += 27.0;

        draw_list.draw_text(
            RectF::new(right.x, y, 96.0, 22.0),
            &format!("Files: {}", self.max_concurrent),
            TextDrawStyle::default().with_size(11.5).with_weight(600),
            ColorToken::TextSecondary,
        );
        render_action_button(
            "sch_conc_dec",
            "-",
            ButtonVariant::Secondary,
            RectF::new(right.x + 98.0, y, 24.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "sch_conc_inc",
            "+",
            ButtonVariant::Secondary,
            RectF::new(right.x + 125.0, y, 24.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        draw_list.draw_text(
            RectF::new(right.x + 158.0, y, 78.0, 22.0),
            &format!("Retries: {}", self.retries_per_file),
            TextDrawStyle::default().with_size(11.5).with_weight(600),
            ColorToken::TextSecondary,
        );
        render_action_button(
            "sch_ret_dec",
            "-",
            ButtonVariant::Secondary,
            RectF::new(right.x + 238.0, y, 24.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "sch_ret_inc",
            "+",
            ButtonVariant::Secondary,
            RectF::new(right.x + 265.0, y, 24.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        draw_field_label(
            draw_list,
            RectF::new(right.x + 298.0, y, 72.0, 22.0),
            "Quota MB:",
        );
        render_text_input(
            &self.quota_mb_input,
            "sch_quota_mb",
            RectF::new(right.x + 372.0, y, (right.width - 372.0).max(60.0), 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 27.0;

        render_checkbox(
            &self.periodic_sync,
            "sch_psync",
            RectF::new(right.x, y, 162.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_text_input(
            &self.periodic_sync_min_input,
            "sch_psync_min",
            RectF::new(right.x + 166.0, y, 64.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_checkbox(
            &self.exit_when_done,
            "sch_exit_done",
            RectF::new(right.x + 240.0, y, 150.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_checkbox(
            &self.hang_up_when_done,
            "sch_hangup",
            RectF::new(right.x + 394.0, y, (right.width - 394.0).max(110.0), 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 27.0;

        draw_field_label(
            draw_list,
            RectF::new(right.x, y, 96.0, 22.0),
            "Power Action:",
        );
        let power_rect = RectF::new(right.x + 100.0, y, 128.0, 22.0);
        draw_field_label(
            draw_list,
            RectF::new(right.x + 236.0, y, 80.0, 22.0),
            "Run Cmd:",
        );
        render_text_input(
            &self.run_command_input,
            "sch_run_cmd",
            RectF::new(right.x + 318.0, y, (right.width - 318.0).max(90.0), 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 30.0;

        draw_kv_row(
            draw_list,
            right.x,
            y,
            (right.width - 196.0).max(100.0),
            "Files in Queue:",
            &format!("{} item(s)", self.queue_items.len()),
        );
        render_action_button(
            "sch_item_up",
            "Up",
            ButtonVariant::Secondary,
            RectF::new(right.right() - 188.0, y, 44.0, 20.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "sch_item_down",
            "Down",
            ButtonVariant::Secondary,
            RectF::new(right.right() - 140.0, y, 48.0, 20.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "sch_item_remove",
            "Remove",
            ButtonVariant::Danger,
            RectF::new(right.right() - 88.0, y, 86.0, 20.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 24.0;

        let list_bottom = if self.validation_error.is_some() {
            right.bottom() - 30.0
        } else {
            right.bottom()
        };
        let list_rect = RectF::from_ltrb(right.x, y, right.right(), list_bottom.max(y + 44.0));
        draw_list.fill_rect(list_rect, ColorToken::BackgroundCard);
        draw_list.stroke_rect(list_rect, 1.0, ColorToken::Border);

        let row_h = 20.0;
        let vis = ((list_rect.height - 4.0).max(0.0) / row_h).floor().max(1.0) as usize;
        let max_off = self.queue_items.len().saturating_sub(vis);
        let off = self.items_scroll_offset.min(max_off);
        let has_scroll = self.queue_items.len() > vis;
        let sb_w = if has_scroll { 8.0 } else { 0.0 };
        let row_w = (list_rect.width - sb_w - 8.0).max(80.0);

        draw_list.push_clip(list_rect.inset(1.0, 1.0));
        for (i, item) in self.queue_items.iter().skip(off).take(vis).enumerate() {
            let actual_idx = off + i;
            let ry = list_rect.y + 2.0 + (i as f32) * row_h;
            let item_rect = RectF::new(list_rect.x + 2.0, ry, row_w, row_h);
            if self.selected_item_index == Some(actual_idx) {
                draw_list.fill_rounded_rect(item_rect, 3.0, ColorToken::CaptionButtonHover);
            }
            draw_kv_row(
                draw_list,
                list_rect.x + 6.0,
                ry,
                row_w - 6.0,
                &item.file_name,
                &format!(
                    "{} ({})",
                    format_bytes_compact(item.total_bytes),
                    item.status_text
                ),
            );
            record_action_hit(&mut hits, item_rect, format!("sch_item:{actual_idx}"));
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
                self.queue_items.len(),
                vis,
                off,
            );
        }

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
