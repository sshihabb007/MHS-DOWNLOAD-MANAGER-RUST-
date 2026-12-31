//! 100k-row O(visible) `VirtualGrid` with 8 v1.2.4 columns, sort/resize/multi-select, and OLE Drag & Drop.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::ffi::c_void;
use std::fmt;
use std::mem::ManuallyDrop;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mhs_app::DownloadRowView;
use mhs_core::error::{MhsError, MhsResult};
use mhs_core::models::DownloadStatus;
use mhs_core::path_safety::is_unc_or_device_path;
use mhs_core::ssrf::validate_external_uri;
use taffy::{Dimension, FlexDirection, NodeId, Style};
use windows::Win32::Foundation::{
    DATA_S_SAMEFORMATETC, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS,
    DV_E_FORMATETC, E_FAIL, E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, E_UNEXPECTED,
    HGLOBAL, POINT, POINTL, S_FALSE, S_OK,
};
use windows::Win32::System::Com::{
    DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IDataObject, IDataObject_Vtbl, IEnumFORMATETC,
    IEnumFORMATETC_Vtbl, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::{
    CF_HDROP, CF_UNICODETEXT, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE,
    DROPEFFECT_NONE, DoDragDrop, IDropSource, IDropSource_Vtbl, IDropTarget, IDropTarget_Vtbl,
    ReleaseStgMedium,
};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Shell::DROPFILES;
use windows::core::{BOOL, HRESULT, Interface};

use super::layout::TaffyLayoutEngine;
use super::sparkline::{SpeedUnit, write_formatted_speed};
use super::uia::{UiaControlType, UiaNodeInfo};
use super::{
    DrawList, PointF, RectF, SingleComImpl, TextDrawStyle, com_catch_hr, deref_com_box,
    into_com_interface, iunknown_vtable,
};
use crate::font_cache::TextAlignment;
use crate::theme_runtime::{ColorToken, ThemePaletteRuntime};

const DEFAULT_ROW_HEIGHT: f32 = 34.0;
const DEFAULT_HEADER_HEIGHT: f32 = 26.0;
const OVERSCAN_ROWS: usize = 2;
const GRID_SCROLLBAR_THICKNESS: f32 = 10.0;

/// All 8 columns matching v1.2.4 specification (`ShihabModernListView` transfer grid mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum GridColumnId {
    Index = 0,
    FileName = 1,
    Size = 2,
    Progress = 3,
    Speed = 4,
    TimeLeft = 5,
    Status = 6,
    Added = 7,
}

impl GridColumnId {
    pub const ALL: [Self; 8] = [
        Self::Index,
        Self::FileName,
        Self::Size,
        Self::Progress,
        Self::Speed,
        Self::TimeLeft,
        Self::Status,
        Self::Added,
    ];

    #[inline]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Index => "#",
            Self::FileName => "FILE NAME",
            Self::Size => "SIZE",
            Self::Progress => "PROGRESS",
            Self::Speed => "SPEED",
            Self::TimeLeft => "ETA",
            Self::Status => "STATUS",
            Self::Added => "DATE ADDED",
        }
    }
}

/// Column configuration for [`VirtualGrid`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridColumn {
    pub id: GridColumnId,
    pub title: &'static str,
    pub width: f32,
    pub min_width: f32,
    pub max_width: f32,
    pub align: TextAlignment,
}

/// Modifier key state for multi-select clicks and keyboard navigation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GridKeyModifiers {
    pub ctrl: bool,
    pub shift: bool,
}

/// Keyboard navigation keys handled by [`VirtualGrid`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GridNavKey {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
}

/// Hit-test target inside [`VirtualGrid`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GridHitTarget {
    Header(GridColumnId),
    ColumnDivider(GridColumnId),
    Row(usize),
}

/// High-performance 100k-row `taffy`-laid-out virtualized download grid.
///
/// Maintains a reusable `sort_order: Vec<usize>` updated only when rows or sort columns change
/// and slices each frame strictly to `first_row..end_row` (+2 overscan) into a reused [`DrawList`].
#[derive(Debug)]
pub struct VirtualGrid {
    columns: [GridColumn; 8],
    row_height: f32,
    header_height: f32,
    scroll_offset_y: f32,
    scroll_offset_x: f32,
    sort_column: Option<GridColumnId>,
    sort_ascending: bool,
    sort_order: Vec<usize>,
    global_indices: Vec<usize>,
    selected_flags: Vec<bool>,
    selected_ids: HashSet<String>,
    row_ids_cache: Vec<String>,
    selected_count: usize,
    anchor_visual_row: Option<usize>,
    anchor_id: Option<String>,
    focused_visual_row: Option<usize>,
    focused_id: Option<String>,
    hovered_visual_row: Option<usize>,
    speed_unit: SpeedUnit,
    last_rendered_range: Range<usize>,
    auto_fit_filename: bool,
    resizing_col: Option<(GridColumnId, f32, f32)>,
    dragging_vscroll: Option<(f32, f32)>,
    dragging_hscroll: Option<(f32, f32)>,

    // Persistent `taffy` node pool for O(visible) row/column layout with zero per-frame allocations
    engine: TaffyLayoutEngine,
    root_node: Option<NodeId>,
    header_node: Option<NodeId>,
    header_col_nodes: [Option<NodeId>; 8],
    body_node: Option<NodeId>,
    row_pool: Vec<NodeId>,
    col_rects: [RectF; 8],
    row_rects: Vec<RectF>,
    header_rect: RectF,
    body_rect: RectF,
    layout_dirty: bool,
    last_viewport: Option<(RectF, u32)>,
    last_viewport_height: f32,
    last_visible_len: usize,
}

impl Default for VirtualGrid {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtualGrid {
    pub fn new() -> Self {
        let columns = [
            GridColumn {
                id: GridColumnId::Index,
                title: GridColumnId::Index.title(),
                width: 44.0,
                min_width: 36.0,
                max_width: 80.0,
                align: TextAlignment::Center,
            },
            GridColumn {
                id: GridColumnId::FileName,
                title: GridColumnId::FileName.title(),
                width: 350.0,
                min_width: 210.0,
                max_width: 1600.0,
                align: TextAlignment::Leading,
            },
            GridColumn {
                id: GridColumnId::Size,
                title: GridColumnId::Size.title(),
                width: 84.0,
                min_width: 56.0,
                max_width: 240.0,
                align: TextAlignment::Leading,
            },
            GridColumn {
                id: GridColumnId::Progress,
                title: GridColumnId::Progress.title(),
                width: 92.0,
                min_width: 68.0,
                max_width: 260.0,
                align: TextAlignment::Leading,
            },
            GridColumn {
                id: GridColumnId::Speed,
                title: GridColumnId::Speed.title(),
                width: 86.0,
                min_width: 60.0,
                max_width: 240.0,
                align: TextAlignment::Leading,
            },
            GridColumn {
                id: GridColumnId::TimeLeft,
                title: GridColumnId::TimeLeft.title(),
                width: 68.0,
                min_width: 52.0,
                max_width: 200.0,
                align: TextAlignment::Leading,
            },
            GridColumn {
                id: GridColumnId::Status,
                title: GridColumnId::Status.title(),
                width: 96.0,
                min_width: 72.0,
                max_width: 260.0,
                align: TextAlignment::Leading,
            },
            GridColumn {
                id: GridColumnId::Added,
                title: GridColumnId::Added.title(),
                width: 96.0,
                min_width: 72.0,
                max_width: 260.0,
                align: TextAlignment::Leading,
            },
        ];

        Self {
            columns,
            row_height: DEFAULT_ROW_HEIGHT,
            header_height: DEFAULT_HEADER_HEIGHT,
            scroll_offset_y: 0.0,
            scroll_offset_x: 0.0,
            sort_column: None,
            sort_ascending: true,
            sort_order: Vec::new(),
            global_indices: Vec::new(),
            selected_flags: Vec::new(),
            selected_ids: HashSet::new(),
            row_ids_cache: Vec::new(),
            selected_count: 0,
            anchor_visual_row: None,
            anchor_id: None,
            focused_visual_row: None,
            focused_id: None,
            hovered_visual_row: None,
            speed_unit: SpeedUnit::MegaBytesPerSec,
            last_rendered_range: 0..0,
            auto_fit_filename: true,
            resizing_col: None,
            dragging_vscroll: None,
            dragging_hscroll: None,
            engine: TaffyLayoutEngine::with_capacity(64),
            root_node: None,
            header_node: None,
            header_col_nodes: [None; 8],
            body_node: None,
            row_pool: Vec::with_capacity(48),
            col_rects: [RectF::default(); 8],
            row_rects: Vec::with_capacity(48),
            header_rect: RectF::default(),
            body_rect: RectF::default(),
            layout_dirty: true,
            last_viewport: None,
            last_viewport_height: 0.0,
            last_visible_len: usize::MAX,
        }
    }

    /// Creates a [`VirtualGrid`] sorted newest-first (`#` / `"ORDER"` descending), matching
    /// `MHSdownloaD` `ShihabMainIdmWindow` default table order.
    pub fn new_newest_first() -> Self {
        let mut grid = Self::new();
        grid.set_default_newest_first();
        grid
    }

    /// Sets the default sort order to newest-first (`GridColumnId::Index` descending).
    pub fn set_default_newest_first(&mut self) {
        self.sort_column = Some(GridColumnId::Index);
        self.sort_ascending = false;
    }

    /// Sets 1-based global row numbers matching the unfiltered master list so `#` displays
    /// stable global indices even while sidebar/search filters are active.
    pub fn set_global_indices(&mut self, indices: Vec<usize>) {
        self.global_indices = indices;
    }

    pub fn clear_global_indices(&mut self) {
        self.global_indices.clear();
    }

    #[inline]
    pub fn columns(&self) -> &[GridColumn; 8] {
        &self.columns
    }

    #[inline]
    pub fn row_height(&self) -> f32 {
        self.row_height
    }

    #[inline]
    pub fn header_height(&self) -> f32 {
        self.header_height
    }

    #[inline]
    pub fn speed_unit(&self) -> SpeedUnit {
        self.speed_unit
    }

    #[inline]
    pub fn set_speed_unit(&mut self, unit: SpeedUnit) {
        self.speed_unit = unit;
    }

    #[inline]
    pub fn sort_column(&self) -> Option<GridColumnId> {
        self.sort_column
    }

    #[inline]
    pub fn sort_ascending(&self) -> bool {
        self.sort_ascending
    }

    #[inline]
    pub fn sort_order(&self) -> &[usize] {
        &self.sort_order
    }

    #[inline]
    pub fn last_rendered_range(&self) -> Range<usize> {
        self.last_rendered_range.clone()
    }

    #[inline]
    pub fn scroll_offset_y(&self) -> f32 {
        self.scroll_offset_y
    }

    #[inline]
    pub fn scroll_offset_x(&self) -> f32 {
        self.scroll_offset_x
    }

    #[inline]
    pub fn total_columns_width(&self) -> f32 {
        self.columns.iter().map(|c| c.width).sum()
    }

    #[inline]
    pub fn max_scroll_x(&self, viewport: RectF) -> f32 {
        let avail_w = viewport.width.max(0.0);
        (self.total_columns_width() - avail_w).max(0.0)
    }

    #[inline]
    pub fn set_scroll_offset_x(&mut self, x: f32, viewport: RectF) {
        let safe = if x.is_finite() { x } else { 0.0 };
        self.scroll_offset_x = safe.clamp(0.0, self.max_scroll_x(viewport));
    }

    #[inline]
    pub fn scroll_x_by(&mut self, delta_x: f32, viewport: RectF) {
        self.set_scroll_offset_x(self.scroll_offset_x + delta_x, viewport);
    }

    #[inline]
    pub fn is_resizing_column(&self) -> bool {
        self.resizing_col.is_some()
    }

    #[inline]
    pub fn is_dragging(&self) -> bool {
        self.resizing_col.is_some()
            || self.dragging_vscroll.is_some()
            || self.dragging_hscroll.is_some()
    }

    pub fn begin_column_resize(&mut self, col: GridColumnId, start_x: f32) {
        let idx = col as usize;
        if let Some(c) = self.columns.get(idx) {
            self.resizing_col = Some((col, start_x, c.width));
            self.auto_fit_filename = false;
        }
    }

    pub fn update_column_resize(&mut self, x: f32) -> bool {
        let Some((col, start_x, start_w)) = self.resizing_col else {
            return false;
        };
        let idx = col as usize;
        let prev = self.columns[idx].width;
        let next = self.set_column_width(idx, start_w + (x - start_x));
        (next - prev).abs() > 0.01
    }

    pub fn end_column_resize(&mut self) -> bool {
        self.resizing_col.take().is_some()
    }

    /// Computes `(track_rect, thumb_rect)` for the vertical scrollbar when rows overflow `viewport`.
    pub fn vertical_scrollbar_rects(
        &self,
        total_rows: usize,
        viewport: RectF,
    ) -> Option<(RectF, RectF)> {
        let max_y = self.max_scroll_y(total_rows, viewport);
        let body_h = (viewport.height - self.header_height).max(0.0);
        if max_y <= 0.5 || body_h < 24.0 || viewport.width < 40.0 {
            return None;
        }
        let h_pad = if self.max_scroll_x(viewport) > 0.5 {
            GRID_SCROLLBAR_THICKNESS
        } else {
            0.0
        };
        let track_h = (body_h - h_pad).max(16.0);
        let track = RectF::new(
            viewport.right() - GRID_SCROLLBAR_THICKNESS,
            viewport.y + self.header_height,
            GRID_SCROLLBAR_THICKNESS,
            track_h,
        );
        let content_h = (total_rows as f32) * self.row_height;
        let thumb_h = ((body_h / content_h.max(1.0)) * track_h).clamp(20.0, track_h - 4.0);
        let travel = (track_h - thumb_h - 4.0).max(0.0);
        let frac = (self.scroll_offset_y / max_y).clamp(0.0, 1.0);
        let thumb = RectF::new(
            track.x + 2.0,
            track.y + 2.0 + frac * travel,
            (track.width - 4.0).max(4.0),
            thumb_h,
        );
        Some((track, thumb))
    }

    /// Computes `(track_rect, thumb_rect)` for the horizontal scrollbar when columns exceed `viewport.width`.
    pub fn horizontal_scrollbar_rects(
        &self,
        total_rows: usize,
        viewport: RectF,
    ) -> Option<(RectF, RectF)> {
        let max_x = self.max_scroll_x(viewport);
        if max_x <= 0.5 || viewport.width < 60.0 || viewport.height < self.header_height + 24.0 {
            return None;
        }
        let v_pad = if self.max_scroll_y(total_rows, viewport) > 0.5 {
            GRID_SCROLLBAR_THICKNESS
        } else {
            0.0
        };
        let track_w = (viewport.width - v_pad).max(24.0);
        let track = RectF::new(
            viewport.x,
            viewport.bottom() - GRID_SCROLLBAR_THICKNESS,
            track_w,
            GRID_SCROLLBAR_THICKNESS,
        );
        let total_w = self.total_columns_width().max(1.0);
        let thumb_w = ((viewport.width / total_w) * track_w).clamp(24.0, track_w - 4.0);
        let travel = (track_w - thumb_w - 4.0).max(0.0);
        let frac = (self.scroll_offset_x / max_x).clamp(0.0, 1.0);
        let thumb = RectF::new(
            track.x + 2.0 + frac * travel,
            track.y + 2.0,
            thumb_w,
            (track.height - 4.0).max(4.0),
        );
        Some((track, thumb))
    }

    /// Handles pointer down on column dividers or vertical/horizontal scrollbars.
    /// Returns `true` when consumed (caller should not treat the click as a row/header click).
    pub fn handle_pointer_down(
        &mut self,
        x: f32,
        y: f32,
        viewport: RectF,
        total_rows: usize,
    ) -> bool {
        if let Some((track, thumb)) = self.vertical_scrollbar_rects(total_rows, viewport)
            && track.contains(x, y)
        {
            if thumb.contains(x, y) {
                self.dragging_vscroll = Some((y, self.scroll_offset_y));
            } else {
                let body_h = (viewport.height - self.header_height).max(self.row_height);
                let delta = if y < thumb.y { -body_h } else { body_h };
                self.scroll_by(delta, total_rows, viewport);
            }
            return true;
        }
        if let Some((track, thumb)) = self.horizontal_scrollbar_rects(total_rows, viewport)
            && track.contains(x, y)
        {
            if thumb.contains(x, y) {
                self.dragging_hscroll = Some((x, self.scroll_offset_x));
            } else {
                let page = (viewport.width * 0.6).max(60.0);
                let delta = if x < thumb.x { -page } else { page };
                self.scroll_x_by(delta, viewport);
            }
            return true;
        }
        if let Some(GridHitTarget::ColumnDivider(col)) = self.hit_test(x, y, viewport, total_rows) {
            self.begin_column_resize(col, x);
            return true;
        }
        false
    }

    /// Updates active column divider resize or scrollbar thumb drag on mouse move.
    pub fn handle_pointer_move(
        &mut self,
        x: f32,
        y: f32,
        viewport: RectF,
        total_rows: usize,
    ) -> bool {
        if self.resizing_col.is_some() {
            return self.update_column_resize(x);
        }
        if let Some((anchor_y, start_scroll)) = self.dragging_vscroll {
            if let Some((track, thumb)) = self.vertical_scrollbar_rects(total_rows, viewport) {
                let max_y = self.max_scroll_y(total_rows, viewport);
                let travel = (track.height - thumb.height - 4.0).max(1.0);
                let delta = ((y - anchor_y) / travel) * max_y;
                let prev = self.scroll_offset_y;
                self.set_scroll_offset_y(start_scroll + delta, total_rows, viewport);
                return (self.scroll_offset_y - prev).abs() > 0.01;
            }
            return false;
        }
        if let Some((anchor_x, start_scroll)) = self.dragging_hscroll {
            if let Some((track, thumb)) = self.horizontal_scrollbar_rects(total_rows, viewport) {
                let max_x = self.max_scroll_x(viewport);
                let travel = (track.width - thumb.width - 4.0).max(1.0);
                let delta = ((x - anchor_x) / travel) * max_x;
                let prev = self.scroll_offset_x;
                self.set_scroll_offset_x(start_scroll + delta, viewport);
                return (self.scroll_offset_x - prev).abs() > 0.01;
            }
            return false;
        }
        false
    }

    /// Ends any active column resize or scrollbar drag gesture.
    pub fn handle_pointer_up(&mut self) -> bool {
        let was_dragging = self.is_dragging();
        self.resizing_col = None;
        self.dragging_vscroll = None;
        self.dragging_hscroll = None;
        was_dragging
    }

    #[inline]
    pub fn set_hovered_row(&mut self, visual_row: Option<usize>) {
        self.hovered_visual_row = visual_row;
    }

    /// Enables or disables automatic flex-filling of the `FILE NAME` column to match viewport width.
    pub fn set_auto_fit_filename(&mut self, enable: bool) {
        self.auto_fit_filename = enable;
    }

    /// Sizes the `FILE NAME` column (`index = 1`) to fill remaining viewport width cleanly (`>= 210` DIP).
    pub fn fit_columns_to_width(&mut self, viewport_width: f32) {
        if viewport_width <= 200.0 {
            return;
        }
        let mut fixed_sum = 0.0f32;
        for (i, col) in self.columns.iter().enumerate() {
            if i != 1 {
                fixed_sum += col.width;
            }
        }
        let col = &mut self.columns[1];
        let target = (viewport_width - fixed_sum).clamp(col.min_width, col.max_width);
        if (col.width - target).abs() > 0.5 {
            col.width = target;
            self.layout_dirty = true;
        }
    }

    /// Sets column width clamped strictly to `[min_width, max_width]`.
    pub fn set_column_width(&mut self, col_idx: usize, width: f32) -> f32 {
        if col_idx == 1 {
            self.auto_fit_filename = false;
        }
        let Some(col) = self.columns.get_mut(col_idx) else {
            return 0.0;
        };
        let safe = if width.is_finite() {
            width.clamp(col.min_width, col.max_width)
        } else {
            col.min_width
        };
        if (col.width - safe).abs() > 0.01 {
            col.width = safe;
            self.layout_dirty = true;
        }
        col.width
    }

    pub fn resize_column(&mut self, col_id: GridColumnId, delta_px: f32) -> f32 {
        let idx = col_id as usize;
        let next = self.columns[idx].width + delta_px;
        self.set_column_width(idx, next)
    }

    /// Rebuilds the reusable `sort_order` index array, preserves selection by `row.id`, and clamps
    /// `scroll_offset_y` ONLY when rows or sort order change — never called on scroll/paint frames.
    pub fn sync_rows(&mut self, rows: &[DownloadRowView]) {
        // Capture current selection/focus IDs from previous row cache before re-indexing.
        if self.row_ids_cache.len() == self.selected_flags.len() && !self.row_ids_cache.is_empty() {
            self.selected_ids.clear();
            for (idx, &sel) in self.selected_flags.iter().enumerate() {
                if sel && let Some(id) = self.row_ids_cache.get(idx) {
                    self.selected_ids.insert(id.clone());
                }
            }
            self.focused_id = self
                .focused_visual_row
                .and_then(|v| self.sort_order.get(v).copied())
                .and_then(|di| self.row_ids_cache.get(di).cloned());
            self.anchor_id = self
                .anchor_visual_row
                .and_then(|v| self.sort_order.get(v).copied())
                .and_then(|di| self.row_ids_cache.get(di).cloned());
        }

        self.sort_order.clear();
        self.sort_order.extend(0..rows.len());
        if let Some(col) = self.sort_column {
            let asc = self.sort_ascending;
            let global_indices = &self.global_indices;
            self.sort_order.sort_unstable_by(|&a, &b| {
                let ga = global_indices.get(a).copied().unwrap_or(a + 1);
                let gb = global_indices.get(b).copied().unwrap_or(b + 1);
                compare_rows(&rows[a], &rows[b], col, asc, ga, gb)
            });
        }

        self.row_ids_cache.clear();
        self.row_ids_cache.reserve(rows.len());
        self.selected_flags.resize(rows.len(), false);
        self.selected_flags.fill(false);
        self.selected_count = 0;

        for (i, row) in rows.iter().enumerate() {
            self.row_ids_cache.push(row.id.clone());
            if self.selected_ids.contains(&row.id) {
                self.selected_flags[i] = true;
                self.selected_count += 1;
            }
        }
        if self.selected_count == 0 {
            self.selected_ids.clear();
        } else {
            self.selected_ids
                .retain(|id| self.row_ids_cache.iter().any(|r| r == id));
        }

        self.focused_visual_row = self.focused_id.as_deref().and_then(|fid| {
            self.sort_order
                .iter()
                .position(|&di| rows.get(di).is_some_and(|r| r.id == fid))
        });
        self.anchor_visual_row = self.anchor_id.as_deref().and_then(|aid| {
            self.sort_order
                .iter()
                .position(|&di| rows.get(di).is_some_and(|r| r.id == aid))
        });
        if self.hovered_visual_row.is_some_and(|r| r >= rows.len()) {
            self.hovered_visual_row = None;
        }
        if rows.is_empty() || !self.scroll_offset_y.is_finite() {
            self.scroll_offset_y = 0.0;
        } else if self.last_viewport_height > 0.0 {
            let body_h = (self.last_viewport_height - self.header_height).max(0.0);
            let max_scroll = ((rows.len() as f32) * self.row_height - body_h).max(0.0);
            self.scroll_offset_y = self.scroll_offset_y.clamp(0.0, max_scroll);
        } else {
            let max_content = (rows.len() as f32) * self.row_height;
            self.scroll_offset_y = self.scroll_offset_y.clamp(0.0, max_content);
        }
    }

    pub fn sort_by(&mut self, rows: &[DownloadRowView], col: GridColumnId, ascending: bool) {
        self.sort_column = Some(col);
        self.sort_ascending = ascending;
        self.sync_rows(rows);
    }

    pub fn toggle_sort(&mut self, rows: &[DownloadRowView], col: GridColumnId) {
        let next_asc = if self.sort_column == Some(col) {
            !self.sort_ascending
        } else {
            matches!(
                col,
                GridColumnId::FileName | GridColumnId::Status | GridColumnId::Index
            )
        };
        self.sort_by(rows, col, next_asc);
    }

    #[inline]
    pub fn visual_to_data_index(&self, visual_row: usize) -> Option<usize> {
        self.sort_order.get(visual_row).copied()
    }

    #[inline]
    pub fn max_scroll_y(&self, total_rows: usize, viewport: RectF) -> f32 {
        let body_h = (viewport.height - self.header_height).max(0.0);
        let content_h = (total_rows as f32) * self.row_height;
        (content_h - body_h).max(0.0)
    }

    #[inline]
    pub fn set_scroll_offset_y(&mut self, y: f32, total_rows: usize, viewport: RectF) {
        self.last_viewport_height = viewport.height;
        let safe = if y.is_finite() { y } else { 0.0 };
        self.scroll_offset_y = safe.clamp(0.0, self.max_scroll_y(total_rows, viewport));
    }

    #[inline]
    pub fn scroll_by(&mut self, delta_y: f32, total_rows: usize, viewport: RectF) {
        self.set_scroll_offset_y(self.scroll_offset_y + delta_y, total_rows, viewport);
    }

    /// Computes exact O(visible) row slice (`first_row..end_row` with +2 overscan).
    #[inline]
    pub fn visible_range(&self, total_rows: usize, viewport: RectF) -> Range<usize> {
        if total_rows == 0 || viewport.height <= self.header_height || self.row_height <= 0.0 {
            return 0..0;
        }
        let body_h = (viewport.height - self.header_height).max(0.0);
        let max_scroll = self.max_scroll_y(total_rows, viewport);
        let clamped_scroll = if self.scroll_offset_y.is_finite() {
            self.scroll_offset_y.clamp(0.0, max_scroll)
        } else {
            0.0
        };
        let first = (clamped_scroll / self.row_height).floor().max(0.0) as usize;
        let first = first.min(total_rows.saturating_sub(1));
        let vis_count = (body_h / self.row_height).ceil().max(1.0) as usize;
        let end = (first + vis_count + OVERSCAN_ROWS).min(total_rows);
        first..end
    }

    #[inline]
    pub fn selected_count(&self) -> usize {
        self.selected_count
    }

    #[inline]
    pub fn focused_visual_row(&self) -> Option<usize> {
        self.focused_visual_row
    }

    #[inline]
    pub fn is_data_row_selected(&self, data_idx: usize) -> bool {
        self.selected_flags.get(data_idx).copied().unwrap_or(false)
    }

    pub fn selected_data_indices(&self) -> Vec<usize> {
        let mut out = Vec::with_capacity(self.selected_count);
        for (idx, &sel) in self.selected_flags.iter().enumerate() {
            if sel {
                out.push(idx);
            }
        }
        out
    }

    pub fn clear_selection(&mut self) {
        if self.selected_count > 0 {
            self.selected_flags.fill(false);
            self.selected_count = 0;
        }
        self.selected_ids.clear();
    }

    pub fn select_all(&mut self, total_rows: usize) {
        if self.selected_flags.len() != total_rows {
            self.selected_flags.resize(total_rows, false);
        }
        self.selected_flags.fill(true);
        self.selected_count = total_rows;
        if self.row_ids_cache.len() == total_rows {
            self.selected_ids = self.row_ids_cache.iter().cloned().collect();
        }
        if total_rows > 0 && self.anchor_visual_row.is_none() {
            self.anchor_visual_row = Some(0);
        }
    }

    fn set_data_selected(&mut self, data_idx: usize, selected: bool) {
        if let Some(slot) = self.selected_flags.get_mut(data_idx)
            && *slot != selected
        {
            *slot = selected;
            if selected {
                self.selected_count += 1;
                if let Some(id) = self.row_ids_cache.get(data_idx) {
                    self.selected_ids.insert(id.clone());
                }
            } else {
                self.selected_count = self.selected_count.saturating_sub(1);
                if let Some(id) = self.row_ids_cache.get(data_idx) {
                    self.selected_ids.remove(id);
                }
            }
        }
    }

    fn ensure_selection_capacity(&mut self, total_rows: usize) {
        if self.selected_flags.len() != total_rows {
            self.selected_flags.resize(total_rows, false);
            self.selected_count = self.selected_flags.iter().filter(|&&b| b).count();
        }
        if self.sort_order.len() != total_rows {
            self.sort_order.clear();
            self.sort_order.extend(0..total_rows);
        }
    }

    /// Handles `Click`, `Ctrl+Click`, and `Shift+Click` selection on a visual row.
    pub fn click_row(&mut self, visual_row: usize, modifiers: GridKeyModifiers, total_rows: usize) {
        if visual_row >= total_rows {
            return;
        }
        self.ensure_selection_capacity(total_rows);
        let Some(data_idx) = self.visual_to_data_index(visual_row) else {
            return;
        };

        if modifiers.shift {
            let anchor = self
                .anchor_visual_row
                .unwrap_or(visual_row)
                .min(total_rows - 1);
            let lo = anchor.min(visual_row);
            let hi = anchor.max(visual_row);
            if !modifiers.ctrl {
                self.clear_selection();
            }
            for v in lo..=hi {
                if let Some(di) = self.visual_to_data_index(v) {
                    self.set_data_selected(di, true);
                }
            }
            self.focused_visual_row = Some(visual_row);
        } else if modifiers.ctrl {
            let currently = self.is_data_row_selected(data_idx);
            self.set_data_selected(data_idx, !currently);
            self.anchor_visual_row = Some(visual_row);
            self.focused_visual_row = Some(visual_row);
        } else {
            self.clear_selection();
            self.set_data_selected(data_idx, true);
            self.anchor_visual_row = Some(visual_row);
            self.focused_visual_row = Some(visual_row);
        }
    }

    /// Handles `Up` / `Down` / `PageUp` / `PageDown` / `Home` / `End` keyboard navigation.
    pub fn handle_key(
        &mut self,
        key: GridNavKey,
        modifiers: GridKeyModifiers,
        total_rows: usize,
        viewport: RectF,
    ) -> bool {
        if total_rows == 0 {
            return false;
        }
        self.ensure_selection_capacity(total_rows);
        let body_h = (viewport.height - self.header_height).max(self.row_height);
        let page_step = (body_h / self.row_height).floor().max(1.0) as usize;
        let current = self.focused_visual_row.unwrap_or(0).min(total_rows - 1);

        let next = match key {
            GridNavKey::Up => current.saturating_sub(1),
            GridNavKey::Down => (current + 1).min(total_rows - 1),
            GridNavKey::PageUp => current.saturating_sub(page_step),
            GridNavKey::PageDown => (current + page_step).min(total_rows - 1),
            GridNavKey::Home => 0,
            GridNavKey::End => total_rows - 1,
        };

        self.click_row(next, modifiers, total_rows);
        self.ensure_visual_row_visible(next, total_rows, viewport);
        true
    }

    fn ensure_visual_row_visible(&mut self, visual_row: usize, total_rows: usize, viewport: RectF) {
        let body_h = (viewport.height - self.header_height).max(0.0);
        let row_top = (visual_row as f32) * self.row_height;
        let row_bottom = row_top + self.row_height;
        if row_top < self.scroll_offset_y {
            self.set_scroll_offset_y(row_top, total_rows, viewport);
        } else if row_bottom > self.scroll_offset_y + body_h {
            self.set_scroll_offset_y(row_bottom - body_h, total_rows, viewport);
        }
    }

    /// Hit-tests header columns, header column dividers, or visible body rows.
    pub fn hit_test(
        &self,
        x: f32,
        y: f32,
        viewport: RectF,
        total_rows: usize,
    ) -> Option<GridHitTarget> {
        if !viewport.contains(x, y) {
            return None;
        }
        if let Some((track, _)) = self.vertical_scrollbar_rects(total_rows, viewport)
            && track.contains(x, y)
        {
            return None;
        }
        if let Some((track, _)) = self.horizontal_scrollbar_rects(total_rows, viewport)
            && track.contains(x, y)
        {
            return None;
        }
        if y < viewport.y + self.header_height {
            let mut cursor_x = viewport.x - self.scroll_offset_x;
            for col in &self.columns {
                let right = cursor_x + col.width;
                if (x - right).abs() <= 4.0 {
                    return Some(GridHitTarget::ColumnDivider(col.id));
                }
                if x >= cursor_x && x < right {
                    return Some(GridHitTarget::Header(col.id));
                }
                cursor_x = right;
            }
            return None;
        }

        if total_rows == 0 || self.row_height <= 0.0 {
            return None;
        }
        let clamped_scroll = if self.scroll_offset_y.is_finite() {
            self.scroll_offset_y
                .clamp(0.0, self.max_scroll_y(total_rows, viewport))
        } else {
            0.0
        };
        let rel_y = (y - (viewport.y + self.header_height)) + clamped_scroll;
        if rel_y < 0.0 {
            return None;
        }
        let vis_row = (rel_y / self.row_height).floor() as usize;
        if vis_row < total_rows {
            Some(GridHitTarget::Row(vis_row))
        } else {
            None
        }
    }

    fn ensure_taffy_layout(&mut self, viewport: RectF, visible_len: usize, scale: f32) {
        let scale_key = (scale * 1000.0).round() as u32;
        if !self.layout_dirty
            && self.last_viewport == Some((viewport, scale_key))
            && visible_len <= self.row_pool.len()
            && self.root_node.is_some()
        {
            if self.last_visible_len != visible_len
                || self.row_rects.len() != visible_len.min(self.row_pool.len())
            {
                self.update_visible_taffy_rects(viewport, visible_len, scale);
                self.last_visible_len = visible_len;
            }
            return;
        }

        // Rebuild persistent node tree once on initialization, column resize, or viewport resize.
        self.engine.clear();
        self.row_pool.clear();

        let mut h_nodes = [None; 8];
        let mut h_vec = Vec::with_capacity(8);
        for (i, col) in self.columns.iter().enumerate() {
            if let Ok(n) = self.engine.new_leaf(Style {
                size: taffy::Size {
                    width: Dimension::Length(col.width),
                    height: Dimension::Length(self.header_height),
                },
                flex_shrink: 0.0,
                ..Default::default()
            }) {
                h_nodes[i] = Some(n);
                h_vec.push(n);
            }
        }
        self.header_col_nodes = h_nodes;

        let header = self
            .engine
            .new_with_children(
                Style {
                    flex_direction: FlexDirection::Row,
                    size: taffy::Size {
                        width: Dimension::Percent(1.0),
                        height: Dimension::Length(self.header_height),
                    },
                    flex_shrink: 0.0,
                    ..Default::default()
                },
                &h_vec,
            )
            .ok();
        self.header_node = header;

        let pool_target = visible_len.max(32);
        for _ in 0..pool_target {
            if let Ok(rn) = self.engine.new_leaf(Style {
                size: taffy::Size {
                    width: Dimension::Percent(1.0),
                    height: Dimension::Length(self.row_height),
                },
                flex_shrink: 0.0,
                ..Default::default()
            }) {
                self.row_pool.push(rn);
            }
        }

        let body = self
            .engine
            .new_with_children(
                Style {
                    flex_direction: FlexDirection::Column,
                    flex_grow: 1.0,
                    ..Default::default()
                },
                &self.row_pool,
            )
            .ok();
        self.body_node = body;

        if let (Some(h), Some(b)) = (header, body) {
            self.root_node = self
                .engine
                .new_with_children(
                    Style {
                        flex_direction: FlexDirection::Column,
                        size: taffy::Size {
                            width: Dimension::Length(viewport.width),
                            height: Dimension::Length(viewport.height),
                        },
                        ..Default::default()
                    },
                    &[h, b],
                )
                .ok();
        }

        self.layout_dirty = false;
        self.last_viewport = Some((viewport, scale_key));
        self.update_visible_taffy_rects(viewport, visible_len, scale);
        self.last_visible_len = visible_len;
    }

    fn update_visible_taffy_rects(&mut self, viewport: RectF, visible_len: usize, scale: f32) {
        let Some(root) = self.root_node else {
            return;
        };
        let _ = self
            .engine
            .compute_layout(root, viewport.width, viewport.height);

        if let Some(header) = self.header_node {
            if let Ok(hr) = self
                .engine
                .node_rect_at(header, viewport.x, viewport.y, scale)
            {
                self.header_rect = hr;
            }
            let mut cx = self.header_rect.x;
            for (i, node_opt) in self.header_col_nodes.iter().enumerate() {
                if let Some(n) = node_opt
                    && let Ok(cr) =
                        self.engine
                            .node_rect_at(*n, self.header_rect.x, self.header_rect.y, scale)
                {
                    self.col_rects[i] = cr;
                    cx = cr.right();
                } else {
                    let w = self.columns[i].width;
                    self.col_rects[i] = RectF::new(cx, self.header_rect.y, w, self.header_height);
                    cx += w;
                }
            }
        }

        if let Some(body) = self.body_node {
            if let Ok(br) = self
                .engine
                .node_rect_at(body, viewport.x, viewport.y, scale)
            {
                self.body_rect = br;
            }
            self.row_rects.clear();
            let count = visible_len.min(self.row_pool.len());
            for &rn in self.row_pool.iter().take(count) {
                if let Ok(rr) =
                    self.engine
                        .node_rect_at(rn, self.body_rect.x, self.body_rect.y, scale)
                {
                    self.row_rects.push(rr);
                }
            }
        }
    }

    /// Emits O(visible) draw commands into `draw_list` with zero per-frame heap churn in steady state.
    pub fn build_draw_list(
        &mut self,
        rows: &[DownloadRowView],
        viewport: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) {
        if viewport.width < 16.0 || viewport.height < self.header_height {
            self.last_rendered_range = 0..0;
            return;
        }

        if self.auto_fit_filename {
            self.fit_columns_to_width(viewport.width);
        }

        self.set_scroll_offset_y(self.scroll_offset_y, rows.len(), viewport);
        self.set_scroll_offset_x(self.scroll_offset_x, viewport);
        let range = self.visible_range(rows.len(), viewport);
        self.last_rendered_range = range.clone();

        self.ensure_taffy_layout(viewport, range.len(), palette.scale_factor());

        let v_sb = self.vertical_scrollbar_rects(rows.len(), viewport);
        let h_sb = self.horizontal_scrollbar_rects(rows.len(), viewport);
        let sx = self.scroll_offset_x;
        let content_right = if v_sb.is_some() {
            viewport.right() - GRID_SCROLLBAR_THICKNESS
        } else {
            viewport.right()
        };
        let content_bottom = if h_sb.is_some() {
            viewport.bottom() - GRID_SCROLLBAR_THICKNESS
        } else {
            viewport.bottom()
        };

        // Grid background (v1.2.4 unstriped canvas)
        draw_list.fill_rect(viewport, ColorToken::BackgroundMain);

        // Header bar (26 DIP tall, uppercase 10.4 DIP bold, full-height column dividers)
        let header_clip = RectF::from_ltrb(
            self.header_rect.x,
            self.header_rect.y,
            content_right.max(self.header_rect.x),
            self.header_rect.bottom(),
        );
        draw_list.push_clip(header_clip);
        draw_list.fill_rect(self.header_rect, ColorToken::GridHeaderBackground);
        draw_list.draw_line(
            PointF::new(self.header_rect.x, self.header_rect.bottom() - 0.5),
            PointF::new(self.header_rect.right(), self.header_rect.bottom() - 0.5),
            1.0,
            ColorToken::GridHeaderBorder,
        );

        let header_style_center = TextDrawStyle::default()
            .with_size(10.4)
            .with_weight(700)
            .with_alignment(TextAlignment::Center);
        let header_style_lead = TextDrawStyle::default()
            .with_size(10.4)
            .with_weight(700)
            .with_alignment(TextAlignment::Leading);
        for (i, col) in self.columns.iter().enumerate() {
            let raw_cell = self.col_rects[i];
            let cell = RectF::new(raw_cell.x - sx, raw_cell.y, raw_cell.width, raw_cell.height);
            if cell.right() <= viewport.x {
                continue;
            }
            if cell.x >= content_right {
                break;
            }
            let sorted = self.sort_column == Some(col.id);
            let txt_col = if sorted {
                ColorToken::GridHeaderSortedText
            } else {
                ColorToken::GridHeaderText
            };
            let arrow = if sorted && col.id != GridColumnId::Index {
                if self.sort_ascending { " ↑" } else { " ↓" }
            } else {
                ""
            };
            let (txt_rect, h_style) = if col.id == GridColumnId::Index {
                (cell, header_style_center)
            } else {
                (
                    RectF::new(
                        cell.x + 10.0,
                        cell.y,
                        (cell.width - 14.0).max(4.0),
                        cell.height,
                    ),
                    header_style_lead,
                )
            };
            draw_list.draw_text_fmt(
                txt_rect,
                h_style,
                txt_col,
                format_args!("{}{}", col.title, arrow),
            );
            draw_list.draw_line(
                PointF::new(cell.right() - 0.5, cell.y),
                PointF::new(cell.right() - 0.5, cell.bottom()),
                1.0,
                ColorToken::GridHeaderBorder,
            );
        }
        draw_list.pop_clip();

        // Scrollable body viewport clip (drawn even when empty to render full-height vertical dividers)
        let body_clip = RectF::from_ltrb(
            self.body_rect.x,
            self.body_rect.y,
            content_right.max(self.body_rect.x),
            content_bottom.max(self.body_rect.y),
        );
        draw_list.push_clip(body_clip);

        let sub_row_offset = -(self.scroll_offset_y - (range.start as f32) * self.row_height);
        let idx_style = TextDrawStyle::default()
            .with_size(11.5)
            .with_weight(400)
            .with_alignment(TextAlignment::Center);
        let text_regular = TextDrawStyle::default()
            .with_size(11.5)
            .with_weight(400)
            .with_alignment(TextAlignment::Leading);
        let text_name = TextDrawStyle::default()
            .with_size(12.0)
            .with_weight(700)
            .with_alignment(TextAlignment::Leading);
        let text_pct = TextDrawStyle::default()
            .with_size(10.9)
            .with_weight(400)
            .with_alignment(TextAlignment::Leading);
        let text_status = TextDrawStyle::default()
            .with_size(11.7)
            .with_weight(700)
            .with_alignment(TextAlignment::Leading);

        for (slot_idx, visual_row) in range.clone().enumerate() {
            let data_idx = self
                .sort_order
                .get(visual_row)
                .copied()
                .unwrap_or(visual_row);
            let Some(row) = rows.get(data_idx) else {
                continue;
            };

            let base_y = self
                .row_rects
                .get(slot_idx)
                .map(|r| r.y)
                .unwrap_or_else(|| self.body_rect.y + (slot_idx as f32) * self.row_height);
            let row_rect = RectF::new(
                self.body_rect.x,
                base_y + sub_row_offset,
                self.body_rect.width,
                self.row_height,
            );

            let selected = self.is_data_row_selected(data_idx);
            let hovered = !selected && self.hovered_visual_row == Some(visual_row);

            if selected {
                draw_list.fill_rect(row_rect, ColorToken::GridRowSelectedFill);
            } else if hovered {
                draw_list.fill_rect(row_rect, ColorToken::BackgroundCard);
            }

            draw_list.draw_line(
                PointF::new(row_rect.x, row_rect.bottom() - 0.5),
                PointF::new(row_rect.right(), row_rect.bottom() - 0.5),
                1.0,
                if selected {
                    ColorToken::GridRowSelectedBorder
                } else {
                    ColorToken::Border
                },
            );

            let row_live = row.is_active
                || matches!(
                    row.status,
                    DownloadStatus::Downloading
                        | DownloadStatus::Connecting
                        | DownloadStatus::Rebuilding
                );

            // 0: #
            let c0 = self.col_rects[0];
            let c0_x = c0.x - sx;
            if c0_x < content_right && c0_x + c0.width > viewport.x {
                let cell = RectF::new(c0_x, row_rect.y, c0.width, row_rect.height);
                let display_idx = self
                    .global_indices
                    .get(data_idx)
                    .copied()
                    .unwrap_or(data_idx + 1);
                draw_list.draw_text_fmt(
                    cell,
                    idx_style,
                    ColorToken::TextSecondary,
                    format_args!("{display_idx}"),
                );
            }

            // 1: FILE NAME
            let c1 = self.col_rects[1];
            let c1_x = c1.x - sx;
            if c1_x < content_right && c1_x + c1.width > viewport.x {
                let cell = RectF::new(
                    c1_x + 10.0,
                    row_rect.y,
                    (c1.width - 16.0).max(4.0),
                    row_rect.height,
                );
                draw_list.draw_text(cell, &row.file_name, text_name, ColorToken::TextPrimary);
            }

            // 2: SIZE
            let c2 = self.col_rects[2];
            let c2_x = c2.x - sx;
            if c2_x < content_right && c2_x + c2.width > viewport.x {
                let cell = RectF::new(
                    c2_x + 10.0,
                    row_rect.y,
                    (c2.width - 14.0).max(4.0),
                    row_rect.height,
                );
                if row.total_bytes > 0 {
                    draw_list.draw_text_fmt(
                        cell,
                        text_regular,
                        ColorToken::GridHeaderText,
                        format_args!("{}", FmtBytes(row.total_bytes)),
                    );
                } else if row.downloaded_bytes > 0 {
                    draw_list.draw_text_fmt(
                        cell,
                        text_regular,
                        ColorToken::GridHeaderText,
                        format_args!("{}", FmtBytes(row.downloaded_bytes)),
                    );
                } else {
                    draw_list.draw_text(cell, "--", text_regular, ColorToken::GridHeaderText);
                }
            }

            // 3: PROGRESS (top percentage + bottom unrounded 4px bar)
            let c3 = self.col_rects[3];
            let c3_x = c3.x - sx;
            if c3_x < content_right && c3_x + c3.width > viewport.x {
                let cell = RectF::new(c3_x, row_rect.y, c3.width, row_rect.height);
                let mut frac = (row.percent.clamp(0.0, 100.0) / 100.0) as f32;
                if row_live && row.total_bytes <= 0 && row.downloaded_bytes > 0 {
                    frac = 0.45;
                }

                let track = RectF::new(
                    cell.x + 10.0,
                    cell.bottom() - 10.0,
                    (cell.width - 20.0).max(14.0),
                    4.0,
                );
                draw_list.fill_rect(track, ColorToken::GridProgressTrack);
                if frac > 0.005 {
                    let fill_w = (track.width * frac.min(1.0)).max(4.0).min(track.width);
                    let bar_tok = if row.status == DownloadStatus::Completed {
                        ColorToken::AccentGreen
                    } else if matches!(
                        row.status,
                        DownloadStatus::Paused | DownloadStatus::WaitingRefresh
                    ) {
                        ColorToken::AccentAmber
                    } else {
                        ColorToken::GridProgressActive
                    };
                    draw_list
                        .fill_rect(RectF::new(track.x, track.y, fill_w, track.height), bar_tok);
                }

                let pct_rect = RectF::new(
                    cell.x + 10.0,
                    cell.y + 3.0,
                    (cell.width - 16.0).max(8.0),
                    17.0,
                );
                if row.status == DownloadStatus::Completed || row.total_bytes > 0 {
                    draw_list.draw_text_fmt(
                        pct_rect,
                        text_pct,
                        ColorToken::GridHeaderText,
                        format_args!("{:.0}%", row.percent.clamp(0.0, 100.0)),
                    );
                } else {
                    draw_list.draw_text(
                        pct_rect,
                        if row_live { "Live" } else { "0%" },
                        text_pct,
                        ColorToken::GridHeaderText,
                    );
                }
            }

            // 4: SPEED
            let c4 = self.col_rects[4];
            let c4_x = c4.x - sx;
            if c4_x < content_right && c4_x + c4.width > viewport.x {
                let cell = RectF::new(
                    c4_x + 10.0,
                    row_rect.y,
                    (c4.width - 14.0).max(4.0),
                    row_rect.height,
                );
                if row_live && row.speed_bps > 1.0 {
                    let col_tok = if row.speed_bps > 5.0 {
                        ColorToken::AccentCyan
                    } else {
                        ColorToken::GridHeaderText
                    };
                    draw_list.draw_text_fmt(
                        cell,
                        text_regular,
                        col_tok,
                        format_args!("{}", FmtSpeed(row.speed_bps, self.speed_unit)),
                    );
                } else {
                    draw_list.draw_text(
                        cell,
                        match self.speed_unit {
                            SpeedUnit::MegaBytesPerSec => "0 B/s",
                            SpeedUnit::MegaBitsPerSec => "0 bps",
                        },
                        text_regular,
                        ColorToken::GridHeaderText,
                    );
                }
            }

            // 5: ETA
            let c5 = self.col_rects[5];
            let c5_x = c5.x - sx;
            if c5_x < content_right && c5_x + c5.width > viewport.x {
                let cell = RectF::new(
                    c5_x + 10.0,
                    row_rect.y,
                    (c5.width - 14.0).max(4.0),
                    row_rect.height,
                );
                if row_live && row.eta_seconds > 0 {
                    draw_list.draw_text_fmt(
                        cell,
                        text_regular,
                        ColorToken::GridHeaderText,
                        format_args!("{}", FmtEta(row.eta_seconds)),
                    );
                } else {
                    draw_list.draw_text(cell, "0s", text_regular, ColorToken::GridHeaderText);
                }
            }

            // 6: STATUS (plain bold semantic colored word, zero pill box)
            let c6 = self.col_rects[6];
            let c6_x = c6.x - sx;
            if c6_x < content_right && c6_x + c6.width > viewport.x {
                let cell = RectF::new(
                    c6_x + 10.0,
                    row_rect.y,
                    (c6.width - 14.0).max(4.0),
                    row_rect.height,
                );
                let (status_word, status_tok) = resolve_status_word_and_color(row, row_live);
                let cc = row.server_country_code.trim();
                let verified = row.checksum_status.len() >= 8
                    && row.checksum_status[..8].eq_ignore_ascii_case("Verified");
                draw_list.draw_text_fmt(
                    cell,
                    text_status,
                    status_tok,
                    format_args!(
                        "{}{}{}{}{}",
                        if cc.is_empty() { "" } else { "[" },
                        cc,
                        if cc.is_empty() { "" } else { "] " },
                        status_word,
                        if verified { " ✔" } else { "" },
                    ),
                );
            }

            // 7: DATE ADDED (falls back to `last_try_date` when `date_added` is blank)
            let c7 = self.col_rects[7];
            let c7_x = c7.x - sx;
            if c7_x < content_right && c7_x + c7.width > viewport.x {
                let cell = RectF::new(
                    c7_x + 10.0,
                    row_rect.y,
                    (c7.width - 14.0).max(4.0),
                    row_rect.height,
                );
                let raw_date = if row.date_added.trim().is_empty() {
                    row.last_try_date.as_str()
                } else {
                    row.date_added.as_str()
                };
                let date_slice = compact_date_slice(raw_date);
                draw_list.draw_text(cell, date_slice, text_regular, ColorToken::GridHeaderText);
            }
        }

        // Full-height vertical column gridlines across entire body (including empty area)
        for col_rect in &self.col_rects {
            let line_x = col_rect.right() - sx - 0.5;
            if line_x <= viewport.x {
                continue;
            }
            if line_x >= content_right {
                break;
            }
            draw_list.draw_line(
                PointF::new(line_x, body_clip.y),
                PointF::new(line_x, body_clip.bottom()),
                1.0,
                ColorToken::GridVerticalDivider,
            );
        }

        draw_list.pop_clip();

        // Visible & draggable vertical scrollbar
        if let Some((track, thumb)) = v_sb {
            draw_list.fill_rect(track, ColorToken::TabStripCanvas);
            draw_list.draw_line(
                PointF::new(track.x, track.y),
                PointF::new(track.x, track.bottom()),
                1.0,
                ColorToken::GridHeaderBorder,
            );
            draw_list.fill_rounded_rect(
                thumb,
                3.0,
                if self.dragging_vscroll.is_some() {
                    ColorToken::AccentPrimary
                } else {
                    ColorToken::SectionDivider
                },
            );
        }

        // Visible & draggable horizontal scrollbar
        if let Some((track, thumb)) = h_sb {
            draw_list.fill_rect(track, ColorToken::TabStripCanvas);
            draw_list.draw_line(
                PointF::new(track.x, track.y),
                PointF::new(track.right(), track.y),
                1.0,
                ColorToken::GridHeaderBorder,
            );
            draw_list.fill_rounded_rect(
                thumb,
                3.0,
                if self.dragging_hscroll.is_some() {
                    ColorToken::AccentPrimary
                } else {
                    ColorToken::SectionDivider
                },
            );
        }
    }

    pub fn uia_nodes(&self, rows: &[DownloadRowView], viewport: RectF) -> Vec<UiaNodeInfo> {
        let range = self.visible_range(rows.len(), viewport);
        let mut nodes = Vec::with_capacity(range.len() + 9);
        nodes.push(UiaNodeInfo {
            automation_id: "virtual_grid".to_string(),
            name: "Downloads Table".to_string(),
            control_type: UiaControlType::DataGrid,
            bounds: viewport,
            is_enabled: true,
            is_keyboard_focusable: true,
            has_keyboard_focus: self.focused_visual_row.is_some(),
            value: Some(format!("{} items", rows.len())),
            toggle_state: None,
            is_selected: None,
            children: Vec::new(),
        });

        for (i, col) in self.columns.iter().enumerate() {
            nodes.push(UiaNodeInfo {
                automation_id: format!("grid_col_{}", col.id as usize),
                name: col.title.to_string(),
                control_type: UiaControlType::HeaderItem,
                bounds: self.col_rects[i],
                is_enabled: true,
                is_keyboard_focusable: false,
                has_keyboard_focus: false,
                value: None,
                toggle_state: None,
                is_selected: None,
                children: Vec::new(),
            });
        }

        let sub_row_offset = -(self.scroll_offset_y - (range.start as f32) * self.row_height);
        for (slot_idx, visual_row) in range.enumerate() {
            let data_idx = self
                .sort_order
                .get(visual_row)
                .copied()
                .unwrap_or(visual_row);
            let Some(row) = rows.get(data_idx) else {
                continue;
            };
            let y = self.body_rect.y + (slot_idx as f32) * self.row_height + sub_row_offset;
            nodes.push(UiaNodeInfo {
                automation_id: format!("grid_row_{}", row.id),
                name: row.file_name.clone(),
                control_type: UiaControlType::DataItem,
                bounds: RectF::new(self.body_rect.x, y, self.body_rect.width, self.row_height),
                is_enabled: true,
                is_keyboard_focusable: true,
                has_keyboard_focus: self.focused_visual_row == Some(visual_row),
                value: Some(format!("{:.1}%", row.percent)),
                toggle_state: None,
                is_selected: Some(self.is_data_row_selected(data_idx)),
                children: Vec::new(),
            });
        }
        nodes
    }
}

#[inline]
fn resolve_status_word_and_color(
    row: &DownloadRowView,
    is_live: bool,
) -> (&'static str, ColorToken) {
    if row.status == DownloadStatus::Completed {
        return ("Completed", ColorToken::AccentGreen);
    }
    if is_live || row.status == DownloadStatus::Downloading {
        return match row.status {
            DownloadStatus::Connecting => ("Connecting", ColorToken::StatusDownloading),
            DownloadStatus::Rebuilding => ("Muxing", ColorToken::StatusDownloading),
            _ => ("Downloading", ColorToken::StatusDownloading),
        };
    }
    match row.status {
        DownloadStatus::Connecting => ("Connecting", ColorToken::StatusDownloading),
        DownloadStatus::Rebuilding => ("Muxing", ColorToken::StatusDownloading),
        DownloadStatus::Queued => ("Scheduled", ColorToken::StatusQueued),
        DownloadStatus::Error => ("Error", ColorToken::AccentRed),
        DownloadStatus::Paused | DownloadStatus::WaitingRefresh => {
            ("Paused", ColorToken::AccentAmber)
        }
        DownloadStatus::Completed | DownloadStatus::Downloading => unreachable!(),
    }
}

#[inline]
fn compact_date_slice(raw: &str) -> &str {
    let trimmed = raw.trim();
    match trimmed.char_indices().nth(10) {
        Some((byte_idx, _)) => &trimmed[..byte_idx],
        None => trimmed,
    }
}

#[inline]
fn cmp_ascii_ci(a: &str, b: &str) -> Ordering {
    for (&ba, &bb) in a.as_bytes().iter().zip(b.as_bytes().iter()) {
        let ord = ba.to_ascii_lowercase().cmp(&bb.to_ascii_lowercase());
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

fn compare_rows(
    a: &DownloadRowView,
    b: &DownloadRowView,
    col: GridColumnId,
    ascending: bool,
    idx_a: usize,
    idx_b: usize,
) -> Ordering {
    fn eff_date(row: &DownloadRowView) -> &str {
        if row.date_added.trim().is_empty() {
            row.last_try_date.as_str()
        } else {
            row.date_added.as_str()
        }
    }
    let ord = match col {
        GridColumnId::Index => idx_a.cmp(&idx_b),
        GridColumnId::FileName => cmp_ascii_ci(&a.file_name, &b.file_name),
        GridColumnId::Size => a.total_bytes.cmp(&b.total_bytes),
        GridColumnId::Progress => a.percent.total_cmp(&b.percent),
        GridColumnId::Speed => a.speed_bps.total_cmp(&b.speed_bps),
        GridColumnId::TimeLeft => a.eta_seconds.cmp(&b.eta_seconds),
        GridColumnId::Status => a.status.code().cmp(&b.status.code()),
        GridColumnId::Added => eff_date(a).cmp(eff_date(b)),
    };
    let oriented = if ascending { ord } else { ord.reverse() };
    oriented.then_with(|| idx_a.cmp(&idx_b))
}

/// Case-insensitive substring search matching `file_name`, `url`, `category_name`, `queue_name`,
/// `save_directory`, `description`, and `referer` (matching `MHSdownloaD` `MatchesShihabTreeAndSearch`).
pub fn row_matches_search(row: &DownloadRowView, query: &str) -> bool {
    row_matches_search_with_meta(row, query, &row.description, &row.referer)
}

/// Case-insensitive substring search matching [`DownloadRowView`] fields plus explicit `description`
/// and `referer` overrides.
pub fn row_matches_search_with_meta(
    row: &DownloadRowView,
    query: &str,
    description: &str,
    referer: &str,
) -> bool {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return true;
    }
    row.file_name.to_ascii_lowercase().contains(&q)
        || row.url.to_ascii_lowercase().contains(&q)
        || row.category_name.to_ascii_lowercase().contains(&q)
        || row.queue_name.to_ascii_lowercase().contains(&q)
        || row.save_directory.to_ascii_lowercase().contains(&q)
        || row.description.to_ascii_lowercase().contains(&q)
        || row.referer.to_ascii_lowercase().contains(&q)
        || description.to_ascii_lowercase().contains(&q)
        || referer.to_ascii_lowercase().contains(&q)
}

struct FmtBytes(i64);
impl fmt::Display for FmtBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 < 0 {
            return f.write_str("Unknown");
        }
        if self.0 < 1024 {
            return write!(f, "{} Bytes", self.0);
        }
        let kb = self.0 as f64 / 1024.0;
        if kb < 1024.0 {
            return write!(f, "{kb:.1} KB");
        }
        let mb = kb / 1024.0;
        if mb < 1024.0 {
            return write!(f, "{mb:.2} MB");
        }
        let gb = mb / 1024.0;
        write!(f, "{gb:.2} GB")
    }
}

struct FmtSpeed(f64, SpeedUnit);
impl fmt::Display for FmtSpeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_formatted_speed(f, self.0, self.1);
        Ok(())
    }
}

struct FmtEta(i64);
impl fmt::Display for FmtEta {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 <= 0 {
            return f.write_str("0s");
        }
        if self.0 < 60 {
            return write!(f, "{} sec", self.0);
        }
        let min = self.0 / 60;
        let sec = self.0 % 60;
        if min < 60 {
            return write!(f, "{min} min {sec} sec");
        }
        let hr = min / 60;
        let rem_min = min % 60;
        write!(f, "{hr} hr {rem_min} min")
    }
}

// ============================================================================
// OLE Drag-and-Drop: `CF_HDROP` drag-out + `IDropTarget` drag-in validation
// ============================================================================

/// Validated target dropped onto [`VirtualGrid`] via OLE Drag-and-Drop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DroppedTarget {
    FilePath(PathBuf),
    Url(String),
}

/// Outcome of a Win32 OLE `DoDragDrop` operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragDropOutcome {
    Copied,
    Linked,
    Moved,
    Cancelled,
}

fn contains_forbidden_control_chars(raw: &str) -> bool {
    raw.chars()
        .any(|ch| ch == '\0' || (ch as u32) < 0x20 || (ch as u32) == 0x7F)
}

/// Validates and extracts safe download URLs (`http/https/ftp/ftps/magnet`) and safe local file
/// paths from raw dropped text (splitting lines and rejecting control chars / unsafe schemes).
pub fn extract_dropped_targets_from_text(raw: &str) -> Vec<DroppedTarget> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let candidate = line.trim().trim_matches('"');
        if candidate.is_empty() || contains_forbidden_control_chars(candidate) {
            continue;
        }
        if let Ok(parsed) = validate_external_uri(candidate, true) {
            if !parsed.scheme().eq_ignore_ascii_case("mailto") {
                out.push(DroppedTarget::Url(candidate.to_string()));
            }
            continue;
        }
        if !is_unc_or_device_path(candidate) && looks_like_local_file_path(candidate) {
            out.push(DroppedTarget::FilePath(PathBuf::from(candidate)));
        }
    }
    out
}

/// Validates dropped file paths (rejecting control characters and UNC/device paths).
pub fn extract_dropped_targets_from_paths(paths: &[String]) -> Vec<DroppedTarget> {
    let mut out = Vec::new();
    for raw in paths {
        let candidate = raw.trim().trim_matches('"');
        if candidate.is_empty()
            || contains_forbidden_control_chars(candidate)
            || is_unc_or_device_path(candidate)
        {
            continue;
        }
        out.push(DroppedTarget::FilePath(PathBuf::from(candidate)));
    }
    out
}

#[inline]
fn looks_like_local_file_path(candidate: &str) -> bool {
    let bytes = candidate.as_bytes();
    let has_drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/');
    has_drive || candidate.contains('\\') || candidate.contains('/')
}

/// Builds a Win32 `CF_HDROP` payload (`DROPFILES` header with `fWide = TRUE` + UTF-16 NUL-separated paths + double NUL).
pub fn build_cf_hdrop_payload(paths: &[&Path]) -> MhsResult<Vec<u8>> {
    if paths.is_empty() {
        return Err(MhsError::Internal(
            "CF_HDROP payload requires at least one file path".into(),
        ));
    }

    let hdr_size = std::mem::size_of::<DROPFILES>();
    let mut wide_units: Vec<u16> = Vec::new();
    for path in paths {
        let s = path
            .to_str()
            .ok_or_else(|| MhsError::PathUnsafe("non-UTF-8 path for CF_HDROP".into()))?
            .trim();
        if s.is_empty() || contains_forbidden_control_chars(s) || is_unc_or_device_path(s) {
            return Err(MhsError::PathUnsafe(format!(
                "unsafe path rejected for CF_HDROP drag-out: {s:?}"
            )));
        }
        wide_units.extend(s.encode_utf16());
        wide_units.push(0);
    }
    wide_units.push(0); // double-null terminator

    let dropfiles = DROPFILES {
        pFiles: hdr_size as u32,
        pt: POINT { x: 0, y: 0 },
        fNC: false.into(),
        fWide: true.into(),
    };

    let mut out = Vec::with_capacity(hdr_size + wide_units.len() * 2);
    // SAFETY: `DROPFILES` is `#[repr(C)]` plain old data.
    let hdr_bytes =
        unsafe { std::slice::from_raw_parts((&raw const dropfiles).cast::<u8>(), hdr_size) };
    out.extend_from_slice(hdr_bytes);
    for unit in wide_units {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    Ok(out)
}

/// Parses a `CF_HDROP` byte buffer (both `fWide` UTF-16 and ANSI modes) into file path strings.
pub fn parse_cf_hdrop_bytes(bytes: &[u8]) -> MhsResult<Vec<String>> {
    let hdr_size = std::mem::size_of::<DROPFILES>();
    if bytes.len() < hdr_size {
        return Err(MhsError::Internal("truncated CF_HDROP header".into()));
    }
    // SAFETY: `bytes.len() >= size_of::<DROPFILES>()` verified above; unaligned read safe.
    let hdr = unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast::<DROPFILES>()) };
    let offset = hdr.pFiles as usize;
    if offset < hdr_size || offset > bytes.len() {
        return Err(MhsError::Internal("invalid CF_HDROP pFiles offset".into()));
    }
    let payload = &bytes[offset..];
    let mut paths = Vec::new();

    if hdr.fWide.as_bool() {
        let mut units = Vec::with_capacity(payload.len() / 2);
        let (chunks, _) = payload.as_chunks::<2>();
        for &chunk in chunks {
            units.push(u16::from_le_bytes(chunk));
        }
        let mut start = 0usize;
        for (i, &u) in units.iter().enumerate() {
            if u == 0 {
                if i == start {
                    break;
                }
                paths.push(String::from_utf16_lossy(&units[start..i]));
                start = i + 1;
            }
        }
    } else {
        let mut start = 0usize;
        for (i, &b) in payload.iter().enumerate() {
            if b == 0 {
                if i == start {
                    break;
                }
                paths.push(String::from_utf8_lossy(&payload[start..i]).into_owned());
                start = i + 1;
            }
        }
    }

    Ok(paths)
}

fn alloc_hglobal_bytes(bytes: &[u8]) -> MhsResult<HGLOBAL> {
    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes.len())
            .map_err(|e| MhsError::Internal(format!("GlobalAlloc failed: {e}")))?;
        let ptr = GlobalLock(hmem).cast::<u8>();
        if ptr.is_null() {
            let _ = windows::Win32::Foundation::GlobalFree(Some(hmem));
            return Err(MhsError::Internal("GlobalLock returned null".into()));
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        let _ = GlobalUnlock(hmem);
        Ok(hmem)
    }
}

/// Extracts validated [`DroppedTarget`]s from a live Win32 `IDataObject` (`CF_HDROP` or `CF_UNICODETEXT`).
///
/// # Safety
/// `data_obj` must be a valid COM `IDataObject` pointer from the active OLE apartment.
pub unsafe fn extract_dropped_targets(data_obj: &IDataObject) -> MhsResult<Vec<DroppedTarget>> {
    // 1. Try CF_HDROP
    let hdrop_fmt = FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    };
    if let Ok(mut medium) = unsafe { data_obj.GetData(&hdrop_fmt) } {
        let res = unsafe { extract_paths_from_stgmedium(&medium) };
        unsafe {
            ReleaseStgMedium(&mut medium);
        }
        if let Ok(paths) = res {
            return Ok(extract_dropped_targets_from_paths(&paths));
        }
    }

    // 2. Fallback to CF_UNICODETEXT
    let text_fmt = FORMATETC {
        cfFormat: CF_UNICODETEXT.0,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    };
    if let Ok(mut medium) = unsafe { data_obj.GetData(&text_fmt) } {
        let res = unsafe { extract_unicode_text_from_stgmedium(&medium) };
        unsafe {
            ReleaseStgMedium(&mut medium);
        }
        if let Ok(raw) = res {
            return Ok(extract_dropped_targets_from_text(&raw));
        }
    }

    Ok(Vec::new())
}

unsafe fn extract_paths_from_stgmedium(medium: &STGMEDIUM) -> MhsResult<Vec<String>> {
    if medium.tymed != TYMED_HGLOBAL.0 as u32 {
        return Err(MhsError::Internal("STGMEDIUM is not TYMED_HGLOBAL".into()));
    }
    let hglobal = unsafe { medium.u.hGlobal };
    let size = unsafe { GlobalSize(hglobal) };
    let ptr = unsafe { GlobalLock(hglobal).cast::<u8>() };
    if ptr.is_null() {
        return Err(MhsError::Internal("GlobalLock failed on CF_HDROP".into()));
    }
    let slice = unsafe { std::slice::from_raw_parts(ptr, size) };
    let parsed = parse_cf_hdrop_bytes(slice);
    unsafe {
        let _ = GlobalUnlock(hglobal);
    }
    parsed
}

unsafe fn extract_unicode_text_from_stgmedium(medium: &STGMEDIUM) -> MhsResult<String> {
    if medium.tymed != TYMED_HGLOBAL.0 as u32 {
        return Err(MhsError::Internal("STGMEDIUM is not TYMED_HGLOBAL".into()));
    }
    let hglobal = unsafe { medium.u.hGlobal };
    let size = unsafe { GlobalSize(hglobal) };
    let ptr = unsafe { GlobalLock(hglobal).cast::<u16>() };
    if ptr.is_null() {
        return Err(MhsError::Internal(
            "GlobalLock failed on CF_UNICODETEXT".into(),
        ));
    }
    let units = unsafe { std::slice::from_raw_parts(ptr, size / 2) };
    let nul_pos = units.iter().position(|&c| c == 0).unwrap_or(units.len());
    let text = String::from_utf16_lossy(&units[..nul_pos]);
    unsafe {
        let _ = GlobalUnlock(hglobal);
    }
    Ok(text)
}

struct SingleFormatEnum {
    format: FORMATETC,
    yielded: std::sync::atomic::AtomicBool,
}

unsafe extern "system" fn enum_fmt_next(
    this: *mut c_void,
    celt: u32,
    rgelt: *mut FORMATETC,
    pceltfetched: *mut u32,
) -> HRESULT {
    if !pceltfetched.is_null() {
        unsafe {
            *pceltfetched = 0;
        }
    }
    if rgelt.is_null() {
        return E_POINTER;
    }
    if celt > 1 && pceltfetched.is_null() {
        return E_INVALIDARG;
    }
    if celt == 0 {
        return S_OK;
    }
    let Some(box_ref) = (unsafe { deref_com_box::<IEnumFORMATETC, SingleFormatEnum>(this) }) else {
        return E_POINTER;
    };
    com_catch_hr(
        || {
            let already = box_ref
                .inner
                .yielded
                .swap(true, std::sync::atomic::Ordering::AcqRel);
            if already {
                return S_FALSE;
            }
            unsafe {
                std::ptr::write(rgelt, box_ref.inner.format);
                if !pceltfetched.is_null() {
                    *pceltfetched = 1;
                }
            }
            if celt == 1 { S_OK } else { S_FALSE }
        },
        E_UNEXPECTED,
    )
}

unsafe extern "system" fn enum_fmt_skip(this: *mut c_void, celt: u32) -> HRESULT {
    let Some(box_ref) = (unsafe { deref_com_box::<IEnumFORMATETC, SingleFormatEnum>(this) }) else {
        return E_POINTER;
    };
    com_catch_hr(
        || {
            if celt > 0 {
                box_ref
                    .inner
                    .yielded
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            S_OK
        },
        E_UNEXPECTED,
    )
}

unsafe extern "system" fn enum_fmt_reset(this: *mut c_void) -> HRESULT {
    let Some(box_ref) = (unsafe { deref_com_box::<IEnumFORMATETC, SingleFormatEnum>(this) }) else {
        return E_POINTER;
    };
    com_catch_hr(
        || {
            box_ref
                .inner
                .yielded
                .store(false, std::sync::atomic::Ordering::Release);
            S_OK
        },
        E_UNEXPECTED,
    )
}

unsafe extern "system" fn enum_fmt_clone(this: *mut c_void, ppenum: *mut *mut c_void) -> HRESULT {
    if ppenum.is_null() {
        return E_POINTER;
    }
    unsafe {
        *ppenum = std::ptr::null_mut();
    }
    let Some(box_ref) = (unsafe { deref_com_box::<IEnumFORMATETC, SingleFormatEnum>(this) }) else {
        return E_POINTER;
    };
    com_catch_hr(
        || {
            let copy = SingleFormatEnum {
                format: box_ref.inner.format,
                yielded: std::sync::atomic::AtomicBool::new(
                    box_ref
                        .inner
                        .yielded
                        .load(std::sync::atomic::Ordering::Acquire),
                ),
            };
            let iface: IEnumFORMATETC = into_com_interface(copy);
            unsafe {
                *ppenum = iface.into_raw();
            }
            S_OK
        },
        E_UNEXPECTED,
    )
}

impl SingleComImpl<IEnumFORMATETC> for SingleFormatEnum {
    const VTABLE: &'static IEnumFORMATETC_Vtbl = &IEnumFORMATETC_Vtbl {
        base__: iunknown_vtable::<IEnumFORMATETC, Self>(),
        Next: enum_fmt_next,
        Skip: enum_fmt_skip,
        Reset: enum_fmt_reset,
        Clone: enum_fmt_clone,
    };
}

struct HdropDataObject {
    payload: Vec<u8>,
}

impl HdropDataObject {
    fn expected_format() -> FORMATETC {
        FORMATETC {
            cfFormat: CF_HDROP.0,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        }
    }

    fn matches(fmt: *const FORMATETC) -> bool {
        if fmt.is_null() {
            return false;
        }
        let f = unsafe { &*fmt };
        f.cfFormat == CF_HDROP.0
            && (f.tymed & (TYMED_HGLOBAL.0 as u32)) != 0
            && f.dwAspect == DVASPECT_CONTENT.0
    }
}

unsafe extern "system" fn data_obj_get_data(
    this: *mut c_void,
    pformatetcin: *const FORMATETC,
    pmedium: *mut STGMEDIUM,
) -> HRESULT {
    if pmedium.is_null() {
        return E_POINTER;
    }
    unsafe {
        std::ptr::write(pmedium, std::mem::zeroed());
    }
    let Some(box_ref) = (unsafe { deref_com_box::<IDataObject, HdropDataObject>(this) }) else {
        return E_POINTER;
    };
    com_catch_hr(
        || {
            if !HdropDataObject::matches(pformatetcin) {
                return DV_E_FORMATETC;
            }
            match alloc_hglobal_bytes(&box_ref.inner.payload) {
                Ok(hglobal) => {
                    unsafe {
                        std::ptr::write(
                            pmedium,
                            STGMEDIUM {
                                tymed: TYMED_HGLOBAL.0 as u32,
                                u: STGMEDIUM_0 { hGlobal: hglobal },
                                pUnkForRelease: ManuallyDrop::new(None),
                            },
                        );
                    }
                    S_OK
                }
                Err(_) => E_OUTOFMEMORY,
            }
        },
        E_UNEXPECTED,
    )
}

unsafe extern "system" fn data_obj_get_data_here(
    this: *mut c_void,
    _pformatetc: *const FORMATETC,
    pmedium: *mut STGMEDIUM,
) -> HRESULT {
    if pmedium.is_null() || this.is_null() {
        return E_POINTER;
    }
    com_catch_hr(|| E_NOTIMPL, E_UNEXPECTED)
}

unsafe extern "system" fn data_obj_query_get_data(
    this: *mut c_void,
    pformatetc: *const FORMATETC,
) -> HRESULT {
    if this.is_null() {
        return E_POINTER;
    }
    com_catch_hr(
        || {
            if HdropDataObject::matches(pformatetc) {
                S_OK
            } else {
                DV_E_FORMATETC
            }
        },
        E_UNEXPECTED,
    )
}

unsafe extern "system" fn data_obj_get_canonical_format_etc(
    this: *mut c_void,
    pformatectin: *const FORMATETC,
    pformatetcout: *mut FORMATETC,
) -> HRESULT {
    if pformatetcout.is_null() || this.is_null() {
        return E_POINTER;
    }
    com_catch_hr(
        || {
            unsafe {
                if !pformatectin.is_null() {
                    std::ptr::write(pformatetcout, *pformatectin);
                } else {
                    std::ptr::write(pformatetcout, std::mem::zeroed());
                }
                (*pformatetcout).ptd = std::ptr::null_mut();
            }
            DATA_S_SAMEFORMATETC
        },
        E_UNEXPECTED,
    )
}

unsafe extern "system" fn data_obj_set_data(
    this: *mut c_void,
    _pformatetc: *const FORMATETC,
    _pmedium: *const STGMEDIUM,
    _frelease: BOOL,
) -> HRESULT {
    if this.is_null() {
        return E_POINTER;
    }
    com_catch_hr(|| E_NOTIMPL, E_UNEXPECTED)
}

unsafe extern "system" fn data_obj_enum_format_etc(
    this: *mut c_void,
    dwdirection: u32,
    ppenumformatetc: *mut *mut c_void,
) -> HRESULT {
    if ppenumformatetc.is_null() {
        return E_POINTER;
    }
    unsafe {
        *ppenumformatetc = std::ptr::null_mut();
    }
    if this.is_null() {
        return E_POINTER;
    }
    com_catch_hr(
        || {
            if dwdirection != DATADIR_GET.0 as u32 {
                return E_NOTIMPL;
            }
            let enumerator: IEnumFORMATETC = into_com_interface(SingleFormatEnum {
                format: HdropDataObject::expected_format(),
                yielded: std::sync::atomic::AtomicBool::new(false),
            });
            unsafe {
                *ppenumformatetc = enumerator.into_raw();
            }
            S_OK
        },
        E_UNEXPECTED,
    )
}

unsafe extern "system" fn data_obj_dadvise(
    this: *mut c_void,
    _pformatetc: *const FORMATETC,
    _advf: u32,
    _padvsink: *mut c_void,
    pdwconnection: *mut u32,
) -> HRESULT {
    if !pdwconnection.is_null() {
        unsafe {
            *pdwconnection = 0;
        }
    }
    if pdwconnection.is_null() || this.is_null() {
        return E_POINTER;
    }
    com_catch_hr(|| E_NOTIMPL, E_UNEXPECTED)
}

unsafe extern "system" fn data_obj_dunadvise(this: *mut c_void, _dwconnection: u32) -> HRESULT {
    if this.is_null() {
        return E_POINTER;
    }
    com_catch_hr(|| E_NOTIMPL, E_UNEXPECTED)
}

unsafe extern "system" fn data_obj_enum_dadvise(
    this: *mut c_void,
    ppenumadvise: *mut *mut c_void,
) -> HRESULT {
    if ppenumadvise.is_null() {
        return E_POINTER;
    }
    unsafe {
        *ppenumadvise = std::ptr::null_mut();
    }
    if this.is_null() {
        return E_POINTER;
    }
    com_catch_hr(|| E_NOTIMPL, E_UNEXPECTED)
}

impl SingleComImpl<IDataObject> for HdropDataObject {
    const VTABLE: &'static IDataObject_Vtbl = &IDataObject_Vtbl {
        base__: iunknown_vtable::<IDataObject, Self>(),
        GetData: data_obj_get_data,
        GetDataHere: data_obj_get_data_here,
        QueryGetData: data_obj_query_get_data,
        GetCanonicalFormatEtc: data_obj_get_canonical_format_etc,
        SetData: data_obj_set_data,
        EnumFormatEtc: data_obj_enum_format_etc,
        DAdvise: data_obj_dadvise,
        DUnadvise: data_obj_dunadvise,
        EnumDAdvise: data_obj_enum_dadvise,
    };
}

/// Constructs a COM `IDataObject` carrying a validated `CF_HDROP` payload for `paths`.
pub fn create_hdrop_data_object(paths: &[&Path]) -> MhsResult<IDataObject> {
    let payload = build_cf_hdrop_payload(paths)?;
    Ok(into_com_interface(HdropDataObject { payload }))
}

struct GridDropSource;

unsafe extern "system" fn drop_source_query_continue_drag(
    this: *mut c_void,
    fescapepressed: BOOL,
    grfkeystate: MODIFIERKEYS_FLAGS,
) -> HRESULT {
    if this.is_null() {
        return DRAGDROP_S_CANCEL;
    }
    com_catch_hr(
        || {
            const MK_LBUTTON_FLAG: u32 = 0x0001;
            if fescapepressed.as_bool() {
                DRAGDROP_S_CANCEL
            } else if (grfkeystate.0 & MK_LBUTTON_FLAG) == 0 {
                DRAGDROP_S_DROP
            } else {
                S_OK
            }
        },
        DRAGDROP_S_CANCEL,
    )
}

unsafe extern "system" fn drop_source_give_feedback(
    this: *mut c_void,
    _dweffect: DROPEFFECT,
) -> HRESULT {
    if this.is_null() {
        return E_POINTER;
    }
    com_catch_hr(|| DRAGDROP_S_USEDEFAULTCURSORS, E_FAIL)
}

impl SingleComImpl<IDropSource> for GridDropSource {
    const VTABLE: &'static IDropSource_Vtbl = &IDropSource_Vtbl {
        base__: iunknown_vtable::<IDropSource, Self>(),
        QueryContinueDrag: drop_source_query_continue_drag,
        GiveFeedback: drop_source_give_feedback,
    };
}

/// Starts a synchronous Win32 OLE `DoDragDrop` `CF_HDROP` drag-out session for completed local files.
pub fn start_file_drag_out(paths: &[&Path]) -> MhsResult<DragDropOutcome> {
    let data_obj = create_hdrop_data_object(paths)?;
    let drop_source: IDropSource = into_com_interface(GridDropSource);
    let mut out_effect = DROPEFFECT_NONE;

    let hr = unsafe {
        DoDragDrop(
            &data_obj,
            &drop_source,
            DROPEFFECT_COPY | DROPEFFECT_LINK,
            &mut out_effect,
        )
    };
    if hr == DRAGDROP_S_DROP {
        if (out_effect.0 & DROPEFFECT_MOVE.0) != 0 {
            Ok(DragDropOutcome::Moved)
        } else if (out_effect.0 & DROPEFFECT_LINK.0) != 0 {
            Ok(DragDropOutcome::Linked)
        } else if (out_effect.0 & DROPEFFECT_COPY.0) != 0 {
            Ok(DragDropOutcome::Copied)
        } else {
            Ok(DragDropOutcome::Cancelled)
        }
    } else if hr == DRAGDROP_S_CANCEL {
        Ok(DragDropOutcome::Cancelled)
    } else {
        Err(MhsError::Internal(format!(
            "DoDragDrop failed with HRESULT 0x{:08X}",
            hr.0 as u32
        )))
    }
}

/// Callback invoked when validated targets are dropped onto a registered `HWND`.
pub type DropCallback = Arc<dyn Fn(Vec<DroppedTarget>) + Send + Sync>;

/// COM `IDropTarget` implementation extracting and validating dropped files/URLs for [`VirtualGrid`].
pub struct GridDropTarget {
    on_drop: DropCallback,
}

impl GridDropTarget {
    pub fn new(on_drop: DropCallback) -> Self {
        Self { on_drop }
    }

    pub fn into_interface(self) -> IDropTarget {
        into_com_interface(self)
    }
}

impl From<GridDropTarget> for IDropTarget {
    fn from(target: GridDropTarget) -> Self {
        target.into_interface()
    }
}

unsafe fn extract_targets_from_raw_data_obj(pdataobj: *mut c_void) -> Vec<DroppedTarget> {
    if pdataobj.is_null() {
        return Vec::new();
    }
    // Borrow COM pointer without altering its reference count.
    let borrowed = ManuallyDrop::new(unsafe { IDataObject::from_raw(pdataobj) });
    unsafe { extract_dropped_targets(&borrowed) }.unwrap_or_default()
}

unsafe extern "system" fn drop_target_drag_enter(
    this: *mut c_void,
    pdataobj: *mut c_void,
    _grfkeystate: MODIFIERKEYS_FLAGS,
    _pt: POINTL,
    pdweffect: *mut DROPEFFECT,
) -> HRESULT {
    if pdweffect.is_null() {
        return E_POINTER;
    }
    unsafe {
        *pdweffect = DROPEFFECT_NONE;
    }
    if this.is_null() {
        return E_POINTER;
    }
    com_catch_hr(
        || {
            let valid = !unsafe { extract_targets_from_raw_data_obj(pdataobj) }.is_empty();
            unsafe {
                *pdweffect = if valid {
                    DROPEFFECT_COPY
                } else {
                    DROPEFFECT_NONE
                };
            }
            S_OK
        },
        E_FAIL,
    )
}

unsafe extern "system" fn drop_target_drag_over(
    this: *mut c_void,
    _grfkeystate: MODIFIERKEYS_FLAGS,
    _pt: POINTL,
    pdweffect: *mut DROPEFFECT,
) -> HRESULT {
    if pdweffect.is_null() {
        return E_POINTER;
    }
    unsafe {
        *pdweffect = DROPEFFECT_NONE;
    }
    if this.is_null() {
        return E_POINTER;
    }
    com_catch_hr(
        || {
            unsafe {
                *pdweffect = DROPEFFECT_COPY;
            }
            S_OK
        },
        E_FAIL,
    )
}

unsafe extern "system" fn drop_target_drag_leave(this: *mut c_void) -> HRESULT {
    if this.is_null() {
        return E_POINTER;
    }
    com_catch_hr(|| S_OK, E_FAIL)
}

unsafe extern "system" fn drop_target_drop(
    this: *mut c_void,
    pdataobj: *mut c_void,
    _grfkeystate: MODIFIERKEYS_FLAGS,
    _pt: POINTL,
    pdweffect: *mut DROPEFFECT,
) -> HRESULT {
    if pdweffect.is_null() {
        return E_POINTER;
    }
    unsafe {
        *pdweffect = DROPEFFECT_NONE;
    }
    let Some(box_ref) = (unsafe { deref_com_box::<IDropTarget, GridDropTarget>(this) }) else {
        return E_POINTER;
    };
    com_catch_hr(
        || {
            let targets = unsafe { extract_targets_from_raw_data_obj(pdataobj) };
            if !targets.is_empty() {
                (box_ref.inner.on_drop)(targets);
                unsafe {
                    *pdweffect = DROPEFFECT_COPY;
                }
            }
            S_OK
        },
        E_FAIL,
    )
}

impl SingleComImpl<IDropTarget> for GridDropTarget {
    const VTABLE: &'static IDropTarget_Vtbl = &IDropTarget_Vtbl {
        base__: iunknown_vtable::<IDropTarget, Self>(),
        DragEnter: drop_target_drag_enter,
        DragOver: drop_target_drag_over,
        DragLeave: drop_target_drag_leave,
        Drop: drop_target_drop,
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use mhs_storage::ThemeRegistry;

    fn sample_row(id: &str, name: &str, date_added: &str, last_try: &str) -> DownloadRowView {
        DownloadRowView {
            id: id.to_string(),
            file_name: name.to_string(),
            url: format!("https://example.com/{name}"),
            save_directory: "C:\\Downloads".to_string(),
            category_name: "General".to_string(),
            queue_name: String::new(),
            status: DownloadStatus::Paused,
            status_text: "Paused".to_string(),
            total_bytes: 1024,
            downloaded_bytes: 512,
            percent: 50.0,
            speed_bps: 0.0,
            eta_seconds: 0,
            date_added: date_added.to_string(),
            last_try_date: last_try.to_string(),
            checksum_status: String::new(),
            expected_checksum: String::new(),
            computed_checksum: String::new(),
            sha256_hex: String::new(),
            is_active: false,
            is_private: false,
            is_hls: false,
            is_torrent: false,
            is_ytdlp: false,
            is_gallery: false,
            resume_supported: true,
            max_connections: 8,
            use_item_speed_limit: false,
            item_speed_limit_kb: 0,
            server_ip: String::new(),
            server_country_code: String::new(),
            torrent_uploaded_bytes: 0,
            torrent_upload_speed_bps: 0.0,
            torrent_active_peers: 0,
            torrent_listen_port: 0,
            active_workers: 0,
            segments: Vec::new(),
            torrent_pieces: Vec::new(),
            referer: "https://origin.test/ref-token".to_string(),
            description: "release notes archive".to_string(),
            auth_user: String::new(),
            auth_password: String::new(),
            archive_password: String::new(),
            etag: String::new(),
            etag_host: String::new(),
            auto_extract: false,
            bypass_debrid: false,
            show_complete_dialog: true,
            open_when_complete: false,
            exit_app_on_complete: false,
            deferred_rename_target: String::new(),
            speed_limit_kbps: 0,
            torrent_files: Vec::new(),
            torrent_peers: Vec::new(),
            torrent_trackers: Vec::new(),
        }
    }

    #[test]
    fn grid_preserves_selection_by_row_id_and_supports_divider_drag_and_scrollbars() {
        let mut grid = VirtualGrid::new_newest_first();
        let rows = vec![
            sample_row("a", "alpha.bin", "", "2026-01-05"),
            sample_row("b", "beta.bin", "2026-01-06", ""),
            sample_row("c", "gamma.bin", "2026-01-07", ""),
        ];
        grid.sync_rows(&rows);
        // Newest-first puts row "c" (idx 2) at visual row 0
        assert_eq!(grid.visual_to_data_index(0), Some(2));
        grid.click_row(0, GridKeyModifiers::default(), rows.len());
        assert_eq!(grid.selected_count(), 1);

        // Insert a new row "d" at the end — selection on "c" must survive!
        let mut rows2 = rows.clone();
        rows2.push(sample_row("d", "delta.bin", "2026-01-08", ""));
        grid.sync_rows(&rows2);
        assert_eq!(grid.selected_count(), 1);
        assert!(grid.is_data_row_selected(2));

        // Wide viewport renders all 4 rows and Date Added (`last_try_date` fallback for row "a")
        let wide_vp = RectF::new(0.0, 0.0, 1200.0, 260.0);
        let mut dl = DrawList::new();
        let pal =
            ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
        grid.build_draw_list(&rows2, wide_vp, &pal, &mut dl);
        assert!(dl.contains_text("2026-01-05")); // last_try_date fallback

        // Narrow/short viewport shows both H & V scrollbars and supports divider drag
        let vp = RectF::new(0.0, 0.0, 600.0, 120.0);
        dl.clear();
        grid.build_draw_list(&rows2, vp, &pal, &mut dl);
        assert!(grid.horizontal_scrollbar_rects(rows2.len(), vp).is_some());
        assert!(grid.vertical_scrollbar_rects(rows2.len(), vp).is_some());

        let old_w = grid.columns()[0].width;
        assert!(grid.handle_pointer_down(old_w, 10.0, vp, rows2.len()));
        assert!(grid.is_resizing_column());
        assert!(grid.handle_pointer_move(old_w + 18.0, 10.0, vp, rows2.len()));
        assert!(grid.columns()[0].width > old_w);
        assert!(grid.handle_pointer_up());

        assert!(row_matches_search(&rows[0], "ref-token"));
        assert!(row_matches_search(&rows[0], "release notes"));
        assert!(!row_matches_search(&rows[0], "unmatched-xyz"));
    }
}
