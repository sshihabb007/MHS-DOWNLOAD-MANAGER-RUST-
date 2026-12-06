use mhs_app::{BatchCaptureRequest, BatchLinkEntry, DownloadRowView, EngineCommand};
use mhs_core::error::MhsResult;
use mhs_storage::{Ef2Entry, export_ef2, parse_ef2};

use crate::chrome_window::DEFAULT_CAPTION_HEIGHT_DIP;
use crate::font_cache::TextAlignment;
use crate::theme_runtime::{ColorToken, ThemePaletteRuntime};
use crate::widgets::{
    Button, ButtonVariant, Checkbox, DrawList, Dropdown, ModalDialogFrame, PointF, RectF,
    TextDrawStyle, TextInput,
};

use super::{
    DialogHit, DialogHitTarget, draw_field_label, draw_kv_row, draw_validation_banner,
    record_action_hit, record_hit, render_action_button, render_checkbox, render_dropdown,
    render_modal_frame_with_hits, render_text_input, validate_download_url, validate_http_only_url,
};

pub const MAX_BATCH_URLS: usize = 5_000;
pub const BATCH_LINKS_WINDOW_WIDTH_DIP: f32 = 800.0;
pub const BATCH_LINKS_WINDOW_HEIGHT_DIP: f32 = 535.0;

#[derive(Debug, Clone)]
pub struct BatchDownloadDialog {
    pub pattern_input: TextInput,
    pub from_input: TextInput,
    pub to_input: TextInput,
    pub pad_width: usize,
    pub save_folder_input: TextInput,
    pub start_immediately: Checkbox,
    pub preview_urls: Vec<String>,
    pub validation_error: Option<String>,
}

impl Default for BatchDownloadDialog {
    fn default() -> Self {
        Self::new()
    }
}

impl BatchDownloadDialog {
    pub fn new() -> Self {
        let mut pattern_input =
            TextInput::new("batch_pat").with_placeholder("https://example.com/archive_[01-10].zip");
        pattern_input.set_text("https://example.com/archive_[01-10].zip");
        let mut from_input = TextInput::new("batch_from");
        from_input.set_text("1");
        let mut to_input = TextInput::new("batch_to");
        to_input.set_text("10");

        let mut dlg = Self {
            pattern_input,
            from_input,
            to_input,
            pad_width: 2,
            save_folder_input: TextInput::new("batch_folder")
                .with_placeholder("Optional save directory"),
            start_immediately: Checkbox::new("batch_start", "Download now", false),
            preview_urls: Vec::new(),
            validation_error: None,
        };
        dlg.refresh_preview();
        dlg
    }

    pub fn refresh_preview(&mut self) {
        match Self::expand_pattern(self.pattern_input.text()) {
            Ok(urls) => {
                self.preview_urls = urls;
                self.validation_error = None;
            }
            Err(err) => {
                self.preview_urls.clear();
                self.validation_error = Some(err);
            }
        }
    }

    /// Expands `[01-05]` zero-padded numeric ranges or `[a-c]` alphabetic ranges in `pattern`,
    /// enforcing `MAX_BATCH_URLS = 5_000` and validating the resulting URL scheme.
    pub fn expand_pattern(pattern: &str) -> Result<Vec<String>, String> {
        let pat = pattern.trim();
        if pat.is_empty() {
            return Err("Batch URL pattern cannot be empty".to_string());
        }

        let Some(open) = pat.find('[') else {
            return Err(
                "Pattern must contain a range expression like [01-05] or [a-c]".to_string(),
            );
        };
        let Some(rel_close) = pat[open + 1..].find(']') else {
            return Err("Unclosed '[' range bracket in batch pattern".to_string());
        };
        let close = open + 1 + rel_close;
        let inner = &pat[open + 1..close];
        let Some((raw_start, raw_end)) = inner.split_once('-') else {
            return Err("Range expression must use '-' (e.g. [01-05] or [a-c])".to_string());
        };

        let prefix = &pat[..open];
        let suffix = &pat[close + 1..];
        let mut out = Vec::new();

        let s_trim = raw_start.trim();
        let e_trim = raw_end.trim();

        if s_trim.chars().all(|c| c.is_ascii_digit())
            && e_trim.chars().all(|c| c.is_ascii_digit())
            && !s_trim.is_empty()
            && !e_trim.is_empty()
        {
            let start_num: u64 = s_trim
                .parse()
                .map_err(|_| "Invalid numeric range start".to_string())?;
            let end_num: u64 = e_trim
                .parse()
                .map_err(|_| "Invalid numeric range end".to_string())?;
            if end_num < start_num {
                return Err("Numeric range end must be >= start".to_string());
            }
            let count = (end_num - start_num)
                .checked_add(1)
                .ok_or_else(|| "Batch range overflow".to_string())?;
            if count > MAX_BATCH_URLS as u64 {
                return Err(format!(
                    "Batch size {count} exceeds MAX_BATCH_URLS ({MAX_BATCH_URLS}) limit"
                ));
            }
            let width = s_trim.len().max(e_trim.len());
            out.reserve(count as usize);
            for n in start_num..=end_num {
                let candidate = format!("{prefix}{n:0width$}{suffix}");
                let validated = validate_download_url(&candidate)?;
                out.push(validated);
            }
            return Ok(out);
        }

        let mut s_chars = s_trim.chars();
        let mut e_chars = e_trim.chars();
        if let (Some(sc), None, Some(ec), None) = (
            s_chars.next(),
            s_chars.next(),
            e_chars.next(),
            e_chars.next(),
        ) {
            let valid_lower = sc.is_ascii_lowercase() && ec.is_ascii_lowercase();
            let valid_upper = sc.is_ascii_uppercase() && ec.is_ascii_uppercase();
            if !(valid_lower || valid_upper) || ec < sc {
                return Err("Alphabetic range must be a..z or A..Z with end >= start".to_string());
            }
            let count = (ec as u32 - sc as u32 + 1) as usize;
            if count > MAX_BATCH_URLS {
                return Err(format!(
                    "Batch size {count} exceeds MAX_BATCH_URLS ({MAX_BATCH_URLS}) limit"
                ));
            }
            out.reserve(count);
            for code in (sc as u8)..=(ec as u8) {
                let ch = code as char;
                let candidate = format!("{prefix}{ch}{suffix}");
                let validated = validate_download_url(&candidate)?;
                out.push(validated);
            }
            return Ok(out);
        }

        Err("Unsupported batch range format; use [01-05] or [a-c]".to_string())
    }

    pub fn expand_wildcard_asterisk(
        pattern: &str,
        is_numeric: bool,
        from: &str,
        to: &str,
        pad_width: usize,
    ) -> Result<Vec<String>, String> {
        if !pattern.contains('*') {
            return Err("Wildcard pattern must contain '*'".to_string());
        }
        let expr = if is_numeric {
            let f = from
                .trim()
                .parse::<u64>()
                .map_err(|_| "Invalid From number".to_string())?;
            let t = to
                .trim()
                .parse::<u64>()
                .map_err(|_| "Invalid To number".to_string())?;
            let w = pad_width.clamp(1, 8);
            format!("[{f:0w$}-{t:0w$}]")
        } else {
            format!("[{}-{}]", from.trim(), to.trim())
        };
        let bracketed = pattern.replacen('*', &expr, 1);
        Self::expand_pattern(&bracketed)
    }

    pub fn to_engine_command(&mut self) -> Result<EngineCommand, String> {
        let urls = Self::expand_pattern(self.pattern_input.text()).inspect_err(|e| {
            self.validation_error = Some(e.clone());
        })?;
        self.validation_error = None;
        let links = urls
            .into_iter()
            .map(|url| BatchLinkEntry {
                url,
                ..Default::default()
            })
            .collect();
        Ok(EngineCommand::add_batch(BatchCaptureRequest {
            links,
            start_immediately: self.start_immediately.checked,
            ..Default::default()
        }))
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
            "Add Batch Download",
            vec![
                Button::new("batch_queue", "Add to Queue", ButtonVariant::Secondary),
                Button::new("batch_start_btn", "Download Now", ButtonVariant::Success),
                Button::new("batch_cancel", "Cancel", ButtonVariant::Secondary),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 14.0;
        let w = content.width - 28.0;
        let mut y = content.y + 12.0;

        draw_field_label(
            draw_list,
            RectF::new(x, y, w, 20.0),
            "URL Pattern ([01-10], [a-f]):",
        );
        y += 22.0;
        render_text_input(
            &self.pattern_input,
            "batch_pat",
            RectF::new(x, y, w, 26.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 34.0;

        if let Some(first) = self.preview_urls.first() {
            draw_kv_row(draw_list, x, y, w, "First URL:", first);
            y += 20.0;
        }
        if let Some(last) = self.preview_urls.last() {
            draw_kv_row(
                draw_list,
                x,
                y,
                w,
                &format!("Last ({} total):", self.preview_urls.len()),
                last,
            );
            y += 22.0;
        }

        render_checkbox(
            &self.start_immediately,
            "batch_start",
            RectF::new(x, y + 6.0, w, 22.0),
            palette,
            draw_list,
            &mut hits,
        );

        if let Some(ref e) = self.validation_error {
            draw_validation_banner(
                draw_list,
                RectF::new(x, content.bottom() - 26.0, w, 22.0),
                e,
                true,
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SiteGrabberFilter {
    AllNonHtml = 0,
    Video = 1,
    Audio = 2,
    Archives = 3,
    Documents = 4,
    Images = 5,
}

impl SiteGrabberFilter {
    pub const ALL: [Self; 6] = [
        Self::AllNonHtml,
        Self::Video,
        Self::Audio,
        Self::Archives,
        Self::Documents,
        Self::Images,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::AllNonHtml => "All Files (except HTML)",
            Self::Video => "Video (.mp4/.mkv/.webm)",
            Self::Audio => "Audio (.mp3/.flac/.wav)",
            Self::Archives => "Archives (.zip/.rar/.7z)",
            Self::Documents => "Documents (.pdf/.docx)",
            Self::Images => "Images (.jpg/.png/.webp)",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SiteGrabberDialog {
    pub start_url_input: TextInput,
    pub depth: i32,
    pub same_domain_only: Checkbox,
    pub filter_dropdown: Dropdown,
    pub custom_regex_input: TextInput,
    pub discovered_urls: Vec<(String, String, bool)>,
    pub validation_error: Option<String>,
}

impl SiteGrabberDialog {
    pub fn new(initial_url: &str) -> Self {
        let mut start_url_input =
            TextInput::new("grab_url").with_placeholder("https://example.org/files/");
        start_url_input.set_text(initial_url);
        let filter_names = SiteGrabberFilter::ALL
            .iter()
            .map(|f| f.label().to_string())
            .collect();
        Self {
            start_url_input,
            depth: 1,
            same_domain_only: Checkbox::new(
                "grab_same_host",
                "Explore within start domain only",
                true,
            ),
            filter_dropdown: Dropdown::new("grab_filter", filter_names),
            custom_regex_input: TextInput::new("grab_regex")
                .with_placeholder("Optional regex filter"),
            discovered_urls: Vec::new(),
            validation_error: None,
        }
    }

    pub fn validate(&mut self) -> Result<String, String> {
        let u = validate_http_only_url(self.start_url_input.text()).inspect_err(|e| {
            self.validation_error = Some(e.clone());
        })?;
        if !(1..=5).contains(&self.depth) {
            let err = "Crawl depth must be in 1..=5".to_string();
            self.validation_error = Some(err.clone());
            return Err(err);
        }
        self.validation_error = None;
        Ok(u)
    }

    pub fn to_engine_command(&mut self, start_immediately: bool) -> Result<EngineCommand, String> {
        let start_url = self.validate()?;
        let links: Vec<BatchLinkEntry> = self
            .discovered_urls
            .iter()
            .filter(|(_, _, checked)| *checked)
            .map(|(url, ext, _)| BatchLinkEntry {
                url: url.clone(),
                file_type: ext.clone(),
                referer: start_url.clone(),
                ..Default::default()
            })
            .collect();
        if links.is_empty() {
            let err = "Select at least one discovered file".to_string();
            self.validation_error = Some(err.clone());
            return Err(err);
        }
        Ok(EngineCommand::add_batch(BatchCaptureRequest {
            page_url: start_url,
            links,
            start_immediately,
            ..Default::default()
        }))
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
            "Site Grabber",
            vec![
                Button::new("grab_explore", "Explore", ButtonVariant::Secondary),
                Button::new("grab_download", "Download Checked", ButtonVariant::Success),
                Button::new("grab_close", "Close", ButtonVariant::Secondary),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 14.0;
        let w = content.width - 28.0;
        let mut y = content.y + 12.0;

        draw_field_label(draw_list, RectF::new(x, y, 100.0, 24.0), "Start URL:");
        render_text_input(
            &self.start_url_input,
            "grab_url",
            RectF::new(x + 106.0, y, w - 106.0, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 32.0;

        let filter_rect = RectF::new(x, y, 250.0, 24.0);
        render_checkbox(
            &self.same_domain_only,
            "grab_same_host",
            RectF::new(x + 264.0, y, w - 264.0, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 30.0;

        draw_kv_row(
            draw_list,
            x,
            y,
            w - 80.0,
            "Crawl Depth:",
            &format!(
                "Depth {} (discovered: {} files)",
                self.depth,
                self.discovered_urls.len()
            ),
        );
        render_action_button(
            "grab_depth_dec",
            "-",
            ButtonVariant::Secondary,
            RectF::new(x + w - 64.0, y, 28.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "grab_depth_inc",
            "+",
            ButtonVariant::Secondary,
            RectF::new(x + w - 30.0, y, 28.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );

        render_dropdown(
            &self.filter_dropdown,
            "grab_filter",
            filter_rect,
            palette,
            draw_list,
            &mut hits,
        );

        if let Some(ref e) = self.validation_error {
            draw_validation_banner(
                draw_list,
                RectF::new(x, content.bottom() - 26.0, w, 22.0),
                e,
                true,
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct ImportExportDialog {
    pub entries: Vec<(Ef2Entry, bool)>,
    pub hide_html: Checkbox,
    pub hide_images: Checkbox,
    pub filter_input: TextInput,
}

impl ImportExportDialog {
    pub fn new(rows: &[DownloadRowView]) -> Self {
        let entries = rows
            .iter()
            .map(|r| {
                (
                    Ef2Entry {
                        url: r.url.clone(),
                        ..Default::default()
                    },
                    true,
                )
            })
            .collect();
        Self {
            entries,
            hide_html: Checkbox::new("ie_hide_html", "Hide HTML pages", true),
            hide_images: Checkbox::new("ie_hide_img", "Hide images", false),
            filter_input: TextInput::new("ie_filter").with_placeholder("Filter URLs..."),
        }
    }

    pub fn import_text(raw: &str) -> MhsResult<Vec<Ef2Entry>> {
        parse_ef2(raw.as_bytes())
    }

    pub fn export_ef2_text(&self) -> String {
        let list: Vec<Ef2Entry> = self
            .entries
            .iter()
            .filter(|(_, selected)| *selected)
            .map(|(entry, _)| entry.clone())
            .collect();
        export_ef2(&list)
    }

    pub fn export_plain_text(&self) -> String {
        self.entries
            .iter()
            .filter(|(_, selected)| *selected)
            .map(|(entry, _)| entry.url.as_str())
            .collect::<Vec<_>>()
            .join("\r\n")
    }

    pub fn to_engine_command(&self, start_immediately: bool) -> Result<EngineCommand, String> {
        let links: Vec<BatchLinkEntry> = self
            .entries
            .iter()
            .filter(|(_, selected)| *selected)
            .map(|(entry, _)| BatchLinkEntry {
                url: entry.url.clone(),
                referer: entry.referer.clone(),
                ..Default::default()
            })
            .collect();
        if links.is_empty() {
            return Err("No links selected for import".to_string());
        }
        Ok(EngineCommand::add_batch(BatchCaptureRequest {
            links,
            start_immediately,
            ..Default::default()
        }))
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
            "Import / Export & Download All Links",
            vec![
                Button::new("ie_export", "Export EF2", ButtonVariant::Secondary),
                Button::new("ie_import", "Import Checked", ButtonVariant::Success),
                Button::new("ie_cancel", "Close", ButtonVariant::Secondary),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 14.0;
        let w = content.width - 28.0;
        let mut y = content.y + 12.0;

        render_checkbox(
            &self.hide_html,
            "ie_hide_html",
            RectF::new(x, y, 160.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_checkbox(
            &self.hide_images,
            "ie_hide_img",
            RectF::new(x + 170.0, y, 140.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_text_input(
            &self.filter_input,
            "ie_filter",
            RectF::new(x + 320.0, y, (w - 320.0).max(120.0), 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 32.0;

        draw_list.draw_text(
            RectF::new(x, y, w, 20.0),
            &format!("{} links ready for import/export", self.entries.len()),
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextSecondary,
        );
        y += 24.0;
        for (idx, (entry, checked)) in self.entries.iter().take(8).enumerate() {
            let row_rect = RectF::new(x, y, w, 20.0);
            draw_kv_row(
                draw_list,
                x,
                y,
                w,
                if *checked { "[x]" } else { "[ ]" },
                &entry.url,
            );
            super::record_action_hit(&mut hits, row_rect, format!("ie_row:{idx}"));
            y += 20.0;
        }
        Ok(())
    }
}

/// Standalone v1.2.4 `MehediDownloadAllLinksForm` (`800×535`) for browser-extension batch captures
/// and Click'n'Load 2 link lists.
#[derive(Debug, Clone)]
pub struct BrowserBatchLinksDialog {
    pub page_url: String,
    pub page_title: String,
    pub cookies: String,
    pub user_agent: String,
    pub incognito: bool,
    pub links: Vec<(BatchLinkEntry, bool)>,
    pub hide_html: Checkbox,
    pub hide_images: Checkbox,
    pub queue_only: Checkbox,
    pub filter_input: TextInput,
    pub scroll_offset: usize,
    pub last_visible_rows: usize,
    pub validation_error: Option<String>,
}

impl BrowserBatchLinksDialog {
    pub fn from_capture_request(req: &BatchCaptureRequest) -> Self {
        let links = req.links.iter().cloned().map(|l| (l, true)).collect();
        Self {
            page_url: req.page_url.clone(),
            page_title: req.page_title.clone(),
            cookies: req.cookies.clone(),
            user_agent: req.user_agent.clone(),
            incognito: req.incognito,
            links,
            hide_html: Checkbox::new("blinks_hide_html", "Hide HTML pages", true),
            hide_images: Checkbox::new("blinks_hide_img", "Hide images", false),
            queue_only: Checkbox::new(
                "blinks_queue_only",
                "Download later (Main Queue)",
                !req.start_immediately,
            ),
            filter_input: TextInput::new("blinks_filter")
                .with_placeholder("Filter URLs or text..."),
            scroll_offset: 0,
            last_visible_rows: 12,
            validation_error: None,
        }
    }

    pub fn filtered_indices(&self) -> Vec<usize> {
        let needle = self.filter_input.text().trim().to_ascii_lowercase();
        let mut out = Vec::new();
        for (idx, (entry, _)) in self.links.iter().enumerate() {
            if self.hide_html.checked && is_html_link(entry) {
                continue;
            }
            if self.hide_images.checked && is_image_link(entry) {
                continue;
            }
            if !needle.is_empty()
                && !entry.url.to_ascii_lowercase().contains(&needle)
                && !entry.text.to_ascii_lowercase().contains(&needle)
                && !entry.file_type.to_ascii_lowercase().contains(&needle)
            {
                continue;
            }
            out.push(idx);
        }
        out
    }

    pub fn selected_count(&self) -> usize {
        self.filtered_indices()
            .into_iter()
            .filter(|&idx| self.links.get(idx).is_some_and(|(_, checked)| *checked))
            .count()
    }

    pub fn check_all_visible(&mut self) {
        let indices = self.filtered_indices();
        for idx in indices {
            if let Some((_, checked)) = self.links.get_mut(idx) {
                *checked = true;
            }
        }
        self.validation_error = None;
    }

    pub fn uncheck_all_visible(&mut self) {
        let indices = self.filtered_indices();
        for idx in indices {
            if let Some((_, checked)) = self.links.get_mut(idx) {
                *checked = false;
            }
        }
    }

    pub fn toggle_row(&mut self, data_idx: usize) {
        if let Some((_, checked)) = self.links.get_mut(data_idx) {
            *checked = !*checked;
            if *checked {
                self.validation_error = None;
            }
        }
    }

    pub fn scroll_by(&mut self, delta_rows: isize) {
        let total = self.filtered_indices().len();
        let max_off = total.saturating_sub(self.last_visible_rows.max(1));
        if delta_rows < 0 {
            self.scroll_offset = self
                .scroll_offset
                .saturating_sub(delta_rows.unsigned_abs())
                .min(max_off);
        } else {
            self.scroll_offset = self
                .scroll_offset
                .saturating_add(delta_rows as usize)
                .min(max_off);
        }
    }

    pub fn to_engine_command(&mut self) -> Result<EngineCommand, String> {
        let links: Vec<BatchLinkEntry> = self
            .filtered_indices()
            .into_iter()
            .filter_map(|idx| {
                let (entry, checked) = self.links.get(idx)?;
                checked.then(|| entry.clone())
            })
            .collect();
        if links.is_empty() {
            let err = "Select at least one link to download".to_string();
            self.validation_error = Some(err.clone());
            return Err(err);
        }
        self.validation_error = None;
        Ok(EngineCommand::add_batch(BatchCaptureRequest {
            page_url: self.page_url.clone(),
            page_title: self.page_title.clone(),
            cookies: self.cookies.clone(),
            user_agent: self.user_agent.clone(),
            links,
            start_immediately: !self.queue_only.checked,
            incognito: self.incognito,
        }))
    }

    pub fn build_draw_list(
        &mut self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) -> MhsResult<()> {
        self.render_into(bounds, palette, draw_list, None)
    }

    pub(crate) fn render_into(
        &mut self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        mut hits: Option<&mut Vec<DialogHit>>,
    ) -> MhsResult<()> {
        let content = RectF::from_ltrb(
            bounds.x + 1.0,
            bounds.y + DEFAULT_CAPTION_HEIGHT_DIP,
            bounds.right() - 1.0,
            bounds.bottom() - 1.0,
        );
        let x = content.x + 14.0;
        let w = (content.width - 28.0).max(200.0);
        let mut y = content.y + 10.0;

        let visible = self.filtered_indices();
        let selected_count = visible
            .iter()
            .filter(|&&i| self.links.get(i).is_some_and(|(_, c)| *c))
            .count();

        let page_label = if !self.page_title.trim().is_empty() {
            self.page_title.trim()
        } else if !self.page_url.trim().is_empty() {
            self.page_url.trim()
        } else {
            "Captured Page Links"
        };
        draw_list.draw_text(
            RectF::new(x, y, (w - 190.0).max(120.0), 22.0),
            page_label,
            TextDrawStyle::default()
                .with_size(13.0)
                .with_weight(700)
                .with_alignment(TextAlignment::Leading),
            ColorToken::TextPrimary,
        );
        draw_list.draw_text(
            RectF::new((x + w - 186.0).max(x), y, 186.0, 22.0),
            &format!("{selected_count} / {} selected", visible.len()),
            TextDrawStyle::default()
                .with_size(11.5)
                .with_weight(600)
                .with_alignment(TextAlignment::Trailing),
            ColorToken::AccentCyan,
        );
        y += 28.0;

        render_checkbox(
            &self.hide_html,
            "blinks_hide_html",
            RectF::new(x, y, 146.0, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_checkbox(
            &self.hide_images,
            "blinks_hide_img",
            RectF::new(x + 152.0, y, 118.0, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        let filter_w = (w - 462.0).max(120.0);
        render_text_input(
            &self.filter_input,
            "blinks_filter",
            RectF::new(x + 276.0, y, filter_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "blinks_check_all",
            "Check All",
            ButtonVariant::Secondary,
            RectF::new(x + w - 180.0, y, 86.0, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "blinks_uncheck_all",
            "Uncheck All",
            ButtonVariant::Secondary,
            RectF::new(x + w - 88.0, y, 88.0, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 32.0;

        let footer_y = content.bottom() - 44.0;
        let list_bottom = if self.validation_error.is_some() {
            footer_y - 28.0
        } else {
            footer_y - 10.0
        };
        let list_rect = RectF::from_ltrb(x, y, x + w, list_bottom.max(y + 60.0));
        draw_list.fill_rect(list_rect, ColorToken::BackgroundCard);
        draw_list.stroke_rect(list_rect, 1.0, ColorToken::Border);

        let hdr_rect = RectF::new(list_rect.x, list_rect.y, list_rect.width, 24.0);
        draw_list.fill_rect(hdr_rect, ColorToken::GridHeaderBackground);
        draw_list.draw_line(
            PointF::new(list_rect.x, hdr_rect.bottom()),
            PointF::new(list_rect.right(), hdr_rect.bottom()),
            1.0,
            ColorToken::GridHeaderBorder,
        );
        let hdr_style = TextDrawStyle::default()
            .with_size(11.5)
            .with_weight(600)
            .with_alignment(TextAlignment::Leading);
        let col_chk_w = 34.0;
        let col_type_w = 78.0;
        let col_name_w = (list_rect.width * 0.28).clamp(110.0, 220.0);
        let col_url_w = (list_rect.width - col_chk_w - col_type_w - col_name_w - 16.0).max(100.0);
        draw_list.draw_text(
            RectF::new(list_rect.x + 8.0, hdr_rect.y, col_chk_w, hdr_rect.height),
            "Sel",
            hdr_style,
            ColorToken::GridHeaderText,
        );
        draw_list.draw_text(
            RectF::new(
                list_rect.x + 8.0 + col_chk_w,
                hdr_rect.y,
                col_type_w,
                hdr_rect.height,
            ),
            "Type",
            hdr_style,
            ColorToken::GridHeaderText,
        );
        draw_list.draw_text(
            RectF::new(
                list_rect.x + 8.0 + col_chk_w + col_type_w,
                hdr_rect.y,
                col_name_w,
                hdr_rect.height,
            ),
            "Description",
            hdr_style,
            ColorToken::GridHeaderText,
        );
        draw_list.draw_text(
            RectF::new(
                list_rect.x + 8.0 + col_chk_w + col_type_w + col_name_w,
                hdr_rect.y,
                col_url_w,
                hdr_rect.height,
            ),
            "URL",
            hdr_style,
            ColorToken::GridHeaderText,
        );

        let row_h = 22.0;
        let rows_fit =
            ((list_rect.bottom() - hdr_rect.bottom() - 2.0).max(0.0) / row_h).floor() as usize;
        self.last_visible_rows = rows_fit.max(1);
        let max_off = visible.len().saturating_sub(self.last_visible_rows);
        if self.scroll_offset > max_off {
            self.scroll_offset = max_off;
        }

        let body_rect = RectF::from_ltrb(
            list_rect.x + 1.0,
            hdr_rect.bottom(),
            list_rect.right() - 1.0,
            list_rect.bottom() - 1.0,
        );
        draw_list.push_clip(body_rect);
        let row_style = TextDrawStyle::default()
            .with_size(11.5)
            .with_alignment(TextAlignment::Leading);
        for (vis_idx, &data_idx) in visible
            .iter()
            .skip(self.scroll_offset)
            .take(self.last_visible_rows)
            .enumerate()
        {
            let Some((entry, checked)) = self.links.get(data_idx) else {
                continue;
            };
            let ry = hdr_rect.bottom() + (vis_idx as f32) * row_h;
            let row_rect = RectF::new(list_rect.x + 1.0, ry, list_rect.width - 2.0, row_h);
            if *checked {
                draw_list.fill_rect(row_rect, ColorToken::GridRowSelectedFill);
            } else if vis_idx % 2 == 1 {
                draw_list.fill_rect(row_rect, ColorToken::GridAlternate);
            }
            let type_label = if !entry.file_type.trim().is_empty() {
                entry.file_type.trim()
            } else {
                "link"
            };
            let desc_label = if !entry.text.trim().is_empty() {
                entry.text.trim()
            } else {
                type_label
            };
            draw_list.draw_text(
                RectF::new(list_rect.x + 8.0, ry, col_chk_w, row_h),
                if *checked { "[x]" } else { "[ ]" },
                row_style,
                if *checked {
                    ColorToken::AccentGreen
                } else {
                    ColorToken::TextSecondary
                },
            );
            draw_list.draw_text(
                RectF::new(list_rect.x + 8.0 + col_chk_w, ry, col_type_w - 6.0, row_h),
                type_label,
                row_style,
                ColorToken::TextSecondary,
            );
            draw_list.draw_text(
                RectF::new(
                    list_rect.x + 8.0 + col_chk_w + col_type_w,
                    ry,
                    col_name_w - 8.0,
                    row_h,
                ),
                desc_label,
                row_style,
                ColorToken::TextPrimary,
            );
            draw_list.draw_text(
                RectF::new(
                    list_rect.x + 8.0 + col_chk_w + col_type_w + col_name_w,
                    ry,
                    col_url_w,
                    row_h,
                ),
                &entry.url,
                row_style,
                ColorToken::AccentCyan,
            );
            record_action_hit(&mut hits, row_rect, format!("blinks_row:{data_idx}"));
        }
        draw_list.pop_clip();

        if let Some(ref err) = self.validation_error {
            draw_validation_banner(
                draw_list,
                RectF::new(x, footer_y - 24.0, w, 20.0),
                err,
                true,
            );
        }

        draw_list.draw_line(
            PointF::new(content.x, footer_y),
            PointF::new(content.right(), footer_y),
            1.0,
            ColorToken::SectionDivider,
        );
        let btn_y = footer_y + 6.0;
        render_checkbox(
            &self.queue_only,
            "blinks_queue_only",
            RectF::new(x, btn_y + 4.0, 260.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        let cancel_rect = RectF::new(content.right() - 110.0, btn_y, 96.0, 32.0);
        let start_rect = RectF::new(cancel_rect.x - 10.0 - 170.0, btn_y, 170.0, 32.0);
        for (id, label, variant, rect) in [
            (
                "blinks_start",
                "Download Selected",
                ButtonVariant::Success,
                start_rect,
            ),
            (
                "blinks_cancel",
                "Cancel",
                ButtonVariant::Secondary,
                cancel_rect,
            ),
        ] {
            let btn = Button::new(id, label, variant);
            btn.build_draw_list(rect, palette, draw_list);
            record_hit(
                &mut hits,
                rect,
                DialogHitTarget::FooterButton(id.to_string()),
            );
        }
        Ok(())
    }
}

fn url_path_extension_lower(raw_url: &str) -> String {
    let trimmed = raw_url.trim();
    let no_frag = trimmed.split('#').next().unwrap_or(trimmed);
    let no_query = no_frag.split('?').next().unwrap_or(no_frag);
    let seg = no_query.rsplit('/').next().unwrap_or("");
    seg.rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default()
}

fn is_html_link(entry: &BatchLinkEntry) -> bool {
    let ft = entry.file_type.trim().to_ascii_lowercase();
    if matches!(ft.as_str(), "html" | "htm" | "xhtml" | "page") {
        return true;
    }
    let ext = url_path_extension_lower(&entry.url);
    matches!(ext.as_str(), "html" | "htm" | "xhtml" | "shtml")
}

fn is_image_link(entry: &BatchLinkEntry) -> bool {
    let ft = entry.file_type.trim().to_ascii_lowercase();
    if matches!(ft.as_str(), "image" | "img") {
        return true;
    }
    let ext = url_path_extension_lower(&entry.url);
    matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "svg"
    )
}
