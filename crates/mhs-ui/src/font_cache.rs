use std::collections::HashMap;

use mhs_core::error::{MhsError, MhsResult};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_ITALIC, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
    DWRITE_PIXEL_GEOMETRY_RGB, DWRITE_READING_DIRECTION_LEFT_TO_RIGHT,
    DWRITE_READING_DIRECTION_RIGHT_TO_LEFT, DWRITE_RENDERING_MODE_CLEARTYPE_NATURAL,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_JUSTIFIED, DWRITE_TEXT_ALIGNMENT_LEADING,
    DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_METRICS, DWRITE_TEXT_RANGE, DWRITE_TRIMMING,
    DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP, DWRITE_WORD_WRAPPING_WRAP,
    IDWriteFactory, IDWriteRenderingParams, IDWriteTextFormat, IDWriteTextLayout,
};
use windows::core::{PCWSTR, w};

use crate::d2d_device::D2dDeviceManager;

/// Preferred Windows 11 UI font family.
pub const FONT_FAMILY_SEGOE_UI_VARIABLE: &str = "Segoe UI Variable Text";
/// Fallback UI font family available on Windows 10 and Server.
pub const FONT_FAMILY_SEGOE_UI: &str = "Segoe UI";

/// Horizontal text alignment mapped onto `DWRITE_TEXT_ALIGNMENT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TextAlignment {
    #[default]
    Leading,
    Center,
    Trailing,
    Justified,
}

/// Text formatting parameters used to resolve cached `IDWriteTextFormat` objects.
#[derive(Debug, Clone, PartialEq)]
pub struct TextStyle {
    /// Font family name; when empty, [`FontCache`] resolves `Segoe UI Variable Text` or `Segoe UI`.
    pub font_family: String,
    /// Font size in DIPs.
    pub font_size: f32,
    /// CSS/DirectWrite weight (`100..=999`, default `400`).
    pub weight: u16,
    /// Italic slant flag.
    pub italic: bool,
    /// Horizontal paragraph alignment.
    pub alignment: TextAlignment,
    /// Explicit RTL reading direction override (auto-enabled when Arabic/Hebrew bidi text is detected).
    pub rtl: bool,
    /// Wraps lines within `max_width` when `true`, otherwise disables wrapping.
    pub word_wrapping: bool,
    /// Adds character-granularity `...` trimming when `true`.
    pub trim_ellipsis: bool,
    /// Optional UTF-16 character index to underline (mnemonic accelerator cue).
    pub underline_char: Option<u32>,
}

impl Default for TextStyle {
    fn default() -> Self {
        Self {
            font_family: String::new(),
            font_size: 13.0,
            weight: 400,
            italic: false,
            alignment: TextAlignment::Leading,
            rtl: false,
            word_wrapping: false,
            trim_ellipsis: false,
            underline_char: None,
        }
    }
}

/// Measured DirectWrite layout metrics returned by [`FontCache::measure_text`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextMetrics {
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub width_including_trailing_whitespace: f32,
    pub height: f32,
    pub layout_width: f32,
    pub layout_height: f32,
    pub line_count: u32,
    pub max_bidi_reordering_depth: u32,
    pub is_rtl: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TextFormatKey {
    font_family: String,
    size_tenths: u32,
    weight: u16,
    italic: bool,
    alignment: TextAlignment,
    rtl: bool,
}

/// DirectWrite `IDWriteTextFormat` cache supporting ClearType rendering, Segoe UI Variable /
/// Segoe UI fallback, UTF-16 complex script shaping (Bengali/CJK/Indic), and RTL bidi detection.
pub struct FontCache {
    factory: IDWriteFactory,
    default_family: String,
    formats: HashMap<TextFormatKey, IDWriteTextFormat>,
}

impl FontCache {
    /// Creates a [`FontCache`] from an existing [`IDWriteFactory`], probing system fonts for
    /// `Segoe UI Variable Text` with automatic fallback to `Segoe UI`.
    pub fn new(factory: IDWriteFactory) -> Self {
        let default_family = if system_font_exists(&factory, FONT_FAMILY_SEGOE_UI_VARIABLE) {
            FONT_FAMILY_SEGOE_UI_VARIABLE.to_string()
        } else {
            FONT_FAMILY_SEGOE_UI.to_string()
        };
        Self {
            factory,
            default_family,
            formats: HashMap::new(),
        }
    }

    /// Creates a [`FontCache`] sharing the [`IDWriteFactory`] owned by `manager`.
    pub fn from_device(manager: &D2dDeviceManager) -> Self {
        Self::new(manager.dwrite_factory().clone())
    }

    /// Returns the resolved primary UI font family (`Segoe UI Variable Text` or `Segoe UI`).
    pub fn default_family(&self) -> &str {
        &self.default_family
    }

    /// Returns the number of cached `IDWriteTextFormat` instances.
    pub fn format_cache_len(&self) -> usize {
        self.formats.len()
    }

    /// Clears cached `IDWriteTextFormat` instances (DirectWrite formats are device-independent,
    /// so clearing is only needed if configuration/locale changes).
    pub fn clear(&mut self) {
        self.formats.clear();
    }

    /// Creates ClearType RGB natural rendering params suitable for `ID2D1DeviceContext`.
    pub fn create_cleartype_rendering_params(&self) -> MhsResult<IDWriteRenderingParams> {
        let params = unsafe {
            self.factory.CreateCustomRenderingParams(
                1.8,
                0.5,
                1.0,
                DWRITE_PIXEL_GEOMETRY_RGB,
                DWRITE_RENDERING_MODE_CLEARTYPE_NATURAL,
            )
        };
        match params {
            Ok(p) => Ok(p),
            Err(_) => unsafe { self.factory.CreateRenderingParams() }
                .map_err(|e| MhsError::Internal(format!("CreateRenderingParams failed: {e}"))),
        }
    }

    /// Retrieves or builds a cached [`IDWriteTextFormat`] for `style` and `effective_rtl`.
    pub fn get_or_create_format(
        &mut self,
        style: &TextStyle,
        effective_rtl: bool,
    ) -> MhsResult<IDWriteTextFormat> {
        let family = if style.font_family.trim().is_empty() {
            self.default_family.as_str()
        } else {
            style.font_family.trim()
        };
        let clamped_size = if style.font_size.is_finite() && style.font_size >= 1.0 {
            style.font_size
        } else {
            13.0
        };
        let size_tenths = (clamped_size * 10.0).round().max(10.0) as u32;
        let weight = style.weight.clamp(1, 999);

        let key = TextFormatKey {
            font_family: family.to_string(),
            size_tenths,
            weight,
            italic: style.italic,
            alignment: style.alignment,
            rtl: effective_rtl,
        };

        if let Some(existing) = self.formats.get(&key) {
            return Ok(existing.clone());
        }

        let family_wide = to_wide_null(family);
        let font_style = if style.italic {
            DWRITE_FONT_STYLE_ITALIC
        } else {
            DWRITE_FONT_STYLE_NORMAL
        };
        let format = unsafe {
            self.factory.CreateTextFormat(
                PCWSTR(family_wide.as_ptr()),
                None,
                DWRITE_FONT_WEIGHT(i32::from(weight)),
                font_style,
                DWRITE_FONT_STRETCH_NORMAL,
                clamped_size,
                w!(""),
            )
        }
        .map_err(|e| MhsError::Internal(format!("CreateTextFormat({family}) failed: {e}")))?;

        let dwrite_align = match style.alignment {
            TextAlignment::Leading => DWRITE_TEXT_ALIGNMENT_LEADING,
            TextAlignment::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
            TextAlignment::Trailing => DWRITE_TEXT_ALIGNMENT_TRAILING,
            TextAlignment::Justified => DWRITE_TEXT_ALIGNMENT_JUSTIFIED,
        };
        unsafe {
            format
                .SetTextAlignment(dwrite_align)
                .map_err(|e| MhsError::Internal(format!("SetTextAlignment failed: {e}")))?;
            format
                .SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)
                .map_err(|e| MhsError::Internal(format!("SetParagraphAlignment failed: {e}")))?;
            format
                .SetReadingDirection(if effective_rtl {
                    DWRITE_READING_DIRECTION_RIGHT_TO_LEFT
                } else {
                    DWRITE_READING_DIRECTION_LEFT_TO_RIGHT
                })
                .map_err(|e| MhsError::Internal(format!("SetReadingDirection failed: {e}")))?;
        }

        self.formats.insert(key, format.clone());
        Ok(format)
    }

    /// Creates a DirectWrite [`IDWriteTextLayout`] for `text` using UTF-16 encoding and automatic
    /// RTL detection for Arabic/Hebrew bidi scripts.
    pub fn create_text_layout(
        &mut self,
        text: &str,
        style: &TextStyle,
        max_width: f32,
        max_height: f32,
    ) -> MhsResult<IDWriteTextLayout> {
        let effective_rtl = style.rtl || contains_rtl_script(text);
        let format = self.get_or_create_format(style, effective_rtl)?;

        let safe_w = sanitize_layout_extent(max_width);
        let safe_h = sanitize_layout_extent(max_height);
        let utf16: Vec<u16> = text.encode_utf16().collect();

        let layout = unsafe {
            self.factory
                .CreateTextLayout(&utf16, &format, safe_w, safe_h)
        }
        .map_err(|e| MhsError::Internal(format!("CreateTextLayout failed: {e}")))?;

        unsafe {
            layout
                .SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR)
                .map_err(|e| MhsError::Internal(format!("layout SetParagraphAlignment: {e}")))?;
            layout
                .SetReadingDirection(if effective_rtl {
                    DWRITE_READING_DIRECTION_RIGHT_TO_LEFT
                } else {
                    DWRITE_READING_DIRECTION_LEFT_TO_RIGHT
                })
                .map_err(|e| MhsError::Internal(format!("layout SetReadingDirection: {e}")))?;
            layout
                .SetWordWrapping(if style.word_wrapping {
                    DWRITE_WORD_WRAPPING_WRAP
                } else {
                    DWRITE_WORD_WRAPPING_NO_WRAP
                })
                .map_err(|e| MhsError::Internal(format!("layout SetWordWrapping: {e}")))?;

            if style.trim_ellipsis {
                let sign = self
                    .factory
                    .CreateEllipsisTrimmingSign(&format)
                    .map_err(|e| {
                        MhsError::Internal(format!("CreateEllipsisTrimmingSign failed: {e}"))
                    })?;
                let trimming = DWRITE_TRIMMING {
                    granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                    delimiter: 0,
                    delimiterCount: 0,
                };
                layout
                    .SetTrimming(&trimming, Some(&sign))
                    .map_err(|e| MhsError::Internal(format!("layout SetTrimming: {e}")))?;
            }

            if let Some(pos) = style.underline_char
                && (pos as usize) < utf16.len()
            {
                layout
                    .SetUnderline(
                        true,
                        DWRITE_TEXT_RANGE {
                            startPosition: pos,
                            length: 1,
                        },
                    )
                    .map_err(|e| MhsError::Internal(format!("layout SetUnderline: {e}")))?;
            }
        }

        Ok(layout)
    }

    /// Shapes `text` with DirectWrite and returns its measured [`TextMetrics`].
    pub fn measure_text(
        &mut self,
        text: &str,
        style: &TextStyle,
        max_width: f32,
    ) -> MhsResult<TextMetrics> {
        let effective_rtl = style.rtl || contains_rtl_script(text);
        let layout = self.create_text_layout(text, style, max_width, 100_000.0)?;
        let mut raw = DWRITE_TEXT_METRICS::default();
        unsafe { layout.GetMetrics(&mut raw) }.map_err(|e| {
            MhsError::Internal(format!("IDWriteTextLayout::GetMetrics failed: {e}"))
        })?;

        Ok(TextMetrics {
            left: raw.left,
            top: raw.top,
            width: raw.width,
            width_including_trailing_whitespace: raw.widthIncludingTrailingWhitespace,
            height: raw.height,
            layout_width: raw.layoutWidth,
            layout_height: raw.layoutHeight,
            line_count: raw.lineCount,
            max_bidi_reordering_depth: raw.maxBidiReorderingDepth,
            is_rtl: effective_rtl,
        })
    }
}

/// Returns `true` when `text` contains Arabic, Hebrew, Syriac, Thaana, NKo, or RLM RTL characters.
pub fn contains_rtl_script(text: &str) -> bool {
    text.chars().any(|ch| {
        let cp = ch as u32;
        matches!(
            cp,
            0x0590..=0x05FF
                | 0x0600..=0x06FF
                | 0x0700..=0x07BF
                | 0x07C0..=0x07FF
                | 0x08A0..=0x08FF
                | 0x200F
                | 0xFB1D..=0xFB4F
                | 0xFB50..=0xFDFF
                | 0xFE70..=0xFEFF
        )
    })
}

fn sanitize_layout_extent(v: f32) -> f32 {
    if v.is_finite() && v > 0.0 {
        v.min(100_000.0)
    } else {
        100_000.0
    }
}

pub(crate) fn to_wide_null(s: &str) -> Vec<u16> {
    let mut wide: Vec<u16> = s.encode_utf16().filter(|&u| u != 0).collect();
    wide.push(0);
    wide
}

fn system_font_exists(factory: &IDWriteFactory, family: &str) -> bool {
    let mut collection = None;
    if unsafe { factory.GetSystemFontCollection(&mut collection, false) }.is_err() {
        return false;
    }
    let Some(collection) = collection else {
        return false;
    };
    let wide = to_wide_null(family);
    let mut index = 0u32;
    let mut exists = windows::core::BOOL(0);
    unsafe {
        if collection
            .FindFamilyName(PCWSTR(wide.as_ptr()), &mut index, &mut exists)
            .is_ok()
        {
            exists.as_bool()
        } else {
            false
        }
    }
}
