//! Top vector toolbar (`RibbonBar`) with all 11 exact v1.2.4 action buttons,
//! 3-stop vertical gradient vector paths, and `Start Queue` / `Stop Queue` split dropdowns.

use std::f32::consts::PI;

use mhs_app::QueueSummaryView;
use mhs_core::error::MhsResult;
use taffy::{AlignItems, Dimension, FlexDirection, LengthPercentage, NodeId, Style};

use super::layout::{Hitbox, TaffyLayoutEngine, hit_test};
use super::uia::{UiaControlType, UiaNodeInfo};
use super::{DrawList, LinearGradientSpec, PointF, RectF, TextDrawStyle};
use crate::font_cache::TextAlignment;
use crate::theme_runtime::{ColorToken, RibbonIconKind, ThemePaletteRuntime};

const SPLIT_CHEVRON_WIDTH: f32 = 15.0;
const RIBBON_GAP: f32 = 1.0;
const DROPDOWN_ROW_HEIGHT: f32 = 26.0;
const DROPDOWN_SEPARATOR_HEIGHT: f32 = 9.0;

/// All 11 primary toolbar actions in [`RibbonBar`] matching `ShihabTopRibbonControl.cs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum RibbonActionId {
    AddUrl = 0,
    Resume = 1,
    Stop = 2,
    StopAll = 3,
    Delete = 4,
    DeleteCompleted = 5,
    Options = 6,
    Scheduler = 7,
    StartQueue = 8,
    StopQueue = 9,
    TellAFriend = 10,
}

impl RibbonActionId {
    pub const ALL: [Self; 11] = [
        Self::AddUrl,
        Self::Resume,
        Self::Stop,
        Self::StopAll,
        Self::Delete,
        Self::DeleteCompleted,
        Self::Options,
        Self::Scheduler,
        Self::StartQueue,
        Self::StopQueue,
        Self::TellAFriend,
    ];

    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::AddUrl => "Add URL",
            Self::Resume => "Resume",
            Self::Stop => "Stop",
            Self::StopAll => "Stop All",
            Self::Delete => "Delete",
            Self::DeleteCompleted => "Delete Completed",
            Self::Options => "Options",
            Self::Scheduler => "Scheduler",
            Self::StartQueue => "Start Queue",
            Self::StopQueue => "Stop Queue",
            Self::TellAFriend => "Tell a Friend",
        }
    }

    #[inline]
    pub const fn automation_id(self) -> &'static str {
        match self {
            Self::AddUrl => "ribbon_add_url",
            Self::Resume => "ribbon_resume",
            Self::Stop => "ribbon_stop",
            Self::StopAll => "ribbon_stop_all",
            Self::Delete => "ribbon_delete",
            Self::DeleteCompleted => "ribbon_delete_completed",
            Self::Options => "ribbon_options",
            Self::Scheduler => "ribbon_scheduler",
            Self::StartQueue => "ribbon_start_queue",
            Self::StopQueue => "ribbon_stop_queue",
            Self::TellAFriend => "ribbon_tell_friend",
        }
    }

    #[inline]
    pub const fn icon_kind(self) -> RibbonIconKind {
        match self {
            Self::AddUrl => RibbonIconKind::AddUrl,
            Self::Resume => RibbonIconKind::Resume,
            Self::Stop => RibbonIconKind::Stop,
            Self::StopAll => RibbonIconKind::StopAll,
            Self::Delete => RibbonIconKind::Delete,
            Self::DeleteCompleted => RibbonIconKind::DeleteCompleted,
            Self::Options => RibbonIconKind::Options,
            Self::Scheduler => RibbonIconKind::Scheduler,
            Self::StartQueue => RibbonIconKind::StartQueue,
            Self::StopQueue => RibbonIconKind::StopQueue,
            Self::TellAFriend => RibbonIconKind::TellAFriend,
        }
    }

    #[inline]
    pub const fn i18n_key(self) -> &'static str {
        match self {
            Self::AddUrl => "btn_add_url",
            Self::Resume => "btn_resume",
            Self::Stop => "btn_stop",
            Self::StopAll => "btn_stop_all",
            Self::Delete => "btn_delete",
            Self::DeleteCompleted => "btn_delete_completed",
            Self::Options => "btn_options",
            Self::Scheduler => "btn_scheduler",
            Self::StartQueue => "btn_start_queue",
            Self::StopQueue => "btn_stop_queue",
            Self::TellAFriend => "btn_tell_friend",
        }
    }

    /// Hover tooltip text matching `MHSdownloaD` `ShihabMainIdmWindow.LayoutAndInit.cs:958-1097`.
    #[inline]
    pub const fn tooltip(self) -> &'static str {
        match self {
            Self::AddUrl => "Add new download URL (Ctrl+N)",
            Self::Resume => "Resume selected download(s)",
            Self::Stop => "Pause/Stop selected download(s)",
            Self::StopAll => "Pause/Stop all active downloads",
            Self::Delete => {
                "Delete selected download(s) (Shift+Click to also delete file from disk)"
            }
            Self::DeleteCompleted => "Remove all completed downloads from the list",
            Self::Options => "Open MHS Download Manager Options & Settings",
            Self::Scheduler => "Open Scheduler & Queue Manager",
            Self::StartQueue => "Start Main Download Queue (click arrow to pick a queue)",
            Self::StopQueue => "Stop all running queues (click arrow to pick a queue)",
            Self::TellAFriend => "Share MHS Download Manager with a friend",
        }
    }

    #[inline]
    pub const fn has_split_dropdown(self) -> bool {
        matches!(self, Self::StartQueue | Self::StopQueue)
    }
}

/// Model entry inside the `Start Queue` / `Stop Queue` split dropdown menus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueDropdownItem {
    pub queue_name: String,
    pub is_running: bool,
    pub item_count: usize,
}

/// Action emitted when a split dropdown menu row is clicked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RibbonDropdownAction {
    StartQueue(String),
    StopQueue(String),
    StopAllQueues,
    OpenScheduler,
}

#[derive(Debug, Clone)]
enum DropdownVisualRow {
    Action {
        label: String,
        checked: bool,
        action: RibbonDropdownAction,
    },
    Separator,
}

/// Interactive hit-test result within [`RibbonBar`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RibbonHit {
    Primary(RibbonActionId),
    SplitDropdown(RibbonActionId),
    DropdownItem(usize),
}

/// `taffy`-laid-out vector ribbon bar containing all 11 v1.2.4 buttons and split queue menus.
#[derive(Debug)]
pub struct RibbonBar {
    enabled: [bool; 11],
    compact_mode: bool,
    visible: bool,
    language_code: String,
    rtl: bool,
    hovered: Option<RibbonHit>,
    pressed: Option<RibbonHit>,
    open_dropdown: Option<RibbonActionId>,
    queue_items: Vec<QueueDropdownItem>,
    dropdown_rows: Vec<DropdownVisualRow>,
    engine: TaffyLayoutEngine,
    root_node: Option<NodeId>,
    button_nodes: Vec<NodeId>,
    button_rects: Vec<RectF>,
    dropdown_rect: Option<RectF>,
    hitboxes: Vec<Hitbox<RibbonHit>>,
    last_layout_key: Option<(RectF, u32, bool, bool, Option<RibbonActionId>, usize)>,
}

impl Default for RibbonBar {
    fn default() -> Self {
        Self::new()
    }
}

impl RibbonBar {
    pub fn new() -> Self {
        Self {
            enabled: [true; 11],
            compact_mode: false,
            visible: true,
            language_code: "en".to_string(),
            rtl: false,
            hovered: None,
            pressed: None,
            open_dropdown: None,
            queue_items: Vec::new(),
            dropdown_rows: Vec::new(),
            engine: TaffyLayoutEngine::new(),
            root_node: None,
            button_nodes: Vec::new(),
            button_rects: Vec::new(),
            dropdown_rect: None,
            hitboxes: Vec::new(),
            last_layout_key: None,
        }
    }

    /// Updates UI localization language and RTL mirroring (`ar`, `ur`, `he`, `fa`).
    pub fn set_language(&mut self, lang_code: &str) {
        let next_rtl = crate::i18n::is_rtl(lang_code);
        self.language_code = lang_code.to_string();
        if self.rtl != next_rtl {
            self.rtl = next_rtl;
            self.last_layout_key = None;
        }
    }

    /// Explicitly toggles right-to-left ribbon layout mirroring.
    pub fn set_rtl(&mut self, rtl: bool) {
        if self.rtl != rtl {
            self.rtl = rtl;
            self.last_layout_key = None;
        }
    }

    #[inline]
    pub fn is_rtl(&self) -> bool {
        self.rtl
    }

    /// Returns `(button_rect, tooltip_text)` when hovering a ribbon button (and no dropdown/press is active).
    pub fn hovered_tooltip(&self) -> Option<(RectF, &'static str)> {
        if self.open_dropdown.is_some() || self.pressed.is_some() {
            return None;
        }
        let action = match self.hovered? {
            RibbonHit::Primary(a) | RibbonHit::SplitDropdown(a) => a,
            RibbonHit::DropdownItem(_) => return None,
        };
        let rect = self.button_rects.get(action as usize).copied()?;
        Some((rect, action.tooltip()))
    }

    #[inline]
    pub fn is_compact_mode(&self) -> bool {
        self.compact_mode
    }

    #[inline]
    pub fn set_compact_mode(&mut self, compact: bool) {
        if self.compact_mode != compact {
            self.compact_mode = compact;
            self.last_layout_key = None;
        }
    }

    #[inline]
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    #[inline]
    pub fn set_visible(&mut self, visible: bool) {
        if self.visible != visible {
            self.visible = visible;
            if !visible {
                self.close_dropdown();
            }
            self.last_layout_key = None;
        }
    }

    #[inline]
    pub fn preferred_height_dip(&self) -> f32 {
        if !self.visible {
            0.0
        } else if self.compact_mode {
            52.0
        } else {
            72.0
        }
    }

    #[inline]
    pub fn is_enabled(&self, action: RibbonActionId) -> bool {
        self.enabled[action as usize]
    }

    #[inline]
    pub fn set_enabled(&mut self, action: RibbonActionId, enabled: bool) {
        self.enabled[action as usize] = enabled;
    }

    #[inline]
    pub fn set_hovered(&mut self, hit: Option<RibbonHit>) {
        self.hovered = hit;
    }

    #[inline]
    pub fn set_pressed(&mut self, hit: Option<RibbonHit>) {
        self.pressed = hit;
    }

    #[inline]
    pub fn open_dropdown(&self) -> Option<RibbonActionId> {
        self.open_dropdown
    }

    #[inline]
    pub fn is_queues_dropdown_open(&self) -> bool {
        self.open_dropdown.is_some()
    }

    pub fn toggle_dropdown(&mut self, action: RibbonActionId) -> Option<RibbonActionId> {
        if !action.has_split_dropdown() {
            return None;
        }
        if self.open_dropdown == Some(action) {
            self.open_dropdown = None;
        } else {
            self.open_dropdown = Some(action);
        }
        self.rebuild_dropdown_rows();
        self.last_layout_key = None;
        self.open_dropdown
    }

    pub fn close_dropdown(&mut self) {
        if self.open_dropdown.is_some() {
            self.open_dropdown = None;
            self.dropdown_rows.clear();
            self.dropdown_rect = None;
            self.last_layout_key = None;
        }
    }

    pub fn set_queues(&mut self, queues: &[QueueSummaryView]) {
        let mut next = Vec::with_capacity(queues.len());
        for q in queues {
            next.push(QueueDropdownItem {
                queue_name: q.queue_name.clone(),
                is_running: q.is_running,
                item_count: q.total_items,
            });
        }
        if next != self.queue_items {
            self.queue_items = next;
            self.rebuild_dropdown_rows();
            self.last_layout_key = None;
        }
    }

    fn rebuild_dropdown_rows(&mut self) {
        self.dropdown_rows.clear();
        let Some(owner) = self.open_dropdown else {
            return;
        };
        match owner {
            RibbonActionId::StartQueue => {
                for q in &self.queue_items {
                    let unit_word = if q.item_count == 1 { "file" } else { "files" };
                    let suffix = if q.is_running { " — Running" } else { "" };
                    self.dropdown_rows.push(DropdownVisualRow::Action {
                        label: format!(
                            "Start {} ({} {}){}",
                            q.queue_name, q.item_count, unit_word, suffix
                        ),
                        checked: q.is_running,
                        action: RibbonDropdownAction::StartQueue(q.queue_name.clone()),
                    });
                }
                if !self.queue_items.is_empty() {
                    self.dropdown_rows.push(DropdownVisualRow::Separator);
                }
                self.dropdown_rows.push(DropdownVisualRow::Action {
                    label: "Edit Queues in Scheduler...".to_string(),
                    checked: false,
                    action: RibbonDropdownAction::OpenScheduler,
                });
            }
            RibbonActionId::StopQueue => {
                for q in &self.queue_items {
                    let suffix = if q.is_running { " (Running)" } else { "" };
                    self.dropdown_rows.push(DropdownVisualRow::Action {
                        label: format!("Stop {}{}", q.queue_name, suffix),
                        checked: false,
                        action: RibbonDropdownAction::StopQueue(q.queue_name.clone()),
                    });
                }
                if !self.queue_items.is_empty() {
                    self.dropdown_rows.push(DropdownVisualRow::Separator);
                }
                self.dropdown_rows.push(DropdownVisualRow::Action {
                    label: "Stop All Queues".to_string(),
                    checked: false,
                    action: RibbonDropdownAction::StopAllQueues,
                });
                self.dropdown_rows.push(DropdownVisualRow::Action {
                    label: "Edit Queues in Scheduler...".to_string(),
                    checked: false,
                    action: RibbonDropdownAction::OpenScheduler,
                });
            }
            _ => {}
        }
    }

    pub fn dropdown_action(&self, idx: usize) -> Option<RibbonDropdownAction> {
        match self.dropdown_rows.get(idx) {
            Some(DropdownVisualRow::Action { action, .. }) => Some(action.clone()),
            _ => None,
        }
    }

    #[inline]
    pub fn queue_items(&self) -> &[QueueDropdownItem] {
        &self.queue_items
    }

    #[inline]
    pub fn hitboxes(&self) -> &[Hitbox<RibbonHit>] {
        &self.hitboxes
    }

    #[inline]
    pub fn hit_test(&self, x: f32, y: f32) -> Option<RibbonHit> {
        hit_test(&self.hitboxes, x, y)
    }

    pub fn layout(&mut self, bounds: RectF, scale: f32) -> MhsResult<()> {
        let scale_key = (scale * 1000.0).round() as u32;
        let key = (
            bounds,
            scale_key,
            self.compact_mode,
            self.rtl,
            self.open_dropdown,
            self.dropdown_rows.len(),
        );
        if self.last_layout_key == Some(key) && self.button_rects.len() == 11 {
            return Ok(());
        }

        self.engine.clear();
        self.button_nodes.clear();
        self.button_rects.clear();
        self.hitboxes.clear();
        self.dropdown_rect = None;

        if !self.visible || bounds.height < 8.0 || bounds.width < 16.0 {
            self.last_layout_key = Some(key);
            return Ok(());
        }

        // Exact v1.2.4 slot distribution formula with 125% UI scale headroom for `Delete Completed`.
        let avail_w = (bounds.width - 16.0).max(320.0);
        let max_slot_w = 102.0f32;
        let min_slot_w = 62.0f32;
        let wide_mode = avail_w >= 760.0;
        let long_label_extra = if wide_mode { 26.0 } else { 0.0 };
        let split_extra = 12.0f32;

        let mut total_extra = 0.0f32;
        for action in RibbonActionId::ALL {
            if action.has_split_dropdown() {
                total_extra += split_extra;
            }
            if wide_mode && action == RibbonActionId::DeleteCompleted {
                total_extra += long_label_extra;
            }
        }
        let count_f = RibbonActionId::ALL.len() as f32;
        let base_slot_w = ((avail_w - total_extra - count_f) / count_f)
            .floor()
            .clamp(min_slot_w, max_slot_w);
        let btn_h = (bounds.height - 6.0).max(32.0);

        for action in RibbonActionId::ALL {
            let mut w = base_slot_w;
            if action.has_split_dropdown() {
                w += split_extra;
            }
            if wide_mode && action == RibbonActionId::DeleteCompleted {
                w += long_label_extra;
            }
            let node = self.engine.new_leaf(Style {
                size: taffy::Size {
                    width: Dimension::Length(w),
                    height: Dimension::Length(btn_h),
                },
                flex_shrink: 1.0,
                ..Default::default()
            })?;
            self.button_nodes.push(node);
        }

        let root = self.engine.new_with_children(
            Style {
                flex_direction: FlexDirection::Row,
                align_items: Some(AlignItems::Center),
                gap: taffy::Size {
                    width: LengthPercentage::Length(RIBBON_GAP),
                    height: LengthPercentage::Length(0.0),
                },
                padding: taffy::Rect {
                    left: LengthPercentage::Length(8.0),
                    right: LengthPercentage::Length(8.0),
                    top: LengthPercentage::Length(3.0),
                    bottom: LengthPercentage::Length(3.0),
                },
                size: taffy::Size {
                    width: Dimension::Length(bounds.width),
                    height: Dimension::Length(bounds.height),
                },
                ..Default::default()
            },
            &self.button_nodes,
        )?;
        self.root_node = Some(root);
        self.engine
            .compute_layout(root, bounds.width, bounds.height)?;
        self.engine
            .collect_child_rects(root, bounds.x, bounds.y, scale, &mut self.button_rects)?;

        if self.rtl {
            for rect in &mut self.button_rects {
                rect.x = bounds.x + (bounds.right() - rect.right());
            }
        }

        for (idx, action) in RibbonActionId::ALL.into_iter().enumerate() {
            let rect = self.button_rects[idx];
            if action.has_split_dropdown() && rect.width > SPLIT_CHEVRON_WIDTH + 8.0 {
                if self.rtl {
                    let split_x = rect.x + SPLIT_CHEVRON_WIDTH + 2.0;
                    let split_rect = RectF::from_ltrb(rect.x, rect.y, split_x, rect.bottom());
                    let primary_rect =
                        RectF::from_ltrb(split_x, rect.y, rect.right(), rect.bottom());
                    self.hitboxes
                        .push(Hitbox::new(split_rect, RibbonHit::SplitDropdown(action)));
                    self.hitboxes
                        .push(Hitbox::new(primary_rect, RibbonHit::Primary(action)));
                } else {
                    let split_x = rect.right() - SPLIT_CHEVRON_WIDTH - 2.0;
                    let primary_rect = RectF::from_ltrb(rect.x, rect.y, split_x, rect.bottom());
                    let split_rect = RectF::from_ltrb(split_x, rect.y, rect.right(), rect.bottom());
                    self.hitboxes
                        .push(Hitbox::new(primary_rect, RibbonHit::Primary(action)));
                    self.hitboxes
                        .push(Hitbox::new(split_rect, RibbonHit::SplitDropdown(action)));
                }
            } else {
                self.hitboxes
                    .push(Hitbox::new(rect, RibbonHit::Primary(action)));
            }
        }

        if let Some(owner) = self.open_dropdown
            && !self.dropdown_rows.is_empty()
            && let Some(anchor) = self.button_rects.get(owner as usize).copied()
        {
            let menu_w = 270.0f32.min((bounds.width - 16.0).max(160.0));
            let menu_x = anchor
                .x
                .min((bounds.right() - menu_w - 8.0).max(bounds.x + 8.0));
            let mut total_h = 8.0f32;
            let mut cur_y = anchor.bottom() + 2.0 + 4.0;
            for (idx, row) in self.dropdown_rows.iter().enumerate() {
                match row {
                    DropdownVisualRow::Action { .. } => {
                        let r = RectF::new(menu_x + 2.0, cur_y, menu_w - 4.0, DROPDOWN_ROW_HEIGHT);
                        self.hitboxes
                            .push(Hitbox::new(r, RibbonHit::DropdownItem(idx)));
                        cur_y += DROPDOWN_ROW_HEIGHT;
                        total_h += DROPDOWN_ROW_HEIGHT;
                    }
                    DropdownVisualRow::Separator => {
                        cur_y += DROPDOWN_SEPARATOR_HEIGHT;
                        total_h += DROPDOWN_SEPARATOR_HEIGHT;
                    }
                }
            }
            self.dropdown_rect = Some(RectF::new(menu_x, anchor.bottom() + 2.0, menu_w, total_h));
        }

        self.last_layout_key = Some(key);
        Ok(())
    }

    pub fn build_draw_list(
        &mut self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) -> MhsResult<()> {
        if !self.visible || bounds.height < 8.0 || bounds.width < 16.0 {
            return Ok(());
        }
        self.layout(bounds, palette.scale_factor())?;

        draw_list.fill_rect(bounds, ColorToken::RibbonBackground);
        draw_list.draw_line(
            PointF::new(bounds.x, bounds.bottom() - 0.5),
            PointF::new(bounds.right(), bounds.bottom() - 0.5),
            1.0,
            ColorToken::RibbonBottomDivider,
        );

        let icon_sz = if self.compact_mode { 24.0f32 } else { 35.0f32 };
        let label_sz = if self.compact_mode { 10.7f32 } else { 11.5f32 };
        let icon_top_pad = if self.compact_mode { 3.0f32 } else { 5.0f32 };

        for (idx, action) in RibbonActionId::ALL.into_iter().enumerate() {
            let rect = self.button_rects[idx];
            if rect.width < 12.0 || rect.height < 12.0 {
                continue;
            }
            let enabled = self.is_enabled(action);
            let is_primary_hot = self.hovered == Some(RibbonHit::Primary(action));
            let is_split_hot = self.hovered == Some(RibbonHit::SplitDropdown(action));
            let is_pressed = self.pressed == Some(RibbonHit::Primary(action))
                || self.pressed == Some(RibbonHit::SplitDropdown(action));
            let hot = (is_primary_hot || is_split_hot) && enabled;
            let pressed = is_pressed && enabled;

            // Resting buttons are transparent/borderless on `RibbonBackground`; hover & press draw rounded-6 pill.
            if hot || pressed || self.open_dropdown == Some(action) {
                let bg_token = if pressed {
                    ColorToken::RibbonButtonPressedFill
                } else {
                    ColorToken::RibbonButtonHoverFill
                };
                draw_list.fill_rounded_rect(rect, 6.0, bg_token);
                draw_list.stroke_rounded_rect(rect, 6.0, 1.0, ColorToken::RibbonButtonHoverBorder);
                if action.has_split_dropdown() && rect.width > SPLIT_CHEVRON_WIDTH + 8.0 {
                    let split_x = if self.rtl {
                        rect.x + SPLIT_CHEVRON_WIDTH + 2.0
                    } else {
                        rect.right() - SPLIT_CHEVRON_WIDTH - 2.0
                    };
                    draw_list.draw_line(
                        PointF::new(split_x, rect.y + 6.0),
                        PointF::new(split_x, rect.bottom() - 6.0),
                        1.0,
                        ColorToken::RibbonButtonHoverBorder,
                    );
                }
            }

            let has_split = action.has_split_dropdown() && rect.width > SPLIT_CHEVRON_WIDTH + 8.0;
            let content_w = if has_split {
                (rect.width - SPLIT_CHEVRON_WIDTH).max(24.0)
            } else {
                rect.width
            };
            let content_left = if has_split && self.rtl {
                rect.x + SPLIT_CHEVRON_WIDTH
            } else {
                rect.x
            };
            let max_icon_sz = (rect.height - 20.0).max(14.0);
            let effective_icon_sz = icon_sz.min(max_icon_sz);
            let icon_rect = RectF::new(
                content_left + (content_w - effective_icon_sz) * 0.5,
                rect.y + icon_top_pad,
                effective_icon_sz,
                effective_icon_sz,
            );

            let grad_spec = palette.ribbon_icon_gradient(action.icon_kind(), enabled);
            emit_v124_vector_icon(draw_list, icon_rect, action, grad_spec);

            if has_split {
                let ax = if self.rtl {
                    rect.x + (SPLIT_CHEVRON_WIDTH + 2.0) * 0.5
                } else {
                    let split_x = rect.right() - SPLIT_CHEVRON_WIDTH - 2.0;
                    split_x + (SPLIT_CHEVRON_WIDTH + 2.0) * 0.5
                };
                let ay = icon_rect.y + icon_rect.height * 0.5 + 2.0;
                let chev_col = if !enabled {
                    ColorToken::RibbonDisabledText
                } else if is_split_hot || self.open_dropdown == Some(action) {
                    ColorToken::RibbonChevronHot
                } else {
                    ColorToken::RibbonChevron
                };
                let chev = [
                    PointF::new(ax - 3.6, ay - 2.0),
                    PointF::new(ax + 3.6, ay - 2.0),
                    PointF::new(ax, ay + 2.4),
                ];
                draw_list.fill_polygon(&chev, chev_col);
            }

            let label_top = icon_rect.bottom() + 2.0;
            let label_rect = RectF::new(
                rect.x + 2.0,
                label_top,
                (rect.width - 4.0).max(20.0),
                (rect.bottom() - label_top - 1.0).max(14.0),
            );
            let text_col = if enabled {
                ColorToken::RibbonLabelText
            } else {
                ColorToken::RibbonDisabledText
            };
            let label_txt =
                crate::i18n::translate_key(&self.language_code, action.i18n_key(), action.label());
            draw_list.draw_text(
                label_rect,
                &label_txt,
                TextDrawStyle::default()
                    .with_size(label_sz)
                    .with_weight(400)
                    .with_alignment(TextAlignment::Center),
                text_col,
            );
        }

        if let Some(menu_rect) = self.dropdown_rect
            && !self.dropdown_rows.is_empty()
        {
            draw_list.fill_rounded_rect(menu_rect, 6.0, ColorToken::DropdownSurface);
            draw_list.stroke_rounded_rect(menu_rect, 6.0, 1.0, ColorToken::DropdownBorder);

            let mut cur_y = menu_rect.y + 4.0;
            for (idx, row) in self.dropdown_rows.iter().enumerate() {
                match row {
                    DropdownVisualRow::Action {
                        label,
                        checked,
                        action: _,
                    } => {
                        let row_rect = RectF::new(
                            menu_rect.x + 2.0,
                            cur_y,
                            menu_rect.width - 4.0,
                            DROPDOWN_ROW_HEIGHT,
                        );
                        if self.hovered == Some(RibbonHit::DropdownItem(idx)) {
                            draw_list.fill_rounded_rect(
                                row_rect,
                                4.0,
                                ColorToken::DropdownItemHover,
                            );
                            draw_list.stroke_rounded_rect(
                                row_rect,
                                4.0,
                                1.0,
                                ColorToken::DropdownItemHoverBorder,
                            );
                        }
                        if *checked {
                            let cx = row_rect.x + 11.0;
                            let cy = row_rect.y + row_rect.height * 0.5;
                            let tick = [
                                PointF::new(cx - 3.5, cy),
                                PointF::new(cx - 1.0, cy + 2.8),
                                PointF::new(cx + 4.0, cy - 3.0),
                            ];
                            draw_list.draw_polyline(&tick, 1.6, ColorToken::AccentGreen);
                        }
                        draw_list.draw_text(
                            RectF::from_ltrb(
                                row_rect.x + 24.0,
                                row_rect.y,
                                row_rect.right() - 8.0,
                                row_rect.bottom(),
                            ),
                            label,
                            TextDrawStyle::default()
                                .with_size(11.5)
                                .with_weight(400)
                                .with_alignment(TextAlignment::Leading),
                            ColorToken::DropdownText,
                        );
                        cur_y += DROPDOWN_ROW_HEIGHT;
                    }
                    DropdownVisualRow::Separator => {
                        let sep_y = cur_y + DROPDOWN_SEPARATOR_HEIGHT * 0.5;
                        draw_list.draw_line(
                            PointF::new(menu_rect.x + 8.0, sep_y),
                            PointF::new(menu_rect.right() - 8.0, sep_y),
                            1.0,
                            ColorToken::DropdownSeparator,
                        );
                        cur_y += DROPDOWN_SEPARATOR_HEIGHT;
                    }
                }
            }
        }

        Ok(())
    }

    pub fn uia_nodes(&self) -> Vec<UiaNodeInfo> {
        RibbonActionId::ALL
            .into_iter()
            .enumerate()
            .map(|(idx, action)| UiaNodeInfo {
                automation_id: action.automation_id().to_string(),
                name: action.label().to_string(),
                control_type: UiaControlType::Button,
                bounds: self.button_rects.get(idx).copied().unwrap_or_default(),
                is_enabled: self.is_enabled(action),
                is_keyboard_focusable: true,
                has_keyboard_focus: false,
                value: None,
                toggle_state: None,
                is_selected: None,
                children: Vec::new(),
            })
            .collect()
    }
}

#[derive(Clone, Copy)]
struct IconSpace {
    ox: f32,
    oy: f32,
    s: f32,
}

impl IconSpace {
    #[inline]
    fn pt(self, x: f32, y: f32) -> PointF {
        PointF::new(self.ox + x * self.s, self.oy + y * self.s)
    }

    /// Samples a GDI+ `AddArc(bx, by, bw, bh, start_deg, sweep_deg)` elliptical arc into `out`.
    fn push_arc(
        self,
        out: &mut Vec<PointF>,
        arc_box: RectF,
        start_deg: f32,
        sweep_deg: f32,
        steps: usize,
    ) {
        let rx = (arc_box.width * 0.5) * self.s;
        let ry = (arc_box.height * 0.5) * self.s;
        let cx = self.ox + (arc_box.x + arc_box.width * 0.5) * self.s;
        let cy = self.oy + (arc_box.y + arc_box.height * 0.5) * self.s;
        let steps = steps.max(4);
        for i in 0..=steps {
            let frac = i as f32 / steps as f32;
            let rad = (start_deg + sweep_deg * frac) * (PI / 180.0);
            out.push(PointF::new(cx + rad.cos() * rx, cy + rad.sin() * ry));
        }
    }
}

/// Renders the exact 11 v1.2.4 36x36 outline vector glyphs from `ShihabTopRibbonIconRenderer`.
fn emit_v124_vector_icon(
    draw_list: &mut DrawList,
    rect: RectF,
    action: RibbonActionId,
    palette_grad: crate::theme_runtime::RibbonIconGradient,
) {
    let size = rect.width.min(rect.height);
    if size < 12.0 {
        return;
    }
    let ox = rect.x + (rect.width - size) * 0.5;
    let oy = rect.y + (rect.height - size) * 0.5;
    let s = size / 36.0;
    let sp = IconSpace { ox, oy, s };
    let stroke_w = (2.25 * s).max(1.85);
    let grad_bounds = RectF::new(ox, oy, size.max(16.0), size.max(16.0));
    let grad = LinearGradientSpec::from_ribbon(palette_grad, grad_bounds);

    let mut path: Vec<PointF> = Vec::with_capacity(96);

    match action {
        RibbonActionId::AddUrl => {
            let (cx, cy, arm, half_t, r) = (18.0, 18.0, 13.2, 3.7, 1.8);
            sp.push_arc(
                &mut path,
                RectF::new(cx - half_t, cy - arm, 2.0 * r, 2.0 * r),
                180.0,
                90.0,
                6,
            );
            sp.push_arc(
                &mut path,
                RectF::new(cx + half_t - 2.0 * r, cy - arm, 2.0 * r, 2.0 * r),
                270.0,
                90.0,
                6,
            );
            path.push(sp.pt(cx + half_t, cy - half_t));
            sp.push_arc(
                &mut path,
                RectF::new(cx + arm - 2.0 * r, cy - half_t, 2.0 * r, 2.0 * r),
                270.0,
                90.0,
                6,
            );
            sp.push_arc(
                &mut path,
                RectF::new(cx + arm - 2.0 * r, cy + half_t - 2.0 * r, 2.0 * r, 2.0 * r),
                0.0,
                90.0,
                6,
            );
            path.push(sp.pt(cx + half_t, cy + half_t));
            sp.push_arc(
                &mut path,
                RectF::new(cx + half_t - 2.0 * r, cy + arm - 2.0 * r, 2.0 * r, 2.0 * r),
                0.0,
                90.0,
                6,
            );
            sp.push_arc(
                &mut path,
                RectF::new(cx - half_t, cy + arm - 2.0 * r, 2.0 * r, 2.0 * r),
                90.0,
                90.0,
                6,
            );
            path.push(sp.pt(cx - half_t, cy + half_t));
            sp.push_arc(
                &mut path,
                RectF::new(cx - arm, cy + half_t - 2.0 * r, 2.0 * r, 2.0 * r),
                90.0,
                90.0,
                6,
            );
            sp.push_arc(
                &mut path,
                RectF::new(cx - arm, cy - half_t, 2.0 * r, 2.0 * r),
                180.0,
                90.0,
                6,
            );
            path.push(sp.pt(cx - half_t, cy - half_t));
            draw_list.stroke_polyline_gradient(&path, true, stroke_w, true, grad);
        }
        RibbonActionId::Resume => {
            draw_list.stroke_ellipse_gradient(
                sp.pt(18.0, 18.0),
                13.5 * s,
                13.5 * s,
                stroke_w,
                grad,
            );
            draw_list.stroke_polyline_gradient(
                &[sp.pt(18.0, 11.2), sp.pt(18.0, 24.4)],
                false,
                stroke_w,
                true,
                grad,
            );
            draw_list.stroke_polyline_gradient(
                &[sp.pt(12.8, 19.2), sp.pt(18.0, 24.6), sp.pt(23.2, 19.2)],
                false,
                stroke_w,
                true,
                grad,
            );
        }
        RibbonActionId::Stop => {
            draw_list.stroke_ellipse_gradient(
                sp.pt(18.0, 18.0),
                13.5 * s,
                13.5 * s,
                stroke_w,
                grad,
            );
            let sq = RectF::new(
                ox + 13.4 * s,
                oy + 13.4 * s,
                (9.2 * s).max(6.0),
                (9.2 * s).max(6.0),
            );
            draw_list.stroke_rounded_rect_gradient(sq, (1.6 * s).max(1.0), stroke_w, grad);
        }
        RibbonActionId::StopAll => {
            path.push(sp.pt(8.2, 22.5));
            path.push(sp.pt(8.2, 16.8));
            sp.push_arc(&mut path, RectF::new(8.2, 15.0, 3.4, 3.4), 180.0, 180.0, 8);
            path.push(sp.pt(11.6, 20.0));
            path.push(sp.pt(11.6, 8.8));
            sp.push_arc(&mut path, RectF::new(11.6, 6.8, 3.8, 3.8), 180.0, 180.0, 8);
            path.push(sp.pt(15.4, 17.6));
            path.push(sp.pt(15.4, 6.8));
            sp.push_arc(&mut path, RectF::new(15.4, 4.8, 3.8, 3.8), 180.0, 180.0, 8);
            path.push(sp.pt(19.2, 17.6));
            path.push(sp.pt(19.2, 8.4));
            sp.push_arc(&mut path, RectF::new(19.2, 6.4, 3.8, 3.8), 180.0, 180.0, 8);
            path.push(sp.pt(23.0, 18.4));
            path.push(sp.pt(23.0, 11.8));
            sp.push_arc(&mut path, RectF::new(23.0, 9.8, 3.6, 3.6), 180.0, 180.0, 8);
            path.push(sp.pt(26.6, 23.0));
            sp.push_arc(&mut path, RectF::new(8.2, 16.2, 18.4, 15.0), 0.0, 180.0, 14);
            draw_list.stroke_polyline_gradient(&path, true, stroke_w, true, grad);
        }
        RibbonActionId::Delete | RibbonActionId::DeleteCompleted => {
            sp.push_arc(&mut path, RectF::new(14.5, 5.0, 7.0, 4.4), 180.0, 180.0, 10);
            draw_list.stroke_polyline_gradient(&path, false, stroke_w, true, grad);

            let lid = RectF::new(
                ox + 8.0 * s,
                oy + 8.0 * s,
                (20.0 * s).max(10.0),
                (3.6 * s).max(3.0),
            );
            draw_list.stroke_rounded_rect_gradient(lid, (1.5 * s).max(1.0), stroke_w, grad);

            path.clear();
            path.push(sp.pt(10.2, 11.8));
            path.push(sp.pt(11.5, 28.4));
            sp.push_arc(&mut path, RectF::new(11.5, 26.6, 4.0, 4.0), 180.0, -90.0, 8);
            path.push(sp.pt(13.5, 30.6));
            path.push(sp.pt(22.5, 30.6));
            sp.push_arc(&mut path, RectF::new(20.5, 26.6, 4.0, 4.0), 90.0, -90.0, 8);
            path.push(sp.pt(25.8, 11.8));
            draw_list.stroke_polyline_gradient(&path, false, stroke_w, true, grad);

            if action == RibbonActionId::DeleteCompleted {
                draw_list.stroke_polyline_gradient(
                    &[sp.pt(13.8, 21.0), sp.pt(16.9, 24.2), sp.pt(22.4, 17.8)],
                    false,
                    stroke_w,
                    true,
                    grad,
                );
            } else {
                draw_list.stroke_polyline_gradient(
                    &[sp.pt(15.8, 16.0), sp.pt(15.8, 25.4)],
                    false,
                    stroke_w,
                    true,
                    grad,
                );
                draw_list.stroke_polyline_gradient(
                    &[sp.pt(20.2, 16.0), sp.pt(20.2, 25.4)],
                    false,
                    stroke_w,
                    true,
                    grad,
                );
            }
        }
        RibbonActionId::Options => {
            let teeth = 8;
            let cx = ox + 18.0 * s;
            let cy = oy + 18.0 * s;
            let r_outer = 13.6 * s;
            let r_inner = 10.2 * s;
            let step = (PI * 2.0) / teeth as f32;
            for i in 0..teeth {
                let base_ang = i as f32 * step - PI * 0.5;
                let a0 = base_ang - step * 0.24;
                let a1 = base_ang - step * 0.14;
                let a2 = base_ang + step * 0.14;
                let a3 = base_ang + step * 0.24;
                path.push(PointF::new(
                    cx + a0.cos() * r_inner,
                    cy + a0.sin() * r_inner,
                ));
                path.push(PointF::new(
                    cx + a1.cos() * r_outer,
                    cy + a1.sin() * r_outer,
                ));
                path.push(PointF::new(
                    cx + a2.cos() * r_outer,
                    cy + a2.sin() * r_outer,
                ));
                path.push(PointF::new(
                    cx + a3.cos() * r_inner,
                    cy + a3.sin() * r_inner,
                ));
            }
            draw_list.stroke_polyline_gradient(&path, true, stroke_w, true, grad);
            draw_list.stroke_ellipse_gradient(
                PointF::new(cx, cy),
                5.0 * s,
                5.0 * s,
                stroke_w,
                grad,
            );
        }
        RibbonActionId::Scheduler => {
            sp.push_arc(&mut path, RectF::new(5.5, 5.0, 8.5, 8.5), 150.0, 175.0, 12);
            draw_list.stroke_polyline_gradient(&path, false, stroke_w, true, grad);

            path.clear();
            sp.push_arc(&mut path, RectF::new(22.0, 5.0, 8.5, 8.5), 215.0, 175.0, 12);
            draw_list.stroke_polyline_gradient(&path, false, stroke_w, true, grad);

            draw_list.stroke_ellipse_gradient(
                sp.pt(18.0, 19.0),
                11.5 * s,
                11.5 * s,
                stroke_w,
                grad,
            );
            draw_list.stroke_polyline_gradient(
                &[sp.pt(11.2, 28.8), sp.pt(8.8, 31.6)],
                false,
                stroke_w,
                true,
                grad,
            );
            draw_list.stroke_polyline_gradient(
                &[sp.pt(24.8, 28.8), sp.pt(27.2, 31.6)],
                false,
                stroke_w,
                true,
                grad,
            );

            let dot_r = (2.0 * s).max(1.6) * 0.5;
            for (dx, dy) in [(18.0, 10.6), (18.0, 27.4), (9.6, 19.0), (26.4, 19.0)] {
                draw_list.fill_ellipse_gradient(sp.pt(dx, dy), dot_r, dot_r, grad);
            }

            draw_list.stroke_polyline_gradient(
                &[sp.pt(14.5, 18.8), sp.pt(17.6, 21.6), sp.pt(22.4, 15.6)],
                false,
                stroke_w,
                true,
                grad,
            );
        }
        RibbonActionId::StartQueue | RibbonActionId::StopQueue => {
            path.push(sp.pt(9.8, 23.2));
            path.push(sp.pt(7.6, 23.2));
            sp.push_arc(&mut path, RectF::new(6.0, 20.0, 3.2, 3.2), 90.0, 90.0, 8);
            path.push(sp.pt(6.0, 7.6));
            sp.push_arc(&mut path, RectF::new(6.0, 6.0, 3.2, 3.2), 180.0, 90.0, 8);
            path.push(sp.pt(21.2, 6.0));
            sp.push_arc(&mut path, RectF::new(19.6, 6.0, 3.2, 3.2), 270.0, 90.0, 8);
            path.push(sp.pt(22.8, 9.6));
            draw_list.stroke_polyline_gradient(&path, false, stroke_w, true, grad);

            path.clear();
            path.push(sp.pt(18.2, 27.6));
            path.push(sp.pt(12.2, 27.6));
            sp.push_arc(&mut path, RectF::new(10.4, 24.0, 3.6, 3.6), 90.0, 90.0, 8);
            path.push(sp.pt(10.4, 12.0));
            sp.push_arc(&mut path, RectF::new(10.4, 10.2, 3.6, 3.6), 180.0, 90.0, 8);
            path.push(sp.pt(25.6, 10.2));
            sp.push_arc(&mut path, RectF::new(23.8, 10.2, 3.6, 3.6), 270.0, 90.0, 8);
            path.push(sp.pt(27.4, 17.6));
            draw_list.stroke_polyline_gradient(&path, false, stroke_w, true, grad);

            if action == RibbonActionId::StartQueue {
                draw_list.stroke_polyline_gradient(
                    &[sp.pt(25.0, 18.2), sp.pt(25.0, 30.2)],
                    false,
                    stroke_w,
                    true,
                    grad,
                );
                draw_list.stroke_polyline_gradient(
                    &[sp.pt(20.6, 25.8), sp.pt(25.0, 30.4), sp.pt(29.4, 25.8)],
                    false,
                    stroke_w,
                    true,
                    grad,
                );
            } else {
                let sq = RectF::new(
                    ox + 20.4 * s,
                    oy + 21.0 * s,
                    (8.8 * s).max(6.0),
                    (8.8 * s).max(6.0),
                );
                draw_list.stroke_rounded_rect_gradient(sq, (1.4 * s).max(1.0), stroke_w, grad);
            }
        }
        RibbonActionId::TellAFriend => {
            let cuff = RectF::new(
                ox + 23.4 * s,
                oy + 15.2 * s,
                (5.2 * s).max(4.0),
                (13.8 * s).max(8.0),
            );
            draw_list.stroke_rounded_rect_gradient(cuff, (1.4 * s).max(1.0), stroke_w, grad);

            path.push(sp.pt(23.2, 16.2));
            path.push(sp.pt(20.4, 13.8));
            path.push(sp.pt(20.0, 8.2));
            sp.push_arc(&mut path, RectF::new(16.4, 6.4, 3.8, 3.8), 0.0, -180.0, 10);
            path.push(sp.pt(15.4, 14.6));
            path.push(sp.pt(10.6, 14.6));
            sp.push_arc(&mut path, RectF::new(8.6, 14.6, 3.6, 3.5), 270.0, -180.0, 8);
            sp.push_arc(&mut path, RectF::new(8.2, 18.1, 3.6, 3.5), 270.0, -180.0, 8);
            sp.push_arc(&mut path, RectF::new(8.6, 21.6, 3.6, 3.5), 270.0, -180.0, 8);
            sp.push_arc(&mut path, RectF::new(9.4, 25.1, 3.6, 3.5), 270.0, -180.0, 8);
            path.push(sp.pt(23.2, 28.4));
            draw_list.stroke_polyline_gradient(&path, false, stroke_w, true, grad);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mhs_storage::ThemeRegistry;

    #[test]
    fn ribbon_tooltips_localization_and_rtl_mirroring() {
        let palette =
            ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
        let bounds = RectF::new(0.0, 0.0, 1200.0, 72.0);
        let mut ribbon = RibbonBar::new();
        ribbon.layout(bounds, 1.0).expect("ltr layout");
        let add_ltr_x = ribbon.button_rects[RibbonActionId::AddUrl as usize].x;
        let tell_ltr_x = ribbon.button_rects[RibbonActionId::TellAFriend as usize].x;
        assert!(add_ltr_x < tell_ltr_x);

        for action in RibbonActionId::ALL {
            assert!(!action.tooltip().is_empty());
        }
        ribbon.set_hovered(Some(RibbonHit::Primary(RibbonActionId::AddUrl)));
        let (_, tip) = ribbon.hovered_tooltip().expect("hovered tooltip");
        assert!(tip.contains("Add"));

        ribbon.set_language("ar - العربية");
        assert!(ribbon.is_rtl());
        let mut dl = DrawList::new();
        ribbon
            .build_draw_list(bounds, &palette, &mut dl)
            .expect("rtl draw");
        let add_rtl_x = ribbon.button_rects[RibbonActionId::AddUrl as usize].x;
        let tell_rtl_x = ribbon.button_rects[RibbonActionId::TellAFriend as usize].x;
        assert!(
            add_rtl_x > tell_rtl_x,
            "RTL must mirror ribbon buttons right-to-left"
        );
        assert!(dl.contains_text("إضافة رابط"));

        // 125% UI scale (944 DIP viewport) gives `Delete Completed` enough width without truncation
        ribbon.set_language("en");
        ribbon
            .layout(RectF::new(0.0, 0.0, 944.0, 72.0), 1.25)
            .expect("125% scale layout");
        let del_comp_w = ribbon.button_rects[RibbonActionId::DeleteCompleted as usize].width;
        assert!(
            del_comp_w >= 102.0,
            "Delete Completed slot width must be >= 102 DIP at 125% scale, got {del_comp_w}"
        );
    }
}
