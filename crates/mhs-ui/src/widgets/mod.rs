//! Retained 9-primitive `taffy`-driven widget kit & zero-allocation `DrawList` -> Direct2D 1.1 renderer.

pub mod layout;
pub mod ribbon;
pub mod segment_map;
pub mod sidebar;
pub mod sparkline;
pub mod tabs;
pub mod text_input;
pub mod uia;
pub mod virtual_grid;

use std::ffi::c_void;
use std::fmt::{self, Write as _};
use std::sync::atomic::{AtomicI32, Ordering};

use mhs_core::error::{MhsError, MhsResult};
use windows::Win32::Foundation::{E_NOINTERFACE, E_POINTER, E_UNEXPECTED, S_OK};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_BEGIN_HOLLOW,
    D2D1_FIGURE_END_CLOSED, D2D1_FIGURE_END_OPEN,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_ELLIPSE,
    D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, D2D1_ROUNDED_RECT, ID2D1Bitmap, ID2D1Brush,
    ID2D1DeviceContext, ID2D1Factory, ID2D1Geometry,
};
use windows::core::{
    ComObject, ComObjectInner, GUID, HRESULT, IUnknown, IUnknown_Vtbl, IUnknownImpl, Interface,
};

use crate::d2d_device::{BrushCache, RawVec2, UiScaleTransformGuard, to_d2d_vec2};
use crate::font_cache::{FontCache, TextAlignment, TextStyle};
use crate::theme_runtime::{ColorToken, ThemePaletteRuntime};

pub use layout::{
    Hitbox, TaffyLayoutEngine, any_hitboxes_overlap, rects_overlap, snap_rect_to_pixels,
};
pub use ribbon::{QueueDropdownItem, RibbonActionId, RibbonBar, RibbonDropdownAction, RibbonHit};
pub use segment_map::{
    MAX_HTTP_SEGMENTS, PieceState, SegmentMapBar, SegmentRect, SegmentVisualState,
    TORRENT_BITMAP_BUCKETS, classify_http_segment_state,
};
pub use sidebar::{LocalStorageCard, SidebarFilterId, SidebarHit, TransfersSidebar};
pub use sparkline::{SPARKLINE_SAMPLE_CAPACITY, SpeedSparkline, SpeedUnit};
pub use tabs::{TabItem, TabNavKey, TabStrip};
pub use text_input::{
    Button, ButtonVariant, Checkbox, CheckedListBox, ClipboardBackend, Dropdown, MemoryClipboard,
    ModalDialogFrame, Slider, TextInput, TextInputContextAction, TextInputKey, Win32Clipboard,
    draw_group_box, draw_section_banner,
};
pub use uia::{UiaControlType, UiaNodeInfo, UiaNodeProvider, UiaToggleState, UiaTreeSnapshot};
pub use virtual_grid::{
    DragDropOutcome, DroppedTarget, GridColumn, GridColumnId, GridDropTarget, GridHitTarget,
    GridKeyModifiers, GridNavKey, VirtualGrid, build_cf_hdrop_payload, create_hdrop_data_object,
    extract_dropped_targets, extract_dropped_targets_from_paths, extract_dropped_targets_from_text,
    parse_cf_hdrop_bytes, row_matches_search, row_matches_search_with_meta, start_file_drag_out,
};

/// 2D DIP point for retained draw commands.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PointF {
    pub x: f32,
    pub y: f32,
}

impl PointF {
    #[inline]
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }
}

/// 2D DIP rectangle (`x, y, width, height`) computed via `taffy` and pixel-snapped.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl RectF {
    pub const ZERO: Self = Self {
        x: 0.0,
        y: 0.0,
        width: 0.0,
        height: 0.0,
    };

    #[inline]
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width: if width > 0.0 { width } else { 0.0 },
            height: if height > 0.0 { height } else { 0.0 },
        }
    }

    #[inline]
    pub fn from_ltrb(left: f32, top: f32, right: f32, bottom: f32) -> Self {
        Self {
            x: left,
            y: top,
            width: (right - left).max(0.0),
            height: (bottom - top).max(0.0),
        }
    }

    #[inline]
    pub fn right(self) -> f32 {
        self.x + self.width
    }

    #[inline]
    pub fn bottom(self) -> f32 {
        self.y + self.height
    }

    #[inline]
    pub fn center(self) -> PointF {
        PointF::new(self.x + self.width * 0.5, self.y + self.height * 0.5)
    }

    #[inline]
    pub fn contains(self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }

    #[inline]
    pub fn inset(self, dx: f32, dy: f32) -> Self {
        let w = (self.width - dx * 2.0).max(0.0);
        let h = (self.height - dy * 2.0).max(0.0);
        Self {
            x: self.x + dx,
            y: self.y + dy,
            width: w,
            height: h,
        }
    }

    #[inline]
    pub fn to_d2d(self) -> D2D_RECT_F {
        D2D_RECT_F {
            left: self.x,
            top: self.y,
            right: self.right(),
            bottom: self.bottom(),
        }
    }

    #[inline]
    pub fn to_d2d_rounded(self, radius: f32) -> D2D1_ROUNDED_RECT {
        let max_r = (self.width.min(self.height) * 0.5).max(0.0);
        let r = radius.clamp(0.0, max_r);
        D2D1_ROUNDED_RECT {
            rect: self.to_d2d(),
            radiusX: r,
            radiusY: r,
        }
    }
}

/// Semantic color reference pointing exclusively to [`ColorToken`] in [`ThemePaletteRuntime`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThemeColor {
    pub token: ColorToken,
    pub alpha: f32,
}

impl ThemeColor {
    #[inline]
    pub const fn solid(token: ColorToken) -> Self {
        Self { token, alpha: 1.0 }
    }

    #[inline]
    pub const fn with_alpha(token: ColorToken, alpha: f32) -> Self {
        let clamped = if alpha < 0.0 {
            0.0
        } else if alpha > 1.0 {
            1.0
        } else {
            alpha
        };
        Self {
            token,
            alpha: clamped,
        }
    }

    #[inline]
    pub fn resolve(self, palette: &ThemePaletteRuntime) -> D2D1_COLOR_F {
        let mut c = palette.color(self.token);
        c.a *= self.alpha.clamp(0.0, 1.0);
        c
    }
}

impl From<ColorToken> for ThemeColor {
    #[inline]
    fn from(token: ColorToken) -> Self {
        Self::solid(token)
    }
}

/// UTF-8 byte slice index into [`DrawList`]'s reusable string arena.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TextRange {
    pub start: u32,
    pub len: u32,
}

/// Slice index into [`DrawList`]'s reusable point arena.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PointRange {
    pub start: u32,
    pub len: u32,
}

/// Vertical 3-stop linear gradient (`0.0`, `0.52`, `1.0`) specification inside [`DrawCommand`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LinearGradientSpec {
    pub top: [f32; 4],
    pub mid: [f32; 4],
    pub bot: [f32; 4],
    pub bounds: RectF,
}

impl LinearGradientSpec {
    #[inline]
    pub const fn new(top: [f32; 4], mid: [f32; 4], bot: [f32; 4], bounds: RectF) -> Self {
        Self {
            top,
            mid,
            bot,
            bounds,
        }
    }

    #[inline]
    pub const fn from_ribbon(
        grad: crate::theme_runtime::RibbonIconGradient,
        bounds: RectF,
    ) -> Self {
        Self {
            top: grad.top,
            mid: grad.mid,
            bot: grad.bot,
            bounds,
        }
    }
}

/// Allocation-free copyable text style stored inside [`DrawCommand::DrawText`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextDrawStyle {
    pub font_size: f32,
    pub weight: u16,
    pub italic: bool,
    pub alignment: TextAlignment,
    pub rtl: bool,
    pub word_wrapping: bool,
    pub trim_ellipsis: bool,
    pub underline_char: Option<u32>,
}

impl Default for TextDrawStyle {
    fn default() -> Self {
        Self {
            font_size: 13.0,
            weight: 400,
            italic: false,
            alignment: TextAlignment::Leading,
            rtl: false,
            word_wrapping: false,
            trim_ellipsis: true,
            underline_char: None,
        }
    }
}

impl TextDrawStyle {
    pub const fn with_size(mut self, font_size: f32) -> Self {
        self.font_size = font_size;
        self
    }

    pub const fn with_weight(mut self, weight: u16) -> Self {
        self.weight = weight;
        self
    }

    pub const fn with_alignment(mut self, alignment: TextAlignment) -> Self {
        self.alignment = alignment;
        self
    }

    pub const fn with_trim(mut self, trim_ellipsis: bool) -> Self {
        self.trim_ellipsis = trim_ellipsis;
        self
    }

    pub const fn with_word_wrapping(mut self, word_wrapping: bool) -> Self {
        self.word_wrapping = word_wrapping;
        self
    }

    pub const fn with_underline_char(mut self, underline_char: Option<u32>) -> Self {
        self.underline_char = underline_char;
        self
    }
}

/// Pure retained rendering command referencing [`ThemeColor`] tokens and arena slices.
#[derive(Debug, Clone, PartialEq)]
pub enum DrawCommand {
    FillRect {
        rect: RectF,
        color: ThemeColor,
    },
    FillRoundedRect {
        rect: RectF,
        radius: f32,
        color: ThemeColor,
    },
    FillRoundedRectHorizontalGradient {
        rect: RectF,
        radius: f32,
        start: ThemeColor,
        end: ThemeColor,
    },
    StrokeRect {
        rect: RectF,
        stroke_width: f32,
        color: ThemeColor,
    },
    StrokeRoundedRect {
        rect: RectF,
        radius: f32,
        stroke_width: f32,
        color: ThemeColor,
    },
    DrawLine {
        p0: PointF,
        p1: PointF,
        stroke_width: f32,
        color: ThemeColor,
    },
    DrawPolyline {
        points: PointRange,
        stroke_width: f32,
        color: ThemeColor,
    },
    FillPolygon {
        points: PointRange,
        color: ThemeColor,
    },
    StrokePolylineGradient {
        points: PointRange,
        closed: bool,
        stroke_width: f32,
        round_caps: bool,
        gradient: LinearGradientSpec,
    },
    StrokeRoundedRectGradient {
        rect: RectF,
        radius: f32,
        stroke_width: f32,
        gradient: LinearGradientSpec,
    },
    StrokeEllipseGradient {
        center: PointF,
        rx: f32,
        ry: f32,
        stroke_width: f32,
        gradient: LinearGradientSpec,
    },
    FillEllipseGradient {
        center: PointF,
        rx: f32,
        ry: f32,
        gradient: LinearGradientSpec,
    },
    DrawAppLogo {
        rect: RectF,
    },
    DrawAuthorAvatar {
        rect: RectF,
    },
    DrawText {
        rect: RectF,
        text: TextRange,
        style: TextDrawStyle,
        color: ThemeColor,
    },
    PushClip {
        rect: RectF,
    },
    PopClip,
}

/// Reusable per-frame retained command buffer + contiguous text/point arenas.
///
/// Calling [`DrawList::clear`] resets lengths without releasing heap allocations, ensuring
/// steady-state frames (e.g. 100k-row scrolling) perform zero heap churn.
#[derive(Debug, Clone, Default)]
pub struct DrawList {
    commands: Vec<DrawCommand>,
    text_arena: String,
    points_arena: Vec<PointF>,
}

impl DrawList {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(commands_cap: usize, text_bytes_cap: usize, points_cap: usize) -> Self {
        Self {
            commands: Vec::with_capacity(commands_cap),
            text_arena: String::with_capacity(text_bytes_cap),
            points_arena: Vec::with_capacity(points_cap),
        }
    }

    /// Clears recorded commands and arena contents while retaining all heap capacities.
    #[inline]
    pub fn clear(&mut self) {
        self.commands.clear();
        self.text_arena.clear();
        self.points_arena.clear();
    }

    #[inline]
    pub fn commands(&self) -> &[DrawCommand] {
        &self.commands
    }

    #[inline]
    pub fn commands_capacity(&self) -> usize {
        self.commands.capacity()
    }

    #[inline]
    pub fn text_capacity(&self) -> usize {
        self.text_arena.capacity()
    }

    #[inline]
    pub fn points_capacity(&self) -> usize {
        self.points_arena.capacity()
    }

    #[inline]
    pub fn text_slice(&self, range: TextRange) -> &str {
        let start = range.start as usize;
        let end = start.saturating_add(range.len as usize);
        self.text_arena.get(start..end).unwrap_or("")
    }

    #[inline]
    pub fn points_slice(&self, range: PointRange) -> &[PointF] {
        let start = range.start as usize;
        let end = start.saturating_add(range.len as usize);
        self.points_arena.get(start..end).unwrap_or(&[])
    }

    /// Returns `true` if any recorded [`DrawCommand::DrawText`] contains `needle`.
    pub fn contains_text(&self, needle: &str) -> bool {
        self.commands.iter().any(|cmd| match cmd {
            DrawCommand::DrawText { text, .. } => self.text_slice(*text).contains(needle),
            _ => false,
        })
    }

    /// Collects all text strings emitted into this draw list (test/diagnostic helper).
    pub fn collect_texts(&self) -> Vec<&str> {
        self.commands
            .iter()
            .filter_map(|cmd| match cmd {
                DrawCommand::DrawText { text, .. } => Some(self.text_slice(*text)),
                _ => None,
            })
            .collect()
    }

    #[inline]
    pub fn fill_rect(&mut self, rect: RectF, color: impl Into<ThemeColor>) {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        self.commands.push(DrawCommand::FillRect {
            rect,
            color: color.into(),
        });
    }

    #[inline]
    pub fn fill_rounded_rect(&mut self, rect: RectF, radius: f32, color: impl Into<ThemeColor>) {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        self.commands.push(DrawCommand::FillRoundedRect {
            rect,
            radius,
            color: color.into(),
        });
    }

    #[inline]
    pub fn fill_rounded_rect_horizontal_gradient(
        &mut self,
        rect: RectF,
        radius: f32,
        start: impl Into<ThemeColor>,
        end: impl Into<ThemeColor>,
    ) {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        self.commands
            .push(DrawCommand::FillRoundedRectHorizontalGradient {
                rect,
                radius,
                start: start.into(),
                end: end.into(),
            });
    }

    #[inline]
    pub fn stroke_rect(&mut self, rect: RectF, stroke_width: f32, color: impl Into<ThemeColor>) {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        self.commands.push(DrawCommand::StrokeRect {
            rect,
            stroke_width,
            color: color.into(),
        });
    }

    #[inline]
    pub fn stroke_rounded_rect(
        &mut self,
        rect: RectF,
        radius: f32,
        stroke_width: f32,
        color: impl Into<ThemeColor>,
    ) {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        self.commands.push(DrawCommand::StrokeRoundedRect {
            rect,
            radius,
            stroke_width,
            color: color.into(),
        });
    }

    #[inline]
    pub fn draw_line(
        &mut self,
        p0: PointF,
        p1: PointF,
        stroke_width: f32,
        color: impl Into<ThemeColor>,
    ) {
        self.commands.push(DrawCommand::DrawLine {
            p0,
            p1,
            stroke_width,
            color: color.into(),
        });
    }

    pub fn draw_polyline(
        &mut self,
        points: &[PointF],
        stroke_width: f32,
        color: impl Into<ThemeColor>,
    ) {
        if points.len() < 2 {
            return;
        }
        let start = self.points_arena.len() as u32;
        self.points_arena.extend_from_slice(points);
        let len = (self.points_arena.len() as u32).saturating_sub(start);
        self.commands.push(DrawCommand::DrawPolyline {
            points: PointRange { start, len },
            stroke_width,
            color: color.into(),
        });
    }

    pub fn fill_polygon(&mut self, points: &[PointF], color: impl Into<ThemeColor>) {
        if points.len() < 3 {
            return;
        }
        let start = self.points_arena.len() as u32;
        self.points_arena.extend_from_slice(points);
        let len = (self.points_arena.len() as u32).saturating_sub(start);
        self.commands.push(DrawCommand::FillPolygon {
            points: PointRange { start, len },
            color: color.into(),
        });
    }

    pub fn stroke_polyline_gradient(
        &mut self,
        points: &[PointF],
        closed: bool,
        stroke_width: f32,
        round_caps: bool,
        gradient: LinearGradientSpec,
    ) {
        if points.len() < 2 {
            return;
        }
        let start = self.points_arena.len() as u32;
        self.points_arena.extend_from_slice(points);
        let len = (self.points_arena.len() as u32).saturating_sub(start);
        self.commands.push(DrawCommand::StrokePolylineGradient {
            points: PointRange { start, len },
            closed,
            stroke_width,
            round_caps,
            gradient,
        });
    }

    #[inline]
    pub fn stroke_rounded_rect_gradient(
        &mut self,
        rect: RectF,
        radius: f32,
        stroke_width: f32,
        gradient: LinearGradientSpec,
    ) {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        self.commands.push(DrawCommand::StrokeRoundedRectGradient {
            rect,
            radius,
            stroke_width,
            gradient,
        });
    }

    #[inline]
    pub fn stroke_ellipse_gradient(
        &mut self,
        center: PointF,
        rx: f32,
        ry: f32,
        stroke_width: f32,
        gradient: LinearGradientSpec,
    ) {
        if rx <= 0.0 || ry <= 0.0 {
            return;
        }
        self.commands.push(DrawCommand::StrokeEllipseGradient {
            center,
            rx,
            ry,
            stroke_width,
            gradient,
        });
    }

    #[inline]
    pub fn fill_ellipse_gradient(
        &mut self,
        center: PointF,
        rx: f32,
        ry: f32,
        gradient: LinearGradientSpec,
    ) {
        if rx <= 0.0 || ry <= 0.0 {
            return;
        }
        self.commands.push(DrawCommand::FillEllipseGradient {
            center,
            rx,
            ry,
            gradient,
        });
    }

    #[inline]
    pub fn draw_app_logo(&mut self, rect: RectF) {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        self.commands.push(DrawCommand::DrawAppLogo { rect });
    }

    #[inline]
    pub fn draw_author_avatar(&mut self, rect: RectF) {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        self.commands.push(DrawCommand::DrawAuthorAvatar { rect });
    }

    /// Parses WinForms-style `&Mnemonic` markers (`&Tasks` -> `"Tasks"`, `underline_char: Some(0)`,
    /// `&&` -> literal `&`) directly into `text_arena` with zero heap allocation.
    pub fn draw_text_mnemonic(
        &mut self,
        rect: RectF,
        raw_text: &str,
        mut style: TextDrawStyle,
        color: impl Into<ThemeColor>,
    ) {
        if raw_text.is_empty() || rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        let start = self.text_arena.len() as u32;
        let mut utf16_pos = 0u32;
        let mut underline_pos = None;
        let mut chars = raw_text.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '&' {
                if chars.peek() == Some(&'&') {
                    chars.next();
                    self.text_arena.push('&');
                    utf16_pos = utf16_pos.saturating_add(1);
                } else if underline_pos.is_none() && chars.peek().is_some() {
                    underline_pos = Some(utf16_pos);
                }
            } else {
                self.text_arena.push(ch);
                utf16_pos = utf16_pos.saturating_add(ch.len_utf16() as u32);
            }
        }
        let len = (self.text_arena.len() as u32).saturating_sub(start);
        if len == 0 {
            return;
        }
        style.underline_char = underline_pos;
        self.commands.push(DrawCommand::DrawText {
            rect,
            text: TextRange { start, len },
            style,
            color: color.into(),
        });
    }

    #[inline]
    pub fn draw_text(
        &mut self,
        rect: RectF,
        text: &str,
        style: TextDrawStyle,
        color: impl Into<ThemeColor>,
    ) {
        if text.is_empty() || rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        let start = self.text_arena.len() as u32;
        self.text_arena.push_str(text);
        let len = (self.text_arena.len() as u32).saturating_sub(start);
        self.commands.push(DrawCommand::DrawText {
            rect,
            text: TextRange { start, len },
            style,
            color: color.into(),
        });
    }

    /// Formats `args` directly into the retained text arena with zero temporary `String` allocations.
    #[inline]
    pub fn draw_text_fmt(
        &mut self,
        rect: RectF,
        style: TextDrawStyle,
        color: impl Into<ThemeColor>,
        args: fmt::Arguments<'_>,
    ) {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        let start = self.text_arena.len() as u32;
        let _ = self.text_arena.write_fmt(args);
        let len = (self.text_arena.len() as u32).saturating_sub(start);
        if len == 0 {
            return;
        }
        self.commands.push(DrawCommand::DrawText {
            rect,
            text: TextRange { start, len },
            style,
            color: color.into(),
        });
    }

    #[inline]
    pub fn push_clip(&mut self, rect: RectF) {
        self.commands.push(DrawCommand::PushClip { rect });
    }

    #[inline]
    pub fn pop_clip(&mut self) {
        self.commands.push(DrawCommand::PopClip);
    }
}

struct ClipDepthGuard<'a> {
    dc: &'a ID2D1DeviceContext,
    depth: usize,
}

impl Drop for ClipDepthGuard<'_> {
    fn drop(&mut self) {
        while self.depth > 0 {
            unsafe {
                self.dc.PopAxisAlignedClip();
            }
            self.depth -= 1;
        }
    }
}

/// Draws a themed hover tooltip pill anchored near `anchor` and clamped inside `viewport`.
pub fn draw_hover_tooltip(draw_list: &mut DrawList, anchor: RectF, viewport: RectF, text: &str) {
    let trimmed = text.trim();
    if trimmed.is_empty() || viewport.width < 40.0 || viewport.height < 24.0 {
        return;
    }
    let text_w = text_input::approx_segoe_ui_text_width(trimmed, 11.2, false);
    let max_w = (viewport.width - 16.0).max(48.0);
    let tip_w = (text_w + 24.0).clamp(44.0, max_w);
    let tip_h = 24.0;
    let preferred_x = anchor.x + (anchor.width - tip_w) * 0.5;
    let x = preferred_x.clamp(
        viewport.x + 6.0,
        (viewport.right() - tip_w - 6.0).max(viewport.x + 6.0),
    );
    let below_y = anchor.bottom() + 4.0;
    let y = if below_y + tip_h <= viewport.bottom() - 4.0 {
        below_y
    } else {
        (anchor.y - tip_h - 4.0).max(viewport.y + 4.0)
    };
    let rect = RectF::new(x, y, tip_w, tip_h);
    draw_list.fill_rounded_rect(rect, 4.0, ColorToken::DropdownSurface);
    draw_list.stroke_rounded_rect(rect, 4.0, 1.0, ColorToken::DropdownBorder);
    draw_list.draw_text(
        rect.inset(8.0, 0.0),
        trimmed,
        TextDrawStyle::default()
            .with_size(11.2)
            .with_alignment(TextAlignment::Center),
        ColorToken::DropdownText,
    );
}

/// Submits a retained [`DrawList`] directly to Direct2D 1.1 (`ID2D1DeviceContext`) using cached
/// solid brushes and DirectWrite text layouts. All colors resolve from [`ThemePaletteRuntime`].
pub fn render_draw_list(
    draw_list: &DrawList,
    dc: &ID2D1DeviceContext,
    brushes: &mut BrushCache,
    fonts: &mut FontCache,
    palette: &ThemePaletteRuntime,
) -> MhsResult<()> {
    let _scale_guard = UiScaleTransformGuard::push_if_identity(dc, palette.scale_factor());
    let mut clip_guard = ClipDepthGuard { dc, depth: 0 };
    let mut cached_factory: Option<ID2D1Factory> = None;
    let mut vec2_scratch: Vec<RawVec2> = Vec::new();
    let mut dwrite_style = TextStyle::default();

    for cmd in draw_list.commands() {
        match *cmd {
            DrawCommand::FillRect { rect, color } => {
                let d2d_rect = rect.to_d2d();
                let brush: &ID2D1Brush = brushes
                    .get_or_create_on_context(dc, color.resolve(palette))?
                    .into();
                unsafe {
                    dc.FillRectangle(&d2d_rect, brush);
                }
            }
            DrawCommand::FillRoundedRect {
                rect,
                radius,
                color,
            } => {
                let rr = rect.to_d2d_rounded(radius);
                let brush: &ID2D1Brush = brushes
                    .get_or_create_on_context(dc, color.resolve(palette))?
                    .into();
                unsafe {
                    dc.FillRoundedRectangle(&rr, brush);
                }
            }
            DrawCommand::FillRoundedRectHorizontalGradient {
                rect,
                radius,
                start,
                end,
            } => {
                let rr = rect.to_d2d_rounded(radius);
                let sc = start.resolve(palette);
                let ec = end.resolve(palette);
                let epoch = brushes.epoch();
                let grad_brush: &ID2D1Brush = brushes
                    .get_or_create_horizontal_gradient_on_context(
                        dc,
                        epoch,
                        [sc.r, sc.g, sc.b, sc.a],
                        [ec.r, ec.g, ec.b, ec.a],
                        rect.to_d2d(),
                    )?
                    .into();
                unsafe {
                    dc.FillRoundedRectangle(&rr, grad_brush);
                }
            }
            DrawCommand::StrokeRect {
                rect,
                stroke_width,
                color,
            } => {
                let d2d_rect = rect.to_d2d();
                let brush: &ID2D1Brush = brushes
                    .get_or_create_on_context(dc, color.resolve(palette))?
                    .into();
                unsafe {
                    dc.DrawRectangle(&d2d_rect, brush, stroke_width.max(0.5), None);
                }
            }
            DrawCommand::StrokeRoundedRect {
                rect,
                radius,
                stroke_width,
                color,
            } => {
                let rr = rect.to_d2d_rounded(radius);
                let brush: &ID2D1Brush = brushes
                    .get_or_create_on_context(dc, color.resolve(palette))?
                    .into();
                unsafe {
                    dc.DrawRoundedRectangle(&rr, brush, stroke_width.max(0.5), None);
                }
            }
            DrawCommand::DrawLine {
                p0,
                p1,
                stroke_width,
                color,
            } => {
                let brush: &ID2D1Brush = brushes
                    .get_or_create_on_context(dc, color.resolve(palette))?
                    .into();
                unsafe {
                    dc.DrawLine(
                        to_d2d_vec2(p0.x, p0.y),
                        to_d2d_vec2(p1.x, p1.y),
                        brush,
                        stroke_width.max(0.5),
                        None,
                    );
                }
            }
            DrawCommand::DrawPolyline {
                points,
                stroke_width,
                color,
            } => {
                let pts = draw_list.points_slice(points);
                if pts.len() < 2 {
                    continue;
                }
                let factory = get_or_init_factory(dc, &mut cached_factory)?;
                let path = build_path_geometry(factory, pts, false, false, &mut vec2_scratch)?;
                let geom: &ID2D1Geometry = (&path).into();
                let brush: &ID2D1Brush = brushes
                    .get_or_create_on_context(dc, color.resolve(palette))?
                    .into();
                unsafe {
                    dc.DrawGeometry(geom, brush, stroke_width.max(0.5), None);
                }
            }
            DrawCommand::FillPolygon { points, color } => {
                let pts = draw_list.points_slice(points);
                if pts.len() < 3 {
                    continue;
                }
                let factory = get_or_init_factory(dc, &mut cached_factory)?;
                let path = build_path_geometry(factory, pts, true, true, &mut vec2_scratch)?;
                let geom: &ID2D1Geometry = (&path).into();
                let brush: &ID2D1Brush = brushes
                    .get_or_create_on_context(dc, color.resolve(palette))?
                    .into();
                unsafe {
                    dc.FillGeometry(geom, brush, None);
                }
            }
            DrawCommand::StrokePolylineGradient {
                points,
                closed,
                stroke_width,
                round_caps,
                gradient,
            } => {
                let pts = draw_list.points_slice(points);
                if pts.len() < 2 {
                    continue;
                }
                let factory = get_or_init_factory(dc, &mut cached_factory)?;
                let path = build_path_geometry(factory, pts, false, closed, &mut vec2_scratch)?;
                let geom: &ID2D1Geometry = (&path).into();
                let stroke_style = if round_caps {
                    Some(brushes.get_or_create_round_stroke_style(factory)?)
                } else {
                    None
                };
                let grad_brush: &ID2D1Brush = brushes
                    .get_or_create_vertical_gradient_on_context(
                        dc,
                        gradient.top,
                        gradient.mid,
                        gradient.bot,
                        gradient.bounds.to_d2d(),
                    )?
                    .into();
                unsafe {
                    dc.DrawGeometry(
                        geom,
                        grad_brush,
                        stroke_width.max(0.5),
                        stroke_style.as_ref(),
                    );
                }
            }
            DrawCommand::StrokeRoundedRectGradient {
                rect,
                radius,
                stroke_width,
                gradient,
            } => {
                let rr = rect.to_d2d_rounded(radius);
                let factory = get_or_init_factory(dc, &mut cached_factory)?;
                let stroke_style = brushes.get_or_create_round_stroke_style(factory)?;
                let grad_brush: &ID2D1Brush = brushes
                    .get_or_create_vertical_gradient_on_context(
                        dc,
                        gradient.top,
                        gradient.mid,
                        gradient.bot,
                        gradient.bounds.to_d2d(),
                    )?
                    .into();
                unsafe {
                    dc.DrawRoundedRectangle(&rr, grad_brush, stroke_width.max(0.5), &stroke_style);
                }
            }
            DrawCommand::StrokeEllipseGradient {
                center,
                rx,
                ry,
                stroke_width,
                gradient,
            } => {
                let ellipse = D2D1_ELLIPSE {
                    point: to_d2d_vec2(center.x, center.y),
                    radiusX: rx,
                    radiusY: ry,
                };
                let factory = get_or_init_factory(dc, &mut cached_factory)?;
                let stroke_style = brushes.get_or_create_round_stroke_style(factory)?;
                let grad_brush: &ID2D1Brush = brushes
                    .get_or_create_vertical_gradient_on_context(
                        dc,
                        gradient.top,
                        gradient.mid,
                        gradient.bot,
                        gradient.bounds.to_d2d(),
                    )?
                    .into();
                unsafe {
                    dc.DrawEllipse(&ellipse, grad_brush, stroke_width.max(0.5), &stroke_style);
                }
            }
            DrawCommand::FillEllipseGradient {
                center,
                rx,
                ry,
                gradient,
            } => {
                let ellipse = D2D1_ELLIPSE {
                    point: to_d2d_vec2(center.x, center.y),
                    radiusX: rx,
                    radiusY: ry,
                };
                let grad_brush: &ID2D1Brush = brushes
                    .get_or_create_vertical_gradient_on_context(
                        dc,
                        gradient.top,
                        gradient.mid,
                        gradient.bot,
                        gradient.bounds.to_d2d(),
                    )?
                    .into();
                unsafe {
                    dc.FillEllipse(&ellipse, grad_brush);
                }
            }
            DrawCommand::DrawAppLogo { rect } => {
                let bmp1 = brushes.get_or_create_app_logo_on_context(dc)?;
                let base_bmp: &ID2D1Bitmap = bmp1;
                let dst = rect.to_d2d();
                unsafe {
                    dc.DrawBitmap(
                        base_bmp,
                        Some(&dst),
                        1.0,
                        D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
                        None,
                        None,
                    );
                }
            }
            DrawCommand::DrawAuthorAvatar { rect } => {
                if let Some(bmp1) = brushes.get_or_create_author_avatar_on_context(dc)? {
                    let base_bmp: &ID2D1Bitmap = bmp1;
                    let dst = rect.to_d2d();
                    unsafe {
                        dc.DrawBitmap(
                            base_bmp,
                            Some(&dst),
                            1.0,
                            D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
                            None,
                            None,
                        );
                    }
                } else {
                    let cx = rect.x + rect.width * 0.5;
                    let cy = rect.y + rect.height * 0.5;
                    let ellipse = D2D1_ELLIPSE {
                        point: to_d2d_vec2(cx, cy),
                        radiusX: rect.width * 0.5,
                        radiusY: rect.height * 0.5,
                    };
                    let fill_brush: &ID2D1Brush = brushes
                        .get_or_create_on_context(dc, palette.color(ColorToken::AccentPrimary))?
                        .into();
                    unsafe {
                        dc.FillEllipse(&ellipse, fill_brush);
                    }
                }
            }
            DrawCommand::DrawText {
                rect,
                text,
                style,
                color,
            } => {
                let s = draw_list.text_slice(text);
                if s.is_empty() {
                    continue;
                }
                dwrite_style.font_size = style.font_size;
                dwrite_style.weight = style.weight;
                dwrite_style.italic = style.italic;
                dwrite_style.alignment = style.alignment;
                dwrite_style.rtl = style.rtl;
                dwrite_style.word_wrapping = style.word_wrapping;
                dwrite_style.trim_ellipsis = style.trim_ellipsis;
                dwrite_style.underline_char = style.underline_char;

                let y_offset = if dwrite_style.word_wrapping {
                    0.0
                } else {
                    ((rect.height - dwrite_style.font_size * 1.35) * 0.5).max(0.0)
                };
                let layout = fonts.create_text_layout(
                    s,
                    &dwrite_style,
                    rect.width.max(1.0),
                    (rect.height - y_offset).max(1.0),
                )?;
                let brush: &ID2D1Brush = brushes
                    .get_or_create_on_context(dc, color.resolve(palette))?
                    .into();
                unsafe {
                    dc.DrawTextLayout(
                        to_d2d_vec2(rect.x, rect.y + y_offset),
                        &layout,
                        brush,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    );
                }
            }
            DrawCommand::PushClip { rect } => {
                let clip_rect = rect.to_d2d();
                unsafe {
                    dc.PushAxisAlignedClip(&clip_rect, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
                }
                clip_guard.depth += 1;
            }
            DrawCommand::PopClip => {
                if clip_guard.depth > 0 {
                    unsafe {
                        dc.PopAxisAlignedClip();
                    }
                    clip_guard.depth -= 1;
                }
            }
        }
    }

    Ok(())
}

fn get_or_init_factory<'a>(
    dc: &ID2D1DeviceContext,
    slot: &'a mut Option<ID2D1Factory>,
) -> MhsResult<&'a ID2D1Factory> {
    if slot.is_none() {
        let factory = unsafe { dc.GetFactory() }.map_err(|e| {
            MhsError::Internal(format!("ID2D1DeviceContext::GetFactory failed: {e}"))
        })?;
        *slot = Some(factory);
    }
    Ok(slot.as_ref().expect("initialized factory"))
}

#[inline]
unsafe fn add_lines_raw<V: Copy, F: FnOnce(&[V])>(add_fn: F, pts: &[RawVec2]) {
    assert_eq!(std::mem::size_of::<RawVec2>(), std::mem::size_of::<V>());
    assert_eq!(std::mem::align_of::<RawVec2>(), std::mem::align_of::<V>());
    let typed = unsafe { std::slice::from_raw_parts(pts.as_ptr().cast::<V>(), pts.len()) };
    add_fn(typed);
}

fn build_path_geometry(
    factory: &ID2D1Factory,
    pts: &[PointF],
    filled: bool,
    closed: bool,
    scratch: &mut Vec<RawVec2>,
) -> MhsResult<windows::Win32::Graphics::Direct2D::ID2D1PathGeometry> {
    let path = unsafe { factory.CreatePathGeometry() }
        .map_err(|e| MhsError::Internal(format!("CreatePathGeometry failed: {e}")))?;
    let sink = unsafe { path.Open() }
        .map_err(|e| MhsError::Internal(format!("ID2D1PathGeometry::Open failed: {e}")))?;

    scratch.clear();
    for p in &pts[1..] {
        scratch.push(RawVec2 { x: p.x, y: p.y });
    }

    let begin_mode = if filled {
        D2D1_FIGURE_BEGIN_FILLED
    } else {
        D2D1_FIGURE_BEGIN_HOLLOW
    };
    let end_mode = if filled || closed {
        D2D1_FIGURE_END_CLOSED
    } else {
        D2D1_FIGURE_END_OPEN
    };

    unsafe {
        sink.BeginFigure(to_d2d_vec2(pts[0].x, pts[0].y), begin_mode);
        add_lines_raw(|s| sink.AddLines(s), scratch);
        sink.EndFigure(end_mode);
        sink.Close()
            .map_err(|e| MhsError::Internal(format!("ID2D1GeometrySink::Close failed: {e}")))?;
    }

    Ok(path)
}

/// Runs `f` across an `extern "system"` COM FFI boundary, converting any Rust panic into `panic_hr`.
#[inline]
pub(crate) fn com_catch_hr(f: impl FnOnce() -> HRESULT, panic_hr: HRESULT) -> HRESULT {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(hr) => hr,
        Err(_) => panic_hr,
    }
}

/// Runs `f` across an `extern "system"` COM FFI boundary returning `u32`, returning `0` on panic.
#[inline]
pub(crate) fn com_catch_u32(f: impl FnOnce() -> u32) -> u32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(0)
}

/// Null-checks and borrows `this` as `&SingleComBox<I, T>` inside an `extern "system"` COM thunk.
///
/// # Safety
/// When non-null, `this` must point to an active `SingleComBox<I, T>` allocation.
#[inline]
pub(crate) unsafe fn deref_com_box<'a, I: Interface + 'static, T: SingleComImpl<I>>(
    this: *mut c_void,
) -> Option<&'a SingleComBox<I, T>>
where
    I::Vtable: 'static,
{
    if this.is_null() {
        None
    } else {
        Some(unsafe { &*(this.cast::<SingleComBox<I, T>>()) })
    }
}

/// Builds an [`IUnknown_Vtbl`] whose `QueryInterface`, `AddRef`, and `Release` thunks validate
/// non-null `this`/`iid`/`interface` pointers and catch panics before crossing the COM ABI.
pub(crate) const fn iunknown_vtable<I: Interface + 'static, T: SingleComImpl<I>>() -> IUnknown_Vtbl
where
    I::Vtable: 'static,
{
    unsafe extern "system" fn query_interface<I: Interface + 'static, T: SingleComImpl<I>>(
        this: *mut c_void,
        iid: *const GUID,
        interface: *mut *mut c_void,
    ) -> HRESULT
    where
        I::Vtable: 'static,
    {
        if !interface.is_null() {
            unsafe {
                *interface = std::ptr::null_mut();
            }
        }
        if interface.is_null() || iid.is_null() {
            return E_POINTER;
        }
        let Some(box_ref) = (unsafe { deref_com_box::<I, T>(this) }) else {
            return E_POINTER;
        };
        unsafe { box_ref.QueryInterface(iid, interface) }
    }

    unsafe extern "system" fn add_ref<I: Interface + 'static, T: SingleComImpl<I>>(
        this: *mut c_void,
    ) -> u32
    where
        I::Vtable: 'static,
    {
        let Some(box_ref) = (unsafe { deref_com_box::<I, T>(this) }) else {
            return 0;
        };
        box_ref.AddRef()
    }

    unsafe extern "system" fn release<I: Interface + 'static, T: SingleComImpl<I>>(
        this: *mut c_void,
    ) -> u32
    where
        I::Vtable: 'static,
    {
        if this.is_null() {
            return 0;
        }
        unsafe { SingleComBox::<I, T>::Release(this.cast()) }
    }

    IUnknown_Vtbl {
        QueryInterface: query_interface::<I, T>,
        AddRef: add_ref::<I, T>,
        Release: release::<I, T>,
    }
}

/// Shared single-interface COM object wrapper avoiding proc-macro extern crate requirements.
pub(crate) trait SingleComImpl<I: Interface>: Sized + 'static
where
    I::Vtable: 'static,
{
    const VTABLE: &'static I::Vtable;
}

#[repr(C)]
pub(crate) struct SingleComBox<I: Interface + 'static, T: SingleComImpl<I>>
where
    I::Vtable: 'static,
{
    pub(crate) vtable: &'static I::Vtable,
    pub(crate) count: AtomicI32,
    pub(crate) inner: T,
}

impl<I: Interface + 'static, T: SingleComImpl<I>> IUnknownImpl for SingleComBox<I, T>
where
    I::Vtable: 'static,
{
    type Impl = T;

    #[inline]
    fn get_impl(&self) -> &Self::Impl {
        &self.inner
    }

    #[inline]
    fn get_impl_mut(&mut self) -> &mut Self::Impl {
        &mut self.inner
    }

    #[inline]
    fn into_inner(self) -> Self::Impl {
        self.inner
    }

    unsafe fn QueryInterface(&self, iid: *const GUID, interface: *mut *mut c_void) -> HRESULT {
        if !interface.is_null() {
            unsafe {
                *interface = std::ptr::null_mut();
            }
        }
        if interface.is_null() || iid.is_null() {
            return E_POINTER;
        }
        com_catch_hr(
            || {
                let target = unsafe { *iid };
                if target == IUnknown::IID || target == I::IID {
                    unsafe {
                        *interface = (self as *const Self).cast_mut().cast();
                    }
                    self.AddRef();
                    S_OK
                } else {
                    E_NOINTERFACE
                }
            },
            E_UNEXPECTED,
        )
    }

    #[inline]
    fn AddRef(&self) -> u32 {
        com_catch_u32(|| (self.count.fetch_add(1, Ordering::Relaxed) + 1) as u32)
    }

    unsafe fn Release(self_: *mut Self) -> u32 {
        if self_.is_null() {
            return 0;
        }
        com_catch_u32(|| {
            let remaining = unsafe { (*self_).count.fetch_sub(1, Ordering::Release) - 1 };
            if remaining == 0 {
                std::sync::atomic::fence(Ordering::Acquire);
                unsafe {
                    drop(Box::from_raw(self_));
                }
            }
            remaining as u32
        })
    }

    #[inline]
    fn is_reference_count_one(&self) -> bool {
        self.count.load(Ordering::Acquire) == 1
    }

    unsafe fn GetTrustLevel(&self, value: *mut i32) -> HRESULT {
        if value.is_null() {
            return E_POINTER;
        }
        com_catch_hr(
            || {
                unsafe {
                    *value = 0;
                }
                S_OK
            },
            E_UNEXPECTED,
        )
    }

    fn to_object(&self) -> ComObject<Self::Impl>
    where
        Self::Impl: ComObjectInner<Outer = Self>,
    {
        self.AddRef();
        unsafe {
            ComObject::from_raw(std::ptr::NonNull::new_unchecked(
                (self as *const Self).cast_mut(),
            ))
        }
    }
}

#[inline]
pub(crate) fn into_com_interface<I: Interface + 'static, T: SingleComImpl<I>>(inner: T) -> I
where
    I::Vtable: 'static,
{
    let boxed = Box::new(SingleComBox {
        vtable: T::VTABLE,
        count: AtomicI32::new(1),
        inner,
    });
    let raw = Box::into_raw(boxed);
    unsafe { I::from_raw(raw.cast()) }
}
