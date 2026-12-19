use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mhs_core::error::{MhsError, MhsResult};
use mhs_core::ssrf::validate_external_uri;
use regex::{Regex, RegexBuilder};
use reqwest::Method;
use url::Url;

use crate::client::{HttpRequestSpec, MhsHttpClient};

const MAX_HTML_PAGE_BYTES: usize = 2 * 1024 * 1024;
const DEFAULT_MAX_PAGES: usize = 35;
const HARD_MAX_PAGES: usize = 100;
const GRABBER_UA: &str = concat!(
    "Mozilla/5.0 ShihabMehediIDM-Grabber/",
    env!("CARGO_PKG_VERSION")
);

fn grabber_link_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| {
        Regex::new(r#"(?i)(?:href|src|data-src|poster)\s*=\s*["']([^"'#\s]{1,1024})["']"#)
            .expect("valid site grabber link regex")
    })
}

fn html_title_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| {
        Regex::new(r"(?is)<title[^>]*>\s*([^<]{1,256}?)\s*</title>")
            .expect("valid HTML title regex")
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SiteGrabberPreset {
    #[default]
    AllFilesExceptHtml,
    Video,
    Audio,
    Archives,
    Documents,
    Images,
    Programs,
}

impl SiteGrabberPreset {
    pub fn from_index(idx: usize) -> Self {
        match idx {
            1 => Self::Video,
            2 => Self::Audio,
            3 => Self::Archives,
            4 => Self::Documents,
            5 => Self::Images,
            6 => Self::Programs,
            _ => Self::AllFilesExceptHtml,
        }
    }

    pub fn from_label(label: &str) -> Self {
        let lower = label.trim().to_ascii_lowercase();
        if lower.contains("video") {
            Self::Video
        } else if lower.contains("audio") || lower.contains("music") {
            Self::Audio
        } else if lower.contains("archive") || lower.contains("compressed") {
            Self::Archives
        } else if lower.contains("document") || lower.contains("pdf") {
            Self::Documents
        } else if lower.contains("picture") || lower.contains("image") {
            Self::Images
        } else if lower.contains("program") || lower.contains("exe") {
            Self::Programs
        } else {
            Self::AllFilesExceptHtml
        }
    }

    pub fn matches_extension(self, ext_lower: &str) -> bool {
        if ext_lower.is_empty() {
            return false;
        }
        match self {
            Self::Video => matches!(
                ext_lower,
                "mp4"
                    | "mkv"
                    | "webm"
                    | "avi"
                    | "mov"
                    | "flv"
                    | "m3u8"
                    | "ts"
                    | "m4v"
                    | "wmv"
                    | "mpg"
                    | "mpeg"
            ),
            Self::Audio => matches!(
                ext_lower,
                "mp3" | "flac" | "wav" | "aac" | "ogg" | "m4a" | "opus" | "wma" | "aif"
            ),
            Self::Archives => matches!(
                ext_lower,
                "zip" | "rar" | "7z" | "gz" | "bz2" | "xz" | "tar" | "tgz" | "txz" | "iso"
            ),
            Self::Documents => matches!(
                ext_lower,
                "pdf"
                    | "doc"
                    | "docx"
                    | "xls"
                    | "xlsx"
                    | "ppt"
                    | "pptx"
                    | "epub"
                    | "txt"
                    | "csv"
                    | "rtf"
            ),
            Self::Images => matches!(
                ext_lower,
                "jpg"
                    | "jpeg"
                    | "png"
                    | "webp"
                    | "gif"
                    | "svg"
                    | "bmp"
                    | "avif"
                    | "ico"
                    | "tif"
                    | "tiff"
            ),
            Self::Programs => matches!(
                ext_lower,
                "exe" | "msi" | "msu" | "apk" | "dmg" | "deb" | "rpm" | "bin" | "img"
            ),
            Self::AllFilesExceptHtml => !matches!(
                ext_lower,
                "html"
                    | "htm"
                    | "css"
                    | "js"
                    | "mjs"
                    | "cjs"
                    | "php"
                    | "asp"
                    | "aspx"
                    | "jsp"
                    | "xhtml"
            ),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SiteGrabberRequest {
    pub start_url: String,
    pub max_depth: u8,
    pub same_domain_only: bool,
    pub preset: SiteGrabberPreset,
    pub custom_regex: Option<String>,
    pub max_pages: usize,
}

impl Default for SiteGrabberRequest {
    fn default() -> Self {
        Self {
            start_url: String::new(),
            max_depth: 1,
            same_domain_only: true,
            preset: SiteGrabberPreset::AllFilesExceptHtml,
            custom_regex: None,
            max_pages: DEFAULT_MAX_PAGES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrabbedUrlItem {
    pub url: String,
    pub title: String,
    pub extension: String,
    pub content_length: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteGrabberResult {
    pub start_url: String,
    pub pages_visited: usize,
    pub items: Vec<GrabbedUrlItem>,
    pub cancelled: bool,
    pub truncated: bool,
}

fn is_probably_html_page(ext_lower: &str) -> bool {
    ext_lower.is_empty()
        || matches!(
            ext_lower,
            "html" | "htm" | "php" | "asp" | "aspx" | "jsp" | "shtml" | "xhtml"
        )
}

fn extract_extension(url: &Url) -> String {
    Path::new(url.path())
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.trim_start_matches('.').to_ascii_lowercase())
        .unwrap_or_default()
}

fn extract_leaf_title(url: &Url, page_title: &str) -> String {
    let seg = url
        .path_segments()
        .and_then(|mut s| s.rfind(|part| !part.is_empty()))
        .unwrap_or("");
    if !seg.is_empty() {
        return seg.to_string();
    }
    if !page_title.is_empty() {
        return page_title.to_string();
    }
    url.host_str().unwrap_or("file").to_string()
}

pub async fn crawl_site(
    client: &MhsHttpClient,
    req: &SiteGrabberRequest,
    cancel: &AtomicBool,
) -> MhsResult<SiteGrabberResult> {
    let trimmed = req.start_url.trim();
    if trimmed.is_empty() {
        return Err(MhsError::InvalidUrl("empty start URL".to_string()));
    }
    let start_uri = validate_external_uri(trimmed, false)?;
    let start_host = start_uri
        .host_str()
        .ok_or_else(|| MhsError::InvalidUrl("start URL missing host".to_string()))?
        .to_ascii_lowercase();

    let custom_rx = match req.custom_regex.as_deref().map(str::trim) {
        Some(pat) if !pat.is_empty() => Some(
            RegexBuilder::new(pat)
                .case_insensitive(true)
                .size_limit(256 * 1024)
                .build()
                .map_err(|e| MhsError::Internal(format!("invalid custom regex: {e}")))?,
        ),
        _ => None,
    };

    let max_depth = req.max_depth.clamp(1, 3);
    let max_pages = if req.max_pages == 0 {
        DEFAULT_MAX_PAGES
    } else {
        req.max_pages.min(HARD_MAX_PAGES)
    };

    let mut visited_pages: HashSet<String> = HashSet::new();
    let mut discovered_keys: HashSet<String> = HashSet::new();
    let mut discovered_items: Vec<GrabbedUrlItem> = Vec::new();
    let mut frontier: VecDeque<(Url, u8)> = VecDeque::new();
    frontier.push_back((start_uri.clone(), 0));

    let mut pages_visited: usize = 0;
    let mut cancelled = false;
    let mut truncated = false;

    while let Some((page_url, depth)) = frontier.pop_front() {
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        if pages_visited >= max_pages {
            truncated = true;
            break;
        }
        let key = page_url.as_str().to_ascii_lowercase();
        if !visited_pages.insert(key) {
            continue;
        }
        if validate_external_uri(page_url.as_str(), false).is_err() {
            continue;
        }

        let mut spec = HttpRequestSpec::new(Method::GET, page_url.as_str());
        spec.user_agent = Some(GRABBER_UA.to_string());
        spec.omit_cookies = true;

        let html = match tokio::time::timeout(Duration::from_secs(12), client.send(spec)).await {
            Ok(Ok(mut resp)) => {
                let status = resp.status().as_u16();
                if !(200..300).contains(&status) {
                    continue;
                }
                let mut buf = Vec::with_capacity(32 * 1024);
                while let Ok(Some(chunk)) = resp.chunk().await {
                    if cancel.load(Ordering::Relaxed) {
                        cancelled = true;
                        break;
                    }
                    let remain = MAX_HTML_PAGE_BYTES.saturating_sub(buf.len());
                    if remain == 0 {
                        break;
                    }
                    let take = chunk.len().min(remain);
                    buf.extend_from_slice(&chunk[..take]);
                }
                if cancelled {
                    break;
                }
                pages_visited += 1;
                String::from_utf8_lossy(&buf).into_owned()
            }
            _ => continue,
        };

        let page_title = html_title_rx()
            .captures(&html)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().trim().to_string())
            .unwrap_or_default();

        for cap in grabber_link_rx().captures_iter(&html) {
            if cancel.load(Ordering::Relaxed) {
                cancelled = true;
                break;
            }
            let raw_link = match cap.get(1) {
                Some(m) => m.as_str().trim(),
                None => continue,
            };
            if raw_link.is_empty()
                || raw_link.starts_with("javascript:")
                || raw_link.starts_with("mailto:")
                || raw_link.starts_with("data:")
            {
                continue;
            }
            let Ok(mut candidate) = page_url.join(raw_link) else {
                continue;
            };
            candidate.set_fragment(None);
            let Ok(verified) = validate_external_uri(candidate.as_str(), false) else {
                continue;
            };
            if req.same_domain_only {
                let cand_host = verified.host_str().unwrap_or("").to_ascii_lowercase();
                if cand_host != start_host {
                    continue;
                }
            }

            let ext = extract_extension(&verified);
            if is_probably_html_page(&ext) && depth + 1 < max_depth {
                if frontier.len() < max_pages * 4 {
                    frontier.push_back((verified, depth + 1));
                }
                continue;
            }

            if !req.preset.matches_extension(&ext) {
                continue;
            }
            if let Some(ref rx) = custom_rx
                && !rx.is_match(verified.as_str())
            {
                continue;
            }

            let dedup_key = verified.as_str().to_ascii_lowercase();
            if discovered_keys.insert(dedup_key) {
                let ext_label = if ext.is_empty() {
                    "BIN".to_string()
                } else {
                    ext.to_ascii_uppercase()
                };
                discovered_items.push(GrabbedUrlItem {
                    title: extract_leaf_title(&verified, &page_title),
                    extension: ext_label,
                    url: verified.to_string(),
                    content_length: None,
                });
            }
        }
    }

    Ok(SiteGrabberResult {
        start_url: start_uri.to_string(),
        pages_visited,
        items: discovered_items,
        cancelled,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_matches_expected_extensions() {
        assert!(SiteGrabberPreset::Video.matches_extension("mp4"));
        assert!(!SiteGrabberPreset::Video.matches_extension("pdf"));
        assert!(SiteGrabberPreset::Archives.matches_extension("7z"));
        assert!(SiteGrabberPreset::AllFilesExceptHtml.matches_extension("zip"));
        assert!(!SiteGrabberPreset::AllFilesExceptHtml.matches_extension("html"));
        assert!(!SiteGrabberPreset::AllFilesExceptHtml.matches_extension("css"));
    }

    #[test]
    fn preset_from_label_maps_all_templates() {
        assert_eq!(
            SiteGrabberPreset::from_label("Video Files (.mp4/.mkv)"),
            SiteGrabberPreset::Video
        );
        assert_eq!(
            SiteGrabberPreset::from_label("Compressed & Archives"),
            SiteGrabberPreset::Archives
        );
        assert_eq!(
            SiteGrabberPreset::from_label("All Pictures"),
            SiteGrabberPreset::Images
        );
    }
}
