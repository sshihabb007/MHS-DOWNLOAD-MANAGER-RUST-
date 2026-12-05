//! Overflow-aware single-row and Win32-style 2-row (`TCS_MULTILINE`) `TabStrip`.

use mhs_core::error::MhsResult;
use taffy::{Dimension, FlexDirection, FlexWrap, LengthPercentage, NodeId, Style};

use super::layout::{Hitbox, TaffyLayoutEngine, hit_test};
use super::uia::{UiaControlType, UiaNodeInfo};
use super::{DrawList, PointF, RectF, TextDrawStyle};
use crate::font_cache::TextAlignment;
use crate::theme_runtime::{ColorToken, ThemePaletteRuntime};

const SCROLL_ARROW_WIDTH: f32 = 24.0;
const TAB_GAP: f32 = 4.0;
const TAB_MIN_WIDTH: f32 = 88.0;

/// Tab descriptor inside [`TabStrip`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabItem {
    pub id: String,
    pub title: String,
    pub enabled: bool,
}

impl TabItem {
    pub fn new(id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            enabled: true,
        }
    }
}

/// Keyboard navigation actions for [`TabStrip`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabNavKey {
    Left,
    Right,
    Home,
    End,
}

/// Hit targets inside [`TabStrip`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TabHit {
    ScrollLeft,
    ScrollRight,
    Tab(usize),
}

/// Tab strip supporting both single-row overflow scrolling and fixed-split 2-row multiline
/// (`TCS_MULTILINE` row-swapping without click-bounce).
#[derive(Debug)]
pub struct TabStrip {
    tabs: Vec<TabItem>,
    selected_index: usize,
    hovered_index: Option<usize>,
    multiline_split_index: Option<usize>,
    scroll_offset_x: f32,
    total_content_width: f32,
    overflowing: bool,
    engine: TaffyLayoutEngine,
    root_node: Option<NodeId>,
    tab_nodes: Vec<NodeId>,
    tab_rects: Vec<RectF>,
    viewport_rect: RectF,
    hitboxes: Vec<Hitbox<TabHit>>,
    last_layout_key: Option<(RectF, u32, Option<usize>, Option<usize>)>,
    last_scale: f32,
}

impl TabStrip {
    pub fn new(tabs: Vec<TabItem>) -> Self {
        Self {
            tabs,
            selected_index: 0,
            hovered_index: None,
            multiline_split_index: None,
            scroll_offset_x: 0.0,
            total_content_width: 0.0,
            overflowing: false,
            engine: TaffyLayoutEngine::new(),
            root_node: None,
            tab_nodes: Vec::new(),
            tab_rects: Vec::new(),
            viewport_rect: RectF::default(),
            hitboxes: Vec::new(),
            last_layout_key: None,
            last_scale: 1.0,
        }
    }

    pub fn with_multiline_split(mut self, split_index: Option<usize>) -> Self {
        self.set_multiline_split(split_index);
        self
    }

    pub fn set_multiline_split(&mut self, split_index: Option<usize>) {
        if self.multiline_split_index != split_index {
            self.multiline_split_index = split_index;
            self.last_layout_key = None;
        }
    }

    #[inline]
    pub fn multiline_split_index(&self) -> Option<usize> {
        self.multiline_split_index
    }

    #[inline]
    fn active_multiline_split(&self) -> Option<usize> {
        self.multiline_split_index
            .filter(|&split| split > 0 && split < self.tabs.len())
    }

    #[inline]
    pub fn tabs(&self) -> &[TabItem] {
        &self.tabs
    }

    #[inline]
    pub fn selected_index(&self) -> usize {
        self.selected_index
    }

    #[inline]
    pub fn hovered_index(&self) -> Option<usize> {
        self.hovered_index
    }

    #[inline]
    pub fn tab_rects(&self) -> &[RectF] {
        &self.tab_rects
    }

    #[inline]
    pub fn scroll_offset_x(&self) -> f32 {
        self.scroll_offset_x
    }

    #[inline]
    pub fn is_overflowing(&self) -> bool {
        self.overflowing
    }

    #[inline]
    pub fn last_scale(&self) -> f32 {
        self.last_scale
    }

    pub fn set_hovered_index(&mut self, index: Option<usize>) {
        self.hovered_index = index.filter(|&i| i < self.tabs.len());
    }

    /// Hit-tests which tab (if any) lies under `(x, y)` without mutating selection state.
    pub fn hit_test_hover(&mut self, x: f32, y: f32, bounds: RectF) -> Option<usize> {
        let _ = self.layout(bounds, self.last_scale);
        hit_test(&self.hitboxes, x, y).and_then(|hit| match hit {
            TabHit::Tab(idx) => Some(idx),
            TabHit::ScrollLeft | TabHit::ScrollRight => None,
        })
    }

    /// Updates [`TabStrip::hovered_index`] from pointer coordinates and reports whether hover changed.
    pub fn update_hover(&mut self, x: f32, y: f32, bounds: RectF) -> bool {
        let next = self.hit_test_hover(x, y, bounds);
        if next != self.hovered_index {
            self.hovered_index = next;
            true
        } else {
            false
        }
    }

    /// Computes single-row or 2-row multiline `taffy` tab rectangles without ever reordering `tabs`.
    pub fn layout(&mut self, bounds: RectF, scale: f32) -> MhsResult<()> {
        let safe_scale = if scale.is_finite() && scale > 0.05 {
            scale
        } else {
            1.0
        };
        let scale_key = (safe_scale * 1000.0).round() as u32;
        self.last_scale = safe_scale;

        let active_split = self.active_multiline_split();
        let active_row_key = active_split.map(|split| usize::from(self.selected_index >= split));
        let layout_key = (bounds, scale_key, active_split, active_row_key);

        if self.last_layout_key == Some(layout_key) && self.tab_rects.len() == self.tabs.len() {
            self.rebuild_hitboxes(bounds);
            return Ok(());
        }

        if let Some(split) = active_split {
            self.layout_multiline(bounds, safe_scale, split)?;
            self.last_layout_key = Some(layout_key);
            self.rebuild_hitboxes(bounds);
            return Ok(());
        }

        self.engine.clear();
        self.tab_nodes.clear();
        self.tab_rects.clear();

        for tab in &self.tabs {
            let est_w = (tab.title.chars().count() as f32 * 7.6 + 26.0).max(TAB_MIN_WIDTH);
            let node = self.engine.new_leaf(Style {
                size: taffy::Size {
                    width: Dimension::Length(est_w),
                    height: Dimension::Length((bounds.height - 2.0).max(16.0)),
                },
                flex_shrink: 0.0,
                ..Default::default()
            })?;
            self.tab_nodes.push(node);
        }

        // Compute natural unconstrained row width first so tabs stay single-row.
        let natural_root = self.engine.new_with_children(
            Style {
                flex_direction: FlexDirection::Row,
                flex_wrap: FlexWrap::NoWrap,
                gap: taffy::Size {
                    width: LengthPercentage::Length(TAB_GAP),
                    height: LengthPercentage::Length(0.0),
                },
                padding: taffy::Rect {
                    left: LengthPercentage::Length(2.0),
                    right: LengthPercentage::Length(2.0),
                    top: LengthPercentage::Length(1.0),
                    bottom: LengthPercentage::Length(1.0),
                },
                ..Default::default()
            },
            &self.tab_nodes,
        )?;
        self.root_node = Some(natural_root);

        let sum_est: f32 = self
            .tabs
            .iter()
            .map(|t| (t.title.chars().count() as f32 * 7.6 + 26.0).max(TAB_MIN_WIDTH) + TAB_GAP)
            .sum::<f32>()
            + 8.0;
        let layout_w = sum_est.max(bounds.width);
        self.engine
            .compute_layout(natural_root, layout_w, bounds.height)?;
        self.engine.collect_child_rects(
            natural_root,
            bounds.x,
            bounds.y,
            safe_scale,
            &mut self.tab_rects,
        )?;

        self.total_content_width = self
            .tab_rects
            .last()
            .map(|r| (r.right() - bounds.x + 2.0).max(0.0))
            .unwrap_or(0.0);
        self.overflowing = self.total_content_width > bounds.width + 0.5;
        self.viewport_rect = if self.overflowing {
            RectF::from_ltrb(
                bounds.x + SCROLL_ARROW_WIDTH,
                bounds.y,
                (bounds.right() - SCROLL_ARROW_WIDTH).max(bounds.x + SCROLL_ARROW_WIDTH),
                bounds.bottom(),
            )
        } else {
            bounds
        };

        let max_scroll = self.max_scroll();
        self.scroll_offset_x = self.scroll_offset_x.clamp(0.0, max_scroll);
        self.last_layout_key = Some(layout_key);
        self.rebuild_hitboxes(bounds);
        Ok(())
    }

    fn layout_multiline(&mut self, bounds: RectF, safe_scale: f32, split: usize) -> MhsResult<()> {
        self.engine.clear();
        self.tab_nodes.clear();
        self.tab_rects.clear();
        self.tab_rects.resize(self.tabs.len(), RectF::default());

        let row_h = (bounds.height * 0.5).max(16.0);
        let active_in_b = self.selected_index >= split;
        let (top_range, bot_range) = if active_in_b {
            (0..split, split..self.tabs.len())
        } else {
            (split..self.tabs.len(), 0..split)
        };

        let make_row = |engine: &mut TaffyLayoutEngine,
                        tab_nodes: &mut Vec<NodeId>,
                        range: std::ops::Range<usize>|
         -> MhsResult<(NodeId, Vec<(usize, NodeId)>)> {
            let mut pairs = Vec::with_capacity(range.len());
            let mut nodes = Vec::with_capacity(range.len());
            for idx in range {
                let title_len = self.tabs[idx].title.chars().count() as f32;
                let est_w = (title_len * 6.8 + 20.0).max(80.0);
                let node = engine.new_leaf(Style {
                    size: taffy::Size {
                        width: Dimension::Length(est_w),
                        height: Dimension::Length(row_h),
                    },
                    flex_grow: 1.0,
                    flex_shrink: 1.0,
                    ..Default::default()
                })?;
                tab_nodes.push(node);
                pairs.push((idx, node));
                nodes.push(node);
            }
            let row = engine.new_with_children(
                Style {
                    flex_direction: FlexDirection::Row,
                    flex_wrap: FlexWrap::NoWrap,
                    gap: taffy::Size {
                        width: LengthPercentage::Length(2.0),
                        height: LengthPercentage::Length(0.0),
                    },
                    size: taffy::Size {
                        width: Dimension::Percent(1.0),
                        height: Dimension::Length(row_h),
                    },
                    flex_shrink: 0.0,
                    ..Default::default()
                },
                &nodes,
            )?;
            Ok((row, pairs))
        };

        let (top_row, top_pairs) = make_row(&mut self.engine, &mut self.tab_nodes, top_range)?;
        let (bot_row, bot_pairs) = make_row(&mut self.engine, &mut self.tab_nodes, bot_range)?;
        let root = self.engine.new_with_children(
            Style {
                flex_direction: FlexDirection::Column,
                size: taffy::Size {
                    width: Dimension::Length(bounds.width),
                    height: Dimension::Length(bounds.height),
                },
                ..Default::default()
            },
            &[top_row, bot_row],
        )?;
        self.root_node = Some(root);

        self.engine
            .compute_layout(root, bounds.width, bounds.height)?;
        let root_origin = self
            .engine
            .node_rect_at(root, bounds.x, bounds.y, safe_scale)?;

        let mut collected = Vec::new();
        self.engine.collect_child_rects(
            top_row,
            root_origin.x,
            root_origin.y,
            safe_scale,
            &mut collected,
        )?;
        for ((tab_idx, _), rect) in top_pairs.into_iter().zip(collected.iter().copied()) {
            if let Some(slot) = self.tab_rects.get_mut(tab_idx) {
                *slot = rect;
            }
        }

        collected.clear();
        self.engine.collect_child_rects(
            bot_row,
            root_origin.x,
            root_origin.y,
            safe_scale,
            &mut collected,
        )?;
        for ((tab_idx, _), rect) in bot_pairs.into_iter().zip(collected.iter().copied()) {
            if let Some(slot) = self.tab_rects.get_mut(tab_idx) {
                *slot = rect;
            }
        }

        self.total_content_width = bounds.width;
        self.overflowing = false;
        self.scroll_offset_x = 0.0;
        self.viewport_rect = bounds;
        Ok(())
    }

    #[inline]
    fn max_scroll(&self) -> f32 {
        if !self.overflowing {
            0.0
        } else {
            (self.total_content_width - self.viewport_rect.width).max(0.0)
        }
    }

    fn rebuild_hitboxes(&mut self, bounds: RectF) {
        self.hitboxes.clear();
        let shift_x = if self.overflowing {
            SCROLL_ARROW_WIDTH - self.scroll_offset_x
        } else {
            0.0
        };
        for (i, rect) in self.tab_rects.iter().enumerate() {
            let shifted = RectF::new(rect.x + shift_x, rect.y, rect.width, rect.height);
            if shifted.right() > self.viewport_rect.x && shifted.x < self.viewport_rect.right() {
                let clipped = RectF::from_ltrb(
                    shifted.x.max(self.viewport_rect.x),
                    shifted.y,
                    shifted.right().min(self.viewport_rect.right()),
                    shifted.bottom(),
                );
                if clipped.width > 0.0 {
                    self.hitboxes.push(Hitbox::new(clipped, TabHit::Tab(i)));
                }
            }
        }
        if self.overflowing && bounds.width > SCROLL_ARROW_WIDTH * 2.0 {
            self.hitboxes.push(Hitbox::new(
                RectF::new(bounds.x, bounds.y, SCROLL_ARROW_WIDTH, bounds.height),
                TabHit::ScrollLeft,
            ));
            self.hitboxes.push(Hitbox::new(
                RectF::new(
                    bounds.right() - SCROLL_ARROW_WIDTH,
                    bounds.y,
                    SCROLL_ARROW_WIDTH,
                    bounds.height,
                ),
                TabHit::ScrollRight,
            ));
        }
    }

    /// Selects tab `index` without ever reordering `tabs` or swapping rows.
    pub fn select(&mut self, index: usize, bounds: RectF) -> bool {
        if index >= self.tabs.len() || !self.tabs[index].enabled {
            return false;
        }
        let changed = self.selected_index != index;
        self.selected_index = index;
        self.ensure_selected_visible(bounds);
        changed
    }

    /// Handles Left / Right / Home / End keyboard navigation across enabled tabs.
    pub fn handle_key(&mut self, key: TabNavKey, bounds: RectF) -> bool {
        if self.tabs.is_empty() {
            return false;
        }
        let target = match key {
            TabNavKey::Home => (0..self.tabs.len()).find(|&i| self.tabs[i].enabled),
            TabNavKey::End => (0..self.tabs.len()).rfind(|&i| self.tabs[i].enabled),
            TabNavKey::Left => (0..self.selected_index)
                .rfind(|&i| self.tabs[i].enabled)
                .or(Some(self.selected_index)),
            TabNavKey::Right => ((self.selected_index + 1)..self.tabs.len())
                .find(|&i| self.tabs[i].enabled)
                .or(Some(self.selected_index)),
        };
        if let Some(idx) = target {
            self.select(idx, bounds)
        } else {
            false
        }
    }

    /// Processes a mouse click at `(x, y)`, returning the newly selected tab index if a tab was clicked.
    pub fn click(&mut self, x: f32, y: f32, bounds: RectF) -> Option<usize> {
        let _ = self.layout(bounds, self.last_scale);
        match hit_test(&self.hitboxes, x, y)? {
            TabHit::ScrollLeft => {
                self.scroll_offset_x = (self.scroll_offset_x - 80.0).clamp(0.0, self.max_scroll());
                self.rebuild_hitboxes(bounds);
                None
            }
            TabHit::ScrollRight => {
                self.scroll_offset_x = (self.scroll_offset_x + 80.0).clamp(0.0, self.max_scroll());
                self.rebuild_hitboxes(bounds);
                None
            }
            TabHit::Tab(idx) => {
                self.select(idx, bounds);
                Some(idx)
            }
        }
    }

    fn ensure_selected_visible(&mut self, bounds: RectF) {
        let _ = self.layout(bounds, self.last_scale);
        if !self.overflowing {
            self.scroll_offset_x = 0.0;
            return;
        }
        let Some(&tab_r) = self.tab_rects.get(self.selected_index) else {
            return;
        };
        let rel_left = tab_r.x - bounds.x;
        let rel_right = tab_r.right() - bounds.x;
        let view_w = self.viewport_rect.width;
        if rel_left < self.scroll_offset_x {
            self.scroll_offset_x = rel_left.clamp(0.0, self.max_scroll());
        } else if rel_right > self.scroll_offset_x + view_w {
            self.scroll_offset_x = (rel_right - view_w).clamp(0.0, self.max_scroll());
        }
        self.rebuild_hitboxes(bounds);
    }

    pub fn build_draw_list(
        &mut self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) -> MhsResult<()> {
        self.layout(bounds, palette.scale_factor())?;
        let multiline = self.active_multiline_split().is_some();
        draw_list.fill_rect(bounds, ColorToken::TabStripCanvas);
        if !multiline {
            draw_list.draw_line(
                PointF::new(bounds.x, bounds.bottom() - 0.5),
                PointF::new(bounds.right(), bounds.bottom() - 0.5),
                1.0,
                ColorToken::TabFrameBorder,
            );
        }

        let shift_x = if self.overflowing {
            SCROLL_ARROW_WIDTH - self.scroll_offset_x
        } else {
            0.0
        };

        draw_list.push_clip(self.viewport_rect);
        for (i, tab) in self.tabs.iter().enumerate() {
            let base = self.tab_rects[i];
            let pill = RectF::new(
                base.x + shift_x + 1.0,
                base.y + 2.0,
                (base.width - 3.0).max(8.0),
                (base.height - 3.0).max(8.0),
            );
            if pill.right() < self.viewport_rect.x || pill.x > self.viewport_rect.right() {
                continue;
            }
            let active = i == self.selected_index;
            let hovered = self.hovered_index == Some(i) && !active;

            if active {
                draw_list.fill_rounded_rect(pill, 6.0, ColorToken::TabActiveFill);
                draw_list.stroke_rounded_rect(pill, 6.0, 1.0, ColorToken::TabActiveBorder);
                let accent_bar = RectF::new(
                    pill.x + 8.0,
                    pill.bottom() - 2.0,
                    (pill.width - 16.0).max(4.0),
                    2.0,
                );
                draw_list.fill_rect(accent_bar, ColorToken::TabActiveUnderline);
            } else if hovered {
                draw_list.fill_rounded_rect(pill, 6.0, ColorToken::TabHoverFill);
            }

            let fg = if !tab.enabled {
                ColorToken::CaptionMutedText
            } else if active {
                ColorToken::TextPrimary
            } else {
                ColorToken::TabInactiveText
            };
            draw_list.draw_text(
                pill.inset(6.0, 0.0),
                &tab.title,
                TextDrawStyle::default()
                    .with_size(12.0)
                    .with_weight(if active { 600 } else { 400 })
                    .with_alignment(TextAlignment::Center),
                fg,
            );
        }
        draw_list.pop_clip();

        if self.overflowing && bounds.width > SCROLL_ARROW_WIDTH * 2.0 {
            let left_btn = RectF::new(
                bounds.x,
                bounds.y + 2.0,
                SCROLL_ARROW_WIDTH,
                bounds.height - 4.0,
            );
            let right_btn = RectF::new(
                bounds.right() - SCROLL_ARROW_WIDTH,
                bounds.y + 2.0,
                SCROLL_ARROW_WIDTH,
                bounds.height - 4.0,
            );
            draw_list.fill_rounded_rect(left_btn, 4.0, ColorToken::BackgroundCard);
            draw_list.draw_text(
                left_btn,
                "<",
                TextDrawStyle::default()
                    .with_size(12.0)
                    .with_weight(700)
                    .with_alignment(TextAlignment::Center),
                ColorToken::TextPrimary,
            );
            draw_list.fill_rounded_rect(right_btn, 4.0, ColorToken::BackgroundCard);
            draw_list.draw_text(
                right_btn,
                ">",
                TextDrawStyle::default()
                    .with_size(12.0)
                    .with_weight(700)
                    .with_alignment(TextAlignment::Center),
                ColorToken::TextPrimary,
            );
        }
        Ok(())
    }

    pub fn uia_nodes(&self) -> Vec<UiaNodeInfo> {
        let mut out = Vec::with_capacity(self.tabs.len());
        let shift_x = if self.overflowing {
            SCROLL_ARROW_WIDTH - self.scroll_offset_x
        } else {
            0.0
        };
        for (i, tab) in self.tabs.iter().enumerate() {
            let r = self.tab_rects.get(i).copied().unwrap_or_default();
            out.push(UiaNodeInfo {
                automation_id: format!("tab_{}", tab.id),
                name: tab.title.clone(),
                control_type: UiaControlType::TabItem,
                bounds: RectF::new(r.x + shift_x, r.y, r.width, r.height),
                is_enabled: tab.enabled,
                is_keyboard_focusable: true,
                has_keyboard_focus: i == self.selected_index,
                value: None,
                toggle_state: None,
                is_selected: Some(i == self.selected_index),
                children: Vec::new(),
            });
        }
        out
    }
}
