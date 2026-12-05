//! 60fps segment & BitTorrent piece-map bar (`1..=128` HTTP segments and `512`-bucket piece bitmap).

use mhs_core::models::SegmentChunk;

use super::{DrawList, PointF, RectF, ThemeColor};
use crate::theme_runtime::{ColorToken, ThemePaletteRuntime};

/// Maximum supported HTTP dynamic segmentation slices rendered in [`SegmentMapBar`].
pub const MAX_HTTP_SEGMENTS: usize = 128;

/// Fixed BitTorrent piece bitmap resolution matching `ShihabProgressDialog`.
pub const TORRENT_BITMAP_BUCKETS: usize = 512;

/// Visual state for a segment or piece bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SegmentVisualState {
    Idle,
    Active,
    Completed,
    Available,
    Paused,
    Error,
}

impl SegmentVisualState {
    #[inline]
    pub const fn to_color(self) -> ThemeColor {
        match self {
            Self::Completed => ThemeColor::solid(ColorToken::AccentGreen),
            Self::Active => ThemeColor::solid(ColorToken::AccentCyan),
            Self::Available => ThemeColor::with_alpha(ColorToken::AccentPrimary, 0.45),
            Self::Paused => ThemeColor::solid(ColorToken::AccentAmber),
            Self::Error => ThemeColor::solid(ColorToken::AccentRed),
            Self::Idle => ThemeColor::solid(ColorToken::ProgressBarTrack),
        }
    }

    #[inline]
    pub const fn to_http_color(self) -> ThemeColor {
        match self {
            Self::Completed | Self::Active | Self::Available => {
                ThemeColor::solid(ColorToken::SegmentMapFill)
            }
            Self::Paused => ThemeColor::solid(ColorToken::AccentAmber),
            Self::Error => ThemeColor::solid(ColorToken::AccentRed),
            Self::Idle => ThemeColor::solid(ColorToken::ProgressBarTrack),
        }
    }
}

/// BitTorrent piece status mapped into the 512-bucket piece bitmap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum PieceState {
    #[default]
    Missing = 0,
    Active = 1,
    Completed = 2,
    Available = 3,
}

impl From<u8> for PieceState {
    #[inline]
    fn from(v: u8) -> Self {
        match v {
            1 => Self::Active,
            2 => Self::Completed,
            3 => Self::Available,
            _ => Self::Missing,
        }
    }
}

impl PieceState {
    #[inline]
    const fn to_visual_state(self) -> SegmentVisualState {
        match self {
            Self::Missing => SegmentVisualState::Idle,
            Self::Active => SegmentVisualState::Active,
            Self::Completed => SegmentVisualState::Completed,
            Self::Available => SegmentVisualState::Available,
        }
    }
}

/// Non-overlapping computed rectangle for a single segment or merged piece run.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SegmentRect {
    pub rect: RectF,
    pub state: SegmentVisualState,
    pub fill_ratio: f32,
}

/// Retained visualizer for dynamic HTTP segmentation (`1..=128`) and BitTorrent piece bitmaps (`512` buckets).
#[derive(Debug, Clone, Default)]
pub struct SegmentMapBar;

impl SegmentMapBar {
    pub fn new() -> Self {
        Self
    }

    /// Computes strictly bounded, non-overlapping segment rectangles for `1..=128` HTTP segments.
    pub fn compute_http_segment_rects(
        &self,
        bounds: RectF,
        total_bytes: i64,
        segments: &[SegmentChunk],
    ) -> Vec<SegmentRect> {
        let inner = inner_bar_bounds(bounds);
        if inner.width <= 0.0 || inner.height <= 0.0 || segments.is_empty() {
            return Vec::new();
        }

        let count = segments.len().min(MAX_HTTP_SEGMENTS);
        let mut order = [0usize; MAX_HTTP_SEGMENTS];
        for (i, slot) in order.iter_mut().take(count).enumerate() {
            *slot = i;
        }
        order[..count]
            .sort_unstable_by_key(|&i| (segments[i].start_byte, segments[i].segment_index, i));

        let mut out = Vec::with_capacity(count);
        let mut cursor_x = inner.x;
        let max_right = inner.right();
        let has_total = total_bytes > 0;
        let total_f = total_bytes.max(1) as f64;

        for (pos, &seg_idx) in order[..count].iter().enumerate() {
            let seg = &segments[seg_idx];
            let (raw_x0, raw_x1) =
                if has_total && seg.end_byte >= seg.start_byte && seg.start_byte >= 0 {
                    let s_frac = (seg.start_byte as f64 / total_f).clamp(0.0, 1.0);
                    let e_frac =
                        ((seg.end_byte.saturating_add(1)) as f64 / total_f).clamp(0.0, 1.0);
                    (
                        inner.x + (s_frac as f32) * inner.width,
                        inner.x + (e_frac as f32) * inner.width,
                    )
                } else {
                    let f0 = pos as f32 / count as f32;
                    let f1 = (pos + 1) as f32 / count as f32;
                    (inner.x + f0 * inner.width, inner.x + f1 * inner.width)
                };

            let x0 = raw_x0.clamp(cursor_x, max_right);
            let x1 = raw_x1.clamp(x0, max_right);
            cursor_x = x1;

            let span = seg.total_span();
            let ratio = if span > 0 {
                (seg.downloaded_bytes.max(0) as f64 / span as f64).clamp(0.0, 1.0) as f32
            } else if seg.downloaded_bytes > 0 {
                0.5
            } else {
                0.0
            };

            let state = classify_http_segment_state(seg, ratio);
            out.push(SegmentRect {
                rect: RectF::from_ltrb(x0, inner.y, x1, inner.bottom()),
                state,
                fill_ratio: ratio,
            });
        }

        out
    }

    /// Downsamples (or expands) an arbitrary piece slice into a fixed 512-bucket bitmap.
    pub fn downsample_pieces_to_512(pieces: &[PieceState]) -> [PieceState; TORRENT_BITMAP_BUCKETS] {
        let mut buckets = [PieceState::Missing; TORRENT_BITMAP_BUCKETS];
        if pieces.is_empty() {
            return buckets;
        }
        let pc = pieces.len();
        for (b, slot) in buckets.iter_mut().enumerate() {
            let start = (b * pc) / TORRENT_BITMAP_BUCKETS;
            let end = (((b + 1) * pc) / TORRENT_BITMAP_BUCKETS)
                .max(start + 1)
                .min(pc);
            let mut all_done = true;
            let mut any_active = false;
            let mut any_done = false;
            let mut any_avail = false;

            for &st in &pieces[start..end] {
                match st {
                    PieceState::Completed => any_done = true,
                    PieceState::Active => {
                        any_active = true;
                        all_done = false;
                    }
                    PieceState::Available => {
                        any_avail = true;
                        all_done = false;
                    }
                    PieceState::Missing => {
                        all_done = false;
                    }
                }
            }

            *slot = if any_active {
                PieceState::Active
            } else if all_done && any_done {
                PieceState::Completed
            } else if any_done || any_avail {
                PieceState::Available
            } else {
                PieceState::Missing
            };
        }
        buckets
    }

    /// Computes non-overlapping bounded rectangles for the 512-bucket BitTorrent piece bitmap.
    pub fn compute_torrent_bucket_rects(
        &self,
        bounds: RectF,
        pieces: &[PieceState],
    ) -> Vec<SegmentRect> {
        let inner = inner_bar_bounds(bounds);
        if inner.width <= 0.0 || inner.height <= 0.0 || pieces.is_empty() {
            return Vec::new();
        }

        let buckets = Self::downsample_pieces_to_512(pieces);
        let mut out = Vec::with_capacity(TORRENT_BITMAP_BUCKETS);

        let mut run_start = 0usize;
        let mut run_state = buckets[0];
        let mut cursor_x = inner.x;
        let max_right = inner.right();

        for (b, &st) in buckets.iter().enumerate().skip(1) {
            if st != run_state {
                let x0 = cursor_x;
                let x1 = (inner.x + (b as f32 / TORRENT_BITMAP_BUCKETS as f32) * inner.width)
                    .clamp(x0, max_right);
                cursor_x = x1;
                if x1 > x0 {
                    out.push(SegmentRect {
                        rect: RectF::from_ltrb(x0, inner.y, x1, inner.bottom()),
                        state: run_state.to_visual_state(),
                        fill_ratio: if run_state == PieceState::Missing {
                            0.0
                        } else {
                            1.0
                        },
                    });
                }
                run_start = b;
                run_state = st;
            }
        }

        let _ = run_start;
        let x0 = cursor_x;
        if max_right > x0 {
            out.push(SegmentRect {
                rect: RectF::from_ltrb(x0, inner.y, max_right, inner.bottom()),
                state: run_state.to_visual_state(),
                fill_ratio: if run_state == PieceState::Missing {
                    0.0
                } else {
                    1.0
                },
            });
        }

        out
    }

    /// Emits retained `DrawCommand`s for `1..=128` HTTP segments within `bounds`.
    pub fn build_http_draw_list(
        &self,
        bounds: RectF,
        total_bytes: i64,
        segments: &[SegmentChunk],
        _palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) {
        if bounds.width < 2.0 || bounds.height < 2.0 {
            return;
        }
        draw_list.fill_rounded_rect(bounds, 3.0, ColorToken::ProgressBarTrack);
        let seg_rects = self.compute_http_segment_rects(bounds, total_bytes, segments);
        let inner = inner_bar_bounds(bounds);
        draw_list.push_clip(inner);
        for (idx, seg) in seg_rects.iter().enumerate() {
            if seg.rect.width <= 0.0 {
                continue;
            }
            if seg.fill_ratio > 0.0 {
                let fill_w = (seg.rect.width * seg.fill_ratio)
                    .clamp(2.0_f32.min(seg.rect.width), seg.rect.width);
                let fill_rect = RectF::new(seg.rect.x, seg.rect.y, fill_w, seg.rect.height);
                draw_list.fill_rect(fill_rect, seg.state.to_http_color());
            }
            let marker_x = if idx == 0 {
                (seg.rect.x + 0.75).min(inner.right())
            } else {
                seg.rect.x
            };
            draw_list.draw_line(
                PointF::new(marker_x, inner.y),
                PointF::new(marker_x, inner.bottom()),
                1.5,
                ColorToken::SegmentMapMarker,
            );
        }
        draw_list.pop_clip();
        draw_list.stroke_rounded_rect(bounds, 3.0, 1.0, ColorToken::ProgressBarBorder);
    }

    /// Emits retained `DrawCommand`s for the 512-bucket BitTorrent piece bitmap within `bounds`.
    pub fn build_torrent_draw_list(
        &self,
        bounds: RectF,
        pieces: &[PieceState],
        _palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) {
        if bounds.width < 2.0 || bounds.height < 2.0 {
            return;
        }
        draw_list.fill_rounded_rect(bounds, 3.0, ColorToken::ProgressBarTrack);
        let rects = self.compute_torrent_bucket_rects(bounds, pieces);
        draw_list.push_clip(inner_bar_bounds(bounds));
        for br in rects {
            if br.state != SegmentVisualState::Idle && br.rect.width > 0.0 {
                draw_list.fill_rect(br.rect, br.state.to_color());
            }
        }
        draw_list.pop_clip();
        draw_list.stroke_rounded_rect(bounds, 3.0, 1.0, ColorToken::ProgressBarBorder);
    }
}

#[inline]
fn inner_bar_bounds(bounds: RectF) -> RectF {
    if bounds.width > 4.0 && bounds.height > 4.0 {
        bounds.inset(1.0, 1.0)
    } else {
        bounds
    }
}

/// Classifies an HTTP/FTP [`SegmentChunk`]'s `segment_state` label into a [`SegmentVisualState`].
#[inline]
pub fn classify_http_segment_state(seg: &SegmentChunk, ratio: f32) -> SegmentVisualState {
    let norm = seg
        .segment_state
        .trim()
        .trim_end_matches('.')
        .trim()
        .to_ascii_lowercase();
    if ratio >= 0.999 || norm == "completed" || norm == "done" {
        SegmentVisualState::Completed
    } else if norm.contains("error") || norm.contains("disconnect") || norm.contains("failed") {
        SegmentVisualState::Error
    } else if norm == "paused" {
        SegmentVisualState::Paused
    } else if norm.contains("receiving")
        || norm.contains("active")
        || norm.contains("downloading")
        || norm.contains("connecting")
        || ratio > 0.0
    {
        SegmentVisualState::Active
    } else {
        SegmentVisualState::Idle
    }
}
