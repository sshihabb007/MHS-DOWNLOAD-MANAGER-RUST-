//! Left transfers sidebar (`TransfersSidebar`) with 11 v1.2.4 filter pills & `LocalStorageCard`.

use mhs_app::{DownloadRowView, UiSnapshot};
use mhs_core::error::MhsResult;
use mhs_core::models::DownloadStatus;
use taffy::{Dimension, FlexDirection, LengthPercentage, NodeId, Style};

use super::layout::{Hitbox, TaffyLayoutEngine, hit_test};
use super::uia::{UiaControlType, UiaNodeInfo};
use super::{DrawList, PointF, RectF, TextDrawStyle};
use crate::font_cache::TextAlignment;
use crate::theme_runtime::{ColorToken, ThemePaletteRuntime};

const PILL_HEIGHT: f32 = 30.0;
const PILL_GAP: f32 = 4.0;
const STORAGE_CARD_OUTER_HEIGHT: f32 = 92.0;

/// All 11 filter/category pills in [`TransfersSidebar`] matching v1.2.4 `ShihabTransfersNavControl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum SidebarFilterId {
    AllDownloads = 0,
    Downloading = 1,
    Completed = 2,
    Paused = 3,
    Scheduled = 4,
    Video = 5,
    Audio = 6,
    Documents = 7,
    Compressed = 8,
    Programs = 9,
    Torrents = 10,
}

impl SidebarFilterId {
    pub const ALL: [Self; 11] = [
        Self::AllDownloads,
        Self::Downloading,
        Self::Completed,
        Self::Paused,
        Self::Scheduled,
        Self::Video,
        Self::Audio,
        Self::Documents,
        Self::Compressed,
        Self::Programs,
        Self::Torrents,
    ];

    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::AllDownloads => "All Downloads",
            Self::Downloading => "Downloading",
            Self::Completed => "Completed",
            Self::Paused => "Paused",
            Self::Scheduled => "Scheduled",
            Self::Video => "Video",
            Self::Audio => "Audio",
            Self::Documents => "Documents",
            Self::Compressed => "Compressed",
            Self::Programs => "Programs",
            Self::Torrents => "Torrents",
        }
    }

    #[inline]
    pub const fn automation_id(self) -> &'static str {
        match self {
            Self::AllDownloads => "sidebar_all_downloads",
            Self::Downloading => "sidebar_downloading",
            Self::Completed => "sidebar_completed",
            Self::Paused => "sidebar_paused",
            Self::Scheduled => "sidebar_scheduled",
            Self::Video => "sidebar_video",
            Self::Audio => "sidebar_audio",
            Self::Documents => "sidebar_documents",
            Self::Compressed => "sidebar_compressed",
            Self::Programs => "sidebar_programs",
            Self::Torrents => "sidebar_torrents",
        }
    }

    /// Returns `true` when `row` matches this sidebar filter pill (v1.2.4 `MatchesShihabTreeAndSearch`).
    pub fn matches_row(self, row: &DownloadRowView) -> bool {
        let is_done = row.status == DownloadStatus::Completed;
        let is_live = row.is_active
            || matches!(
                row.status,
                DownloadStatus::Downloading
                    | DownloadStatus::Connecting
                    | DownloadStatus::Rebuilding
            );
        match self {
            Self::AllDownloads => true,
            Self::Downloading => is_live,
            Self::Completed => is_done,
            Self::Paused => {
                !is_done
                    && !is_live
                    && matches!(
                        row.status,
                        DownloadStatus::Paused | DownloadStatus::WaitingRefresh
                    )
            }
            Self::Scheduled => {
                !is_done
                    && (!row.queue_name.trim().is_empty() || row.status == DownloadStatus::Queued)
            }
            Self::Video => row.category_name.eq_ignore_ascii_case("Video"),
            Self::Audio => {
                row.category_name.eq_ignore_ascii_case("Audio")
                    || row.category_name.eq_ignore_ascii_case("Music")
            }
            Self::Documents => row.category_name.eq_ignore_ascii_case("Documents"),
            Self::Compressed => {
                row.category_name.eq_ignore_ascii_case("Compressed")
                    || row.category_name.eq_ignore_ascii_case("Archive")
                    || row.category_name.eq_ignore_ascii_case("Archives")
            }
            Self::Programs => row.category_name.eq_ignore_ascii_case("Programs"),
            Self::Torrents => row.is_torrent || row.category_name.eq_ignore_ascii_case("Torrents"),
        }
    }
}

/// Interactive hit targets within [`TransfersSidebar`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SidebarHit {
    Filter(SidebarFilterId),
    StorageSpeedToggle,
}

/// Bottom-docked local disk usage & speed-limit quick-toggle card (`92` DIP tall).
#[derive(Debug, Clone, PartialEq)]
pub struct LocalStorageCard {
    pub used_bytes: u64,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub speed_label: String,
    pub outer_rect: RectF,
    pub card_rect: RectF,
    pub progress_rect: RectF,
    pub speed_toggle_rect: RectF,
}

impl Default for LocalStorageCard {
    fn default() -> Self {
        Self {
            used_bytes: 0,
            total_bytes: 0,
            free_bytes: 0,
            speed_label: "Speed: Unlimited".to_string(),
            outer_rect: RectF::default(),
            card_rect: RectF::default(),
            progress_rect: RectF::default(),
            speed_toggle_rect: RectF::default(),
        }
    }
}

impl LocalStorageCard {
    #[inline]
    pub fn usage_ratio(&self) -> f32 {
        if self.total_bytes == 0 {
            0.0
        } else {
            (self.used_bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0) as f32
        }
    }
}

/// Left navigation sidebar (`224` DIP) laid out via `taffy` with 11 filter pills and [`LocalStorageCard`].
#[derive(Debug)]
pub struct TransfersSidebar {
    active_filter: SidebarFilterId,
    hovered: Option<SidebarHit>,
    counts: [usize; 11],
    storage: LocalStorageCard,
    engine: TaffyLayoutEngine,
    header_rect: RectF,
    list_viewport_rect: RectF,
    scroll_offset_y: f32,
    max_scroll_y: f32,
    language_code: String,
    rtl: bool,
    pill_rects: Vec<(SidebarFilterId, RectF)>,
    hitboxes: Vec<Hitbox<SidebarHit>>,
    last_layout_key: Option<(RectF, u32, u32)>,
}

impl Default for TransfersSidebar {
    fn default() -> Self {
        Self::new()
    }
}

impl TransfersSidebar {
    pub fn new() -> Self {
        Self {
            active_filter: SidebarFilterId::AllDownloads,
            hovered: None,
            counts: [0; 11],
            storage: LocalStorageCard::default(),
            engine: TaffyLayoutEngine::new(),
            header_rect: RectF::default(),
            list_viewport_rect: RectF::default(),
            scroll_offset_y: 0.0,
            max_scroll_y: 0.0,
            language_code: "en".to_string(),
            rtl: false,
            pill_rects: Vec::with_capacity(11),
            hitboxes: Vec::with_capacity(12),
            last_layout_key: None,
        }
    }

    pub fn set_language(&mut self, lang_code: &str) {
        self.language_code = lang_code.to_string();
        self.rtl = crate::i18n::is_rtl(lang_code);
    }

    #[inline]
    pub fn is_rtl(&self) -> bool {
        self.rtl
    }

    #[inline]
    pub fn scroll_offset_y(&self) -> f32 {
        self.scroll_offset_y
    }

    #[inline]
    pub fn max_scroll_y(&self) -> f32 {
        self.max_scroll_y
    }

    /// Scrolls the sidebar filter pill list vertically by `delta_px` (positive = scroll down).
    pub fn scroll_by(&mut self, delta_px: f32) -> bool {
        if !delta_px.is_finite() || self.max_scroll_y <= 0.0 {
            return false;
        }
        let next = (self.scroll_offset_y + delta_px).clamp(0.0, self.max_scroll_y);
        if (next - self.scroll_offset_y).abs() > 0.01 {
            self.scroll_offset_y = next;
            self.last_layout_key = None;
            true
        } else {
            false
        }
    }

    /// Handles mouse-wheel scroll (`delta_lines > 0` scrolls down).
    pub fn handle_wheel(&mut self, delta_lines: f32) -> bool {
        self.scroll_by(delta_lines * (PILL_HEIGHT + PILL_GAP))
    }

    #[inline]
    pub fn active_filter(&self) -> SidebarFilterId {
        self.active_filter
    }

    #[inline]
    pub fn set_active_filter(&mut self, filter: SidebarFilterId) {
        self.active_filter = filter;
    }

    #[inline]
    pub fn set_hovered(&mut self, hit: Option<SidebarHit>) {
        self.hovered = hit;
    }

    #[inline]
    pub fn set_count(&mut self, filter: SidebarFilterId, count: usize) {
        self.counts[filter as usize] = count;
    }

    #[inline]
    pub fn count(&self, filter: SidebarFilterId) -> usize {
        self.counts[filter as usize]
    }

    pub fn update_counts_from_rows(&mut self, rows: &[DownloadRowView]) {
        let mut next = [0usize; 11];
        next[SidebarFilterId::AllDownloads as usize] = rows.len();
        for row in rows {
            for filter in SidebarFilterId::ALL.into_iter().skip(1) {
                if filter.matches_row(row) {
                    next[filter as usize] += 1;
                }
            }
        }
        self.counts = next;
    }

    pub fn update_from_snapshot(&mut self, snapshot: &UiSnapshot) {
        self.update_from_snapshot_with_unit(snapshot, false);
    }

    pub fn update_from_snapshot_with_unit(&mut self, snapshot: &UiSnapshot, use_bits: bool) {
        self.update_counts_from_rows(&snapshot.items);
        if snapshot.items.is_empty() && snapshot.total_count > 0 {
            self.counts[SidebarFilterId::AllDownloads as usize] = snapshot.total_count;
            self.counts[SidebarFilterId::Downloading as usize] = snapshot.active_count;
            self.counts[SidebarFilterId::Completed as usize] = snapshot.completed_count;
            self.counts[SidebarFilterId::Paused as usize] = snapshot.paused_count;
            self.counts[SidebarFilterId::Scheduled as usize] = snapshot.queued_count;
        }
        if snapshot.free_disk_bytes >= 0 {
            self.storage.free_bytes = snapshot.free_disk_bytes as u64;
            if self.storage.total_bytes >= self.storage.free_bytes && self.storage.total_bytes > 0 {
                self.storage.used_bytes = self.storage.total_bytes - self.storage.free_bytes;
            }
        }
        self.storage.speed_label = format_sidebar_speed_cap(
            snapshot.speed_limit_enabled,
            snapshot.speed_limit_kbps,
            use_bits,
        );
    }

    pub fn set_storage_stats(
        &mut self,
        used_bytes: u64,
        total_bytes: u64,
        free_bytes: u64,
        speed_label: impl Into<String>,
    ) {
        self.storage.used_bytes = used_bytes;
        self.storage.total_bytes = total_bytes;
        self.storage.free_bytes = free_bytes;
        self.storage.speed_label = speed_label.into();
    }

    pub fn update_storage_totals(&mut self, used_bytes: u64, total_bytes: u64, free_bytes: u64) {
        self.storage.used_bytes = used_bytes;
        self.storage.total_bytes = total_bytes;
        self.storage.free_bytes = free_bytes;
    }

    #[inline]
    pub fn storage_card(&self) -> &LocalStorageCard {
        &self.storage
    }

    #[inline]
    pub fn pill_rects(&self) -> &[(SidebarFilterId, RectF)] {
        &self.pill_rects
    }

    #[inline]
    pub fn hitboxes(&self) -> &[Hitbox<SidebarHit>] {
        &self.hitboxes
    }

    #[inline]
    pub fn hit_test(&self, x: f32, y: f32) -> Option<SidebarHit> {
        hit_test(&self.hitboxes, x, y)
    }

    pub fn layout(&mut self, bounds: RectF, scale: f32) -> MhsResult<()> {
        let scale_key = (scale * 1000.0).round() as u32;
        let scroll_key = (self.scroll_offset_y * 10.0).round() as u32;
        if self.last_layout_key == Some((bounds, scale_key, scroll_key))
            && self.pill_rects.len() == 11
        {
            return Ok(());
        }

        self.engine.clear();
        self.pill_rects.clear();
        self.hitboxes.clear();

        if bounds.width < 16.0 || bounds.height < 40.0 {
            self.header_rect = RectF::default();
            self.list_viewport_rect = RectF::default();
            self.max_scroll_y = 0.0;
            self.scroll_offset_y = 0.0;
            self.storage.outer_rect = RectF::default();
            self.storage.card_rect = RectF::default();
            self.storage.progress_rect = RectF::default();
            self.storage.speed_toggle_rect = RectF::default();
            self.last_layout_key = Some((bounds, scale_key, 0));
            return Ok(());
        }

        // Heading sits in the top 36 DIP (34 + 4 gap puts first nav pill at y + 38, matching C# 36 + 2).
        let header_node = self.engine.new_leaf(Style {
            size: taffy::Size {
                width: Dimension::Percent(1.0),
                height: Dimension::Length(34.0),
            },
            flex_shrink: 0.0,
            ..Default::default()
        })?;

        let mut pill_nodes: Vec<NodeId> = Vec::with_capacity(11);
        for _ in SidebarFilterId::ALL {
            pill_nodes.push(self.engine.new_leaf(Style {
                size: taffy::Size {
                    width: Dimension::Percent(1.0),
                    height: Dimension::Length(PILL_HEIGHT),
                },
                margin: taffy::Rect {
                    left: taffy::LengthPercentageAuto::Length(10.0),
                    right: taffy::LengthPercentageAuto::Length(11.0),
                    top: taffy::LengthPercentageAuto::Length(0.0),
                    bottom: taffy::LengthPercentageAuto::Length(0.0),
                },
                flex_shrink: 0.0,
                ..Default::default()
            })?);
        }

        let spacer_node = self.engine.new_leaf(Style {
            flex_grow: 1.0,
            flex_shrink: 1.0,
            ..Default::default()
        })?;

        let card_node = self.engine.new_leaf(Style {
            size: taffy::Size {
                width: Dimension::Percent(1.0),
                height: Dimension::Length(STORAGE_CARD_OUTER_HEIGHT),
            },
            flex_shrink: 0.0,
            ..Default::default()
        })?;

        let mut children = Vec::with_capacity(14);
        children.push(header_node);
        children.extend_from_slice(&pill_nodes);
        children.push(spacer_node);
        children.push(card_node);

        let root = self.engine.new_with_children(
            Style {
                flex_direction: FlexDirection::Column,
                gap: taffy::Size {
                    width: LengthPercentage::Length(0.0),
                    height: LengthPercentage::Length(PILL_GAP),
                },
                size: taffy::Size {
                    width: Dimension::Length(bounds.width),
                    height: Dimension::Length(bounds.height),
                },
                ..Default::default()
            },
            &children,
        )?;

        self.engine
            .compute_layout(root, bounds.width, bounds.height)?;
        self.header_rect = self
            .engine
            .node_rect_at(header_node, bounds.x, bounds.y, scale)?;

        let card_y = (bounds.bottom() - STORAGE_CARD_OUTER_HEIGHT).max(bounds.y + 38.0);
        let storage_outer = RectF::new(
            bounds.x,
            card_y,
            (bounds.width - 1.0).max(0.0),
            (bounds.bottom() - card_y).max(0.0),
        );
        self.storage.outer_rect = storage_outer;

        let list_top = bounds.y + 38.0;
        let list_bottom = (storage_outer.y - 2.0).max(list_top);
        self.list_viewport_rect = RectF::from_ltrb(
            bounds.x,
            list_top,
            (bounds.right() - 1.0).max(bounds.x),
            list_bottom,
        );

        let total_pills_h =
            (SidebarFilterId::ALL.len() as f32) * (PILL_HEIGHT + PILL_GAP) - PILL_GAP;
        self.max_scroll_y = (total_pills_h - self.list_viewport_rect.height).max(0.0);
        self.scroll_offset_y = self.scroll_offset_y.clamp(0.0, self.max_scroll_y);

        let sb_pad = if self.max_scroll_y > 0.5 { 6.0 } else { 0.0 };
        let clamped_w = (bounds.width - 21.0 - sb_pad).max(24.0);
        for (idx, filter) in SidebarFilterId::ALL.into_iter().enumerate() {
            let y = list_top + (idx as f32) * (PILL_HEIGHT + PILL_GAP) - self.scroll_offset_y;
            let pill_rect = RectF::new(bounds.x + 10.0, y, clamped_w, PILL_HEIGHT);
            self.pill_rects.push((filter, pill_rect));
            let vis_top = pill_rect.y.max(self.list_viewport_rect.y);
            let vis_bot = pill_rect.bottom().min(self.list_viewport_rect.bottom());
            if vis_bot > vis_top + 1.0 {
                let hit_rect = RectF::from_ltrb(pill_rect.x, vis_top, pill_rect.right(), vis_bot);
                self.hitboxes
                    .push(Hitbox::new(hit_rect, SidebarHit::Filter(filter)));
            }
        }

        let inner_card = RectF::new(
            storage_outer.x + 10.0,
            storage_outer.y + 4.0,
            (bounds.width - 21.0).max(20.0),
            (storage_outer.height - 14.0).max(20.0),
        );
        self.storage.card_rect = inner_card;
        self.storage.progress_rect = RectF::new(
            inner_card.x + 10.0,
            inner_card.y + 34.0,
            (inner_card.width - 20.0).max(16.0),
            5.0,
        );
        let speed_w = (inner_card.width * 0.54)
            .max(76.0)
            .min((inner_card.width - 20.0).max(0.0));
        self.storage.speed_toggle_rect = RectF::new(
            (inner_card.right() - speed_w - 8.0).max(inner_card.x + 8.0),
            (inner_card.bottom() - 23.0).max(inner_card.y + 44.0),
            speed_w,
            17.0,
        );
        self.hitboxes.push(Hitbox::new(
            self.storage.speed_toggle_rect,
            SidebarHit::StorageSpeedToggle,
        ));

        let final_scroll_key = (self.scroll_offset_y * 10.0).round() as u32;
        self.last_layout_key = Some((bounds, scale_key, final_scroll_key));
        Ok(())
    }

    pub fn build_draw_list(
        &mut self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) -> MhsResult<()> {
        self.layout(bounds, palette.scale_factor())?;
        if bounds.width < 16.0 || bounds.height < 40.0 {
            return Ok(());
        }

        draw_list.fill_rect(bounds, ColorToken::BackgroundSidebar);
        draw_list.draw_line(
            PointF::new(bounds.right() - 0.5, bounds.y),
            PointF::new(bounds.right() - 0.5, bounds.bottom()),
            1.0,
            ColorToken::SidebarDivider,
        );

        let text_align = if self.rtl {
            TextAlignment::Trailing
        } else {
            TextAlignment::Leading
        };
        let heading = crate::i18n::translate_ui(&self.language_code, "TRANSFERS");
        draw_list.draw_text(
            RectF::new(
                bounds.x + 16.0,
                bounds.y + 11.0,
                (bounds.width - 25.0).max(16.0),
                20.0,
            ),
            &heading,
            TextDrawStyle::default()
                .with_size(10.4)
                .with_weight(700)
                .with_alignment(text_align),
            ColorToken::SidebarHeadingText,
        );

        if self.list_viewport_rect.height > 4.0 {
            draw_list.push_clip(self.list_viewport_rect);
            for (filter, rect) in &self.pill_rects {
                if rect.bottom() < self.list_viewport_rect.y
                    || rect.y > self.list_viewport_rect.bottom()
                {
                    continue;
                }
                let active = *filter == self.active_filter;
                let hovered = self.hovered == Some(SidebarHit::Filter(*filter)) && !active;

                if active {
                    draw_list.fill_rounded_rect(*rect, 7.0, ColorToken::AccentPrimary);
                } else if hovered {
                    draw_list.fill_rounded_rect(*rect, 7.0, ColorToken::BackgroundCard);
                }

                let fg = if active {
                    ColorToken::CloseTextHot
                } else if hovered {
                    ColorToken::TextPrimary
                } else {
                    ColorToken::TextSecondary
                };

                let title_rect = RectF::from_ltrb(
                    rect.x + 12.0,
                    rect.y,
                    (rect.right() - 8.0).max(rect.x + 14.0),
                    rect.bottom(),
                );
                let pill_label = crate::i18n::translate_ui(&self.language_code, filter.label());
                draw_list.draw_text_fmt(
                    title_rect,
                    TextDrawStyle::default()
                        .with_size(12.1)
                        .with_weight(if active { 700 } else { 400 })
                        .with_alignment(text_align),
                    fg,
                    format_args!("{} ({})", pill_label, self.count(*filter)),
                );
            }

            if self.max_scroll_y > 0.5 && self.list_viewport_rect.height > 20.0 {
                let total_h =
                    (SidebarFilterId::ALL.len() as f32) * (PILL_HEIGHT + PILL_GAP) - PILL_GAP;
                let thumb_h = ((self.list_viewport_rect.height / total_h.max(1.0))
                    * self.list_viewport_rect.height)
                    .clamp(18.0, self.list_viewport_rect.height - 4.0);
                let travel = (self.list_viewport_rect.height - thumb_h - 4.0).max(0.0);
                let frac = (self.scroll_offset_y / self.max_scroll_y).clamp(0.0, 1.0);
                let thumb = RectF::new(
                    self.list_viewport_rect.right() - 6.0,
                    self.list_viewport_rect.y + 2.0 + frac * travel,
                    4.0,
                    thumb_h,
                );
                draw_list.fill_rounded_rect(thumb, 2.0, ColorToken::SectionDivider);
            }
            draw_list.pop_clip();
        }

        // LocalStorageCard (92 DIP outer card at bottom of sidebar)
        let card = &self.storage;
        if card.card_rect.height >= 40.0 {
            draw_list.fill_rect(card.outer_rect, ColorToken::StorageCardOuterBg);
            draw_list.fill_rounded_rect(card.card_rect, 9.0, ColorToken::StorageCardFill);
            draw_list.stroke_rounded_rect(card.card_rect, 9.0, 1.0, ColorToken::StorageCardBorder);

            let badge_w = 82.0f32.min((card.card_rect.width - 82.0).max(30.0));
            let cap_badge_rect = RectF::new(
                (card.card_rect.right() - badge_w - 8.0).max(card.card_rect.x + 8.0),
                card.card_rect.y + 8.0,
                badge_w,
                18.0,
            );
            let title_rect = RectF::from_ltrb(
                card.card_rect.x + 10.0,
                card.card_rect.y + 8.0,
                (cap_badge_rect.x - 4.0).max(card.card_rect.x + 20.0),
                card.card_rect.y + 26.0,
            );

            let storage_title = crate::i18n::translate_ui(&self.language_code, "Local Storage");
            draw_list.draw_text(
                title_rect,
                &storage_title,
                TextDrawStyle::default()
                    .with_size(10.8)
                    .with_weight(700)
                    .with_alignment(TextAlignment::Leading),
                ColorToken::TextPrimary,
            );
            draw_list.fill_rounded_rect(cap_badge_rect, 5.0, ColorToken::StorageCapBadgeFill);
            if card.total_bytes > 0 {
                let used_gb = card.used_bytes as f64 / 1_073_741_824.0;
                let total_gb = card.total_bytes as f64 / 1_073_741_824.0;
                draw_list.draw_text_fmt(
                    cap_badge_rect,
                    TextDrawStyle::default()
                        .with_size(10.0)
                        .with_weight(400)
                        .with_alignment(TextAlignment::Center),
                    ColorToken::StorageCapBadgeText,
                    format_args!("{used_gb:.1} / {total_gb:.0} GB"),
                );
            } else {
                draw_list.draw_text(
                    cap_badge_rect,
                    "-- / -- GB",
                    TextDrawStyle::default()
                        .with_size(10.0)
                        .with_weight(400)
                        .with_alignment(TextAlignment::Center),
                    ColorToken::StorageCapBadgeText,
                );
            }

            // Disk usage progress track + fill (5 DIP tall, 2 DIP radius)
            draw_list.fill_rounded_rect(card.progress_rect, 2.0, ColorToken::StorageTrackBg);
            let ratio = card.usage_ratio();
            if ratio > 0.01 {
                let fill_w = (card.progress_rect.width * ratio)
                    .max(6.0)
                    .min(card.progress_rect.width);
                draw_list.fill_rounded_rect(
                    RectF::new(
                        card.progress_rect.x,
                        card.progress_rect.y,
                        fill_w,
                        card.progress_rect.height,
                    ),
                    2.0,
                    ColorToken::StorageBarFill,
                );
            }

            let free_gb = card.free_bytes as f64 / 1_073_741_824.0;
            let free_rect = RectF::from_ltrb(
                card.card_rect.x + 10.0,
                card.speed_toggle_rect.y,
                (card.speed_toggle_rect.x - 4.0).max(card.card_rect.x + 18.0),
                card.speed_toggle_rect.bottom(),
            );
            draw_list.draw_text_fmt(
                free_rect,
                TextDrawStyle::default()
                    .with_size(10.0)
                    .with_weight(400)
                    .with_alignment(TextAlignment::Leading),
                ColorToken::StorageFreeText,
                format_args!("Free: {free_gb:.1} GB"),
            );

            let speed_hovered = self.hovered == Some(SidebarHit::StorageSpeedToggle);
            if speed_hovered {
                draw_list.fill_rounded_rect(
                    card.speed_toggle_rect,
                    4.0,
                    ColorToken::CaptionButtonHover,
                );
            }
            draw_list.draw_text(
                card.speed_toggle_rect,
                &card.speed_label,
                TextDrawStyle::default()
                    .with_size(10.0)
                    .with_weight(600)
                    .with_alignment(TextAlignment::Trailing),
                ColorToken::StorageSpeedLink,
            );
        }

        Ok(())
    }

    pub fn uia_nodes(&self) -> Vec<UiaNodeInfo> {
        let mut nodes = Vec::with_capacity(12);
        for (filter, rect) in &self.pill_rects {
            nodes.push(UiaNodeInfo {
                automation_id: filter.automation_id().to_string(),
                name: format!("{} ({})", filter.label(), self.count(*filter)),
                control_type: UiaControlType::ListItem,
                bounds: *rect,
                is_enabled: true,
                is_keyboard_focusable: true,
                has_keyboard_focus: *filter == self.active_filter,
                value: Some(self.count(*filter).to_string()),
                toggle_state: None,
                is_selected: Some(*filter == self.active_filter),
                children: Vec::new(),
            });
        }
        nodes.push(UiaNodeInfo {
            automation_id: "sidebar_speed_toggle".to_string(),
            name: self.storage.speed_label.clone(),
            control_type: UiaControlType::Button,
            bounds: self.storage.speed_toggle_rect,
            is_enabled: true,
            is_keyboard_focusable: true,
            has_keyboard_focus: false,
            value: Some(self.storage.speed_label.clone()),
            toggle_state: None,
            is_selected: None,
            children: Vec::new(),
        });
        nodes
    }
}

pub(crate) fn format_sidebar_speed_cap(enabled: bool, limit_kbps: i32, use_bits: bool) -> String {
    if !enabled || limit_kbps <= 0 {
        return "Speed: Unlimited".to_string();
    }
    if use_bits {
        let kbps_bits = f64::from(limit_kbps) * 8.0;
        if kbps_bits >= 1000.0 {
            format!("Speed: {:.1} Mbps", kbps_bits / 1000.0)
        } else {
            format!("Speed: {:.0} Kbps", kbps_bits)
        }
    } else {
        format!("Speed: {} KB/s", limit_kbps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mhs_storage::ThemeRegistry;

    #[test]
    fn sidebar_scrolls_bottom_pills_into_view_on_short_viewport() {
        let palette =
            ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
        let mut sb = TransfersSidebar::new();
        let short_bounds = RectF::new(0.0, 0.0, 224.0, 300.0);
        let mut dl = DrawList::new();
        sb.build_draw_list(short_bounds, &palette, &mut dl)
            .expect("sidebar short draw");
        assert!(sb.max_scroll_y() > 50.0);
        assert!(sb.handle_wheel(8.0));
        assert!(sb.scroll_offset_y() > 0.0);
        sb.layout(short_bounds, 1.0).expect("relayout");
        assert!(
            sb.hitboxes()
                .iter()
                .any(|h| h.tag == SidebarHit::Filter(SidebarFilterId::Torrents)),
            "Torrents pill must become clickable after scrolling down"
        );
    }

    #[test]
    fn sidebar_supports_rtl_and_localized_labels() {
        let palette =
            ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
        let mut sb = TransfersSidebar::new();
        sb.set_language("ar - العربية");
        assert!(sb.is_rtl());
        let mut dl = DrawList::new();
        sb.build_draw_list(RectF::new(0.0, 0.0, 224.0, 600.0), &palette, &mut dl)
            .expect("rtl draw");
        assert!(dl.contains_text("التحويلات"));
        assert!(dl.contains_text("كل التحميلات"));
    }
}
