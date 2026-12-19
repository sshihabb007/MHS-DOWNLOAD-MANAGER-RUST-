//! Core form primitives: `TextInput`, `Button`, `Checkbox`, `Dropdown`, `Slider`, `CheckedListBox`, `ModalDialogFrame`.

use std::borrow::Cow;
use std::cell::Cell;

use mhs_core::error::MhsResult;
use taffy::{AlignItems, Dimension, FlexDirection, JustifyContent, LengthPercentage, Style};
use windows::Win32::Foundation::{HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::CF_UNICODETEXT;

use super::layout::TaffyLayoutEngine;
use super::uia::{UiaControlType, UiaNodeInfo, UiaToggleState};
use super::{DrawList, PointF, RectF, TextDrawStyle, ThemeColor};
use crate::font_cache::TextAlignment;
use crate::theme_runtime::{ColorToken, ThemePaletteRuntime};

/// Abstract clipboard interface enabling deterministic tests alongside live Win32 `CF_UNICODETEXT`.
pub trait ClipboardBackend {
    fn get_text(&mut self) -> Option<String>;
    fn set_text(&mut self, text: &str) -> bool;
}

/// Deterministic in-memory clipboard for headless unit tests.
#[derive(Debug, Default, Clone)]
pub struct MemoryClipboard {
    content: String,
}

impl MemoryClipboard {
    pub fn new(initial: impl Into<String>) -> Self {
        Self {
            content: initial.into(),
        }
    }

    pub fn text(&self) -> &str {
        &self.content
    }
}

impl ClipboardBackend for MemoryClipboard {
    fn get_text(&mut self) -> Option<String> {
        Some(self.content.clone())
    }

    fn set_text(&mut self, text: &str) -> bool {
        self.content.clear();
        self.content.push_str(text);
        true
    }
}

/// Live Win32 `CF_UNICODETEXT` clipboard backend with RAII `CloseClipboard` guard.
#[derive(Debug, Default)]
pub struct Win32Clipboard;

struct ClipboardOpenGuard;
impl Drop for ClipboardOpenGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

impl ClipboardBackend for Win32Clipboard {
    fn get_text(&mut self) -> Option<String> {
        unsafe {
            OpenClipboard(None).ok()?;
            let _guard = ClipboardOpenGuard;
            let handle = GetClipboardData(u32::from(CF_UNICODETEXT.0)).ok()?;
            let hglobal = HGLOBAL(handle.0);
            let ptr = GlobalLock(hglobal) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let max_u16 = GlobalSize(hglobal) / std::mem::size_of::<u16>();
            let slice = std::slice::from_raw_parts(ptr, max_u16);
            let nul_pos = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            let decoded = String::from_utf16_lossy(&slice[..nul_pos]);
            let _ = GlobalUnlock(hglobal);
            Some(decoded)
        }
    }

    fn set_text(&mut self, text: &str) -> bool {
        let mut wide: Vec<u16> = text.encode_utf16().filter(|&u| u != 0).collect();
        wide.push(0);
        let byte_len = wide.len() * std::mem::size_of::<u16>();

        unsafe {
            if OpenClipboard(None).is_err() {
                return false;
            }
            let _guard = ClipboardOpenGuard;
            if EmptyClipboard().is_err() {
                return false;
            }
            let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, byte_len) else {
                return false;
            };
            let dst = GlobalLock(hmem) as *mut u16;
            if dst.is_null() {
                let _ = windows::Win32::Foundation::GlobalFree(Some(hmem));
                return false;
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
            let _ = GlobalUnlock(hmem);

            if SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(hmem.0))).is_err() {
                let _ = windows::Win32::Foundation::GlobalFree(Some(hmem));
                return false;
            }
            true
        }
    }
}

/// Key events supported by [`TextInput`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextInputKey {
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    Enter,
    Backspace,
    Delete,
    Char(char),
    Copy,
    Paste,
    Cut,
    SelectAll,
}

/// Standard desktop right-click context menu action for [`TextInput`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextInputContextAction {
    Cut,
    Copy,
    Paste,
    SelectAll,
}

const TEXT_INPUT_FONT_SIZE: f32 = 12.0;
const MULTILINE_LINE_HEIGHT: f32 = 17.0;
const MULTILINE_SCROLLBAR_W: f32 = 8.0;

/// UTF-8 char-boundary-safe text field with selection, clipboard (`Ctrl+C/V/X/A`), IME,
/// multiline editing/scrolling, pointer caret/drag-selection, and password masking (`•`).
#[derive(Debug, Clone)]
pub struct TextInput {
    id: String,
    text: String,
    placeholder: String,
    password_mode: bool,
    multiline: bool,
    cursor: usize,
    selection_anchor: Option<usize>,
    focused: bool,
    enabled: bool,
    read_only: bool,
    max_len_chars: Option<usize>,
    ime_composition: Option<String>,
    scroll_x: f32,
    scroll_y: f32,
    scroll_y_manual: bool,
    last_wrap_width: Cell<f32>,
    dragging: bool,
}

impl TextInput {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            text: String::new(),
            placeholder: String::new(),
            password_mode: false,
            multiline: false,
            cursor: 0,
            selection_anchor: None,
            focused: false,
            enabled: true,
            read_only: false,
            max_len_chars: None,
            ime_composition: None,
            scroll_x: 0.0,
            scroll_y: 0.0,
            scroll_y_manual: false,
            last_wrap_width: Cell::new(0.0),
            dragging: false,
        }
    }

    pub fn with_password_mode(mut self, password_mode: bool) -> Self {
        self.password_mode = password_mode;
        self
    }

    pub fn with_multiline(mut self, multiline: bool) -> Self {
        self.multiline = multiline;
        self
    }

    pub fn with_placeholder(mut self, placeholder: impl Into<String>) -> Self {
        self.placeholder = placeholder.into();
        self
    }

    pub fn with_max_len_chars(mut self, max_chars: Option<usize>) -> Self {
        self.max_len_chars = max_chars;
        self
    }

    #[inline]
    pub fn id(&self) -> &str {
        &self.id
    }

    #[inline]
    pub fn text(&self) -> &str {
        &self.text
    }

    #[inline]
    pub fn is_multiline(&self) -> bool {
        self.multiline
    }

    #[inline]
    pub fn scroll_x(&self) -> f32 {
        self.scroll_x
    }

    #[inline]
    pub fn scroll_y(&self) -> f32 {
        self.scroll_y
    }

    #[inline]
    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    pub fn set_text(&mut self, text: impl Into<String>) {
        let raw = text.into();
        self.text = if self.multiline {
            sanitize_multiline(&raw)
        } else {
            sanitize_single_line(&raw)
        };
        self.cursor = self.text.len();
        self.selection_anchor = None;
        self.ime_composition = None;
        self.scroll_x = 0.0;
        self.scroll_y = 0.0;
        self.scroll_y_manual = false;
    }

    /// Returns `'•'`-masked display string when `password_mode` is enabled, or `&self.text` otherwise.
    pub fn display_text(&self) -> Cow<'_, str> {
        if self.password_mode {
            let count = self.text.chars().count();
            let mut masked = String::with_capacity(count * '•'.len_utf8());
            for _ in 0..count {
                masked.push('•');
            }
            Cow::Owned(masked)
        } else {
            Cow::Borrowed(&self.text)
        }
    }

    #[inline]
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    #[inline]
    pub fn focused(&self) -> bool {
        self.focused
    }

    #[inline]
    pub fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
        if !focused {
            self.ime_composition = None;
            self.dragging = false;
        }
    }

    #[inline]
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    #[inline]
    pub fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
    }

    #[inline]
    pub fn read_only(&self) -> bool {
        self.read_only
    }

    #[inline]
    pub fn set_ime_composition(&mut self, preedit: Option<String>) {
        self.ime_composition = preedit.filter(|s| !s.is_empty());
    }

    #[inline]
    pub fn ime_composition(&self) -> Option<&str> {
        self.ime_composition.as_deref()
    }

    pub fn selection_range(&self) -> Option<(usize, usize)> {
        let anchor = self.selection_anchor?;
        if anchor == self.cursor {
            None
        } else {
            Some((anchor.min(self.cursor), anchor.max(self.cursor)))
        }
    }

    pub fn selected_text(&self) -> &str {
        match self.selection_range() {
            Some((start, end)) => self.text.get(start..end).unwrap_or(""),
            None => "",
        }
    }

    fn update_selection_before_move(&mut self, extend_selection: bool) {
        if extend_selection {
            if self.selection_anchor.is_none() {
                self.selection_anchor = Some(self.cursor);
            }
        } else {
            self.selection_anchor = None;
        }
    }

    fn multiline_line_spans(&self) -> Vec<(usize, usize)> {
        self.multiline_wrapped_line_spans(self.last_wrap_width.get())
    }

    fn multiline_wrapped_line_spans(&self, max_width: f32) -> Vec<(usize, usize)> {
        let mut lines = Vec::new();
        let wrap_enabled = max_width.is_finite() && max_width > 24.0;
        let wrap_w = (max_width - 4.0).max(20.0);

        let mut para_start = 0usize;
        for (idx, ch) in self.text.char_indices() {
            if ch == '\n' {
                self.push_wrapped_paragraph(para_start, idx, wrap_enabled, wrap_w, &mut lines);
                para_start = idx + 1;
            }
        }
        self.push_wrapped_paragraph(
            para_start,
            self.text.len(),
            wrap_enabled,
            wrap_w,
            &mut lines,
        );
        lines
    }

    fn push_wrapped_paragraph(
        &self,
        para_start: usize,
        para_end: usize,
        wrap_enabled: bool,
        wrap_w: f32,
        out: &mut Vec<(usize, usize)>,
    ) {
        if !wrap_enabled || para_start >= para_end {
            out.push((para_start, para_end));
            return;
        }
        let para = &self.text[para_start..para_end];
        let mut line_start = para_start;
        let mut acc_w = 0.0f32;
        let mut last_space_after: Option<usize> = None;

        for (rel_idx, ch) in para.char_indices() {
            let abs_idx = para_start + rel_idx;
            let cw = measure_input_char_width(ch, self.password_mode);
            if acc_w + cw > wrap_w && abs_idx > line_start {
                if let Some(break_pos) = last_space_after
                    && break_pos > line_start
                    && break_pos <= abs_idx
                {
                    out.push((line_start, break_pos));
                    line_start = break_pos;
                    acc_w = measure_input_slice_width(
                        &self.text[line_start..abs_idx],
                        self.password_mode,
                    ) + cw;
                    last_space_after = None;
                } else {
                    out.push((line_start, abs_idx));
                    line_start = abs_idx;
                    acc_w = cw;
                    last_space_after = None;
                }
            } else {
                acc_w += cw;
            }
            if ch == ' ' || ch == '\t' {
                last_space_after = Some(abs_idx + ch.len_utf8());
            }
        }
        out.push((line_start, para_end));
    }

    fn multiline_layout_for(&self, text_rect: RectF) -> (Vec<(usize, usize)>, f32, bool) {
        let mut content_w = text_rect.width.max(8.0);
        let mut lines = self.multiline_wrapped_line_spans(content_w);
        let has_sb = (lines.len() as f32) * MULTILINE_LINE_HEIGHT > text_rect.height + 1.0
            && text_rect.width > 24.0;
        if has_sb {
            content_w = (text_rect.width - MULTILINE_SCROLLBAR_W - 2.0).max(8.0);
            lines = self.multiline_wrapped_line_spans(content_w);
        }
        self.last_wrap_width.set(content_w);
        (lines, content_w, has_sb)
    }

    fn cursor_line_and_x(&self, lines: &[(usize, usize)]) -> (usize, f32) {
        let cur = clamp_char_boundary(&self.text, self.cursor);
        for (li, &(ls, le)) in lines.iter().enumerate() {
            if cur >= ls && cur <= le {
                if cur == le
                    && let Some(&(next_ls, _)) = lines.get(li + 1)
                    && next_ls == cur
                {
                    return (li + 1, 0.0);
                }
                let prefix = &self.text[ls..cur];
                return (li, measure_input_slice_width(prefix, self.password_mode));
            }
        }
        let last = lines.len().saturating_sub(1);
        let (ls, le) = lines.get(last).copied().unwrap_or((0, 0));
        (
            last,
            measure_input_slice_width(&self.text[ls..le], self.password_mode),
        )
    }

    pub fn move_left(&mut self, extend_selection: bool) {
        self.scroll_y_manual = false;
        if !extend_selection && let Some((start, _)) = self.selection_range() {
            self.cursor = start;
            self.selection_anchor = None;
            return;
        }
        self.update_selection_before_move(extend_selection);
        self.cursor = prev_char_boundary(&self.text, self.cursor);
        if self.selection_anchor == Some(self.cursor) && extend_selection {
            self.selection_anchor = None;
        }
    }

    pub fn move_right(&mut self, extend_selection: bool) {
        self.scroll_y_manual = false;
        if !extend_selection && let Some((_, end)) = self.selection_range() {
            self.cursor = end;
            self.selection_anchor = None;
            return;
        }
        self.update_selection_before_move(extend_selection);
        self.cursor = next_char_boundary(&self.text, self.cursor);
        if self.selection_anchor == Some(self.cursor) && extend_selection {
            self.selection_anchor = None;
        }
    }

    pub fn move_up(&mut self, extend_selection: bool) {
        if !self.multiline {
            return;
        }
        self.scroll_y_manual = false;
        self.update_selection_before_move(extend_selection);
        let lines = self.multiline_line_spans();
        let (li, target_x) = self.cursor_line_and_x(&lines);
        if li == 0 {
            self.cursor = 0;
        } else {
            let (ps, pe) = lines[li - 1];
            let rel = byte_offset_at_x(&self.text[ps..pe], self.password_mode, target_x);
            self.cursor = ps + rel;
        }
        if self.selection_anchor == Some(self.cursor) && extend_selection {
            self.selection_anchor = None;
        }
    }

    pub fn move_down(&mut self, extend_selection: bool) {
        if !self.multiline {
            return;
        }
        self.scroll_y_manual = false;
        self.update_selection_before_move(extend_selection);
        let lines = self.multiline_line_spans();
        let (li, target_x) = self.cursor_line_and_x(&lines);
        if li + 1 >= lines.len() {
            self.cursor = self.text.len();
        } else {
            let (ns, ne) = lines[li + 1];
            let rel = byte_offset_at_x(&self.text[ns..ne], self.password_mode, target_x);
            self.cursor = ns + rel;
        }
        if self.selection_anchor == Some(self.cursor) && extend_selection {
            self.selection_anchor = None;
        }
    }

    pub fn move_home(&mut self, extend_selection: bool) {
        self.scroll_y_manual = false;
        self.update_selection_before_move(extend_selection);
        if self.multiline {
            let cur = clamp_char_boundary(&self.text, self.cursor);
            let line_start = self.text[..cur].rfind('\n').map_or(0, |i| i + 1);
            self.cursor = line_start;
        } else {
            self.cursor = 0;
        }
    }

    pub fn move_end(&mut self, extend_selection: bool) {
        self.scroll_y_manual = false;
        self.update_selection_before_move(extend_selection);
        if self.multiline {
            let cur = clamp_char_boundary(&self.text, self.cursor);
            let line_end = self.text[cur..]
                .find('\n')
                .map_or(self.text.len(), |rel| cur + rel);
            self.cursor = line_end;
        } else {
            self.cursor = self.text.len();
        }
    }

    pub fn select_all(&mut self) {
        self.scroll_y_manual = false;
        if self.text.is_empty() {
            self.cursor = 0;
            self.selection_anchor = None;
        } else {
            self.selection_anchor = Some(0);
            self.cursor = self.text.len();
        }
    }

    fn delete_active_selection(&mut self) -> bool {
        if let Some((start, end)) = self.selection_range() {
            self.text.replace_range(start..end, "");
            self.cursor = start;
            self.selection_anchor = None;
            true
        } else {
            self.selection_anchor = None;
            false
        }
    }

    pub fn insert_str(&mut self, raw: &str) {
        if !self.enabled || self.read_only {
            return;
        }
        self.scroll_y_manual = false;
        self.delete_active_selection();
        let clean = if self.multiline {
            sanitize_multiline(raw)
        } else {
            sanitize_single_line(raw)
        };
        if clean.is_empty() {
            return;
        }
        let allowed_str = if let Some(limit) = self.max_len_chars {
            let cur_chars = self.text.chars().count();
            let avail = limit.saturating_sub(cur_chars);
            if avail == 0 {
                return;
            }
            let take_bytes = clean
                .char_indices()
                .nth(avail)
                .map(|(idx, _)| idx)
                .unwrap_or(clean.len());
            &clean[..take_bytes]
        } else {
            clean.as_str()
        };

        let at = clamp_char_boundary(&self.text, self.cursor);
        self.text.insert_str(at, allowed_str);
        self.cursor = at + allowed_str.len();
        self.ime_composition = None;
    }

    pub fn backspace(&mut self) {
        if !self.enabled || self.read_only {
            return;
        }
        self.scroll_y_manual = false;
        if self.delete_active_selection() {
            return;
        }
        if self.cursor == 0 {
            return;
        }
        let prev = prev_char_boundary(&self.text, self.cursor);
        self.text.replace_range(prev..self.cursor, "");
        self.cursor = prev;
    }

    pub fn delete(&mut self) {
        if !self.enabled || self.read_only {
            return;
        }
        self.scroll_y_manual = false;
        if self.delete_active_selection() {
            return;
        }
        if self.cursor >= self.text.len() {
            return;
        }
        let next = next_char_boundary(&self.text, self.cursor);
        self.text.replace_range(self.cursor..next, "");
    }

    /// Returns selected text for `Ctrl+C` (`None` when empty or `password_mode == true`).
    pub fn copy_selection(&self) -> Option<String> {
        if self.password_mode {
            return None;
        }
        let sel = self.selected_text();
        if sel.is_empty() {
            None
        } else {
            Some(sel.to_string())
        }
    }

    /// Cuts selected text for `Ctrl+X` (`None` when empty, read-only, or `password_mode == true`).
    pub fn cut_selection(&mut self) -> Option<String> {
        if self.password_mode || self.read_only || !self.enabled {
            return None;
        }
        let sel = self.selected_text();
        if sel.is_empty() {
            return None;
        }
        let copied = sel.to_string();
        self.delete_active_selection();
        Some(copied)
    }

    pub fn paste_str(&mut self, raw: &str) {
        self.insert_str(raw);
    }

    fn text_rect_for(&self, bounds: RectF) -> RectF {
        if self.multiline {
            bounds.inset(6.0, 5.0)
        } else {
            bounds.inset(8.0, 2.0)
        }
    }

    fn compute_effective_scroll_x(&self, text_rect: RectF) -> f32 {
        if self.multiline || text_rect.width <= 4.0 {
            return 0.0;
        }
        let total_w = measure_input_slice_width(&self.text, self.password_mode);
        let max_sx = (total_w - text_rect.width + 6.0).max(0.0);
        let mut sx = self.scroll_x.clamp(0.0, max_sx);
        if self.focused {
            let cur = clamp_char_boundary(&self.text, self.cursor);
            let caret_x = measure_input_slice_width(&self.text[..cur], self.password_mode);
            let pad = 8.0f32.min(text_rect.width * 0.25);
            if caret_x - sx > text_rect.width - pad {
                sx = (caret_x - (text_rect.width - pad)).clamp(0.0, max_sx);
            } else if caret_x < sx + pad {
                sx = (caret_x - pad).max(0.0);
            }
        }
        sx
    }

    fn compute_effective_scroll_y(&self, text_rect: RectF, lines: &[(usize, usize)]) -> f32 {
        if !self.multiline || text_rect.height <= 4.0 {
            return 0.0;
        }
        let total_h = (lines.len() as f32) * MULTILINE_LINE_HEIGHT;
        let max_sy = (total_h - text_rect.height).max(0.0);
        let mut sy = self.scroll_y.clamp(0.0, max_sy);
        if self.focused && !self.scroll_y_manual {
            let (li, _) = self.cursor_line_and_x(lines);
            let line_top = (li as f32) * MULTILINE_LINE_HEIGHT;
            let line_bottom = line_top + MULTILINE_LINE_HEIGHT;
            if line_top < sy {
                sy = line_top;
            } else if line_bottom > sy + text_rect.height {
                sy = (line_bottom - text_rect.height).clamp(0.0, max_sy);
            }
        }
        sy
    }

    /// Maps a DIP point `(x, y)` inside `bounds` to the nearest UTF-8 char boundary byte index.
    pub fn char_index_at_point(&self, bounds: RectF, x: f32, y: f32) -> usize {
        let text_rect = self.text_rect_for(bounds);
        if self.multiline {
            let (lines, _, _) = self.multiline_layout_for(text_rect);
            let sy = self.compute_effective_scroll_y(text_rect, &lines);
            let rel_y = (y - text_rect.y + sy).max(0.0);
            let li = ((rel_y / MULTILINE_LINE_HEIGHT).floor() as usize)
                .min(lines.len().saturating_sub(1));
            let (ls, le) = lines[li];
            let local_x = (x - text_rect.x).max(0.0);
            ls + byte_offset_at_x(&self.text[ls..le], self.password_mode, local_x)
        } else {
            let sx = self.compute_effective_scroll_x(text_rect);
            let local_x = (x - text_rect.x + sx).max(0.0);
            byte_offset_at_x(&self.text, self.password_mode, local_x)
        }
    }

    /// Positions the caret on left mouse button down, optionally extending selection with `shift`,
    /// and begins pointer drag-selection.
    pub fn handle_pointer_down(&mut self, bounds: RectF, x: f32, y: f32, shift: bool) -> bool {
        if !self.enabled || !bounds.contains(x, y) {
            return false;
        }
        self.focused = true;
        self.dragging = true;
        self.scroll_y_manual = false;
        let idx = self.char_index_at_point(bounds, x, y);
        if shift {
            if self.selection_anchor.is_none() {
                self.selection_anchor = Some(self.cursor);
            }
        } else {
            self.selection_anchor = None;
        }
        self.cursor = idx;
        let text_rect = self.text_rect_for(bounds);
        if self.multiline {
            let (lines, _, _) = self.multiline_layout_for(text_rect);
            self.scroll_y = self.compute_effective_scroll_y(text_rect, &lines);
        } else {
            self.scroll_x = self.compute_effective_scroll_x(text_rect);
        }
        true
    }

    /// Extends drag-selection while left mouse button is held after [`TextInput::handle_pointer_down`].
    pub fn handle_pointer_move(&mut self, bounds: RectF, x: f32, y: f32) -> bool {
        if !self.dragging || !self.enabled {
            return false;
        }
        let idx = self.char_index_at_point(bounds, x, y);
        if self.selection_anchor.is_none() {
            self.selection_anchor = Some(self.cursor);
        }
        if self.cursor != idx {
            self.cursor = idx;
            let text_rect = self.text_rect_for(bounds);
            if self.multiline {
                let (lines, _, _) = self.multiline_layout_for(text_rect);
                self.scroll_y = self.compute_effective_scroll_y(text_rect, &lines);
            } else {
                self.scroll_x = self.compute_effective_scroll_x(text_rect);
            }
            return true;
        }
        false
    }

    /// Ends an active pointer drag-selection gesture.
    pub fn handle_pointer_up(&mut self) -> bool {
        if self.dragging {
            self.dragging = false;
            if self.selection_anchor == Some(self.cursor) {
                self.selection_anchor = None;
            }
            true
        } else {
            false
        }
    }

    /// Selects the word (or contiguous token) under `(x, y)` on double-click.
    pub fn handle_double_click(&mut self, bounds: RectF, x: f32, y: f32) -> bool {
        if !self.enabled || !bounds.contains(x, y) {
            return false;
        }
        self.focused = true;
        self.dragging = false;
        self.scroll_y_manual = false;
        if self.text.is_empty() {
            return true;
        }
        let mut idx = self.char_index_at_point(bounds, x, y);
        if idx >= self.text.len() {
            idx = prev_char_boundary(&self.text, self.text.len());
        }
        let ch = self.text[idx..].chars().next().unwrap_or(' ');
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        let pred = if is_word(ch) {
            |c: char| c.is_alphanumeric() || c == '_'
        } else if ch.is_whitespace() {
            |c: char| c.is_whitespace() && c != '\n'
        } else {
            |c: char| !c.is_alphanumeric() && c != '_' && !c.is_whitespace()
        };

        let mut start = idx;
        while start > 0 {
            let prev = prev_char_boundary(&self.text, start);
            let pc = self.text[prev..start].chars().next().unwrap_or('\n');
            if pred(pc) {
                start = prev;
            } else {
                break;
            }
        }
        let mut end = next_char_boundary(&self.text, idx);
        while end < self.text.len() {
            let nc = self.text[end..].chars().next().unwrap_or('\n');
            if pred(nc) {
                end = next_char_boundary(&self.text, end);
            } else {
                break;
            }
        }
        self.selection_anchor = Some(start);
        self.cursor = end;
        true
    }

    /// Scrolls a multiline [`TextInput`] vertically by `delta_lines` (positive = scroll down).
    pub fn handle_wheel(&mut self, bounds: RectF, delta_lines: f32) -> bool {
        if !self.multiline || !self.enabled || !delta_lines.is_finite() {
            return false;
        }
        let text_rect = self.text_rect_for(bounds);
        let (lines, _, _) = self.multiline_layout_for(text_rect);
        let total_h = (lines.len() as f32) * MULTILINE_LINE_HEIGHT;
        let max_sy = (total_h - text_rect.height).max(0.0);
        if max_sy <= 0.0 {
            self.scroll_y = 0.0;
            return false;
        }
        let next = (self.scroll_y + delta_lines * MULTILINE_LINE_HEIGHT).clamp(0.0, max_sy);
        if (next - self.scroll_y).abs() > 0.01 {
            self.scroll_y = next;
            self.scroll_y_manual = true;
            true
        } else {
            false
        }
    }

    /// Returns standard right-click context menu entries `(action, label, enabled)` for this input.
    pub fn context_menu_actions(&self) -> Vec<(TextInputContextAction, &'static str, bool)> {
        let has_sel = self.selection_range().is_some();
        let can_edit = self.enabled && !self.read_only;
        vec![
            (
                TextInputContextAction::Cut,
                "Cut",
                can_edit && has_sel && !self.password_mode,
            ),
            (
                TextInputContextAction::Copy,
                "Copy",
                has_sel && !self.password_mode,
            ),
            (TextInputContextAction::Paste, "Paste", can_edit),
            (
                TextInputContextAction::SelectAll,
                "Select All",
                !self.text.is_empty(),
            ),
        ]
    }

    /// Executes a right-click context menu action against `clipboard`.
    pub fn execute_context_action(
        &mut self,
        action: TextInputContextAction,
        clipboard: &mut dyn ClipboardBackend,
    ) -> bool {
        let key = match action {
            TextInputContextAction::Cut => TextInputKey::Cut,
            TextInputContextAction::Copy => TextInputKey::Copy,
            TextInputContextAction::Paste => TextInputKey::Paste,
            TextInputContextAction::SelectAll => TextInputKey::SelectAll,
        };
        self.handle_key(key, false, clipboard)
    }

    pub fn handle_key(
        &mut self,
        key: TextInputKey,
        shift: bool,
        clipboard: &mut dyn ClipboardBackend,
    ) -> bool {
        if !self.enabled {
            return false;
        }
        match key {
            TextInputKey::Left => self.move_left(shift),
            TextInputKey::Right => self.move_right(shift),
            TextInputKey::Up => {
                if !self.multiline {
                    return false;
                }
                self.move_up(shift);
            }
            TextInputKey::Down => {
                if !self.multiline {
                    return false;
                }
                self.move_down(shift);
            }
            TextInputKey::Home => self.move_home(shift),
            TextInputKey::End => self.move_end(shift),
            TextInputKey::Enter => {
                if !self.multiline || self.read_only {
                    return false;
                }
                self.insert_str("\n");
            }
            TextInputKey::Backspace => self.backspace(),
            TextInputKey::Delete => self.delete(),
            TextInputKey::Char(ch) => {
                let mut buf = [0u8; 4];
                self.insert_str(ch.encode_utf8(&mut buf));
            }
            TextInputKey::SelectAll => self.select_all(),
            TextInputKey::Copy => {
                if let Some(sel) = self.copy_selection() {
                    return clipboard.set_text(&sel);
                }
                return false;
            }
            TextInputKey::Cut => {
                if let Some(sel) = self.cut_selection() {
                    return clipboard.set_text(&sel);
                }
                return false;
            }
            TextInputKey::Paste => {
                if let Some(pasted) = clipboard.get_text() {
                    self.paste_str(&pasted);
                } else {
                    return false;
                }
            }
        }
        true
    }

    pub fn build_draw_list(
        &self,
        bounds: RectF,
        _palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) {
        if bounds.width < 12.0 || bounds.height < 12.0 {
            return;
        }
        draw_list.fill_rounded_rect(bounds, 2.5, ColorToken::BackgroundCard);
        let border_col = if self.focused {
            ColorToken::AccentPrimary
        } else {
            ColorToken::ButtonBorder
        };
        draw_list.stroke_rounded_rect(
            bounds,
            2.5,
            if self.focused { 1.5 } else { 1.0 },
            border_col,
        );

        let text_rect = self.text_rect_for(bounds);
        draw_list.push_clip(text_rect);

        let fg = if !self.enabled {
            ColorToken::CaptionMutedText
        } else if self.read_only {
            ColorToken::TextSecondary
        } else {
            ColorToken::TextPrimary
        };

        if self.multiline {
            let (lines, content_w, has_sb) = self.multiline_layout_for(text_rect);
            let total_h = (lines.len() as f32) * MULTILINE_LINE_HEIGHT;
            let sy = self.compute_effective_scroll_y(text_rect, &lines);
            let line_style = TextDrawStyle::default()
                .with_size(TEXT_INPUT_FONT_SIZE)
                .with_alignment(TextAlignment::Leading)
                .with_trim(false);

            if self.text.is_empty() && self.ime_composition.is_none() {
                if !self.placeholder.is_empty() {
                    draw_list.draw_text(
                        RectF::new(text_rect.x, text_rect.y, content_w, MULTILINE_LINE_HEIGHT),
                        &self.placeholder,
                        line_style,
                        ColorToken::TextSecondary,
                    );
                }
            } else {
                let sel = self.selection_range();
                for (li, &(ls, le)) in lines.iter().enumerate() {
                    let ly = text_rect.y + (li as f32) * MULTILINE_LINE_HEIGHT - sy;
                    if ly + MULTILINE_LINE_HEIGHT < text_rect.y || ly > text_rect.bottom() {
                        continue;
                    }
                    let slice = &self.text[ls..le];
                    if let Some((ss, se)) = sel {
                        let ov_s = ss.max(ls);
                        let ov_e = se.min(le);
                        if ov_s < ov_e || (ss <= le && se > le) {
                            let sx = text_rect.x
                                + measure_input_slice_width(
                                    &self.text[ls..ov_s.min(le)],
                                    self.password_mode,
                                );
                            let mut sw = measure_input_slice_width(
                                &self.text[ov_s.min(le)..ov_e.min(le)],
                                self.password_mode,
                            );
                            if se > le {
                                sw += 4.5;
                            }
                            if sw > 0.5 {
                                draw_list.fill_rect(
                                    RectF::new(
                                        sx,
                                        ly + 1.0,
                                        sw.min((text_rect.x + content_w - sx).max(0.0)),
                                        MULTILINE_LINE_HEIGHT - 2.0,
                                    ),
                                    ThemeColor::with_alpha(ColorToken::AccentPrimary, 0.30),
                                );
                            }
                        }
                    }
                    if !slice.is_empty() {
                        let line_w = measure_input_slice_width(slice, self.password_mode)
                            .max(content_w)
                            + 16.0;
                        if self.password_mode {
                            let masked: String =
                                std::iter::repeat_n('•', slice.chars().count()).collect();
                            draw_list.draw_text(
                                RectF::new(text_rect.x, ly, line_w, MULTILINE_LINE_HEIGHT),
                                &masked,
                                line_style,
                                fg,
                            );
                        } else {
                            draw_list.draw_text(
                                RectF::new(text_rect.x, ly, line_w, MULTILINE_LINE_HEIGHT),
                                slice,
                                line_style,
                                fg,
                            );
                        }
                    }
                }
            }

            if self.focused && self.enabled && !self.read_only {
                let (li, caret_rel_x) = self.cursor_line_and_x(&lines);
                let cy = text_rect.y + (li as f32) * MULTILINE_LINE_HEIGHT - sy;
                let cx = (text_rect.x + caret_rel_x).min(text_rect.x + content_w - 1.0);
                if cy + MULTILINE_LINE_HEIGHT >= text_rect.y && cy <= text_rect.bottom() {
                    if let Some(ref preedit) = self.ime_composition {
                        let pw = measure_input_slice_width(preedit, false);
                        let ime_rect = RectF::new(
                            cx,
                            cy,
                            (text_rect.x + content_w - cx).max(4.0),
                            MULTILINE_LINE_HEIGHT,
                        );
                        draw_list.draw_text(ime_rect, preedit, line_style, ColorToken::AccentCyan);
                        draw_list.draw_line(
                            PointF::new(cx, cy + MULTILINE_LINE_HEIGHT - 2.0),
                            PointF::new(
                                (cx + pw).min(text_rect.x + content_w),
                                cy + MULTILINE_LINE_HEIGHT - 2.0,
                            ),
                            1.2,
                            ColorToken::AccentCyan,
                        );
                    }
                    draw_list.draw_line(
                        PointF::new(cx, cy + 2.0),
                        PointF::new(cx, cy + MULTILINE_LINE_HEIGHT - 2.0),
                        1.5,
                        ColorToken::TextPrimary,
                    );
                }
            }

            if has_sb {
                let max_sy = (total_h - text_rect.height).max(1.0);
                let frac = (sy / max_sy).clamp(0.0, 1.0);
                let thumb_h =
                    ((text_rect.height / total_h) * text_rect.height).clamp(14.0, text_rect.height);
                let travel = (text_rect.height - thumb_h).max(0.0);
                let thumb_rect = RectF::new(
                    text_rect.right() - MULTILINE_SCROLLBAR_W + 2.0,
                    text_rect.y + frac * travel,
                    (MULTILINE_SCROLLBAR_W - 3.0).max(3.0),
                    thumb_h,
                );
                draw_list.fill_rounded_rect(thumb_rect, 2.5, ColorToken::SectionDivider);
            }
            draw_list.pop_clip();
            return;
        }

        // Single-line rendering with proportional metrics & horizontal auto-scroll
        let sx = self.compute_effective_scroll_x(text_rect);
        let text_style = TextDrawStyle::default()
            .with_size(TEXT_INPUT_FONT_SIZE)
            .with_alignment(TextAlignment::Leading)
            .with_trim(!self.focused && sx <= 0.5);

        if let Some((sel_start, sel_end)) = self.selection_range() {
            let x0 = text_rect.x
                + measure_input_slice_width(&self.text[..sel_start], self.password_mode)
                - sx;
            let x1 = text_rect.x
                + measure_input_slice_width(&self.text[..sel_end], self.password_mode)
                - sx;
            let clamped_x0 = x0.max(text_rect.x);
            let clamped_x1 = x1.min(text_rect.right());
            if clamped_x1 > clamped_x0 {
                draw_list.fill_rect(
                    RectF::new(
                        clamped_x0,
                        text_rect.y + 3.0,
                        clamped_x1 - clamped_x0,
                        (text_rect.height - 6.0).max(4.0),
                    ),
                    ThemeColor::with_alpha(ColorToken::AccentPrimary, 0.30),
                );
            }
        }

        if self.text.is_empty() && self.ime_composition.is_none() {
            if !self.placeholder.is_empty() {
                draw_list.draw_text(
                    text_rect,
                    &self.placeholder,
                    text_style,
                    ColorToken::TextSecondary,
                );
            }
        } else {
            let disp = self.display_text();
            let draw_w = if self.focused || sx > 0.5 {
                (measure_input_slice_width(&self.text, self.password_mode) + 32.0)
                    .max(text_rect.width)
            } else {
                text_rect.width
            };
            let draw_rect = RectF::new(text_rect.x - sx, text_rect.y, draw_w, text_rect.height);
            draw_list.draw_text(draw_rect, &disp, text_style, fg);

            if let Some(ref preedit) = self.ime_composition {
                let cur = clamp_char_boundary(&self.text, self.cursor);
                let offset_x =
                    measure_input_slice_width(&self.text[..cur], self.password_mode) - sx;
                let ime_x = (text_rect.x + offset_x).max(text_rect.x);
                let ime_rect =
                    RectF::from_ltrb(ime_x, text_rect.y, text_rect.right(), text_rect.bottom());
                if ime_rect.width > 4.0 {
                    draw_list.draw_text(
                        ime_rect,
                        preedit,
                        TextDrawStyle::default()
                            .with_size(TEXT_INPUT_FONT_SIZE)
                            .with_alignment(TextAlignment::Leading)
                            .with_trim(false),
                        ColorToken::AccentCyan,
                    );
                    let uw = measure_input_slice_width(preedit, false).min(ime_rect.width);
                    draw_list.draw_line(
                        PointF::new(ime_rect.x, ime_rect.bottom() - 3.0),
                        PointF::new(ime_rect.x + uw, ime_rect.bottom() - 3.0),
                        1.2,
                        ColorToken::AccentCyan,
                    );
                }
            }
        }

        if self.focused && self.enabled && !self.read_only {
            let cur = clamp_char_boundary(&self.text, self.cursor);
            let caret_px = measure_input_slice_width(&self.text[..cur], self.password_mode);
            let cx = (text_rect.x + caret_px - sx)
                .clamp(text_rect.x, (text_rect.right() - 1.0).max(text_rect.x));
            draw_list.draw_line(
                PointF::new(cx, text_rect.y + 4.0),
                PointF::new(cx, text_rect.bottom() - 4.0),
                1.5,
                ColorToken::TextPrimary,
            );
        }
        draw_list.pop_clip();
    }

    pub fn uia_node(&self, bounds: RectF) -> UiaNodeInfo {
        UiaNodeInfo {
            automation_id: self.id.clone(),
            name: if self.placeholder.is_empty() {
                self.id.clone()
            } else {
                self.placeholder.clone()
            },
            control_type: UiaControlType::Edit,
            bounds,
            is_enabled: self.enabled,
            is_keyboard_focusable: true,
            has_keyboard_focus: self.focused,
            value: if self.password_mode {
                None
            } else {
                Some(self.text.clone())
            },
            toggle_state: None,
            is_selected: None,
            children: Vec::new(),
        }
    }
}

/// Visual button variant resolved against [`ThemePaletteRuntime`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ButtonVariant {
    Primary,
    Secondary,
    Success,
    Danger,
    Ghost,
}

#[derive(Debug, Clone)]
pub struct Button {
    pub id: String,
    pub label: String,
    pub variant: ButtonVariant,
    pub width: Option<f32>,
    pub enabled: bool,
    pub hovered: bool,
    pub pressed: bool,
    pub focused: bool,
}

impl Button {
    pub fn new(id: impl Into<String>, label: impl Into<String>, variant: ButtonVariant) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            variant,
            width: None,
            enabled: true,
            hovered: false,
            pressed: false,
            focused: false,
        }
    }

    pub fn with_width(mut self, width: f32) -> Self {
        self.width = Some(width.max(40.0));
        self
    }

    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub fn with_hovered(mut self, hovered: bool) -> Self {
        self.hovered = hovered;
        self
    }

    pub fn with_pressed(mut self, pressed: bool) -> Self {
        self.pressed = pressed;
        self
    }

    pub fn with_focused(mut self, focused: bool) -> Self {
        self.focused = focused;
        self
    }

    pub fn with_state(mut self, hovered: bool, pressed: bool, focused: bool) -> Self {
        self.hovered = hovered;
        self.pressed = pressed;
        self.focused = focused;
        self
    }

    pub fn build_draw_list(
        &self,
        bounds: RectF,
        _palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) {
        if bounds.width < 8.0 || bounds.height < 8.0 {
            return;
        }
        let (fill, fg, border) = match self.variant {
            ButtonVariant::Success => (
                if !self.enabled {
                    ThemeColor::with_alpha(ColorToken::SuccessButtonFill, 0.45)
                } else if self.pressed {
                    ThemeColor::solid(ColorToken::SuccessButtonPressed)
                } else if self.hovered {
                    ThemeColor::solid(ColorToken::SuccessButtonHover)
                } else {
                    ThemeColor::solid(ColorToken::SuccessButtonFill)
                },
                ColorToken::CloseTextHot,
                if self.focused {
                    ColorToken::TextPrimary
                } else {
                    ColorToken::ButtonBorder
                },
            ),
            ButtonVariant::Primary => (
                if !self.enabled {
                    ThemeColor::with_alpha(ColorToken::AccentPrimary, 0.45)
                } else if self.pressed {
                    ThemeColor::solid(ColorToken::HeaderPrimaryPillPressed)
                } else if self.hovered {
                    ThemeColor::solid(ColorToken::HeaderPrimaryPillHover)
                } else {
                    ThemeColor::solid(ColorToken::AccentPrimary)
                },
                ColorToken::CloseTextHot,
                if self.focused {
                    ColorToken::AccentCyan
                } else {
                    ColorToken::ButtonBorder
                },
            ),
            ButtonVariant::Danger => (
                if !self.enabled {
                    ThemeColor::with_alpha(ColorToken::AccentRed, 0.45)
                } else if self.pressed {
                    ThemeColor::solid(ColorToken::ClosePressed)
                } else if self.hovered {
                    ThemeColor::solid(ColorToken::CloseHover)
                } else {
                    ThemeColor::solid(ColorToken::AccentRed)
                },
                ColorToken::CloseTextHot,
                if self.focused {
                    ColorToken::TextPrimary
                } else {
                    ColorToken::ButtonBorder
                },
            ),
            ButtonVariant::Secondary => (
                if !self.enabled {
                    ThemeColor::with_alpha(ColorToken::BackgroundCard, 0.6)
                } else if self.pressed {
                    ThemeColor::solid(ColorToken::CaptionButtonPressed)
                } else if self.hovered {
                    ThemeColor::solid(ColorToken::CaptionButtonHover)
                } else {
                    ThemeColor::solid(ColorToken::BackgroundCard)
                },
                ColorToken::TextPrimary,
                if self.focused || (self.hovered && self.enabled) {
                    ColorToken::AccentPrimary
                } else {
                    ColorToken::ButtonBorder
                },
            ),
            ButtonVariant::Ghost => (
                if self.pressed && self.enabled {
                    ThemeColor::solid(ColorToken::CaptionButtonPressed)
                } else if self.hovered && self.enabled {
                    ThemeColor::solid(ColorToken::CaptionButtonHover)
                } else {
                    ThemeColor::with_alpha(ColorToken::BackgroundMain, 0.0)
                },
                ColorToken::TextPrimary,
                ColorToken::BorderInactive,
            ),
        };

        if fill.alpha > 0.01 {
            draw_list.fill_rounded_rect(bounds, 3.0, fill);
        }
        if self.variant != ButtonVariant::Ghost || self.focused {
            draw_list.stroke_rounded_rect(bounds, 3.0, 1.0, border);
        }
        let text_col = if self.enabled {
            fg
        } else {
            ColorToken::CaptionMutedText
        };
        draw_list.draw_text(
            bounds.inset(8.0, 0.0),
            &self.label,
            TextDrawStyle::default()
                .with_size(12.0)
                .with_weight(600)
                .with_alignment(TextAlignment::Center),
            text_col,
        );
    }

    pub fn uia_node(&self, bounds: RectF) -> UiaNodeInfo {
        UiaNodeInfo {
            automation_id: self.id.clone(),
            name: self.label.clone(),
            control_type: UiaControlType::Button,
            bounds,
            is_enabled: self.enabled,
            is_keyboard_focusable: true,
            has_keyboard_focus: self.focused,
            value: None,
            toggle_state: None,
            is_selected: None,
            children: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Checkbox {
    pub id: String,
    pub label: String,
    pub checked: bool,
    pub enabled: bool,
    pub hovered: bool,
    pub focused: bool,
}

impl Checkbox {
    pub fn new(id: impl Into<String>, label: impl Into<String>, checked: bool) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            checked,
            enabled: true,
            hovered: false,
            focused: false,
        }
    }

    pub fn toggle(&mut self) -> bool {
        if self.enabled {
            self.checked = !self.checked;
        }
        self.checked
    }

    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub fn with_hovered(mut self, hovered: bool) -> Self {
        self.hovered = hovered;
        self
    }

    pub fn with_focused(mut self, focused: bool) -> Self {
        self.focused = focused;
        self
    }

    pub fn with_state(mut self, hovered: bool, focused: bool) -> Self {
        self.hovered = hovered;
        self.focused = focused;
        self
    }

    pub fn build_draw_list(
        &self,
        bounds: RectF,
        _palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) {
        if bounds.width < 16.0 || bounds.height < 14.0 {
            return;
        }
        if self.hovered && self.enabled {
            draw_list.fill_rounded_rect(
                bounds,
                3.0,
                ThemeColor::with_alpha(ColorToken::CaptionButtonHover, 0.65),
            );
        }
        let box_size = 14.0f32.min((bounds.height - 2.0).max(10.0));
        let box_rect = RectF::new(
            bounds.x + 2.0,
            bounds.y + (bounds.height - box_size) * 0.5,
            box_size,
            box_size,
        );
        if self.checked {
            draw_list.fill_rounded_rect(box_rect, 2.0, ColorToken::CheckboxCheckedFill);
            let tick = [
                PointF::new(box_rect.x + box_size * 0.22, box_rect.y + box_size * 0.52),
                PointF::new(box_rect.x + box_size * 0.44, box_rect.y + box_size * 0.74),
                PointF::new(box_rect.x + box_size * 0.80, box_rect.y + box_size * 0.26),
            ];
            draw_list.draw_polyline(&tick, 1.8, ColorToken::CloseTextHot);
        } else {
            draw_list.fill_rounded_rect(box_rect, 2.0, ColorToken::CheckboxUncheckedFill);
            draw_list.stroke_rounded_rect(
                box_rect,
                2.0,
                1.0,
                if self.focused || (self.hovered && self.enabled) {
                    ColorToken::AccentPrimary
                } else {
                    ColorToken::CheckboxUncheckedBorder
                },
            );
        }

        let label_rect = RectF::from_ltrb(
            box_rect.right() + 6.0,
            bounds.y,
            bounds.right(),
            bounds.bottom(),
        );
        draw_list.draw_text(
            label_rect,
            &self.label,
            TextDrawStyle::default()
                .with_size(12.0)
                .with_alignment(TextAlignment::Leading),
            if self.enabled {
                ColorToken::TextPrimary
            } else {
                ColorToken::CaptionMutedText
            },
        );
    }

    pub fn uia_node(&self, bounds: RectF) -> UiaNodeInfo {
        UiaNodeInfo {
            automation_id: self.id.clone(),
            name: self.label.clone(),
            control_type: UiaControlType::CheckBox,
            bounds,
            is_enabled: self.enabled,
            is_keyboard_focusable: true,
            has_keyboard_focus: self.focused,
            value: None,
            toggle_state: Some(if self.checked {
                UiaToggleState::On
            } else {
                UiaToggleState::Off
            }),
            is_selected: None,
            children: Vec::new(),
        }
    }
}

const DROPDOWN_MAX_POPUP_HEIGHT_DIP: f32 = 220.0;
const DROPDOWN_SCROLLBAR_W: f32 = 10.0;

#[derive(Debug, Clone)]
pub struct Dropdown {
    pub id: String,
    options: Vec<String>,
    selected_index: Option<usize>,
    pub open: bool,
    pub open_upward: bool,
    pub item_height: f32,
    pub hovered_index: Option<usize>,
    pub enabled: bool,
    pub focused: bool,
    pub scroll_offset: usize,
    pub max_visible_items: usize,
}

impl Dropdown {
    pub fn new(id: impl Into<String>, options: Vec<String>) -> Self {
        let selected_index = if options.is_empty() { None } else { Some(0) };
        Self {
            id: id.into(),
            options,
            selected_index,
            open: false,
            open_upward: false,
            item_height: 26.0,
            hovered_index: None,
            enabled: true,
            focused: false,
            scroll_offset: 0,
            max_visible_items: 10,
        }
    }

    pub fn with_open_upward(mut self, open_upward: bool) -> Self {
        self.open_upward = open_upward;
        self
    }

    pub fn with_item_height(mut self, item_height: f32) -> Self {
        self.item_height = item_height.max(16.0);
        self
    }

    pub fn with_max_visible_items(mut self, max_items: usize) -> Self {
        self.max_visible_items = max_items.max(1);
        self
    }

    pub fn options(&self) -> &[String] {
        &self.options
    }

    pub fn set_options(&mut self, options: Vec<String>) {
        self.options = options;
        self.selected_index = match self.selected_index {
            Some(i) if i < self.options.len() => Some(i),
            _ if !self.options.is_empty() => Some(0),
            _ => None,
        };
        self.scroll_offset = self.scroll_offset.min(self.max_scroll());
    }

    pub fn select(&mut self, index: Option<usize>) {
        self.selected_index = index.filter(|&i| i < self.options.len());
        if let Some(idx) = self.selected_index {
            self.ensure_index_visible(idx);
        }
    }

    pub fn selected_index(&self) -> Option<usize> {
        self.selected_index
    }

    pub fn selected_text(&self) -> Option<&str> {
        self.selected_index
            .and_then(|i| self.options.get(i))
            .map(String::as_str)
    }

    #[inline]
    pub fn visible_item_count(&self) -> usize {
        if self.options.is_empty() {
            return 0;
        }
        let item_h = self.item_height.max(16.0);
        let max_by_height = ((DROPDOWN_MAX_POPUP_HEIGHT_DIP - 4.0) / item_h)
            .floor()
            .max(1.0) as usize;
        self.options
            .len()
            .min(self.max_visible_items.max(1))
            .min(max_by_height)
    }

    #[inline]
    pub fn max_scroll(&self) -> usize {
        self.options.len().saturating_sub(self.visible_item_count())
    }

    fn ensure_index_visible(&mut self, idx: usize) {
        let vis = self.visible_item_count().max(1);
        if idx < self.scroll_offset {
            self.scroll_offset = idx;
        } else if idx >= self.scroll_offset + vis {
            self.scroll_offset = (idx + 1).saturating_sub(vis);
        }
        self.scroll_offset = self.scroll_offset.min(self.max_scroll());
    }

    pub fn scroll_by(&mut self, delta_rows: isize) -> bool {
        let max_s = self.max_scroll();
        if max_s == 0 {
            self.scroll_offset = 0;
            return false;
        }
        let next = if delta_rows < 0 {
            self.scroll_offset.saturating_sub(delta_rows.unsigned_abs())
        } else {
            self.scroll_offset
                .saturating_add(delta_rows as usize)
                .min(max_s)
        };
        if next != self.scroll_offset {
            self.scroll_offset = next;
            true
        } else {
            false
        }
    }

    pub fn toggle_open(&mut self) {
        if self.enabled {
            self.open = !self.open;
            if self.open {
                self.hovered_index = self.selected_index;
                if let Some(idx) = self.selected_index {
                    self.ensure_index_visible(idx);
                }
            }
        }
    }

    pub fn option_list_rect(&self, bounds: RectF) -> Option<RectF> {
        if !self.open || self.options.is_empty() {
            return None;
        }
        let item_h = self.item_height.max(16.0);
        let vis = self.visible_item_count();
        let list_h = (vis as f32) * item_h + 4.0;
        let list_y = if self.open_upward {
            (bounds.y - list_h - 2.0).max(4.0)
        } else {
            bounds.bottom() + 2.0
        };
        Some(RectF::new(bounds.x, list_y, bounds.width, list_h))
    }

    /// Updates `hovered_index` while open; returns `true` when hover changed.
    pub fn update_hover(&mut self, bounds: RectF, x: f32, y: f32) -> bool {
        if !self.open {
            return false;
        }
        let next = if let Some(list_rect) = self.option_list_rect(bounds)
            && list_rect.contains(x, y)
        {
            let has_sb = self.max_scroll() > 0;
            let content_right = if has_sb {
                list_rect.right() - DROPDOWN_SCROLLBAR_W - 2.0
            } else {
                list_rect.right()
            };
            if x < content_right {
                let item_h = self.item_height.max(16.0);
                let rel_y = (y - (list_rect.y + 2.0)).max(0.0);
                let vis_idx = (rel_y / item_h).floor() as usize;
                let idx = self.scroll_offset.min(self.max_scroll()) + vis_idx;
                (idx < self.options.len()).then_some(idx)
            } else {
                None
            }
        } else {
            None
        };
        if next != self.hovered_index {
            self.hovered_index = next;
            true
        } else {
            false
        }
    }

    /// Scrolls the open dropdown list on mouse wheel (`delta_rows > 0` scrolls down).
    pub fn handle_wheel(&mut self, bounds: RectF, x: f32, y: f32, delta_rows: isize) -> bool {
        if !self.open || !self.enabled {
            return false;
        }
        if let Some(list_rect) = self.option_list_rect(bounds)
            && (list_rect.contains(x, y) || bounds.contains(x, y))
        {
            return self.scroll_by(delta_rows);
        }
        false
    }

    /// Handles keyboard navigation (`VK_UP`, `VK_DOWN`, `VK_HOME`, `VK_END`, `VK_RETURN`,
    /// `VK_ESCAPE`, `VK_SPACE`) for this dropdown. Returns `(consumed, selection_changed)`.
    pub fn handle_key(&mut self, vk: u16) -> (bool, bool) {
        const VK_RETURN: u16 = 0x0D;
        const VK_ESCAPE: u16 = 0x1B;
        const VK_SPACE: u16 = 0x20;
        const VK_END: u16 = 0x23;
        const VK_HOME: u16 = 0x24;
        const VK_UP: u16 = 0x26;
        const VK_DOWN: u16 = 0x28;

        if !self.enabled || self.options.is_empty() {
            return (false, false);
        }

        if !self.open {
            match vk {
                VK_SPACE | VK_RETURN => {
                    self.toggle_open();
                    return (true, false);
                }
                VK_UP => {
                    let cur = self.selected_index.unwrap_or(0);
                    let next = cur.saturating_sub(1);
                    let changed = self.selected_index != Some(next);
                    self.select(Some(next));
                    return (true, changed);
                }
                VK_DOWN => {
                    let cur = self.selected_index.unwrap_or(0);
                    let next = (cur + 1).min(self.options.len() - 1);
                    let changed = self.selected_index != Some(next);
                    self.select(Some(next));
                    return (true, changed);
                }
                _ => return (false, false),
            }
        }

        let cur = self.hovered_index.or(self.selected_index).unwrap_or(0);
        match vk {
            VK_UP => {
                let next = cur.saturating_sub(1);
                self.hovered_index = Some(next);
                self.ensure_index_visible(next);
                (true, false)
            }
            VK_DOWN => {
                let next = (cur + 1).min(self.options.len() - 1);
                self.hovered_index = Some(next);
                self.ensure_index_visible(next);
                (true, false)
            }
            VK_HOME => {
                self.hovered_index = Some(0);
                self.ensure_index_visible(0);
                (true, false)
            }
            VK_END => {
                let last = self.options.len() - 1;
                self.hovered_index = Some(last);
                self.ensure_index_visible(last);
                (true, false)
            }
            VK_RETURN | VK_SPACE => {
                let changed = self.selected_index != Some(cur);
                self.select(Some(cur));
                self.open = false;
                (true, changed)
            }
            VK_ESCAPE => {
                self.open = false;
                (true, false)
            }
            _ => (false, false),
        }
    }

    /// Handles a left click at `(x, y)` for a dropdown positioned at `bounds`.
    /// Returns `(consumed, selection_changed)`. Dismissing an open dropdown on outside click
    /// returns `(true, false)` so the host repaints cleanly and never clicks through.
    pub fn handle_click(&mut self, bounds: RectF, x: f32, y: f32) -> (bool, bool) {
        if !self.enabled {
            return (false, false);
        }
        if let Some(list_rect) = self.option_list_rect(bounds)
            && list_rect.contains(x, y)
        {
            let max_s = self.max_scroll();
            if max_s > 0 && x >= list_rect.right() - DROPDOWN_SCROLLBAR_W - 2.0 {
                let mid = list_rect.y + list_rect.height * 0.5;
                let page = self.visible_item_count().max(1) as isize;
                let _ = self.scroll_by(if y < mid { -page } else { page });
                return (true, false);
            }
            let item_h = self.item_height.max(16.0);
            let rel_y = (y - (list_rect.y + 2.0)).max(0.0);
            let vis_idx = (rel_y / item_h).floor() as usize;
            let idx = self.scroll_offset.min(max_s) + vis_idx;
            let changed = idx < self.options.len() && self.selected_index != Some(idx);
            if idx < self.options.len() {
                self.select(Some(idx));
            }
            self.open = false;
            return (true, changed);
        }
        if bounds.contains(x, y) {
            self.toggle_open();
            return (true, false);
        }
        if self.open {
            self.open = false;
            return (true, false);
        }
        (false, false)
    }

    pub fn build_draw_list(
        &self,
        bounds: RectF,
        _palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) {
        if bounds.width < 16.0 || bounds.height < 14.0 {
            return;
        }
        draw_list.fill_rounded_rect(bounds, 2.5, ColorToken::BackgroundCard);
        let arrow_w = 20.0f32.min((bounds.width - 14.0).max(0.0));
        let arrow_rect = RectF::new(
            bounds.right() - arrow_w - 1.0,
            bounds.y + 1.0,
            arrow_w,
            (bounds.height - 2.0).max(8.0),
        );
        if arrow_w > 6.0 {
            draw_list.fill_rect(arrow_rect, ColorToken::ComboArrowBg);
            let c = arrow_rect.center();
            let tri = [
                PointF::new(c.x - 3.5, c.y - 1.8),
                PointF::new(c.x + 3.5, c.y - 1.8),
                PointF::new(c.x, c.y + 2.5),
            ];
            draw_list.fill_polygon(&tri, ColorToken::ComboArrowFg);
        }
        draw_list.stroke_rounded_rect(
            bounds,
            2.5,
            if self.focused || self.open { 1.5 } else { 1.0 },
            if self.focused || self.open {
                ColorToken::AccentPrimary
            } else {
                ColorToken::ButtonBorder
            },
        );
        let text_rect = RectF::from_ltrb(
            bounds.x + 7.0,
            bounds.y,
            (arrow_rect.x - 3.0).max(bounds.x + 10.0),
            bounds.bottom(),
        );
        draw_list.draw_text(
            text_rect,
            self.selected_text().unwrap_or(""),
            TextDrawStyle::default()
                .with_size(12.0)
                .with_alignment(TextAlignment::Leading),
            ColorToken::TextPrimary,
        );

        if let Some(list_rect) = self.option_list_rect(bounds) {
            let item_h = self.item_height.max(16.0);
            let vis_count = self.visible_item_count();
            let max_s = self.max_scroll();
            let start = self.scroll_offset.min(max_s);
            let end = (start + vis_count).min(self.options.len());
            let has_sb = max_s > 0 && list_rect.width > 28.0;
            let row_w = if has_sb {
                (list_rect.width - DROPDOWN_SCROLLBAR_W - 4.0).max(8.0)
            } else {
                (list_rect.width - 4.0).max(8.0)
            };

            draw_list.fill_rounded_rect(list_rect, 4.0, ColorToken::DropdownSurface);
            draw_list.stroke_rounded_rect(list_rect, 4.0, 1.0, ColorToken::DropdownBorder);
            draw_list.push_clip(list_rect.inset(1.0, 1.0));
            for (vis_idx, idx) in (start..end).enumerate() {
                let opt = &self.options[idx];
                let row_rect = RectF::new(
                    list_rect.x + 2.0,
                    list_rect.y + 2.0 + (vis_idx as f32) * item_h,
                    row_w,
                    item_h,
                );
                if self.hovered_index == Some(idx) || self.selected_index == Some(idx) {
                    draw_list.fill_rounded_rect(row_rect, 3.0, ColorToken::DropdownItemHover);
                    draw_list.stroke_rounded_rect(
                        row_rect,
                        3.0,
                        1.0,
                        ColorToken::DropdownItemHoverBorder,
                    );
                }
                draw_list.draw_text(
                    row_rect.inset(8.0, 0.0),
                    opt,
                    TextDrawStyle::default()
                        .with_size(12.0)
                        .with_alignment(TextAlignment::Leading),
                    ColorToken::DropdownText,
                );
            }
            if has_sb {
                let track = RectF::new(
                    list_rect.right() - DROPDOWN_SCROLLBAR_W - 1.0,
                    list_rect.y + 2.0,
                    DROPDOWN_SCROLLBAR_W - 1.0,
                    (list_rect.height - 4.0).max(8.0),
                );
                draw_list.fill_rect(track, ColorToken::TabStripCanvas);
                let frac = (start as f32) / (max_s as f32);
                let thumb_h = ((vis_count as f32 / self.options.len() as f32) * track.height)
                    .clamp(14.0, track.height);
                let travel = (track.height - thumb_h).max(0.0);
                let thumb = RectF::new(
                    track.x + 2.0,
                    track.y + frac * travel,
                    (track.width - 4.0).max(3.0),
                    thumb_h,
                );
                draw_list.fill_rounded_rect(thumb, 2.5, ColorToken::SectionDivider);
            }
            draw_list.pop_clip();
        }
    }
}

/// Scrollable multi-item checkbox list matching WinForms `CheckedListBox` (`19.0` DIP rows + scrollbar).
#[derive(Debug, Clone)]
pub struct CheckedListBox {
    pub id: String,
    pub items: Vec<(String, bool)>,
    pub scroll_offset: usize,
    pub visible_rows: usize,
    pub hovered_index: Option<usize>,
    pub selected_index: Option<usize>,
    pub focused: bool,
    pub enabled: bool,
    dragging_thumb: bool,
    drag_anchor_y: f32,
    drag_anchor_scroll: usize,
}

impl CheckedListBox {
    pub fn new(id: impl Into<String>, items: Vec<(String, bool)>, visible_rows: usize) -> Self {
        let selected_index = if items.is_empty() { None } else { Some(0) };
        Self {
            id: id.into(),
            items,
            scroll_offset: 0,
            visible_rows: visible_rows.max(1),
            hovered_index: None,
            selected_index,
            focused: false,
            enabled: true,
            dragging_thumb: false,
            drag_anchor_y: 0.0,
            drag_anchor_scroll: 0,
        }
    }

    #[inline]
    pub const fn row_height(&self) -> f32 {
        19.0
    }

    #[inline]
    pub fn is_dragging_scrollbar(&self) -> bool {
        self.dragging_thumb
    }

    #[inline]
    pub fn max_scroll(&self) -> usize {
        self.items.len().saturating_sub(self.visible_rows.max(1))
    }

    pub fn scroll_by(&mut self, delta_rows: isize) -> bool {
        let max_s = self.max_scroll();
        let next = if delta_rows < 0 {
            self.scroll_offset.saturating_sub(delta_rows.unsigned_abs())
        } else {
            self.scroll_offset
                .saturating_add(delta_rows as usize)
                .min(max_s)
        };
        if next != self.scroll_offset {
            self.scroll_offset = next;
            true
        } else {
            false
        }
    }

    fn ensure_selected_visible(&mut self) {
        let Some(idx) = self.selected_index else {
            return;
        };
        let vis = self.visible_rows.max(1);
        if idx < self.scroll_offset {
            self.scroll_offset = idx;
        } else if idx >= self.scroll_offset + vis {
            self.scroll_offset = (idx + 1).saturating_sub(vis);
        }
        self.scroll_offset = self.scroll_offset.min(self.max_scroll());
    }

    pub fn set_items(&mut self, items: Vec<(String, bool)>) {
        self.items = items;
        self.scroll_offset = self.scroll_offset.min(self.max_scroll());
        self.hovered_index = self.hovered_index.filter(|&i| i < self.items.len());
        self.selected_index = match self.selected_index {
            Some(i) if i < self.items.len() => Some(i),
            _ if !self.items.is_empty() => Some(0),
            _ => None,
        };
    }

    pub fn checked_labels(&self) -> Vec<String> {
        self.items
            .iter()
            .filter(|(_, checked)| *checked)
            .map(|(label, _)| label.clone())
            .collect()
    }

    /// Computes `(scrollbar_track, scrollbar_thumb)` rects when scrolling is available.
    pub fn scrollbar_rects(&self, bounds: RectF) -> Option<(RectF, RectF)> {
        let max_s = self.max_scroll();
        if max_s == 0 || bounds.height <= 14.0 {
            return None;
        }
        let sb_w = 14.0f32.min((bounds.width * 0.25).max(8.0));
        let track = RectF::new(
            bounds.right() - sb_w - 1.0,
            bounds.y + 1.0,
            sb_w,
            (bounds.height - 2.0).max(4.0),
        );
        let start = self.scroll_offset.min(max_s);
        let frac = (start as f32) / (max_s as f32);
        let thumb_h = ((self.visible_rows as f32 / self.items.len() as f32) * track.height)
            .clamp(16.0, (track.height - 4.0).max(8.0));
        let travel = (track.height - thumb_h - 4.0).max(0.0);
        let thumb = RectF::new(
            track.x + 3.0,
            track.y + 2.0 + frac * travel,
            (track.width - 6.0).max(4.0),
            thumb_h,
        );
        Some((track, thumb))
    }

    pub fn hit_test_item(&self, bounds: RectF, x: f32, y: f32) -> Option<usize> {
        if !self.enabled || !bounds.contains(x, y) {
            return None;
        }
        let sb_left = bounds.right() - 15.0;
        if x >= sb_left {
            return None;
        }
        let rel_y = y - (bounds.y + 1.0);
        if rel_y < 0.0 {
            return None;
        }
        let vis_row = (rel_y / self.row_height()).floor() as usize;
        if vis_row >= self.visible_rows {
            return None;
        }
        let start = self.scroll_offset.min(self.max_scroll());
        let idx = start + vis_row;
        (idx < self.items.len()).then_some(idx)
    }

    /// Handles mouse hover over items, returning `true` when hover changed.
    pub fn update_hover(&mut self, bounds: RectF, x: f32, y: f32) -> bool {
        let next = self.hit_test_item(bounds, x, y);
        if next != self.hovered_index {
            self.hovered_index = next;
            true
        } else {
            false
        }
    }

    /// Handles left pointer down: grabs scrollbar thumb for dragging, pages track, or toggles item.
    pub fn handle_pointer_down(&mut self, bounds: RectF, x: f32, y: f32) -> bool {
        if !self.enabled || !bounds.contains(x, y) {
            return false;
        }
        self.focused = true;
        if let Some((track, thumb)) = self.scrollbar_rects(bounds)
            && track.contains(x, y)
        {
            if thumb.contains(x, y) {
                self.dragging_thumb = true;
                self.drag_anchor_y = y;
                self.drag_anchor_scroll = self.scroll_offset;
                return true;
            }
            let page = self.visible_rows.max(1) as isize;
            return if y < thumb.y {
                self.scroll_by(-page)
            } else {
                self.scroll_by(page)
            };
        }
        if let Some(idx) = self.hit_test_item(bounds, x, y) {
            self.selected_index = Some(idx);
            self.items[idx].1 = !self.items[idx].1;
            return true;
        }
        false
    }

    /// Handles pointer move: updates scrollbar thumb drag when active, otherwise updates row hover.
    pub fn handle_pointer_move(&mut self, bounds: RectF, x: f32, y: f32) -> bool {
        if !self.enabled {
            return false;
        }
        if self.dragging_thumb {
            let max_s = self.max_scroll();
            if max_s == 0 {
                return false;
            }
            if let Some((track, thumb)) = self.scrollbar_rects(bounds) {
                let travel = (track.height - thumb.height - 4.0).max(1.0);
                let delta_rows = ((y - self.drag_anchor_y) / travel) * (max_s as f32);
                let target = ((self.drag_anchor_scroll as f32) + delta_rows)
                    .round()
                    .clamp(0.0, max_s as f32) as usize;
                if target != self.scroll_offset {
                    self.scroll_offset = target;
                    return true;
                }
            }
            return false;
        }
        self.update_hover(bounds, x, y)
    }

    /// Releases an active scrollbar thumb drag.
    pub fn handle_pointer_up(&mut self) -> bool {
        if self.dragging_thumb {
            self.dragging_thumb = false;
            true
        } else {
            false
        }
    }

    /// Handles keyboard navigation (`VK_UP`, `VK_DOWN`, `VK_HOME`, `VK_END`, `VK_SPACE`) when focused.
    pub fn handle_key(&mut self, vk: u16) -> bool {
        const VK_SPACE: u16 = 0x20;
        const VK_END: u16 = 0x23;
        const VK_HOME: u16 = 0x24;
        const VK_UP: u16 = 0x26;
        const VK_DOWN: u16 = 0x28;

        if !self.enabled || self.items.is_empty() {
            return false;
        }
        let cur = self.selected_index.unwrap_or(0).min(self.items.len() - 1);
        match vk {
            VK_UP => {
                let next = cur.saturating_sub(1);
                self.selected_index = Some(next);
                self.ensure_selected_visible();
                true
            }
            VK_DOWN => {
                let next = (cur + 1).min(self.items.len() - 1);
                self.selected_index = Some(next);
                self.ensure_selected_visible();
                true
            }
            VK_HOME => {
                self.selected_index = Some(0);
                self.ensure_selected_visible();
                true
            }
            VK_END => {
                self.selected_index = Some(self.items.len() - 1);
                self.ensure_selected_visible();
                true
            }
            VK_SPACE => {
                self.selected_index = Some(cur);
                self.items[cur].1 = !self.items[cur].1;
                self.ensure_selected_visible();
                true
            }
            _ => false,
        }
    }

    /// Handles a left click inside the list box (toggles item or scrolls track), returning `true` if state changed.
    pub fn handle_click(&mut self, bounds: RectF, x: f32, y: f32) -> bool {
        if !self.enabled || !bounds.contains(x, y) {
            return false;
        }
        let sb_left = bounds.right() - 15.0;
        if x >= sb_left {
            let max_s = self.max_scroll();
            if max_s == 0 {
                return false;
            }
            let track_top = bounds.y + 1.0;
            let track_h = (bounds.height - 2.0).max(16.0);
            let frac = self.scroll_offset.min(max_s) as f32 / max_s as f32;
            let thumb_h = ((self.visible_rows as f32 / self.items.len() as f32) * track_h)
                .clamp(16.0, track_h);
            let thumb_y = track_top + frac * (track_h - thumb_h);
            let thumb_mid = thumb_y + thumb_h * 0.5;
            let page = self.visible_rows.max(1) as isize;
            if y < thumb_mid {
                return self.scroll_by(-page);
            } else {
                return self.scroll_by(page);
            }
        }
        if let Some(idx) = self.hit_test_item(bounds, x, y) {
            self.selected_index = Some(idx);
            self.items[idx].1 = !self.items[idx].1;
            return true;
        }
        false
    }

    pub fn build_draw_list(
        &self,
        bounds: RectF,
        _palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) {
        if bounds.width < 24.0 || bounds.height < 18.0 {
            return;
        }
        draw_list.fill_rect(bounds, ColorToken::BackgroundCard);
        draw_list.stroke_rect(
            bounds,
            1.0,
            if self.focused {
                ColorToken::AccentPrimary
            } else {
                ColorToken::ButtonBorder
            },
        );

        let sb_w = 14.0f32.min((bounds.width * 0.25).max(8.0));
        let sb_rect = RectF::new(
            bounds.right() - sb_w - 1.0,
            bounds.y + 1.0,
            sb_w,
            (bounds.height - 2.0).max(4.0),
        );
        let content_clip = RectF::from_ltrb(
            bounds.x + 1.0,
            bounds.y + 1.0,
            (sb_rect.x - 1.0).max(bounds.x + 4.0),
            bounds.bottom() - 1.0,
        );

        let start = self.scroll_offset.min(self.max_scroll());
        let end = (start + self.visible_rows).min(self.items.len());
        let row_h = self.row_height();

        draw_list.push_clip(content_clip);
        for (vis_idx, idx) in (start..end).enumerate() {
            let (ref label, checked) = self.items[idx];
            let row_rect = RectF::new(
                content_clip.x,
                content_clip.y + (vis_idx as f32) * row_h,
                content_clip.width,
                row_h,
            );
            if self.focused && self.selected_index == Some(idx) {
                draw_list.fill_rect(row_rect, ColorToken::DropdownItemHover);
                draw_list.stroke_rect(row_rect, 1.0, ColorToken::DropdownItemHoverBorder);
            } else if self.hovered_index == Some(idx) {
                draw_list.fill_rect(row_rect, ColorToken::TabHoverFill);
            }
            let box_rect = RectF::new(row_rect.x + 5.0, row_rect.y + 3.0, 13.0, 13.0);
            if checked {
                draw_list.fill_rounded_rect(box_rect, 2.0, ColorToken::CheckboxCheckedFill);
                let tick = [
                    PointF::new(box_rect.x + 2.8, box_rect.y + 6.7),
                    PointF::new(box_rect.x + 5.6, box_rect.y + 9.5),
                    PointF::new(box_rect.x + 10.3, box_rect.y + 3.4),
                ];
                draw_list.draw_polyline(&tick, 1.7, ColorToken::CloseTextHot);
            } else {
                draw_list.fill_rounded_rect(box_rect, 2.0, ColorToken::CheckboxListUncheckedFill);
                draw_list.stroke_rounded_rect(
                    box_rect,
                    2.0,
                    1.0,
                    ColorToken::CheckboxListUncheckedBorder,
                );
            }
            let label_rect = RectF::from_ltrb(
                box_rect.right() + 6.0,
                row_rect.y,
                (row_rect.right() - 4.0).max(box_rect.right() + 10.0),
                row_rect.bottom(),
            );
            draw_list.draw_text(
                label_rect,
                label,
                TextDrawStyle::default()
                    .with_size(12.0)
                    .with_alignment(TextAlignment::Leading),
                ColorToken::TextPrimary,
            );
        }
        draw_list.pop_clip();

        // Vertical scrollbar channel & thumb
        draw_list.fill_rect(sb_rect, ColorToken::TabStripCanvas);
        draw_list.draw_line(
            PointF::new(sb_rect.x, sb_rect.y),
            PointF::new(sb_rect.x, sb_rect.bottom()),
            1.0,
            ColorToken::TabFrameBorder,
        );
        if let Some((_, thumb_rect)) = self.scrollbar_rects(bounds) {
            draw_list.fill_rounded_rect(
                thumb_rect,
                3.0,
                if self.dragging_thumb {
                    ColorToken::AccentPrimary
                } else {
                    ColorToken::SectionDivider
                },
            );
        }
    }
}

/// Draws a right-aligned `13.3` DIP section banner heading + `1px` `SectionDivider` underline.
pub fn draw_section_banner(
    draw_list: &mut DrawList,
    rect: RectF,
    title: &str,
    _palette: &ThemePaletteRuntime,
) {
    if rect.width < 16.0 || rect.height < 14.0 {
        return;
    }
    let line_y = (rect.y + 21.5).min(rect.bottom() - 0.5);
    let text_rect = RectF::new(
        rect.x,
        rect.y,
        rect.width,
        (line_y - rect.y - 2.0).max(16.0),
    );
    draw_list.draw_text(
        text_rect,
        title,
        TextDrawStyle::default()
            .with_size(13.3)
            .with_weight(700)
            .with_alignment(TextAlignment::Trailing),
        ColorToken::TextPrimary,
    );
    draw_list.draw_line(
        PointF::new(rect.x, line_y),
        PointF::new(rect.right(), line_y),
        1.0,
        ColorToken::SectionDivider,
    );
}

/// Draws a WinForms-style notched `GroupBox` perimeter with the title seated along the top gap.
pub fn draw_group_box(
    draw_list: &mut DrawList,
    rect: RectF,
    title: &str,
    _palette: &ThemePaletteRuntime,
) {
    if rect.width < 24.0 || rect.height < 18.0 {
        return;
    }
    let border_y = rect.y + 7.5;
    let text_x = rect.x + 10.0;
    let title_w = approx_segoe_ui_text_width(title, 12.0, false);
    let gap_start = (rect.x + 7.0).min(rect.right() - 4.0);
    let gap_end = (text_x + title_w + 10.0)
        .min(rect.right() - 6.0)
        .max(gap_start);

    draw_list.draw_line(
        PointF::new(rect.x, border_y),
        PointF::new(gap_start, border_y),
        1.0,
        ColorToken::SectionDivider,
    );
    if gap_end < rect.right() {
        draw_list.draw_line(
            PointF::new(gap_end, border_y),
            PointF::new(rect.right(), border_y),
            1.0,
            ColorToken::SectionDivider,
        );
    }
    draw_list.draw_line(
        PointF::new(rect.x + 0.5, border_y),
        PointF::new(rect.x + 0.5, rect.bottom()),
        1.0,
        ColorToken::SectionDivider,
    );
    draw_list.draw_line(
        PointF::new(rect.right() - 0.5, border_y),
        PointF::new(rect.right() - 0.5, rect.bottom()),
        1.0,
        ColorToken::SectionDivider,
    );
    draw_list.draw_line(
        PointF::new(rect.x, rect.bottom() - 0.5),
        PointF::new(rect.right(), rect.bottom() - 0.5),
        1.0,
        ColorToken::SectionDivider,
    );

    if !title.is_empty() && gap_end > text_x {
        draw_list.draw_text(
            RectF::new(text_x, rect.y, (gap_end - text_x).max(16.0), 15.0),
            title,
            TextDrawStyle::default()
                .with_size(12.0)
                .with_weight(400)
                .with_alignment(TextAlignment::Leading),
            ColorToken::TextPrimary,
        );
    }
}

/// Lightweight glyph-width heuristic matching DirectWrite `Segoe UI` metrics with safe headroom
/// so GroupBox titles, tooltips, and soft-wrapped multiline text never clip or truncate early.
pub(crate) fn approx_segoe_ui_text_width(text: &str, font_size_dip: f32, bold: bool) -> f32 {
    let factor = font_size_dip / 12.0 * if bold { 1.08 } else { 1.0 };
    let base: f32 = text
        .chars()
        .map(|c| match c {
            ' ' | 'i' | 'l' | 'I' | '.' | ',' | ':' | ';' | '|' | '\'' | '!' => 3.9,
            'f' | 'j' | 'r' | 't' | '(' | ')' | '[' | ']' | '/' | '-' => 5.2,
            'm' | 'w' => 10.2,
            'M' | 'W' | '@' => 11.5,
            c if c.is_ascii_uppercase() => 8.7,
            c if c.is_ascii_digit() || c.is_ascii_lowercase() => 6.9,
            c if (c as u32) >= 0x2E80 => 12.2,
            _ => 9.5,
        })
        .sum();
    base * factor
}

#[derive(Debug, Clone)]
pub struct Slider {
    pub id: String,
    pub min: f64,
    pub max: f64,
    pub step: f64,
    value: f64,
    pub enabled: bool,
    pub focused: bool,
}

impl Slider {
    pub fn new(id: impl Into<String>, min: f64, max: f64, step: f64, value: f64) -> Self {
        let mut s = Self {
            id: id.into(),
            min,
            max: max.max(min + f64::EPSILON),
            step: step.max(0.0),
            value: min,
            enabled: true,
            focused: false,
        };
        s.set_value(value);
        s
    }

    #[inline]
    pub fn value(&self) -> f64 {
        self.value
    }

    pub fn set_value(&mut self, raw: f64) -> f64 {
        let clamped = if raw.is_finite() {
            raw.clamp(self.min, self.max)
        } else {
            self.min
        };
        self.value = if self.step > 0.0 {
            let steps = ((clamped - self.min) / self.step).round();
            (self.min + steps * self.step).clamp(self.min, self.max)
        } else {
            clamped
        };
        self.value
    }

    pub fn set_from_x(&mut self, bounds: RectF, x: f32) -> f64 {
        let track = bounds.inset(8.0, 0.0);
        if track.width <= 0.0 {
            return self.value;
        }
        let frac = ((x - track.x) / track.width).clamp(0.0, 1.0) as f64;
        self.set_value(self.min + frac * (self.max - self.min))
    }

    pub fn build_draw_list(
        &self,
        bounds: RectF,
        _palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) {
        if bounds.width < 16.0 || bounds.height < 12.0 {
            return;
        }
        let track = RectF::new(
            bounds.x + 8.0,
            bounds.y + (bounds.height - 4.0) * 0.5,
            (bounds.width - 16.0).max(4.0),
            4.0,
        );
        draw_list.fill_rounded_rect(track, 2.0, ColorToken::Border);
        let frac = ((self.value - self.min) / (self.max - self.min)).clamp(0.0, 1.0) as f32;
        let fill_w = track.width * frac;
        if fill_w > 0.0 {
            draw_list.fill_rounded_rect(
                RectF::new(track.x, track.y, fill_w, track.height),
                2.0,
                ColorToken::AccentPrimary,
            );
        }
        let thumb_x = track.x + fill_w - 6.0;
        let thumb_y = bounds.y + (bounds.height - 12.0) * 0.5;
        draw_list.fill_rounded_rect(
            RectF::new(thumb_x, thumb_y, 12.0, 12.0),
            6.0,
            if self.focused {
                ColorToken::AccentCyan
            } else {
                ColorToken::TextPrimary
            },
        );
    }
}

/// Modal dialog frame laid out via `taffy` (header with logo + `[×]`, body content area, footer action row).
#[derive(Debug)]
pub struct ModalDialogFrame {
    pub title: String,
    pub buttons: Vec<Button>,
    pub preferred_size: Option<(f32, f32)>,
}

impl ModalDialogFrame {
    pub fn new(title: impl Into<String>, buttons: Vec<Button>) -> Self {
        Self {
            title: title.into(),
            buttons,
            preferred_size: None,
        }
    }

    pub fn with_preferred_size(mut self, width: f32, height: f32) -> Self {
        self.preferred_size = Some((width.max(320.0), height.max(200.0)));
        self
    }

    /// Returns the bounds of the header close `[×]` button for a computed `header_rect`.
    pub fn close_button_rect(header_rect: RectF) -> RectF {
        let size = (header_rect.height - 8.0).clamp(18.0, 28.0);
        RectF::new(
            (header_rect.right() - size - 8.0).max(header_rect.x),
            header_rect.y + (header_rect.height - size) * 0.5,
            size,
            size,
        )
    }

    /// Computes exact `(header_rect, content_rect, footer_rect, button_rects)` via `taffy`.
    pub fn layout_rects(
        &self,
        bounds: RectF,
        scale: f32,
    ) -> MhsResult<(RectF, RectF, RectF, Vec<RectF>)> {
        let mut engine = TaffyLayoutEngine::new();
        let header = engine.new_leaf(Style {
            size: taffy::Size {
                width: Dimension::Percent(1.0),
                height: Dimension::Length(36.0),
            },
            flex_shrink: 0.0,
            ..Default::default()
        })?;
        let content = engine.new_leaf(Style {
            flex_grow: 1.0,
            ..Default::default()
        })?;

        let mut btn_nodes = Vec::with_capacity(self.buttons.len());
        for btn in &self.buttons {
            btn_nodes.push(engine.new_leaf(Style {
                size: taffy::Size {
                    width: Dimension::Length(btn.width.unwrap_or(110.0)),
                    height: Dimension::Length(32.0),
                },
                flex_shrink: 0.0,
                ..Default::default()
            })?);
        }

        let footer = engine.new_with_children(
            Style {
                flex_direction: FlexDirection::Row,
                justify_content: Some(JustifyContent::FlexEnd),
                align_items: Some(AlignItems::Center),
                gap: taffy::Size {
                    width: LengthPercentage::Length(8.0),
                    height: LengthPercentage::Length(0.0),
                },
                padding: taffy::Rect {
                    left: LengthPercentage::Length(14.0),
                    right: LengthPercentage::Length(16.0),
                    top: LengthPercentage::Length(6.0),
                    bottom: LengthPercentage::Length(8.0),
                },
                size: taffy::Size {
                    width: Dimension::Percent(1.0),
                    height: Dimension::Length(46.0),
                },
                flex_shrink: 0.0,
                ..Default::default()
            },
            &btn_nodes,
        )?;

        let root = engine.new_with_children(
            Style {
                flex_direction: FlexDirection::Column,
                size: taffy::Size {
                    width: Dimension::Length(bounds.width),
                    height: Dimension::Length(bounds.height),
                },
                ..Default::default()
            },
            &[header, content, footer],
        )?;

        engine.compute_layout(root, bounds.width, bounds.height)?;
        let header_rect = engine.node_rect_at(header, bounds.x, bounds.y, scale)?;
        let content_rect = engine.node_rect_at(content, bounds.x, bounds.y, scale)?;
        let footer_rect = engine.node_rect_at(footer, bounds.x, bounds.y, scale)?;

        let mut btn_rects = Vec::with_capacity(self.buttons.len());
        engine.collect_child_rects(footer, bounds.x, bounds.y, scale, &mut btn_rects)?;
        Ok((header_rect, content_rect, footer_rect, btn_rects))
    }

    pub fn hit_test_button(&self, bounds: RectF, scale: f32, x: f32, y: f32) -> Option<&str> {
        let (_, _, _, btn_rects) = self.layout_rects(bounds, scale).ok()?;
        for (btn, rect) in self.buttons.iter().zip(btn_rects) {
            if btn.enabled && rect.contains(x, y) {
                return Some(btn.id.as_str());
            }
        }
        None
    }

    pub fn build_draw_list(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) -> MhsResult<(RectF, RectF)> {
        let (header_rect, content_rect, footer_rect, btn_rects) =
            self.layout_rects(bounds, palette.scale_factor())?;

        draw_list.fill_rounded_rect(bounds, 8.0, ColorToken::BackgroundMain);
        draw_list.fill_rect(
            RectF::new(
                bounds.x + 1.0,
                header_rect.y + 1.0,
                (bounds.width - 2.0).max(4.0),
                (header_rect.height - 1.0).max(4.0),
            ),
            ColorToken::TitleBarBackground,
        );

        let logo_rect = RectF::new(
            header_rect.x + 12.0,
            header_rect.y + (header_rect.height - 16.0) * 0.5,
            16.0,
            16.0,
        );
        draw_list.draw_app_logo(logo_rect);

        let close_rect = Self::close_button_rect(header_rect);
        draw_list.draw_text(
            RectF::from_ltrb(
                logo_rect.right() + 6.0,
                header_rect.y,
                (close_rect.x - 6.0).max(logo_rect.right() + 12.0),
                header_rect.bottom(),
            ),
            &self.title,
            TextDrawStyle::default()
                .with_size(12.5)
                .with_weight(600)
                .with_alignment(TextAlignment::Leading),
            ColorToken::TitleBarText,
        );

        let cc = close_rect.center();
        draw_list.draw_line(
            PointF::new(cc.x - 4.5, cc.y - 4.5),
            PointF::new(cc.x + 4.5, cc.y + 4.5),
            1.35,
            ColorToken::TitleBarMuted,
        );
        draw_list.draw_line(
            PointF::new(cc.x + 4.5, cc.y - 4.5),
            PointF::new(cc.x - 4.5, cc.y + 4.5),
            1.35,
            ColorToken::TitleBarMuted,
        );

        draw_list.draw_line(
            PointF::new(bounds.x, header_rect.bottom()),
            PointF::new(bounds.right(), header_rect.bottom()),
            1.0,
            ColorToken::Border,
        );
        draw_list.draw_line(
            PointF::new(bounds.x, footer_rect.y),
            PointF::new(bounds.right(), footer_rect.y),
            1.0,
            ColorToken::Border,
        );
        draw_list.stroke_rounded_rect(bounds, 8.0, 1.0, ColorToken::Border);

        for (btn, rect) in self.buttons.iter().zip(btn_rects) {
            btn.build_draw_list(rect, palette, draw_list);
        }

        Ok((content_rect, footer_rect))
    }
}

#[inline]
fn measure_input_char_width(c: char, password_mode: bool) -> f32 {
    if password_mode {
        return 6.6;
    }
    match c {
        '\t' => 16.0,
        ' ' | 'i' | 'l' | 'I' | '.' | ',' | ':' | ';' | '|' | '\'' | '!' => 3.9,
        'f' | 'j' | 'r' | 't' | '(' | ')' | '[' | ']' | '/' | '-' => 5.2,
        'm' | 'w' => 10.2,
        'M' | 'W' | '@' => 11.5,
        c if c.is_ascii_uppercase() => 8.7,
        c if c.is_ascii_digit() || c.is_ascii_lowercase() => 6.9,
        c if (c as u32) >= 0x2E80 => 12.2,
        _ => 9.5,
    }
}

#[inline]
fn measure_input_slice_width(slice: &str, password_mode: bool) -> f32 {
    if password_mode {
        (slice.chars().count() as f32) * 6.6
    } else {
        slice
            .chars()
            .map(|c| measure_input_char_width(c, false))
            .sum()
    }
}

fn byte_offset_at_x(slice: &str, password_mode: bool, target_x: f32) -> usize {
    if target_x <= 0.0 || slice.is_empty() {
        return 0;
    }
    let mut acc = 0.0f32;
    for (idx, ch) in slice.char_indices() {
        let w = measure_input_char_width(ch, password_mode);
        if target_x < acc + w * 0.5 {
            return idx;
        }
        acc += w;
    }
    slice.len()
}

#[inline]
fn sanitize_single_line(raw: &str) -> String {
    raw.chars()
        .filter(|&c| c != '\0' && c != '\r' && c != '\n' && !c.is_control())
        .collect()
}

#[inline]
fn sanitize_multiline(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            out.push('\n');
        } else if c == '\n' || c == '\t' || (c != '\0' && !c.is_control()) {
            out.push(c);
        }
    }
    out
}

#[inline]
fn clamp_char_boundary(s: &str, idx: usize) -> usize {
    let mut c = idx.min(s.len());
    while c > 0 && !s.is_char_boundary(c) {
        c -= 1;
    }
    c
}

#[inline]
fn prev_char_boundary(s: &str, idx: usize) -> usize {
    let mut c = clamp_char_boundary(s, idx);
    if c == 0 {
        return 0;
    }
    c -= 1;
    while c > 0 && !s.is_char_boundary(c) {
        c -= 1;
    }
    c
}

#[inline]
fn next_char_boundary(s: &str, idx: usize) -> usize {
    let mut c = clamp_char_boundary(s, idx);
    if c >= s.len() {
        return s.len();
    }
    c += 1;
    while c < s.len() && !s.is_char_boundary(c) {
        c += 1;
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;
    use mhs_storage::ThemeRegistry;

    fn test_palette() -> ThemePaletteRuntime {
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100)
    }

    #[test]
    fn multiline_text_input_preserves_newlines_navigates_and_scrolls() {
        let mut input = TextInput::new("notes").with_multiline(true);
        let mut clip = MemoryClipboard::default();
        input.set_text("line1\r\nline2\nline3\nline4\nline5");
        assert_eq!(input.text(), "line1\nline2\nline3\nline4\nline5");
        assert!(input.handle_key(TextInputKey::Enter, false, &mut clip));
        assert!(input.text().ends_with('\n'));
        input.handle_key(TextInputKey::Char('X'), false, &mut clip);
        assert!(input.text().ends_with("\nX"));

        let bounds = RectF::new(0.0, 0.0, 200.0, 48.0);
        input.set_focused(true);
        let mut dl = DrawList::new();
        input.build_draw_list(bounds, &test_palette(), &mut dl);
        assert!(dl.contains_text("X"));

        assert!(input.handle_key(TextInputKey::Up, false, &mut clip));
        assert!(input.cursor() < input.text().len());
        assert!(input.handle_wheel(bounds, 2.0) || input.scroll_y() >= 0.0);
    }

    #[test]
    fn single_line_pointer_caret_drag_select_and_double_click() {
        let mut input = TextInput::new("url");
        input.set_text("https://example.com/file_name.zip");
        let bounds = RectF::new(10.0, 10.0, 260.0, 28.0);

        assert!(input.handle_pointer_down(bounds, 20.0, 20.0, false));
        let first_pos = input.cursor();
        assert!(first_pos < input.text().len());

        assert!(input.handle_pointer_move(bounds, 120.0, 20.0));
        assert!(input.selection_range().is_some());
        assert!(input.handle_pointer_up());

        assert!(input.handle_double_click(bounds, 26.0, 20.0));
        assert_eq!(input.selected_text(), "https");

        let mut clip = MemoryClipboard::default();
        assert!(input.execute_context_action(TextInputContextAction::Copy, &mut clip));
        assert_eq!(clip.text(), "https");
    }

    #[test]
    fn dropdown_dismiss_repaints_scrolls_and_navigates_keyboard() {
        let opts: Vec<String> = (0..14).map(|i| format!("Lang {i}")).collect();
        let mut dd = Dropdown::new("lang", opts).with_item_height(21.0);
        let bounds = RectF::new(10.0, 10.0, 180.0, 26.0);
        dd.toggle_open();
        let list = dd.option_list_rect(bounds).expect("open list");
        assert!(list.height <= DROPDOWN_MAX_POPUP_HEIGHT_DIP + 0.1);
        assert!(dd.max_scroll() > 0);
        assert!(dd.handle_wheel(bounds, list.center().x, list.center().y, 2));
        assert_eq!(dd.scroll_offset, 2);

        let (consumed, changed) = dd.handle_key(0x28); // VK_DOWN
        assert!(consumed && !changed);
        let (consumed_enter, changed_enter) = dd.handle_key(0x0D); // VK_RETURN
        assert!(consumed_enter && changed_enter);
        assert!(!dd.open);

        dd.toggle_open();
        let (dismiss_consumed, dismiss_changed) = dd.handle_click(bounds, 500.0, 500.0);
        assert!(dismiss_consumed);
        assert!(!dismiss_changed);
        assert!(!dd.open);
    }

    #[test]
    fn checked_list_box_thumb_drag_and_keyboard_space_toggle() {
        let items: Vec<(String, bool)> = (0..18).map(|i| (format!("Browser {i}"), false)).collect();
        let mut clb = CheckedListBox::new("browsers", items, 5);
        let bounds = RectF::new(0.0, 0.0, 220.0, 100.0);

        let (_, thumb) = clb.scrollbar_rects(bounds).expect("scrollable");
        assert!(clb.handle_pointer_down(bounds, thumb.center().x, thumb.center().y));
        assert!(clb.is_dragging_scrollbar());
        assert!(clb.handle_pointer_move(bounds, thumb.center().x, thumb.center().y + 45.0));
        assert!(clb.scroll_offset > 0);
        assert!(clb.handle_pointer_up());
        assert!(!clb.is_dragging_scrollbar());

        assert!(clb.handle_key(0x28)); // VK_DOWN -> index 1
        assert!(clb.handle_key(0x20)); // VK_SPACE -> toggle index 1
        assert!(clb.items[1].1);
    }

    #[test]
    fn multiline_soft_wraps_long_space_separated_lists_and_navigates() {
        let mut input = TextInput::new("opt_ft_types").with_multiline(true);
        input.set_text(
            "3GP 7Z AAC ACE AIF APK ARJ ASF AVI BIN BZ2 EXE GZ GZIP IMG ISO LZH M4A M4V MKV MOV MP3 MP4 MPA MPE MPEG MPG MSI MSU OGG OGV PDF PLJ PPS PPT PPTX QT R0* R1* RA RAR RM RMVB SEA SIT SITX TAR TIF TIFF TORRENT WAV WEBM WMA WMV XZ Z ZIP",
        );
        let bounds = RectF::new(20.0, 160.0, 604.0, 84.0);
        let pal = ThemePaletteRuntime::from_registry(
            &mhs_storage::ThemeRegistry::default(),
            "Obsidian Dark",
            100,
        );
        let mut dl = DrawList::new();
        input.build_draw_list(bounds, &pal, &mut dl);

        let lines = input.multiline_line_spans();
        assert!(
            lines.len() >= 3,
            "long space-separated extensions must wrap into >=3 visual lines, got {}",
            lines.len()
        );
        assert!(dl.contains_text("3GP 7Z"));
        assert!(dl.contains_text("ZIP"));

        // Clicking on visual row 2 lands inside line index 1, and Up/Down step across wrapped lines
        assert!(input.handle_pointer_down(
            bounds,
            35.0,
            165.0 + MULTILINE_LINE_HEIGHT * 1.4,
            false
        ));
        let row1_cursor = input.cursor();
        assert!(row1_cursor >= lines[1].0 && row1_cursor <= lines[1].1);
        input.move_up(false);
        assert!(input.cursor() <= lines[0].1);

        // GroupBox width heuristic gives full headroom for long uppercase & technical titles
        let title = "GitHub Releases Auto-Updater (sshihabb007/MHS-DOWNLOAD-MANAGER)";
        assert!(approx_segoe_ui_text_width(title, 12.0, false) >= 430.0);
    }
}
