use mhs_app::{BatchCaptureRequest, BatchLinkEntry, DownloadRowView, EngineCommand};
use mhs_core::error::MhsResult;
use mhs_storage::{Ef2Entry, export_ef2, parse_ef2};

use crate::theme_runtime::{ColorToken, ThemePaletteRuntime};
use crate::widgets::{
    Button, ButtonVariant, Checkbox, DrawList, Dropdown, ModalDialogFrame, RectF, TextDrawStyle,
    TextInput,
};

use super::{
    DialogHit, draw_field_label, draw_kv_row, draw_validation_banner, render_action_button,
    render_checkbox, render_dropdown, render_modal_frame_with_hits, render_text_input,
    validate_download_url, validate_http_only_url,
};

pub const MAX_BATCH_URLS: usize = 5_000;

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
