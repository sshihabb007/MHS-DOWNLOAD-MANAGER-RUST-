use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use mhs_core::models::DownloadItem;
use mhs_core::ssrf::{is_disallowed_hostname, validate_external_uri};
use mhs_net::{HttpRequestSpec, MhsHttpClient, NetworkPolicyManager};
use regex::Regex;
use reqwest::Method;
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE, CONTENT_TYPE, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

use crate::http_util::read_bounded_bytes;

pub const VISIONOS_CLIENT_VERSION: &str = "1.02";
pub const VISIONOS_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";
pub const ANDROID_CLIENT_VERSION: &str = "20.10.38";
pub const ANDROID_USER_AGENT: &str =
    "com.google.android.youtube/20.10.38 (Linux; U; Android 14) gzip";
pub const IOS_CLIENT_VERSION: &str = "20.10.4";
pub const IOS_USER_AGENT: &str =
    "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)";

const DEFAULT_YOUTUBE_BASE_URL: &str = "https://www.youtube.com";
const CHROME_DESKTOP_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const DEFAULT_STREAM_CACHE_TTL: Duration = Duration::from_secs(15 * 60);
const VISITOR_CACHE_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_STREAM_CACHE_ENTRIES: usize = 256;
const MAX_TITLE_CACHE_ENTRIES: usize = 512;
const MAX_HTTP_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Subtitle/caption track metadata extracted from InnerTube `playerCaptionsTracklistRenderer`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct YouTubeCaptionTrack {
    pub base_url: String,
    pub name: String,
    pub vss_id: String,
    pub language_code: String,
    pub is_translatable: bool,
}

/// Storyboard sprite sheet template extracted from InnerTube `playerStoryboardSpecRenderer`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct YouTubeStoryboardSpec {
    pub spec: String,
}

/// Resolved direct-download YouTube format DTO matching C# `MehediYouTubeResolvedStreamDto`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct YouTubeResolvedStream {
    pub itag: i32,
    pub url: String,
    pub mime_type: String,
    pub codecs: String,
    pub ext: String,
    pub width: i32,
    pub height: i32,
    pub fps: i32,
    pub resolution: String,
    pub track_role: String,
    pub has_video: bool,
    pub has_audio: bool,
    pub size_bytes: i64,
    pub bitrate: i64,
    pub is_original_audio: bool,
    pub is_drc_audio: bool,
    pub is_hdr: bool,
    pub user_agent: String,
    pub audio_companion_url: String,
    pub audio_companion_bytes: i64,
}

/// Resolved YouTube stream list reply DTO matching `ShihabYouTubeStreamsReplyDto`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct YouTubeStreamsReply {
    pub ok: bool,
    pub video_id: String,
    pub title: String,
    pub duration_sec: i32,
    pub client_used: String,
    pub error: String,
    pub streams: Vec<YouTubeResolvedStream>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub captions: Vec<YouTubeCaptionTrack>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storyboard: Option<YouTubeStoryboardSpec>,
}

struct CachedStreamEntry {
    cached_at: Instant,
    reply: YouTubeStreamsReply,
}

struct InnerTubeCache {
    streams: HashMap<String, CachedStreamEntry>,
    stream_order: VecDeque<String>,
    title_to_id: HashMap<String, String>,
    title_order: VecDeque<String>,
    visitor_data: String,
    visitor_cached_at: Option<Instant>,
}

impl InnerTubeCache {
    fn new() -> Self {
        Self {
            streams: HashMap::new(),
            stream_order: VecDeque::new(),
            title_to_id: HashMap::new(),
            title_order: VecDeque::new(),
            visitor_data: String::new(),
            visitor_cached_at: None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum ClientKind {
    VisionOs,
    Android,
    Ios,
}

impl ClientKind {
    fn name(self) -> &'static str {
        match self {
            Self::VisionOs => "VISIONOS",
            Self::Android => "ANDROID",
            Self::Ios => "IOS",
        }
    }

    fn version(self) -> &'static str {
        match self {
            Self::VisionOs => VISIONOS_CLIENT_VERSION,
            Self::Android => ANDROID_CLIENT_VERSION,
            Self::Ios => IOS_CLIENT_VERSION,
        }
    }

    fn user_agent(self) -> &'static str {
        match self {
            Self::VisionOs => VISIONOS_USER_AGENT,
            Self::Android => ANDROID_USER_AGENT,
            Self::Ios => IOS_USER_AGENT,
        }
    }

    fn header_name_id(self) -> &'static str {
        match self {
            Self::VisionOs => "101",
            Self::Android => "3",
            Self::Ios => "5",
        }
    }

    fn build_client_json(self, clean_visitor: &str) -> Value {
        let mut obj = match self {
            Self::VisionOs => json!({
                "clientName": "VISIONOS",
                "clientVersion": VISIONOS_CLIENT_VERSION,
                "deviceMake": "Apple",
                "deviceModel": "RealityDevice17,1",
                "osName": "visionOS",
                "osVersion": "26.5.23O471",
                "userAgent": VISIONOS_USER_AGENT,
                "hl": "en",
                "utcOffsetMinutes": 0
            }),
            Self::Android => json!({
                "clientName": "ANDROID",
                "clientVersion": ANDROID_CLIENT_VERSION,
                "androidSdkVersion": 34,
                "osName": "Android",
                "osVersion": "14",
                "userAgent": ANDROID_USER_AGENT,
                "hl": "en",
                "utcOffsetMinutes": 0
            }),
            Self::Ios => json!({
                "clientName": "IOS",
                "clientVersion": IOS_CLIENT_VERSION,
                "deviceMake": "Apple",
                "deviceModel": "iPhone16,2",
                "osName": "iPhone",
                "osVersion": "18.3.2.22D82",
                "userAgent": IOS_USER_AGENT,
                "hl": "en",
                "utcOffsetMinutes": 0
            }),
        };
        if !clean_visitor.is_empty()
            && let Some(map) = obj.as_object_mut()
        {
            map.insert(
                "visitorData".to_string(),
                Value::String(clean_visitor.to_string()),
            );
        }
        obj
    }
}

/// Async YouTube InnerTube stream resolver with `VISIONOS -> ANDROID -> IOS` client cascade,
/// format ranking, companion audio pairing, and bounded 15-minute cache.
pub struct YouTubeInnerTubeResolver {
    http: MhsHttpClient,
    base_url: String,
    cache_ttl: Duration,
    cache: Mutex<InnerTubeCache>,
}

impl YouTubeInnerTubeResolver {
    /// Creates a production [`YouTubeInnerTubeResolver`] against `https://www.youtube.com` with 15-min cache.
    pub fn new(policy: Arc<NetworkPolicyManager>) -> Self {
        Self::with_test_base_url(policy, DEFAULT_YOUTUBE_BASE_URL, DEFAULT_STREAM_CACHE_TTL)
    }

    /// Creates a [`YouTubeInnerTubeResolver`] targeting a custom `base_url` and cache TTL (for mock tests).
    pub fn with_test_base_url(
        policy: Arc<NetworkPolicyManager>,
        base_url: impl Into<String>,
        cache_ttl: Duration,
    ) -> Self {
        Self {
            http: MhsHttpClient::new(policy),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            cache_ttl,
            cache: Mutex::new(InnerTubeCache::new()),
        }
    }

    fn is_custom_test_endpoint(&self) -> bool {
        !self.base_url.eq_ignore_ascii_case(DEFAULT_YOUTUBE_BASE_URL)
    }

    /// Normalizes YouTube `VISITOR_DATA` tokens (up to 2 passes of percent-decoding).
    pub fn normalize_visitor_data(raw: &str) -> String {
        let mut s = raw.trim().to_string();
        for _ in 0..2 {
            if !s.contains('%') {
                break;
            }
            match percent_decode_str(&s) {
                Some(decoded) => s = decoded,
                None => break,
            }
        }
        s.trim().to_string()
    }

    /// Validates an 11-character YouTube video ID (`[A-Za-z0-9_-]{11}`).
    pub fn is_valid_video_id(candidate: &str) -> bool {
        let trimmed = candidate.trim();
        trimmed.len() == 11
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    }

    /// Extracts a YouTube watch/shorts/embed/live video ID from a URL.
    pub fn try_extract_watch_video_id(raw_url: &str) -> Option<String> {
        let parsed = Url::parse(raw_url.trim()).ok()?;
        let host = parsed.host_str()?.to_ascii_lowercase();
        if host == "youtu.be" || host.ends_with(".youtu.be") {
            let seg = parsed.path().trim_matches('/').split('/').next()?;
            return Self::is_valid_video_id(seg).then(|| seg.to_string());
        }
        if host == "youtube.com"
            || host.ends_with(".youtube.com")
            || host == "youtube-nocookie.com"
            || host.ends_with(".youtube-nocookie.com")
        {
            for (k, v) in parsed.query_pairs() {
                if k == "v" && Self::is_valid_video_id(&v) {
                    return Some(v.into_owned());
                }
            }
            if let Some(caps) = watch_path_rx().captures(parsed.path()) {
                let id = caps.get(1)?.as_str();
                if Self::is_valid_video_id(id) {
                    return Some(id.to_string());
                }
            }
        }
        None
    }

    /// Extracts a YouTube video ID from `item.url`, `docid`, `referer`, `description`, or searched title.
    pub async fn extract_video_id_from_item(&self, item: &DownloadItem) -> Option<String> {
        if let Some(id) = Self::try_extract_watch_video_id(&item.url) {
            return Some(id);
        }
        if is_real_googlevideo_domain(&item.url)
            && let Ok(u) = Url::parse(item.url.trim())
            && let Some(docid) = u.query_pairs().find(|(k, _)| k == "docid").map(|(_, v)| v)
            && Self::is_valid_video_id(&docid)
        {
            return Some(docid.into_owned());
        }
        if let Some(id) = Self::try_extract_watch_video_id(&item.referer) {
            return Some(id);
        }
        if !item.description.trim().is_empty() {
            if let Some(id) = Self::try_extract_watch_video_id(&item.description) {
                return Some(id);
            }
            if let Some(caps) = desc_video_id_rx().captures(&item.description)
                && let Some(id) = caps.get(1).map(|m| m.as_str())
                && Self::is_valid_video_id(id)
            {
                return Some(id.to_string());
            }
        }
        if is_real_googlevideo_domain(&item.url) && !item.file_name.trim().is_empty() {
            let stem = std::path::Path::new(&item.file_name)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let cleaned = trailing_idx_rx()
                .replace(&bracket_suffix_rx().replace(stem, ""), "")
                .trim()
                .to_string();
            if cleaned.len() >= 6
                && !cleaned
                    .get(..13)
                    .is_some_and(|p| p.eq_ignore_ascii_case("videoplayback"))
                && !cleaned
                    .get(..8)
                    .is_some_and(|p| p.eq_ignore_ascii_case("download"))
            {
                return self.search_video_id_by_title(&cleaned).await;
            }
        }
        None
    }

    /// Searches YouTube for `title_query` and caches up to 512 title -> videoId mappings.
    pub async fn search_video_id_by_title(&self, title_query: &str) -> Option<String> {
        let trimmed = title_query.trim();
        if trimmed.is_empty() {
            return None;
        }
        let cache_key = trimmed.to_ascii_lowercase();
        {
            let guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = guard.title_to_id.get(&cache_key) {
                return Some(hit.clone());
            }
        }
        let encoded: String = url::form_urlencoded::byte_serialize(trimmed.as_bytes()).collect();
        let search_url = format!(
            "{}/results?search_query={encoded}&sp=EgIQAQ%253D%253D",
            self.base_url
        );
        let mut spec = HttpRequestSpec::new(Method::GET, search_url);
        spec.user_agent = Some(CHROME_DESKTOP_USER_AGENT.to_string());
        spec.headers
            .insert(ACCEPT_LANGUAGE, HeaderValue::from_static("en-US,en;q=0.9"));
        let resp = self.http.send(spec).await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let bytes = read_bounded_bytes(resp, MAX_HTTP_RESPONSE_BYTES, "yt search")
            .await
            .ok()?;
        let html = String::from_utf8_lossy(&bytes);
        let id = search_renderer_rx()
            .captures(&html)
            .or_else(|| search_fallback_rx().captures(&html))
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
            .filter(|id| Self::is_valid_video_id(id))?;

        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        store_bounded_title(&mut guard, cache_key, id.clone());
        Some(id)
    }

    /// Resolves direct playback streams via `VISIONOS -> ANDROID -> IOS` cascade and 15-min cache.
    pub async fn resolve_streams(
        &self,
        video_id: &str,
        visitor_data: &str,
        force_refresh: bool,
    ) -> YouTubeStreamsReply {
        let mut fail = YouTubeStreamsReply {
            ok: false,
            video_id: video_id.to_string(),
            ..YouTubeStreamsReply::default()
        };

        if !Self::is_valid_video_id(video_id) {
            fail.error = "Invalid YouTube videoId.".to_string();
            return fail;
        }

        if !force_refresh {
            let guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = guard.streams.get(video_id)
                && hit.cached_at.elapsed() < self.cache_ttl
            {
                return hit.reply.clone();
            }
        }

        let mut effective_visitor = Self::normalize_visitor_data(visitor_data);
        if effective_visitor.is_empty() && !self.is_custom_test_endpoint() {
            effective_visitor = self
                .obtain_fresh_visitor_data(video_id, force_refresh)
                .await
                .unwrap_or_default();
        }

        let mut last_err = String::new();
        for client in [ClientKind::VisionOs, ClientKind::Android, ClientKind::Ios] {
            let mut attempt = self
                .query_single_client(video_id, client, &effective_visitor)
                .await;

            if attempt.is_err()
                && matches!(client, ClientKind::VisionOs)
                && !self.is_custom_test_endpoint()
                && let Some(refreshed) = self.obtain_fresh_visitor_data(video_id, true).await
                && refreshed != effective_visitor
            {
                effective_visitor = refreshed;
                attempt = self
                    .query_single_client(video_id, client, &effective_visitor)
                    .await;
            }

            match attempt {
                Ok(reply) if reply.ok && !reply.streams.is_empty() => {
                    let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                    store_bounded_stream(
                        &mut guard,
                        video_id.to_string(),
                        reply.clone(),
                        self.cache_ttl,
                    );
                    return reply;
                }
                Ok(_) => {
                    last_err = format!("{}: zero streams returned", client.name());
                }
                Err(err) => {
                    last_err = err;
                }
            }
        }

        fail.error = if last_err.trim().is_empty() {
            "No unencrypted direct YouTube streams returned.".to_string()
        } else {
            last_err
        };
        fail
    }

    async fn obtain_fresh_visitor_data(
        &self,
        video_id: &str,
        force_refresh: bool,
    ) -> Option<String> {
        if !force_refresh {
            let guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.visitor_data.is_empty()
                && guard
                    .visitor_cached_at
                    .is_some_and(|t| t.elapsed() < VISITOR_CACHE_TTL)
            {
                return Some(guard.visitor_data.clone());
            }
        }

        let probe_urls: Vec<String> = if Self::is_valid_video_id(video_id) {
            vec![
                format!("{}/watch?v={video_id}", self.base_url),
                format!("{}/sw.js_data", self.base_url),
            ]
        } else {
            vec![format!("{}/sw.js_data", self.base_url)]
        };

        for url in probe_urls {
            let mut spec = HttpRequestSpec::new(Method::GET, url);
            spec.user_agent = Some(CHROME_DESKTOP_USER_AGENT.to_string());
            spec.headers
                .insert(ACCEPT_LANGUAGE, HeaderValue::from_static("en-US,en;q=0.9"));
            let Ok(resp) = self.http.send(spec).await else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            let Ok(bytes) = read_bounded_bytes(resp, MAX_HTTP_RESPONSE_BYTES, "yt visitor").await
            else {
                continue;
            };
            let body = String::from_utf8_lossy(&bytes);
            let matched = visitor_json_rx()
                .captures(&body)
                .or_else(|| visitor_token_rx().captures(&body))
                .and_then(|c| c.get(1))
                .map(|m| Self::normalize_visitor_data(m.as_str()));
            if let Some(vis) = matched
                && !vis.is_empty()
            {
                let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                guard.visitor_data = vis.clone();
                guard.visitor_cached_at = Some(Instant::now());
                return Some(vis);
            }
        }
        None
    }

    async fn query_single_client(
        &self,
        video_id: &str,
        client: ClientKind,
        visitor_data: &str,
    ) -> Result<YouTubeStreamsReply, String> {
        let clean_vis = Self::normalize_visitor_data(visitor_data);
        let payload = json!({
            "videoId": video_id,
            "racyCheckOk": true,
            "contentCheckOk": true,
            "context": {
                "client": client.build_client_json(&clean_vis),
            },
            "playbackContext": {
                "contentPlaybackContext": {
                    "html5Preference": "HTML5_PREF_WANTS"
                }
            }
        });
        let body_bytes = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;

        let endpoint = format!("{}/youtubei/v1/player?prettyPrint=false", self.base_url);
        let mut spec = HttpRequestSpec::new(Method::POST, endpoint);
        spec.user_agent = Some(client.user_agent().to_string());
        spec.post_body = Some(Bytes::from(body_bytes));
        spec.headers
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        spec.headers
            .insert(ACCEPT, HeaderValue::from_static("application/json"));
        spec.headers.insert(
            HeaderName::from_static("x-youtube-client-name"),
            HeaderValue::from_static(client.header_name_id()),
        );
        spec.headers.insert(
            HeaderName::from_static("x-youtube-client-version"),
            HeaderValue::from_static(client.version()),
        );
        spec.headers.insert(
            HeaderName::from_static("x-goog-api-format-version"),
            HeaderValue::from_static("2"),
        );
        if !clean_vis.is_empty()
            && let Ok(hv) = HeaderValue::from_str(&clean_vis)
        {
            spec.headers
                .insert(HeaderName::from_static("x-goog-visitor-id"), hv);
        }

        let resp = self
            .http
            .send(spec)
            .await
            .map_err(|e| format!("{} HTTP error: {e}", client.name()))?;
        let status = resp.status();
        let bytes = read_bounded_bytes(resp, MAX_HTTP_RESPONSE_BYTES, "innertube player")
            .await
            .map_err(|e| format!("{} read error: {e}", client.name()))?;
        if !status.is_success() {
            return Err(format!("{} HTTP status {}", client.name(), status.as_u16()));
        }

        let root: Value = serde_json::from_slice(&bytes)
            .map_err(|e| format!("{} JSON error: {e}", client.name()))?;

        let play_status = root
            .pointer("/playabilityStatus/status")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !play_status.eq_ignore_ascii_case("OK") {
            let reason = root
                .pointer("/playabilityStatus/reason")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(if play_status.is_empty() {
                    "Unplayable"
                } else {
                    play_status
                });
            return Err(format!("{}: {reason}", client.name()));
        }

        let Some(streaming_data) = root.get("streamingData") else {
            return Err(format!("{}: missing streamingData", client.name()));
        };

        let mut raw_formats: Vec<&Value> = Vec::new();
        if let Some(arr) = streaming_data.get("formats").and_then(Value::as_array) {
            raw_formats.extend(arr.iter());
        }
        if let Some(arr) = streaming_data
            .get("adaptiveFormats")
            .and_then(Value::as_array)
        {
            raw_formats.extend(arr.iter());
        }

        let has_explicit_default_audio = raw_formats.iter().any(|f| {
            f.pointer("/audioTrack/audioIsDefault")
                .and_then(Value::as_bool)
                == Some(true)
        });

        let duration_sec = root
            .pointer("/videoDetails/lengthSeconds")
            .and_then(json_value_as_i32)
            .unwrap_or(0);
        let title = root
            .pointer("/videoDetails/title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        let captions = extract_captions(&root);
        let storyboard = extract_storyboard(&root);

        let mut candidates = Vec::new();
        for fmt in raw_formats {
            if let Some(parsed) = parse_format_entry(
                fmt,
                client.user_agent(),
                duration_sec,
                has_explicit_default_audio,
            ) {
                candidates.push(parsed);
            }
        }
        if candidates.is_empty() {
            return Err(format!("{}: zero direct formats available", client.name()));
        }

        let best_m4a = select_best_audio_by_ext(&candidates, "m4a").cloned();
        let best_webm = select_best_audio_by_ext(&candidates, "webm").cloned();

        let mut best_by_res: HashMap<String, YouTubeResolvedStream> = HashMap::new();
        for mut cand in candidates {
            if !cand.has_video {
                continue;
            }
            if !cand.has_audio {
                let companion = if cand.ext.eq_ignore_ascii_case("mp4") {
                    best_m4a.as_ref().or(best_webm.as_ref())
                } else {
                    best_webm.as_ref().or(best_m4a.as_ref())
                };
                let Some(aud) = companion else {
                    continue;
                };
                cand.audio_companion_url = aud.url.clone();
                cand.audio_companion_bytes = aud.size_bytes;
            }
            let key = if cand.resolution.trim().is_empty() {
                format!("itag_{}", cand.itag)
            } else {
                cand.resolution.to_ascii_lowercase()
            };
            let replace = match best_by_res.get(&key) {
                None => true,
                Some(existing) => compare_video_preference(&cand, existing).is_gt(),
            };
            if replace {
                best_by_res.insert(key, cand);
            }
        }

        let mut final_streams: Vec<YouTubeResolvedStream> = best_by_res.into_values().collect();
        final_streams.sort_by(|a, b| {
            let ha = parse_resolution_number(&a.resolution);
            let hb = parse_resolution_number(&b.resolution);
            hb.cmp(&ha).then_with(|| b.bitrate.cmp(&a.bitrate))
        });

        if let Some(aud) = best_m4a.or(best_webm) {
            final_streams.push(aud);
        }

        Ok(YouTubeStreamsReply {
            ok: !final_streams.is_empty(),
            video_id: video_id.to_string(),
            title,
            duration_sec,
            client_used: client.name().to_string(),
            error: String::new(),
            streams: final_streams,
            captions,
            storyboard,
        })
    }
}

/// Selects best video+companion audio (or audio-only stream) from resolved streams.
pub fn select_best_stream_pair(
    reply: &YouTubeStreamsReply,
    desired_quality: &str,
    wants_audio_only: bool,
) -> (Option<YouTubeResolvedStream>, Option<YouTubeResolvedStream>) {
    if reply.streams.is_empty() {
        return (None, None);
    }
    let audio_stream = reply
        .streams
        .iter()
        .find(|s| !s.has_video && s.has_audio)
        .cloned();
    if wants_audio_only {
        return (audio_stream, None);
    }

    let desired_h = parse_resolution_number(desired_quality);
    let mut best_video: Option<&YouTubeResolvedStream> = None;
    for vid in reply.streams.iter().filter(|s| s.has_video) {
        let h = parse_resolution_number(&vid.resolution);
        if desired_h > 0 {
            if h == desired_h {
                best_video = Some(vid);
                break;
            }
        } else {
            if best_video.is_none() {
                best_video = Some(vid);
            }
            if h == 1080 {
                best_video = Some(vid);
                break;
            }
        }
    }
    if best_video.is_none() {
        best_video = reply.streams.iter().find(|s| s.has_video);
    }

    let primary = best_video.cloned();
    let companion = match best_video {
        Some(vid) if !vid.has_audio => {
            if !vid.audio_companion_url.trim().is_empty() {
                Some(YouTubeResolvedStream {
                    url: vid.audio_companion_url.clone(),
                    size_bytes: vid.audio_companion_bytes,
                    has_audio: true,
                    has_video: false,
                    user_agent: vid.user_agent.clone(),
                    ..YouTubeResolvedStream::default()
                })
            } else {
                audio_stream
            }
        }
        _ => None,
    };

    (primary, companion)
}

/// Parses numeric vertical resolution (`1080p60` -> `1080`).
pub fn parse_resolution_number(res: &str) -> i32 {
    resolution_num_rx()
        .captures(res.trim())
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse().ok())
        .unwrap_or(0)
}

/// Maps well-known YouTube itags to standard resolution labels (`137` -> `"1080p"`).
pub fn infer_resolution_from_itag(itag: i32) -> &'static str {
    match itag {
        313 | 315 | 401 | 305 => "2160p",
        271 | 308 | 400 | 304 => "1440p",
        137 | 299 | 248 | 303 | 399 => "1080p",
        22 | 136 | 298 | 247 | 302 | 398 => "720p",
        135 | 244 | 397 => "480p",
        18 | 134 | 243 | 396 => "360p",
        133 | 242 | 395 => "240p",
        160 | 278 | 394 => "144p",
        _ => "",
    }
}

/// Returns `true` if `raw_url` points to a real `googlevideo.com` CDN host.
pub fn is_real_googlevideo_domain(raw_url: &str) -> bool {
    Url::parse(raw_url.trim())
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|h| h == "googlevideo.com" || h.ends_with(".googlevideo.com"))
}

/// Detects unusable `c=WEB`, `sabr=1`, or `ump=1` stream URLs requiring SABR/PO-token chunks.
pub fn is_poisoned_web_googlevideo_url(raw_url: &str) -> bool {
    let Ok(u) = Url::parse(raw_url.trim()) else {
        return false;
    };
    for (k, v) in u.query_pairs() {
        if k == "c" && (v.eq_ignore_ascii_case("WEB") || v.eq_ignore_ascii_case("WEB_REMIX")) {
            return true;
        }
        if (k == "sabr" || k == "ump") && v == "1" {
            return true;
        }
    }
    false
}

/// Strips transient YouTube streaming range/pacing params (`alr`, `rn`, `rbuf`, `ump`, `sabr`,
/// and unsigned `range` unless listed in `sparams`) while preserving raw query encoding and
/// extracting `clen` if present.
pub fn sanitize_googlevideo_url(raw_url: &str) -> (String, Option<i64>) {
    let (clean, clen) = mhs_net::sanitize_googlevideo_url(raw_url);
    (clean, clen.and_then(|c| i64::try_from(c).ok()))
}

fn parse_format_entry(
    fmt: &Value,
    user_agent: &str,
    duration_sec: i32,
    has_explicit_default_audio: bool,
) -> Option<YouTubeResolvedStream> {
    if fmt
        .get("drmFamilies")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        return None;
    }
    let raw_url = fmt
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    if fmt
        .get("signatureCipher")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
        || fmt
            .get("cipher")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    {
        return None;
    }

    let validated = validate_external_uri(raw_url, false).ok()?;
    if !matches!(validated.scheme(), "http" | "https") {
        return None;
    }
    if validated.host_str().is_none_or(is_disallowed_hostname) {
        return None;
    }
    if is_poisoned_web_googlevideo_url(raw_url) {
        return None;
    }

    if has_explicit_default_audio
        && let Some(track) = fmt.get("audioTrack")
        && track.get("audioIsDefault").and_then(Value::as_bool) != Some(true)
    {
        return None;
    }

    let mime_raw = fmt.get("mimeType").and_then(Value::as_str).unwrap_or("");
    let base_mime = mime_raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let codecs = mime_codecs_rx()
        .captures(mime_raw)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .unwrap_or_default();

    let is_audio_mime = base_mime.starts_with("audio/");
    let is_video_mime = base_mime.starts_with("video/");
    if !is_audio_mime && !is_video_mime {
        return None;
    }
    if base_mime.contains("3gpp") {
        return None;
    }

    let itag = fmt.get("itag").and_then(json_value_as_i32).unwrap_or(0);
    let width = fmt.get("width").and_then(json_value_as_i32).unwrap_or(0);
    let height = fmt.get("height").and_then(json_value_as_i32).unwrap_or(0);
    let fps = fmt.get("fps").and_then(json_value_as_i32).unwrap_or(0);
    let audio_channels = fmt
        .get("audioChannels")
        .and_then(json_value_as_i32)
        .unwrap_or(0);
    let has_sample_rate = fmt
        .get("audioSampleRate")
        .and_then(|v| {
            v.as_str()
                .map(|s| !s.trim().is_empty())
                .or_else(|| Some(v.is_number()))
        })
        .unwrap_or(false);

    let has_video = is_video_mime;
    let codecs_lower = codecs.to_ascii_lowercase();
    let has_audio = is_audio_mime
        || audio_channels > 0
        || has_sample_rate
        || codecs_lower.contains("mp4a")
        || codecs_lower.contains("opus")
        || codecs_lower.contains("vorbis");

    let ext = if base_mime.contains("webm") {
        "webm"
    } else if is_audio_mime {
        "m4a"
    } else {
        "mp4"
    };

    let (clean_url, query_clen) = sanitize_googlevideo_url(raw_url);
    let mut size_bytes = fmt
        .get("contentLength")
        .and_then(json_value_as_i64)
        .unwrap_or(-1);
    if size_bytes <= 0
        && let Some(qc) = query_clen
    {
        size_bytes = qc;
    }
    let bitrate = fmt
        .get("averageBitrate")
        .and_then(json_value_as_i64)
        .filter(|&b| b > 0)
        .or_else(|| fmt.get("bitrate").and_then(json_value_as_i64))
        .unwrap_or(0);
    if size_bytes <= 0 && bitrate > 0 && duration_sec > 0 {
        size_bytes = (bitrate * i64::from(duration_sec)) / 8;
    }

    let raw_ql = fmt
        .get("qualityLabel")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let resolution = if has_video {
        if !raw_ql.is_empty() {
            quality_label_p_rx()
                .captures(raw_ql)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().to_string())
                .unwrap_or_else(|| raw_ql.to_string())
        } else if height > 0 {
            let short = if width > 0 { width.min(height) } else { height };
            format!("{short}p")
        } else {
            infer_resolution_from_itag(itag).to_string()
        }
    } else {
        String::new()
    };

    let is_original_audio = if let Some(track) = fmt.get("audioTrack") {
        let disp = track
            .get("displayName")
            .and_then(Value::as_str)
            .unwrap_or("");
        track.get("audioIsDefault").and_then(Value::as_bool) == Some(true)
            || disp.to_ascii_lowercase().contains("original")
    } else {
        is_audio_mime && !has_explicit_default_audio
    };

    let xtags = Url::parse(&clean_url)
        .ok()
        .and_then(|u| {
            u.query_pairs()
                .find(|(k, _)| k == "xtags")
                .map(|(_, v)| v.into_owned())
        })
        .unwrap_or_default();
    let track_id = fmt
        .pointer("/audioTrack/id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let is_drc_audio = xtags.to_ascii_lowercase().contains("drc=1")
        || track_id.to_ascii_lowercase().contains("drc");

    let transfer = fmt
        .pointer("/colorInfo/transferCharacteristics")
        .and_then(Value::as_str)
        .unwrap_or("");
    let is_hdr = transfer.to_ascii_uppercase().contains("SMPTEST2084")
        || transfer.to_ascii_uppercase().contains("ARIB_STD_B67")
        || raw_ql.to_ascii_uppercase().contains("HDR");

    let track_role = if has_video && has_audio {
        "progressive"
    } else if has_video {
        "video_only"
    } else {
        "audio"
    };

    Some(YouTubeResolvedStream {
        itag,
        url: clean_url,
        mime_type: base_mime,
        codecs,
        ext: ext.to_string(),
        width,
        height,
        fps,
        resolution,
        track_role: track_role.to_string(),
        has_video,
        has_audio,
        size_bytes,
        bitrate,
        is_original_audio,
        is_drc_audio,
        is_hdr,
        user_agent: user_agent.to_string(),
        audio_companion_url: String::new(),
        audio_companion_bytes: -1,
    })
}

fn select_best_audio_by_ext<'a>(
    candidates: &'a [YouTubeResolvedStream],
    target_ext: &str,
) -> Option<&'a YouTubeResolvedStream> {
    let mut best: Option<&YouTubeResolvedStream> = None;
    for cand in candidates {
        if cand.has_video || !cand.has_audio || !cand.ext.eq_ignore_ascii_case(target_ext) {
            continue;
        }
        let Some(cur) = best else {
            best = Some(cand);
            continue;
        };
        if cand.is_original_audio != cur.is_original_audio {
            if cand.is_original_audio {
                best = Some(cand);
            }
            continue;
        }
        if (cand.itag == 140) != (cur.itag == 140) {
            if cand.itag == 140 {
                best = Some(cand);
            }
            continue;
        }
        if (cand.itag == 251) != (cur.itag == 251) {
            if cand.itag == 251 {
                best = Some(cand);
            }
            continue;
        }
        if cand.is_drc_audio != cur.is_drc_audio {
            if !cand.is_drc_audio {
                best = Some(cand);
            }
            continue;
        }
        if cand.bitrate > cur.bitrate {
            best = Some(cand);
        }
    }
    best
}

fn compare_video_preference(
    cand: &YouTubeResolvedStream,
    existing: &YouTubeResolvedStream,
) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    if cand.is_hdr != existing.is_hdr {
        return if cand.is_hdr {
            Ordering::Less
        } else {
            Ordering::Greater
        };
    }
    let cand_mp4 = cand.ext.eq_ignore_ascii_case("mp4");
    let ex_mp4 = existing.ext.eq_ignore_ascii_case("mp4");
    if cand_mp4 != ex_mp4 {
        return if cand_mp4 {
            Ordering::Greater
        } else {
            Ordering::Less
        };
    }
    let cand_avc = cand.codecs.to_ascii_lowercase().contains("avc1");
    let ex_avc = existing.codecs.to_ascii_lowercase().contains("avc1");
    if cand_avc != ex_avc {
        return if cand_avc {
            Ordering::Greater
        } else {
            Ordering::Less
        };
    }
    let cand_adaptive = cand.itag != 18 && !cand.audio_companion_url.is_empty();
    let ex_adaptive = existing.itag != 18 && !existing.audio_companion_url.is_empty();
    if cand.itag != 18 && existing.itag == 18 && cand_adaptive {
        return Ordering::Greater;
    }
    if cand.itag == 18 && existing.itag != 18 && ex_adaptive {
        return Ordering::Less;
    }
    cand.fps
        .cmp(&existing.fps)
        .then_with(|| cand.bitrate.cmp(&existing.bitrate))
}

fn extract_captions(root: &Value) -> Vec<YouTubeCaptionTrack> {
    let Some(arr) = root
        .pointer("/captions/playerCaptionsTracklistRenderer/captionTracks")
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let base_url = item
                .get("baseUrl")
                .and_then(Value::as_str)?
                .trim()
                .to_string();
            if base_url.is_empty() {
                return None;
            }
            let name = item
                .pointer("/name/simpleText")
                .and_then(Value::as_str)
                .or_else(|| item.pointer("/name/runs/0/text").and_then(Value::as_str))
                .unwrap_or("")
                .to_string();
            let vss_id = item
                .get("vssId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let language_code = item
                .get("languageCode")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let is_translatable = item
                .get("isTranslatable")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Some(YouTubeCaptionTrack {
                base_url,
                name,
                vss_id,
                language_code,
                is_translatable,
            })
        })
        .collect()
}

fn extract_storyboard(root: &Value) -> Option<YouTubeStoryboardSpec> {
    let spec = root
        .pointer("/storyboards/playerStoryboardSpecRenderer/spec")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(YouTubeStoryboardSpec {
        spec: spec.to_string(),
    })
}

fn store_bounded_stream(
    cache: &mut InnerTubeCache,
    video_id: String,
    reply: YouTubeStreamsReply,
    ttl: Duration,
) {
    let now = Instant::now();
    cache
        .streams
        .retain(|_, entry| now.saturating_duration_since(entry.cached_at) < ttl);
    if !cache.streams.contains_key(&video_id) {
        while cache.streams.len() >= MAX_STREAM_CACHE_ENTRIES {
            let Some(oldest) = cache.stream_order.pop_front() else {
                break;
            };
            cache.streams.remove(&oldest);
        }
        cache.stream_order.push_back(video_id.clone());
    }
    cache.streams.insert(
        video_id,
        CachedStreamEntry {
            cached_at: now,
            reply,
        },
    );
}

fn store_bounded_title(cache: &mut InnerTubeCache, query: String, video_id: String) {
    if !cache.title_to_id.contains_key(&query) {
        while cache.title_to_id.len() >= MAX_TITLE_CACHE_ENTRIES {
            let Some(oldest) = cache.title_order.pop_front() else {
                break;
            };
            cache.title_to_id.remove(&oldest);
        }
        cache.title_order.push_back(query.clone());
    }
    cache.title_to_id.insert(query, video_id);
}

fn json_value_as_i32(v: &Value) -> Option<i32> {
    if let Some(n) = v.as_i64() {
        return i32::try_from(n).ok();
    }
    if let Some(f) = v.as_f64() {
        return Some(f.round() as i32);
    }
    v.as_str().and_then(|s| s.trim().parse::<i32>().ok())
}

fn json_value_as_i64(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        return Some(n);
    }
    v.as_str().and_then(|s| s.trim().parse::<i64>().ok())
}

fn percent_decode_str(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn visitor_json_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| Regex::new(r#""VISITOR_DATA"\s*:\s*"([^"]+)""#).expect("visitor json rx"))
}

fn visitor_token_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| Regex::new(r"(Cgt[A-Za-z0-9_\-%=]{16,})").expect("visitor token rx"))
}

fn watch_path_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| {
        Regex::new(r"(?i)^/(?:shorts|embed|live|v|reels)/([A-Za-z0-9_-]{11})(?:[/?#]|$)")
            .expect("watch path rx")
    })
}

fn desc_video_id_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| Regex::new(r"(?:v=|yt:|youtu\.be/)([A-Za-z0-9_-]{11})").expect("desc rx"))
}

fn bracket_suffix_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| Regex::new(r"\s*\[[^\]]+\]\s*(?:_\d+)?$").expect("bracket suffix rx"))
}

fn trailing_idx_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| Regex::new(r"_\d+$").expect("trailing index rx"))
}

fn search_renderer_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| {
        Regex::new(r#""videoRenderer"\s*:\s*\{\s*"videoId"\s*:\s*"([A-Za-z0-9_-]{11})""#)
            .expect("search renderer rx")
    })
}

fn search_fallback_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| Regex::new(r#""videoId"\s*:\s*"([A-Za-z0-9_-]{11})""#).expect("search fb rx"))
}

fn mime_codecs_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| Regex::new(r#"(?i)codecs="([^"]+)""#).expect("codecs rx"))
}

fn quality_label_p_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| Regex::new(r"^(\d{3,4}p)").expect("ql rx"))
}

fn resolution_num_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| Regex::new(r"(\d{3,4})").expect("res num rx"))
}
