use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use chrono::{DateTime, NaiveDateTime, Utc};
use mhs_core::error::{MhsError, MhsResult};
use mhs_core::format::wildcard_matches;
use mhs_core::models::{AppConfig, DownloadItem, DownloadStatus, SegmentChunk};
use mhs_core::path_safety::{
    resolve_part_file_strictly_under_dir, resolve_path_strictly_under_root, sanitize_file_name,
};
use mhs_core::rate_limit::GcraLimiter;
use mhs_core::ssrf::is_browser_service_worker_virtual_url;
use mhs_net::is_any_adapter_spec;
pub use mhs_net::{
    HttpRequestSpec, MhsHttpClient, NetworkPolicyManager, is_direct_mobile_googlevideo_url,
    is_real_googlevideo_domain, is_unexpected_html_error_payload, sanitize_googlevideo_url,
    sanitize_media_cdn_url,
};
use mhs_win32::{SparsePartFile, has_reparse_point_in_path, move_file_atomic};
use reqwest::Method;
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::disk_pool::{DISK_WRITE_CHUNK_BYTES, OverlappedDiskPool};
use crate::map_win32;
use crate::relay_hub::{BrowserRelayHub, RelayJobRequest, RelayProgressCallback};
use crate::segment_table::{
    AtomicSegmentSlot, DEFAULT_MAX_CONNECTIONS, DEFAULT_MAX_DYNAMIC_SEGMENTS,
    MIN_MULTI_SEGMENT_BYTES, OPEN_END, SLOT_ACTIVE, SLOT_CANCELLED, SLOT_COMPLETED, SLOT_ERROR,
    SegmentTable, UNLOCKED_MAX_CONNECTIONS, UNLOCKED_MAX_DYNAMIC_SEGMENTS,
};

const MAX_HOST_RATE_ENTRIES: usize = 1024;
const MAX_RETRY_AFTER_SECS: u64 = 120;
const DEFAULT_TTFB_PREEMPT_MS: u64 = 3000;
const DEFAULT_SLOW_SHED_MS: u64 = 4000;
const SLOW_PEAK_THRESHOLD_BPS: u64 = 65_536;
const RESUME_OVERLAP_BYTES: usize = 64;
const MAX_TRANSIENT_RETRIES: usize = 3;
const ITEM_LIMITER_MIN_FLOOR_BPS: u64 = 4_096;
const BROWSER_SW_VIRTUAL_DOWNLOAD_404_MSG: &str = "Browser Service Worker virtual download (e.g. WeTransfer local-bartender) cannot be downloaded externally; please download it directly in your browser.";

/// Progress snapshot emitted during HTTP segmented transfers.
#[derive(Debug, Clone)]
pub struct TransferProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed_bps: f64,
    pub eta_seconds: Option<i64>,
    pub active_workers: usize,
    pub status: DownloadStatus,
    pub status_text: String,
    pub resume_supported: Option<bool>,
    pub server_ip: Option<String>,
    pub server_country_code: Option<String>,
    pub segments: Option<Vec<SegmentChunk>>,
    pub preserve_byte_totals: bool,
}

impl Default for TransferProgress {
    fn default() -> Self {
        Self {
            downloaded_bytes: 0,
            total_bytes: None,
            speed_bps: 0.0,
            eta_seconds: None,
            active_workers: 0,
            status: DownloadStatus::Downloading,
            status_text: String::new(),
            resume_supported: None,
            server_ip: None,
            server_country_code: None,
            segments: None,
            preserve_byte_totals: false,
        }
    }
}

/// Callback receiving throttled (`>= 250ms`) transfer progress snapshots.
pub type ProgressCallback = Arc<dyn Fn(TransferProgress) + Send + Sync>;

/// Completion metadata returned by [`DynamicSegmentEngine::download_item`].
#[derive(Debug, Clone)]
pub struct TransferOutcome {
    pub target_path: PathBuf,
    pub total_bytes: u64,
    pub sha256_hex: String,
    pub used_browser_relay: bool,
    pub fell_back_to_single_stream: bool,
    pub restarted_from_overlap_mismatch: bool,
    pub steals_performed: usize,
    pub redirected_hls_url: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct HostAdaptiveState {
    cap: Option<usize>,
    cooldown_until: Option<Instant>,
}

/// Returns `true` if `raw_url` targets `googlevideo.com` or contains `/videoplayback`.
pub fn is_googlevideo_url(raw_url: &str) -> bool {
    let Ok(u) = Url::parse(raw_url.trim()) else {
        return false;
    };
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    host == "googlevideo.com"
        || host.ends_with(".googlevideo.com")
        || u.path().to_ascii_lowercase().contains("/videoplayback")
}

/// Returns GoogleVideo burst slice cap (`1 MiB` for audio, `4 MiB` for video), or `None` for non-GoogleVideo URLs.
pub fn googlevideo_burst_slice_bytes(raw_url: &str) -> Option<u64> {
    if !is_real_googlevideo_domain(raw_url) {
        return None;
    }
    if let Ok(u) = Url::parse(raw_url.trim()) {
        for (k, v) in u.query_pairs() {
            if k.eq_ignore_ascii_case("mime")
                && v.trim()
                    .get(..6)
                    .is_some_and(|p| p.eq_ignore_ascii_case("audio/"))
            {
                return Some(1_048_576);
            }
        }
    }
    if raw_url.to_ascii_lowercase().contains("mime=audio") {
        return Some(1_048_576);
    }
    Some(4_194_304)
}

/// Parses an HTTP `Retry-After` header (integer seconds or RFC 9110 IMF-fixdate/RFC 2822),
/// clamped to `1..=120` seconds.
pub fn parse_retry_after_secs(header_val: &str) -> Option<u64> {
    let trimmed = header_val.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(sec) = trimmed.parse::<u64>() {
        if sec > 0 {
            return Some(sec.min(MAX_RETRY_AFTER_SECS));
        }
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc2822(trimmed) {
        let diff = dt
            .with_timezone(&Utc)
            .signed_duration_since(Utc::now())
            .num_seconds();
        if diff > 0 {
            return Some((diff as u64).min(MAX_RETRY_AFTER_SECS));
        }
        return None;
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, "%a, %d %b %Y %H:%M:%S GMT") {
        let dt = naive.and_utc();
        let diff = dt.signed_duration_since(Utc::now()).num_seconds();
        if diff > 0 {
            return Some((diff as u64).min(MAX_RETRY_AFTER_SECS));
        }
    }
    None
}

fn parse_content_range_header(raw: &str) -> Option<(u64, u64, Option<u64>)> {
    let trimmed = raw.trim();
    if trimmed.len() < 6 || !trimmed[..5].eq_ignore_ascii_case("bytes") {
        return None;
    }
    if !trimmed.as_bytes()[5].is_ascii_whitespace() {
        return None;
    }
    let rest = trimmed[5..].trim_start();
    let (range_part, total_part) = rest.split_once('/')?;
    let range_part = range_part.trim();
    let total_part = total_part.trim();
    if range_part == "*" {
        return None;
    }
    let (s_str, e_str) = range_part.split_once('-')?;
    let start: u64 = s_str.trim().parse().ok()?;
    let end: u64 = e_str.trim().parse().ok()?;
    if end < start {
        return None;
    }
    let total = if total_part == "*" {
        None
    } else {
        let t: u64 = total_part.parse().ok()?;
        if end >= t {
            return None;
        }
        Some(t)
    };
    Some((start, end, total))
}

fn remove_part_file_strict(part_path: &Path) -> MhsResult<()> {
    match std::fs::remove_file(part_path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(MhsError::Io(e)),
    }
}

fn is_weak_etag(etag: &str) -> bool {
    etag.trim_start()
        .get(..2)
        .is_some_and(|p| p.eq_ignore_ascii_case("W/"))
}

fn is_placeholder_filename(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("download.bin")
        || trimmed.eq_ignore_ascii_case("shihab_download.bin")
        || trimmed.eq_ignore_ascii_case("videoplayback")
        || trimmed.eq_ignore_ascii_case("uc")
}

pub(crate) async fn apply_gcra_limit(
    limiter: Option<&GcraLimiter>,
    bytes: usize,
    cancel: &CancellationToken,
) -> MhsResult<()> {
    let Some(lim) = limiter else {
        return Ok(());
    };
    if bytes == 0 || lim.rate_bps() == 0 {
        return Ok(());
    }
    let mut delay = lim.acquire_delay(bytes as u64);
    while !delay.is_zero() {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(MhsError::Cancelled),
            _ = tokio::time::sleep(delay) => {}
        }
        delay = lim.pending_delay();
    }
    Ok(())
}

/// Lock-free async HTTP/2 dynamic segment download engine powered by [`SegmentTable`],
/// [`OverlappedDiskPool`], [`mhs_core::GcraLimiter`], and [`BrowserRelayHub`].
pub struct DynamicSegmentEngine {
    policy: Arc<NetworkPolicyManager>,
    http_client: MhsHttpClient,
    disk_pool: Arc<OverlappedDiskPool>,
    relay_hub: Arc<BrowserRelayHub>,
    global_limiter: Arc<GcraLimiter>,
    host_throttle: Arc<Mutex<HashMap<String, HostAdaptiveState>>>,
    ttfb_preempt_timeout: Duration,
    slow_shed_timeout: Duration,
}

impl DynamicSegmentEngine {
    /// Creates a [`DynamicSegmentEngine`] wired to `policy`, `disk_pool`, and `relay_hub`.
    pub fn new(
        policy: Arc<NetworkPolicyManager>,
        disk_pool: Arc<OverlappedDiskPool>,
        relay_hub: Arc<BrowserRelayHub>,
    ) -> Self {
        let cfg = policy.config_snapshot();
        let limiter = crate::global_limiter_from_config(&cfg);
        Self::with_global_limiter(policy, disk_pool, relay_hub, limiter)
    }

    pub fn with_global_limiter(
        policy: Arc<NetworkPolicyManager>,
        disk_pool: Arc<OverlappedDiskPool>,
        relay_hub: Arc<BrowserRelayHub>,
        global_limiter: Arc<GcraLimiter>,
    ) -> Self {
        let http_client = MhsHttpClient::new(policy.clone());
        Self {
            policy,
            http_client,
            disk_pool,
            relay_hub,
            global_limiter,
            host_throttle: Arc::new(Mutex::new(HashMap::new())),
            ttfb_preempt_timeout: Duration::from_millis(DEFAULT_TTFB_PREEMPT_MS),
            slow_shed_timeout: Duration::from_millis(DEFAULT_SLOW_SHED_MS),
        }
    }

    pub fn global_limiter(&self) -> &Arc<GcraLimiter> {
        &self.global_limiter
    }

    /// Overrides TTFB preemption (`3000ms`) and slow-connection shedding (`4000ms`) timers.
    pub fn with_timeouts(mut self, ttfb_preempt: Duration, slow_shed: Duration) -> Self {
        self.ttfb_preempt_timeout = ttfb_preempt;
        self.slow_shed_timeout = slow_shed;
        self
    }

    /// Returns the shared [`OverlappedDiskPool`].
    pub fn disk_pool(&self) -> &Arc<OverlappedDiskPool> {
        &self.disk_pool
    }

    /// Returns the shared [`BrowserRelayHub`].
    pub fn relay_hub(&self) -> &Arc<BrowserRelayHub> {
        &self.relay_hub
    }

    /// Returns the shared [`NetworkPolicyManager`].
    pub fn policy(&self) -> &Arc<NetworkPolicyManager> {
        &self.policy
    }

    /// Updates the global GCRA speed limit (`enabled == false` or `limit_kb <= 0` disables throttling).
    pub fn set_global_speed_limit_kb(&self, enabled: bool, limit_kb: i32) {
        let bps = if enabled && limit_kb > 0 {
            (limit_kb as u64).saturating_mul(1024)
        } else {
            0
        };
        self.global_limiter.set_rate(bps);
    }

    /// Computes effective connection limit for `host` honoring global cap (`32`/`128`),
    /// per-host wildcard limits, `transient_max_chunks`, and adaptive 429/503 throttling.
    pub fn effective_host_cap(
        &self,
        host: &str,
        item: &DownloadItem,
        transient_max_chunks: Option<usize>,
    ) -> usize {
        let cfg = self.policy.config_snapshot();
        let global_cap = if cfg.allow_more_than_32_connections {
            UNLOCKED_MAX_CONNECTIONS
        } else {
            DEFAULT_MAX_CONNECTIONS
        };
        let requested = if item.max_connections > 0 {
            item.max_connections as usize
        } else if cfg.default_max_connections > 0 {
            cfg.default_max_connections as usize
        } else {
            8
        };
        let mut effective = requested.clamp(1, global_cap);
        if let Some(t_max) = transient_max_chunks
            && t_max > 0
        {
            effective = effective.min(t_max);
        }

        let clean_host = host.trim().to_ascii_lowercase();
        if !clean_host.is_empty() {
            for rule in &cfg.host_connection_limits {
                if rule.host_pattern.trim().is_empty() || rule.max_connections <= 0 {
                    continue;
                }
                let pat = rule.host_pattern.trim();
                if clean_host.eq_ignore_ascii_case(pat) || wildcard_matches(&clean_host, pat) {
                    effective = effective.min(rule.max_connections as usize);
                }
            }

            let map = self.host_throttle.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = map.get(&clean_host)
                && let Some(adaptive) = entry.cap
                && adaptive > 0
            {
                effective = effective.min(adaptive);
            }
        }
        effective.max(1)
    }

    /// Records a `429`/`503` throttle signal for `host`, halving its concurrency (`floor = 1`)
    /// and enforcing a `Retry-After` cooldown (default `2s`, capped at `120s`, max `1024` hosts).
    pub fn record_host_throttle(
        &self,
        host: &str,
        retry_after_header: Option<&str>,
        current_desired: usize,
    ) {
        let clean_host = host.trim().to_ascii_lowercase();
        if clean_host.is_empty() {
            return;
        }
        let retry_sec = retry_after_header
            .and_then(parse_retry_after_secs)
            .unwrap_or(2);
        let until = Instant::now() + Duration::from_secs(retry_sec);

        let mut map = self.host_throttle.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_HOST_RATE_ENTRIES && !map.contains_key(&clean_host) {
            map.clear();
        }
        let entry = map.entry(clean_host).or_default();
        let prev = entry.cap.unwrap_or_else(|| current_desired.max(1)).max(1);
        entry.cap = Some((prev / 2).max(1));
        entry.cooldown_until = Some(match entry.cooldown_until {
            Some(existing) if existing > until => existing,
            _ => until,
        });
    }

    async fn wait_host_cooldown(&self, host: &str, cancel: &CancellationToken) -> MhsResult<()> {
        wait_host_cooldown_map(&self.host_throttle, host, cancel).await
    }

    /// Executes a complete HTTP(S) download (with probe, RFC 9110 validation, 64-byte resume overlap
    /// verification, live CAS work-stealing, HTTP 200 fallback, optional `BrowserRelayHub` fallback,
    /// and atomic `.mhs.part` finalization).
    pub async fn download_item(
        &self,
        item: &mut DownloadItem,
        cancel: CancellationToken,
        progress_cb: Option<ProgressCallback>,
    ) -> MhsResult<TransferOutcome> {
        self.download_item_with_relay_policy(item, cancel, progress_cb, false)
            .await
    }

    /// Executes a complete HTTP(S) download with explicit control over whether non-mobile
    /// `googlevideo.com` `401`/`403` errors may fall back to [`BrowserRelayHub`] (used after
    /// InnerTube URL refresh has already been attempted).
    pub async fn download_item_with_relay_policy(
        &self,
        item: &mut DownloadItem,
        cancel: CancellationToken,
        progress_cb: Option<ProgressCallback>,
        allow_googlevideo_relay: bool,
    ) -> MhsResult<TransferOutcome> {
        if cancel.is_cancelled() {
            return Err(MhsError::Cancelled);
        }

        let cfg = self.policy.config_snapshot();
        let vpn_nic_bound = !is_any_adapter_spec(&cfg.bound_network_adapter);
        self.set_global_speed_limit_kb(cfg.global_speed_limiter_enabled, cfg.global_speed_limit_kb);

        let save_dir_str = item.save_directory.trim().to_string();
        if save_dir_str.is_empty() {
            return Err(MhsError::PathUnsafe("empty save_directory".into()));
        }
        let save_dir = PathBuf::from(&save_dir_str);
        if has_reparse_point_in_path(&save_dir) {
            return Err(MhsError::PathUnsafe(format!(
                "unsafe NTFS reparse point in save_directory: {}",
                save_dir.display()
            )));
        }

        let safe_name = sanitize_file_name(&item.file_name);
        let mut target_path = resolve_path_strictly_under_root(&save_dir, &safe_name)?;
        if has_reparse_point_in_path(&target_path) {
            return Err(MhsError::PathUnsafe(format!(
                "unsafe NTFS reparse point in target path: {}",
                target_path.display()
            )));
        }

        let staging_dir = crate::resolve_staging_dir(&cfg, &save_dir);
        let default_part_name = format!("{safe_name}.mhs.part");
        let raw_part = if item.part_file_path.trim().is_empty() {
            default_part_name.as_str()
        } else {
            item.part_file_path.trim()
        };
        let part_path = if !item.part_file_path.trim().is_empty() {
            resolve_part_file_strictly_under_dir(&staging_dir, raw_part, &safe_name).or_else(
                |_| resolve_part_file_strictly_under_dir(&save_dir, raw_part, &safe_name),
            )?
        } else {
            resolve_part_file_strictly_under_dir(&staging_dir, raw_part, &safe_name)?
        };
        if has_reparse_point_in_path(&part_path) {
            return Err(MhsError::PathUnsafe(format!(
                "unsafe NTFS reparse point in .mhs.part path: {}",
                part_path.display()
            )));
        }
        item.part_file_path = part_path.to_string_lossy().into_owned();

        // Media CDN URL sanitization (fbcdn.net / cdninstagram.com bytestart/byteend/alr)
        let sanitized_cdn = sanitize_media_cdn_url(&item.url);
        if sanitized_cdn != item.url {
            item.url = sanitized_cdn;
        }

        // GoogleVideo URL sanitization before probe/transfer
        if is_googlevideo_url(&item.url) {
            let (clean, clen) = sanitize_googlevideo_url(&item.url);
            item.url = clean;
            if item.total_bytes <= 0
                && let Some(c) = clen
                && let Ok(c_i64) = i64::try_from(c)
            {
                item.total_bytes = c_i64;
            }
        }

        let initial_host = Url::parse(&item.url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .unwrap_or_default();
        self.wait_host_cooldown(&initial_host, &cancel).await?;
        let mut probe_spec = build_item_request_spec(item, &item.url);
        probe_spec.retry_own_ua_on_403_412 = true;
        let probe = self.http_client.probe_url_with_spec(probe_spec).await?;
        if cancel.is_cancelled() {
            return Err(MhsError::Cancelled);
        }

        let mut effective_url = if !probe.final_url.is_empty() {
            sanitize_media_cdn_url(&probe.final_url)
        } else {
            item.url.clone()
        };

        let has_existing_progress =
            item.downloaded_bytes > 0 || item.segments.iter().any(|s| s.downloaded_bytes > 0);
        let mut direct_relay_fallback_status: Option<u16> = None;
        if probe.success {
            if probe.status_code != 200 && probe.status_code != 206 {
                return Err(MhsError::HttpStatus {
                    status: probe.status_code,
                    message: format!("HTTP {}", probe.status_code),
                });
            }
            if probe.is_hls_playlist || effective_url.to_ascii_lowercase().contains(".m3u8") {
                item.url = effective_url.clone();
                item.is_hls_stream = true;
                return Ok(TransferOutcome {
                    target_path,
                    total_bytes: 0,
                    sha256_hex: String::new(),
                    used_browser_relay: false,
                    fell_back_to_single_stream: false,
                    restarted_from_overlap_mismatch: false,
                    steals_performed: 0,
                    redirected_hls_url: Some(effective_url),
                });
            }
            if probe.is_html_page
                && is_unexpected_html_error_payload(
                    &item.file_name,
                    &probe.content_type,
                    probe.content_length,
                    &[],
                )
            {
                if item.source_tab_id >= 0 && !is_real_googlevideo_domain(&effective_url) {
                    if vpn_nic_bound {
                        return Err(MhsError::VpnKillSwitch(
                            "VPN kill-switch blocked Browser Relay fallback while a bound network adapter is active"
                                .into(),
                        ));
                    }
                    direct_relay_fallback_status = Some(probe.status_code);
                } else {
                    return Err(MhsError::Io(io::Error::other(format!(
                        "Server returned an HTML error or login page instead of the requested file ({})",
                        item.file_name
                    ))));
                }
            } else {
                // RFC 9110 Validator Check on Resume (Strong ETag + Last-Modified + Content-Length)
                let probe_host = Url::parse(&effective_url)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_string))
                    .unwrap_or_default();
                if has_existing_progress {
                    let same_host = item.etag_host.is_empty()
                        || item.etag_host.eq_ignore_ascii_case(&probe_host);
                    let strong_etag_mismatch = same_host
                        && !item.etag.is_empty()
                        && !probe.etag.is_empty()
                        && !is_weak_etag(&item.etag)
                        && !is_weak_etag(&probe.etag)
                        && item.etag != probe.etag;
                    let last_mod_mismatch = same_host
                        && item.etag.is_empty()
                        && !item.server_last_modified.is_empty()
                        && !probe.last_modified.is_empty()
                        && item.server_last_modified != probe.last_modified;
                    let length_mismatch = item.total_bytes > 0
                        && probe.content_length > 0
                        && item.total_bytes != probe.content_length;

                    if strong_etag_mismatch || last_mod_mismatch || length_mismatch {
                        item.segments.clear();
                        item.downloaded_bytes = 0;
                        item.total_bytes = if probe.content_length >= 0 {
                            probe.content_length
                        } else {
                            -1
                        };
                        remove_part_file_strict(&part_path)?;
                    } else if item.total_bytes <= 0 && probe.content_length >= 0 {
                        item.total_bytes = probe.content_length;
                    }
                } else if probe.content_length >= 0 {
                    // Fresh download: unconditionally replace any pre-populated extension
                    // bitrate estimate with the authoritative server Content-Length.
                    item.total_bytes = probe.content_length;
                    if !item.segments.is_empty() {
                        item.segments.clear();
                    }
                } else {
                    // Fresh download with unknown/chunked length: clear any stale estimate so
                    // we never clamp, zero-pad, or fail 206 Content-Range checks falsely.
                    item.total_bytes = -1;
                    if !item.segments.is_empty() {
                        item.segments.clear();
                    }
                }

                if !probe.etag.trim().is_empty() {
                    item.etag = probe.etag.clone();
                    item.etag_host = probe_host;
                }
                if item.expected_checksum.trim().is_empty()
                    && let Some(ref digest) = probe.digest_spec
                {
                    item.expected_checksum =
                        format!("{}:{}", digest.algo.prefix_name(), digest.hex);
                }
                if !probe.server_ip.is_empty() {
                    item.server_ip = probe.server_ip.clone();
                    item.server_country_code = probe.server_country_code.clone();
                }
                item.resume_supported = probe.accepts_ranges && item.total_bytes > 0;
                if !probe.last_modified.trim().is_empty() {
                    item.server_last_modified = probe.last_modified.clone();
                }
                if is_placeholder_filename(&item.file_name) && !probe.suggested_file_name.is_empty()
                {
                    let suggested = sanitize_file_name(&probe.suggested_file_name);
                    let new_target = resolve_path_strictly_under_root(&save_dir, &suggested)?;
                    if !has_reparse_point_in_path(&new_target) {
                        item.file_name = suggested;
                        target_path = new_target;
                    }
                }
            }
        } else {
            if !probe.server_ip.is_empty() {
                item.server_ip = probe.server_ip.clone();
                item.server_country_code = probe.server_country_code.clone();
            }
            if !has_existing_progress {
                item.total_bytes = -1;
                if !item.segments.is_empty() {
                    item.segments.clear();
                }
            }
            if probe.status_code == 404
                && (is_browser_service_worker_virtual_url(&item.url)
                    || is_browser_service_worker_virtual_url(&effective_url))
            {
                return Err(MhsError::HttpStatus {
                    status: 404,
                    message: BROWSER_SW_VIRTUAL_DOWNLOAD_404_MSG.to_string(),
                });
            }
            let is_gv = is_real_googlevideo_domain(&effective_url);
            if matches!(probe.status_code, 401 | 403) && is_gv && !allow_googlevideo_relay {
                return Err(MhsError::HttpStatus {
                    status: probe.status_code,
                    message: format!("HTTP {}", probe.status_code),
                });
            }
            let relay_eligible_status = if !is_gv {
                matches!(probe.status_code, 401 | 403 | 429 | 503)
            } else {
                allow_googlevideo_relay
                    && matches!(probe.status_code, 401 | 403)
                    && !is_direct_mobile_googlevideo_url(&effective_url)
            };
            if relay_eligible_status && item.source_tab_id >= 0 {
                if vpn_nic_bound {
                    return Err(MhsError::VpnKillSwitch(
                        "VPN kill-switch blocked Browser Relay fallback while a bound network adapter is active"
                            .into(),
                    ));
                }
                direct_relay_fallback_status = Some(probe.status_code);
            }
        }

        if is_real_googlevideo_domain(&effective_url) {
            let (_, gv_clen) = sanitize_googlevideo_url(&effective_url);
            if let Some(c) = gv_clen
                && c > 0
            {
                if item.total_bytes <= 0
                    && let Ok(c_i64) = i64::try_from(c)
                {
                    item.total_bytes = c_i64;
                }
                item.resume_supported = true;
            }
        }

        // Zero-byte file fast path
        if direct_relay_fallback_status.is_none() && item.total_bytes == 0 {
            let empty_file = self
                .disk_pool
                .open_or_create(part_path.clone(), Some(0), cfg.enable_sparse_files)
                .await?;
            self.disk_pool.flush_all(empty_file.clone()).await?;
            let (sha256_hex, len) = self
                .disk_pool
                .compute_sha256_and_len(empty_file.clone())
                .await?;
            drop(empty_file);
            finalize_move(&part_path, &target_path)?;
            apply_completed_item_fields(item, &sha256_hex, len, Vec::new());
            return Ok(TransferOutcome {
                target_path,
                total_bytes: len,
                sha256_hex,
                used_browser_relay: false,
                fell_back_to_single_stream: false,
                restarted_from_overlap_mismatch: false,
                steals_performed: 0,
                redirected_hls_url: None,
            });
        }

        let item_limiter = if item.use_item_speed_limit && item.item_speed_limit_kb > 0 {
            Some(Arc::new(GcraLimiter::new(
                (item.item_speed_limit_kb as u64).saturating_mul(1024),
                ITEM_LIMITER_MIN_FLOOR_BPS,
            )))
        } else {
            None
        };

        let mut used_browser_relay = false;
        let mut fell_back_to_single_stream = false;
        let mut restarted_from_overlap_mismatch = false;
        let mut steals_performed = 0usize;
        let mut prefetched_200_resp: Option<reqwest::Response> = None;
        let mut open_part_file: Option<Arc<SparsePartFile>> = None;

        if direct_relay_fallback_status.is_some() {
            self.execute_relay_into_part(
                item,
                &effective_url,
                &part_path,
                &cfg,
                &cancel,
                progress_cb.clone(),
            )
            .await?;
            used_browser_relay = true;
        } else {
            effective_url = effective_url.trim().to_string();
            loop {
                let total_opt = if item.total_bytes >= 0 {
                    Some(item.total_bytes as u64)
                } else {
                    None
                };

                let resuming_existing = item.resume_supported
                    && !item.segments.is_empty()
                    && (item.downloaded_bytes > 0
                        || item.segments.iter().any(|s| s.downloaded_bytes > 0));
                let part_file = if resuming_existing {
                    self.disk_pool
                        .open_or_create(part_path.clone(), total_opt, cfg.enable_sparse_files)
                        .await?
                } else {
                    let f = self
                        .disk_pool
                        .open_or_create(part_path.clone(), Some(0), cfg.enable_sparse_files)
                        .await?;
                    if let Some(total) = total_opt
                        && total > 0
                    {
                        self.disk_pool.set_len(f.clone(), total).await?;
                    }
                    f
                };
                let mut disk_len = part_file.len().map_err(map_win32)?;

                let host = Url::parse(&effective_url)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_string))
                    .unwrap_or_default();
                let desired_conns = self.effective_host_cap(&host, item, None);
                let max_segments = if cfg.allow_more_than_32_connections {
                    UNLOCKED_MAX_DYNAMIC_SEGMENTS
                } else {
                    DEFAULT_MAX_DYNAMIC_SEGMENTS
                };

                let table = Arc::new(if !item.segments.is_empty() && item.resume_supported {
                    SegmentTable::from_persisted_segments(
                        &item.segments,
                        disk_len,
                        total_opt,
                        desired_conns,
                        max_segments,
                        item.resume_supported,
                    )
                } else {
                    SegmentTable::new(
                        total_opt,
                        desired_conns,
                        max_segments,
                        item.resume_supported,
                    )
                });
                if table.total_downloaded() == 0 && disk_len != total_opt.unwrap_or(0) {
                    if disk_len > 0 {
                        self.disk_pool.set_len(part_file.clone(), 0).await?;
                    }
                    if let Some(total) = total_opt
                        && total > 0
                    {
                        self.disk_pool.set_len(part_file.clone(), total).await?;
                    }
                    disk_len = part_file.len().map_err(map_win32)?;
                }
                let _ = disk_len;

                item.set_status(DownloadStatus::Downloading, "Downloading");
                item.segments = table.to_persisted_segments(&item.part_file_path);
                if let Some(ref pcb) = progress_cb {
                    pcb(TransferProgress {
                        downloaded_bytes: table.total_downloaded(),
                        total_bytes: total_opt,
                        speed_bps: 0.0,
                        eta_seconds: None,
                        active_workers: table.allocated_len(),
                        status: DownloadStatus::Downloading,
                        status_text: "Downloading".to_string(),
                        resume_supported: Some(item.resume_supported),
                        server_ip: (!item.server_ip.is_empty()).then(|| item.server_ip.clone()),
                        server_country_code: (!item.server_country_code.is_empty())
                            .then(|| item.server_country_code.clone()),
                        segments: Some(item.segments.clone()),
                        preserve_byte_totals: false,
                    });
                }

                let gv_slice_cap = if item.resume_supported {
                    googlevideo_burst_slice_bytes(&effective_url)
                } else {
                    None
                };
                let if_range_val = if !item.etag.trim().is_empty() && !is_weak_etag(&item.etag) {
                    item.etag.trim().to_string()
                } else if !item.server_last_modified.trim().is_empty() {
                    item.server_last_modified.trim().to_string()
                } else {
                    String::new()
                };

                let coord_res = self
                    .run_coordinator(CoordinatorParams {
                        effective_url: &effective_url,
                        host: &host,
                        item,
                        table: table.clone(),
                        part_file: part_file.clone(),
                        total_opt,
                        max_segments,
                        desired_conns,
                        gv_slice_cap,
                        if_range_val: &if_range_val,
                        cfg: &cfg,
                        item_limiter: item_limiter.clone(),
                        cancel: &cancel,
                        progress_cb: progress_cb.clone(),
                        prefetched_200: prefetched_200_resp.take(),
                    })
                    .await;

                match coord_res {
                    Ok(CoordResult::Completed { steals }) => {
                        steals_performed += steals;
                        item.segments = table.to_persisted_segments(&item.part_file_path);
                        open_part_file = Some(part_file);
                        break;
                    }
                    Ok(CoordResult::Http200Fallback(resp_opt, cl_opt)) => {
                        fell_back_to_single_stream = true;
                        item.resume_supported = false;
                        item.segments.clear();
                        item.downloaded_bytes = 0;
                        item.total_bytes = resp_opt
                            .as_ref()
                            .and_then(|r| r.content_length())
                            .or(cl_opt)
                            .and_then(|cl| i64::try_from(cl).ok())
                            .unwrap_or(-1);
                        // Wipe any partial data before single-stream restart from byte 0
                        self.disk_pool.set_len(part_file.clone(), 0).await?;
                        drop(part_file);
                        prefetched_200_resp = resp_opt;
                        continue;
                    }
                    Ok(CoordResult::OverlapMismatch) => {
                        if restarted_from_overlap_mismatch {
                            drop(part_file);
                            return Err(MhsError::Io(io::Error::other(
                                "Resume overlap verification failed: remote file bytes changed on server.",
                            )));
                        }
                        restarted_from_overlap_mismatch = true;
                        item.segments.clear();
                        item.downloaded_bytes = 0;
                        self.disk_pool.set_len(part_file.clone(), 0).await?;
                        drop(part_file);
                        remove_part_file_strict(&part_path)?;
                        continue;
                    }
                    Err(e) => {
                        let is_auth_block = matches!(
                            e,
                            MhsError::HttpStatus {
                                status: 401 | 403,
                                ..
                            }
                        );
                        drop(part_file);
                        let can_relay_on_auth = item.source_tab_id >= 0
                            && (!is_real_googlevideo_domain(&effective_url)
                                || (allow_googlevideo_relay
                                    && !is_direct_mobile_googlevideo_url(&effective_url)));
                        if is_auth_block && can_relay_on_auth {
                            if vpn_nic_bound {
                                item.segments = table.to_persisted_segments(&item.part_file_path);
                                item.downloaded_bytes = table.total_downloaded() as i64;
                                return Err(MhsError::VpnKillSwitch(
                                    "VPN kill-switch blocked Browser Relay fallback while a bound network adapter is active"
                                        .into(),
                                ));
                            }
                            self.execute_relay_into_part(
                                item,
                                &effective_url,
                                &part_path,
                                &cfg,
                                &cancel,
                                progress_cb.clone(),
                            )
                            .await?;
                            used_browser_relay = true;
                            break;
                        }
                        item.segments = table.to_persisted_segments(&item.part_file_path);
                        item.downloaded_bytes = table.total_downloaded() as i64;
                        return Err(e);
                    }
                }
            }
        }

        // Finalize: verify reparse safety -> set_len -> flush_all -> streaming SHA-256 -> drop handle -> move_file_atomic
        if has_reparse_point_in_path(&part_path) || has_reparse_point_in_path(&target_path) {
            return Err(MhsError::PathUnsafe(
                "unsafe NTFS reparse point detected during finalization".into(),
            ));
        }

        let final_len_hint = if item.total_bytes >= 0 {
            Some(item.total_bytes as u64)
        } else {
            None
        };
        let part_file = match open_part_file {
            Some(f) => f,
            None => {
                self.disk_pool
                    .open_or_create(part_path.clone(), None, cfg.enable_sparse_files)
                    .await?
            }
        };
        let final_len = match final_len_hint {
            Some(total) => {
                if part_file.len().map_err(map_win32)? != total {
                    self.disk_pool.set_len(part_file.clone(), total).await?;
                }
                total
            }
            None => part_file.len().map_err(map_win32)?,
        };
        self.disk_pool.flush_all(part_file.clone()).await?;
        if item.has_companion_audio() {
            drop(part_file);
            let actual_len = std::fs::metadata(&part_path)?.len();
            if actual_len != final_len {
                return Err(MhsError::Io(io::Error::other(format!(
                    "finalized .mhs.part length mismatch: expected {final_len} bytes, found {actual_len} bytes"
                ))));
            }
            let len_i64 = i64::try_from(final_len).unwrap_or(i64::MAX);
            item.total_bytes = len_i64;
            item.downloaded_bytes = len_i64;
            item.set_status(DownloadStatus::Rebuilding, "Downloading audio track...");
            return Ok(TransferOutcome {
                target_path: part_path,
                total_bytes: final_len,
                sha256_hex: String::new(),
                used_browser_relay,
                fell_back_to_single_stream,
                restarted_from_overlap_mismatch,
                steals_performed,
                redirected_hls_url: None,
            });
        }

        let (sha256_hex, hashed_len) = self
            .disk_pool
            .compute_sha256_and_len(part_file.clone())
            .await?;
        drop(part_file);

        if hashed_len != final_len {
            return Err(MhsError::Io(io::Error::other(format!(
                "finalized .mhs.part length mismatch: expected {final_len} bytes, hashed {hashed_len} bytes"
            ))));
        }
        finalize_move(&part_path, &target_path)?;

        let final_segments = item.segments.clone();
        apply_completed_item_fields(item, &sha256_hex, hashed_len, final_segments);

        Ok(TransferOutcome {
            target_path,
            total_bytes: hashed_len,
            sha256_hex,
            used_browser_relay,
            fell_back_to_single_stream,
            restarted_from_overlap_mismatch,
            steals_performed,
            redirected_hls_url: None,
        })
    }

    async fn execute_relay_into_part(
        &self,
        item: &mut DownloadItem,
        effective_url: &str,
        part_path: &Path,
        cfg: &AppConfig,
        cancel: &CancellationToken,
        progress_cb: Option<ProgressCallback>,
    ) -> MhsResult<u64> {
        if !is_any_adapter_spec(&cfg.bound_network_adapter) {
            return Err(MhsError::VpnKillSwitch(
                "VPN kill-switch blocked Browser Relay download while a bound network adapter is active"
                    .into(),
            ));
        }
        let server_ip = (!item.server_ip.is_empty()).then(|| item.server_ip.clone());
        let server_cc =
            (!item.server_country_code.is_empty()).then(|| item.server_country_code.clone());
        let cb: Option<RelayProgressCallback> = progress_cb.map(|pcb| {
            let started = Instant::now();
            let rate_state = Arc::new(Mutex::new((started, 0u64, 0.0f64)));
            let arc: RelayProgressCallback = Arc::new(move |got, rep_total| {
                let now = Instant::now();
                let speed_bps = {
                    let mut st = rate_state.lock().unwrap_or_else(|e| e.into_inner());
                    let dt_ms = now.saturating_duration_since(st.0).as_millis();
                    if dt_ms >= 200 || st.2 <= 1.0 {
                        let eff_ms = if st.2 <= 1.0 && dt_ms < 50 {
                            now.saturating_duration_since(started).as_millis().max(100)
                        } else {
                            dt_ms.max(1)
                        };
                        let delta = got.saturating_sub(st.1);
                        let inst = (delta as f64 * 1000.0) / (eff_ms as f64);
                        st.2 = if st.2 <= 1.0 {
                            inst
                        } else {
                            (st.2 * 0.65) + (inst * 0.35)
                        };
                        st.0 = now;
                        st.1 = got;
                    }
                    st.2
                };
                let total_opt = if rep_total > 0 {
                    Some(rep_total as u64)
                } else {
                    None
                };
                let eta_seconds = total_opt.and_then(|tot| {
                    if tot > got && speed_bps > 10.0 {
                        Some(((tot - got) as f64 / speed_bps) as i64)
                    } else {
                        None
                    }
                });
                pcb(TransferProgress {
                    downloaded_bytes: got,
                    total_bytes: total_opt,
                    speed_bps,
                    eta_seconds,
                    active_workers: 1,
                    status: DownloadStatus::Downloading,
                    status_text: "Receiving via Browser Bridge...".into(),
                    resume_supported: Some(false),
                    server_ip: server_ip.clone(),
                    server_country_code: server_cc.clone(),
                    segments: None,
                    preserve_byte_totals: false,
                });
            });
            arc
        });

        let relayed_bytes = self
            .relay_hub
            .execute_relay_download(
                RelayJobRequest {
                    url: effective_url.to_string(),
                    source_tab_id: item.source_tab_id,
                    referer: item.referer.clone(),
                    origin: item.origin_header.clone(),
                    omit_cookies: item.omit_cookies,
                    expected_total_bytes: item.total_bytes,
                },
                part_path,
                cfg.enable_sparse_files,
                cancel.clone(),
                cb,
            )
            .await?;
        item.total_bytes = i64::try_from(relayed_bytes).unwrap_or(i64::MAX);
        item.segments.clear();
        Ok(relayed_bytes)
    }

    async fn run_coordinator<'a>(
        &self,
        mut params: CoordinatorParams<'a>,
    ) -> MhsResult<CoordResult> {
        let batch_cancel = params.cancel.child_token();
        let state_notify = Arc::new(Notify::new());
        let engine_start = Instant::now();
        let discovered_total = Arc::new(AtomicU64::new(params.total_opt.unwrap_or(0)));

        let ctx = Arc::new(WorkerContext {
            http_client: self.http_client.clone(),
            disk_pool: self.disk_pool.clone(),
            table: params.table.clone(),
            part_file: params.part_file,
            effective_url: params.effective_url.to_string(),
            origin_url: params.item.url.clone(),
            host: params.host.to_string(),
            if_range_val: params.if_range_val.to_string(),
            gv_slice_cap: params.gv_slice_cap,
            cookies: if params.item.cookies.is_empty() {
                None
            } else {
                Some(params.item.cookies.expose().to_string())
            },
            omit_cookies: params.item.omit_cookies,
            referer: if params.item.referer.trim().is_empty() {
                None
            } else {
                Some(params.item.referer.trim().to_string())
            },
            origin: if params.item.origin_header.trim().is_empty() {
                None
            } else {
                Some(params.item.origin_header.trim().to_string())
            },
            auth_basic: if !params.item.auth_user.trim().is_empty() {
                Some((
                    params.item.auth_user.clone(),
                    params.item.auth_password.expose().to_string(),
                ))
            } else {
                None
            },
            user_agent: if params.item.user_agent.trim().is_empty() {
                None
            } else {
                Some(params.item.user_agent.clone())
            },
            post_body: if params.item.post_body.is_empty() {
                None
            } else {
                Some(Bytes::copy_from_slice(
                    params.item.post_body.expose().as_bytes(),
                ))
            },
            file_name: params.item.file_name.clone(),
            verify_resume_overlap: params.cfg.verify_resume_overlap,
            resume_supported: params.item.resume_supported,
            expected_total: params.total_opt,
            discovered_total: discovered_total.clone(),
            item_limiter: params.item_limiter,
            global_limiter: self.global_limiter.clone(),
            host_throttle: self.host_throttle.clone(),
            desired_conns: params.desired_conns,
            state_notify: state_notify.clone(),
            engine_start,
        });

        let mut workers: JoinSet<WorkerOutcome> = JoinSet::new();
        let mut active_workers: HashMap<usize, CancellationToken> = HashMap::new();

        let initial_len = params.table.allocated_len();
        for slot_idx in 0..initial_len {
            let Some(slot) = params.table.slot(slot_idx) else {
                continue;
            };
            if slot.state.load(Ordering::Acquire) == SLOT_COMPLETED
                || slot.remaining_bytes().is_some_and(|r| r == 0)
            {
                slot.state.store(SLOT_COMPLETED, Ordering::Release);
                slot.active_worker.store(false, Ordering::Release);
                continue;
            }
            let prefetched = if slot_idx == 0 {
                params.prefetched_200.take()
            } else {
                None
            };
            spawn_slot_worker(
                &ctx,
                &batch_cancel,
                &mut workers,
                &mut active_workers,
                slot_idx,
                prefetched,
            );
        }

        let mut steals_performed = 0usize;
        let mut first_error: Option<MhsError> = None;
        let mut last_progress_at = Instant::now();
        let mut last_progress_bytes = params.table.total_downloaded();
        let mut smoothed_bps = 0.0f64;

        loop {
            if active_workers.is_empty() && workers.is_empty() {
                break;
            }

            let now = Instant::now();
            let now_ms = elapsed_ms(&engine_start, now);
            let mut next_deadline: Option<Instant> = None;

            if params.item.resume_supported && !active_workers.is_empty() {
                if active_workers.len() == 1 {
                    if let Some((&sole_idx, _)) = active_workers.iter().next()
                        && let Some(sole) = params.table.slot(sole_idx)
                        && !sole.first_byte_received.load(Ordering::Acquire)
                        && !sole.preempted.load(Ordering::Acquire)
                        && sole
                            .remaining_bytes()
                            .is_none_or(|r| r >= MIN_MULTI_SEGMENT_BYTES)
                    {
                        let started = sole.started_ms.load(Ordering::Acquire);
                        let ttfb_at = engine_start
                            + Duration::from_millis(started)
                            + self.ttfb_preempt_timeout;
                        next_deadline = Some(ttfb_at);
                    }
                } else if params.cfg.shed_slow_connections {
                    let mut peak_bps = 0u64;
                    for &sidx in active_workers.keys() {
                        if let Some(s) = params.table.slot(sidx) {
                            peak_bps = peak_bps.max(s.last_rate_bps.load(Ordering::Acquire));
                        }
                    }
                    if peak_bps > SLOW_PEAK_THRESHOLD_BPS {
                        let slow_thresh = peak_bps / 4;
                        for &sidx in active_workers.keys() {
                            let Some(wt) = params.table.slot(sidx) else {
                                continue;
                            };
                            if wt.preempted.load(Ordering::Acquire)
                                || !wt.first_byte_received.load(Ordering::Acquire)
                                || wt
                                    .remaining_bytes()
                                    .is_none_or(|r| r < MIN_MULTI_SEGMENT_BYTES)
                            {
                                continue;
                            }
                            let rate = wt.last_rate_bps.load(Ordering::Acquire);
                            if rate > 0 && rate < slow_thresh {
                                let slow_since = wt.slow_since_ms.load(Ordering::Acquire);
                                let since_ms = if slow_since == 0 {
                                    wt.slow_since_ms.store(now_ms, Ordering::Release);
                                    now_ms
                                } else {
                                    slow_since
                                };
                                let shed_at = engine_start
                                    + Duration::from_millis(since_ms)
                                    + self.slow_shed_timeout;
                                next_deadline =
                                    Some(next_deadline.map_or(shed_at, |d| d.min(shed_at)));
                            } else {
                                wt.slow_since_ms.store(0, Ordering::Release);
                            }
                        }
                    }
                }
            }

            if params.progress_cb.is_some() {
                let prog_at = last_progress_at + Duration::from_millis(250);
                next_deadline = Some(next_deadline.map_or(prog_at, |d| d.min(prog_at)));
            }

            let state_notified = state_notify.notified();
            tokio::pin!(state_notified);
            state_notified.as_mut().enable();

            tokio::select! {
                biased;
                _ = params.cancel.cancelled() => {
                    batch_cancel.cancel();
                    while workers.join_next().await.is_some() {}
                    return Err(MhsError::Cancelled);
                }
                Some(join_res) = workers.join_next() => {
                    let outcome = match join_res {
                        Ok(o) => o,
                        Err(join_err) => {
                            batch_cancel.cancel();
                            while workers.join_next().await.is_some() {}
                            return Err(MhsError::Internal(format!("segment worker panicked: {join_err}")));
                        }
                    };
                    active_workers.remove(&outcome.slot_idx);
                    match outcome.reason {
                        WorkerExitReason::Completed => {
                            if let Some(slot) = params.table.slot(outcome.slot_idx) {
                                slot.active_worker.store(false, Ordering::Release);
                                slot.state.store(SLOT_COMPLETED, Ordering::Release);
                            }
                            if params.item.resume_supported
                                && params.total_opt.is_some()
                                && first_error.is_none()
                                && let Some(new_idx) = params.table.try_steal_half(params.max_segments)
                            {
                                steals_performed += 1;
                                spawn_slot_worker(
                                    &ctx,
                                    &batch_cancel,
                                    &mut workers,
                                    &mut active_workers,
                                    new_idx,
                                    None,
                                );
                            }
                        }
                        WorkerExitReason::PreemptedOrShed => {
                            if first_error.is_none()
                                && params.table.slot(outcome.slot_idx).is_some_and(|s| s.remaining_bytes().is_none_or(|r| r > 0))
                            {
                                spawn_slot_worker(
                                    &ctx,
                                    &batch_cancel,
                                    &mut workers,
                                    &mut active_workers,
                                    outcome.slot_idx,
                                    None,
                                );
                            } else if let Some(slot) = params.table.slot(outcome.slot_idx) {
                                slot.active_worker.store(false, Ordering::Release);
                                slot.state.store(SLOT_COMPLETED, Ordering::Release);
                            }
                        }
                        WorkerExitReason::Http200Fallback(resp_opt, cl_opt) => {
                            batch_cancel.cancel();
                            while workers.join_next().await.is_some() {}
                            return Ok(CoordResult::Http200Fallback(resp_opt, cl_opt));
                        }
                        WorkerExitReason::OverlapMismatch => {
                            batch_cancel.cancel();
                            while workers.join_next().await.is_some() {}
                            return Ok(CoordResult::OverlapMismatch);
                        }
                        WorkerExitReason::Failed(err) => {
                            if let Some(slot) = params.table.slot(outcome.slot_idx) {
                                slot.active_worker.store(false, Ordering::Release);
                                slot.state.store(SLOT_ERROR, Ordering::Release);
                            }
                            first_error.get_or_insert(err);
                            batch_cancel.cancel();
                        }
                        WorkerExitReason::Cancelled => {
                            if let Some(slot) = params.table.slot(outcome.slot_idx) {
                                slot.active_worker.store(false, Ordering::Release);
                                slot.state.store(SLOT_CANCELLED, Ordering::Release);
                            }
                        }
                    }
                }
                _ = sleep_until_opt(next_deadline), if next_deadline.is_some() => {
                    let check_now = Instant::now();
                    let check_ms = elapsed_ms(&engine_start, check_now);
                    if params.item.resume_supported {
                        if active_workers.len() == 1 {
                            if let Some((&sole_idx, sole_tok)) = active_workers.iter().next()
                                && let Some(sole) = params.table.slot(sole_idx)
                                && !sole.first_byte_received.load(Ordering::Acquire)
                                && !sole.preempted.load(Ordering::Acquire)
                                && sole.remaining_bytes().is_none_or(|r| r >= MIN_MULTI_SEGMENT_BYTES)
                            {
                                let started = sole.started_ms.load(Ordering::Acquire);
                                if check_ms.saturating_sub(started) >= self.ttfb_preempt_timeout.as_millis() as u64 {
                                    sole.preempted.store(true, Ordering::Release);
                                    sole_tok.cancel();
                                }
                            }
                        } else if params.cfg.shed_slow_connections && active_workers.len() > 1 {
                            let mut peak_bps = 0u64;
                            for &sidx in active_workers.keys() {
                                if let Some(s) = params.table.slot(sidx) {
                                    peak_bps = peak_bps.max(s.last_rate_bps.load(Ordering::Acquire));
                                }
                            }
                            if peak_bps > SLOW_PEAK_THRESHOLD_BPS {
                                for (&sidx, w_tok) in &active_workers {
                                    let Some(wt) = params.table.slot(sidx) else {
                                        continue;
                                    };
                                    if wt.preempted.load(Ordering::Acquire)
                                        || !wt.first_byte_received.load(Ordering::Acquire)
                                        || wt.remaining_bytes().is_none_or(|r| r < MIN_MULTI_SEGMENT_BYTES)
                                    {
                                        continue;
                                    }
                                    let slow_since = wt.slow_since_ms.load(Ordering::Acquire);
                                    let cur_rate = wt.last_rate_bps.load(Ordering::Acquire);
                                    if slow_since > 0
                                        && cur_rate > 0
                                        && cur_rate < (peak_bps / 4)
                                        && check_ms.saturating_sub(slow_since) >= self.slow_shed_timeout.as_millis() as u64
                                    {
                                        wt.preempted.store(true, Ordering::Release);
                                        w_tok.cancel();
                                        break;
                                    }
                                }
                            }
                        }
                    }

                    if let Some(ref pcb) = params.progress_cb {
                        let dt_ms = check_now.saturating_duration_since(last_progress_at).as_millis();
                        if dt_ms >= 250 {
                            let cur_bytes = params.table.total_downloaded();
                            let delta_b = cur_bytes.saturating_sub(last_progress_bytes);
                            let inst_bps = (delta_b as f64 * 1000.0) / (dt_ms.max(1) as f64);
                            smoothed_bps = if smoothed_bps <= 1.0 {
                                inst_bps
                            } else {
                                (smoothed_bps * 0.65) + (inst_bps * 0.35)
                            };
                            let effective_total_opt =
                                params.total_opt.filter(|&t| t > 0).or_else(|| {
                                    let d = discovered_total.load(Ordering::Acquire);
                                    (d > 0).then_some(d)
                                });
                            let eta_seconds = effective_total_opt.and_then(|tot| {
                                if tot > cur_bytes && smoothed_bps > 10.0 {
                                    Some(((tot - cur_bytes) as f64 / smoothed_bps) as i64)
                                } else {
                                    None
                                }
                            });
                            pcb(TransferProgress {
                                downloaded_bytes: cur_bytes,
                                total_bytes: effective_total_opt,
                                speed_bps: smoothed_bps,
                                eta_seconds,
                                active_workers: active_workers.len(),
                                status: DownloadStatus::Downloading,
                                status_text: "Downloading".to_string(),
                                resume_supported: Some(params.item.resume_supported),
                                server_ip: (!params.item.server_ip.is_empty())
                                    .then(|| params.item.server_ip.clone()),
                                server_country_code: (!params.item.server_country_code.is_empty())
                                    .then(|| params.item.server_country_code.clone()),
                                segments: Some(
                                    params
                                        .table
                                        .to_persisted_segments(&params.item.part_file_path),
                                ),
                                preserve_byte_totals: false,
                            });
                            last_progress_bytes = cur_bytes;
                            last_progress_at = check_now;
                        }
                    }
                }
                _ = &mut state_notified => {}
            }
        }

        if params.cancel.is_cancelled() {
            return Err(MhsError::Cancelled);
        }
        if let Some(err) = first_error {
            return Err(err);
        }
        if !params.table.all_completed() {
            return Err(MhsError::Io(io::Error::other(
                "One or more download segments terminated incomplete.",
            )));
        }

        let completed_bytes = params.table.total_downloaded();
        let disc_total = discovered_total.load(Ordering::Acquire);
        if params.item.total_bytes <= 0 && disc_total > 0 && disc_total == completed_bytes {
            params.item.total_bytes = i64::try_from(disc_total).unwrap_or(i64::MAX);
        }

        if let Some(ref pcb) = params.progress_cb {
            let effective_total = params
                .total_opt
                .filter(|&t| t > 0)
                .or((disc_total > 0 && disc_total == completed_bytes).then_some(disc_total))
                .unwrap_or(completed_bytes);
            pcb(TransferProgress {
                downloaded_bytes: effective_total,
                total_bytes: Some(effective_total),
                speed_bps: 0.0,
                eta_seconds: None,
                active_workers: 0,
                status: DownloadStatus::Rebuilding,
                status_text: "Finalizing...".to_string(),
                resume_supported: Some(params.item.resume_supported),
                server_ip: (!params.item.server_ip.is_empty())
                    .then(|| params.item.server_ip.clone()),
                server_country_code: (!params.item.server_country_code.is_empty())
                    .then(|| params.item.server_country_code.clone()),
                segments: Some(
                    params
                        .table
                        .to_persisted_segments(&params.item.part_file_path),
                ),
                preserve_byte_totals: false,
            });
        }

        Ok(CoordResult::Completed {
            steals: steals_performed,
        })
    }
}

struct CoordinatorParams<'a> {
    effective_url: &'a str,
    host: &'a str,
    item: &'a mut DownloadItem,
    table: Arc<SegmentTable>,
    part_file: Arc<SparsePartFile>,
    total_opt: Option<u64>,
    max_segments: usize,
    desired_conns: usize,
    gv_slice_cap: Option<u64>,
    if_range_val: &'a str,
    cfg: &'a AppConfig,
    item_limiter: Option<Arc<GcraLimiter>>,
    cancel: &'a CancellationToken,
    progress_cb: Option<ProgressCallback>,
    prefetched_200: Option<reqwest::Response>,
}

enum CoordResult {
    Completed { steals: usize },
    Http200Fallback(Option<reqwest::Response>, Option<u64>),
    OverlapMismatch,
}

struct WorkerContext {
    http_client: MhsHttpClient,
    disk_pool: Arc<OverlappedDiskPool>,
    table: Arc<SegmentTable>,
    part_file: Arc<SparsePartFile>,
    effective_url: String,
    origin_url: String,
    host: String,
    if_range_val: String,
    gv_slice_cap: Option<u64>,
    cookies: Option<String>,
    omit_cookies: bool,
    referer: Option<String>,
    origin: Option<String>,
    auth_basic: Option<(String, String)>,
    user_agent: Option<String>,
    post_body: Option<Bytes>,
    file_name: String,
    verify_resume_overlap: bool,
    resume_supported: bool,
    expected_total: Option<u64>,
    discovered_total: Arc<AtomicU64>,
    item_limiter: Option<Arc<GcraLimiter>>,
    global_limiter: Arc<GcraLimiter>,
    host_throttle: Arc<Mutex<HashMap<String, HostAdaptiveState>>>,
    desired_conns: usize,
    state_notify: Arc<Notify>,
    engine_start: Instant,
}

struct WorkerOutcome {
    slot_idx: usize,
    reason: WorkerExitReason,
}

enum WorkerExitReason {
    Completed,
    PreemptedOrShed,
    Http200Fallback(Option<reqwest::Response>, Option<u64>),
    OverlapMismatch,
    Failed(MhsError),
    Cancelled,
}

fn elapsed_ms(origin: &Instant, now: Instant) -> u64 {
    u64::try_from(now.saturating_duration_since(*origin).as_millis()).unwrap_or(u64::MAX)
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

fn spawn_slot_worker(
    ctx: &Arc<WorkerContext>,
    batch_cancel: &CancellationToken,
    workers: &mut JoinSet<WorkerOutcome>,
    active_workers: &mut HashMap<usize, CancellationToken>,
    slot_idx: usize,
    prefetched_200: Option<reqwest::Response>,
) {
    let worker_cancel = batch_cancel.child_token();
    if let Some(slot) = ctx.table.slot(slot_idx) {
        let now_ms = elapsed_ms(&ctx.engine_start, Instant::now());
        slot.started_ms.store(now_ms, Ordering::Release);
        slot.first_byte_received.store(false, Ordering::Release);
        slot.slow_since_ms.store(0, Ordering::Release);
        slot.last_rate_bps.store(0, Ordering::Release);
        slot.preempted.store(false, Ordering::Release);
        slot.active_worker.store(true, Ordering::Release);
        slot.state.store(SLOT_ACTIVE, Ordering::Release);
    }
    active_workers.insert(slot_idx, worker_cancel.clone());
    let c = ctx.clone();
    workers.spawn(async move {
        let reason = run_segment_worker(c, slot_idx, worker_cancel, prefetched_200).await;
        WorkerOutcome { slot_idx, reason }
    });
}

struct PendingWrite {
    rx: oneshot::Receiver<MhsResult<BytesMut>>,
    bytes: u64,
}

async fn drain_pending_write(
    slot: &AtomicSegmentSlot,
    pending_write: &mut Option<PendingWrite>,
    spare_buf: &mut BytesMut,
) -> MhsResult<()> {
    let Some(pw) = pending_write.take() else {
        return Ok(());
    };
    match pw.rx.await {
        Ok(Ok(reclaimed)) => {
            *spare_buf = reclaimed;
            // Disk write MUST complete BEFORE advancing `slot.downloaded`!
            slot.downloaded.fetch_add(pw.bytes, Ordering::Release);
            Ok(())
        }
        Ok(Err(e)) => {
            slot.claimed
                .store(slot.downloaded.load(Ordering::Acquire), Ordering::Release);
            Err(e)
        }
        Err(_) => {
            slot.claimed
                .store(slot.downloaded.load(Ordering::Acquire), Ordering::Release);
            Err(MhsError::Internal("disk pool worker dropped reply".into()))
        }
    }
}

async fn run_segment_worker(
    ctx: Arc<WorkerContext>,
    slot_idx: usize,
    worker_cancel: CancellationToken,
    mut prefetched_200: Option<reqwest::Response>,
) -> WorkerExitReason {
    let Some(slot) = ctx.table.slot(slot_idx) else {
        return WorkerExitReason::Completed;
    };

    let mut overlap_verified = false;
    let mut transient_retries = 0usize;
    let mut write_buf = BytesMut::with_capacity(DISK_WRITE_CHUNK_BYTES);
    let mut spare_buf = BytesMut::with_capacity(DISK_WRITE_CHUNK_BYTES);
    let mut pending_write: Option<PendingWrite> = None;
    let mut bytes_since_speed_tick = 0u64;
    let mut last_speed_tick = Instant::now();
    let mut last_flush_at = Instant::now();
    let mut smoothed_worker_bps = 0.0f64;

    'request_loop: loop {
        if let Err(disk_err) = drain_pending_write(slot, &mut pending_write, &mut spare_buf).await {
            return WorkerExitReason::Failed(disk_err);
        }
        if worker_cancel.is_cancelled() {
            return exit_on_cancel(slot);
        }

        let start = slot.start.load(Ordering::Relaxed);
        let existing_disk = slot.downloaded.load(Ordering::Acquire);
        let current_end = slot.end.load(Ordering::Acquire);
        if current_end != OPEN_END && start.saturating_add(existing_disk) > current_end {
            return WorkerExitReason::Completed;
        }
        slot.claimed.store(existing_disk, Ordering::Release);
        let sub_start = start.saturating_add(existing_disk);

        // 64-byte resume overlap read from existing .mhs.part
        let mut expected_overlap: Option<Vec<u8>> = None;
        if prefetched_200.is_none()
            && !overlap_verified
            && ctx.verify_resume_overlap
            && ctx.resume_supported
            && existing_disk > 0
        {
            let want_overlap = (existing_disk.min(RESUME_OVERLAP_BYTES as u64)) as usize;
            let check_off = sub_start - want_overlap as u64;
            if let Ok(disk_bytes) = ctx
                .disk_pool
                .read_exact_at(ctx.part_file.clone(), check_off, want_overlap)
                .await
                && disk_bytes.len() == want_overlap
            {
                expected_overlap = Some(disk_bytes);
            }
        }

        let req_start = if ctx.resume_supported {
            Some(sub_start.saturating_sub(expected_overlap.as_ref().map_or(0, |v| v.len() as u64)))
        } else {
            None
        };
        let mut req_end =
            if ctx.resume_supported && current_end != OPEN_END && current_end >= sub_start {
                Some(current_end)
            } else {
                None
            };
        if let (Some(cap), Some(rs)) = (ctx.gv_slice_cap, req_start) {
            let burst_end = rs.saturating_add(cap).saturating_sub(1);
            req_end = Some(req_end.map_or(burst_end, |e| e.min(burst_end)));
        }

        if prefetched_200.is_none()
            && let Err(e) =
                wait_host_cooldown_map(&ctx.host_throttle, &ctx.host, &worker_cancel).await
        {
            return match e {
                MhsError::Cancelled => exit_on_cancel(slot),
                other => WorkerExitReason::Failed(other),
            };
        }

        let resp_res = if let Some(resp) = prefetched_200.take() {
            Ok(resp)
        } else {
            let mut spec = build_raw_request_spec(&ctx, req_start, req_end, sub_start > 0);
            spec.retry_own_ua_on_403_412 = true;
            tokio::select! {
                biased;
                _ = worker_cancel.cancelled() => return exit_on_cancel(slot),
                res = ctx.http_client.send(spec) => res,
            }
        };

        let mut resp = match resp_res {
            Ok(r) => r,
            Err(e) => {
                if worker_cancel.is_cancelled() {
                    return exit_on_cancel(slot);
                }
                let fatal = matches!(
                    e,
                    MhsError::SsrfBlocked(_)
                        | MhsError::VpnKillSwitch(_)
                        | MhsError::InvalidUrl(_)
                        | MhsError::Cancelled
                );
                if fatal || !ctx.resume_supported || transient_retries >= MAX_TRANSIENT_RETRIES {
                    return WorkerExitReason::Failed(e);
                }
                transient_retries += 1;
                let backoff = Duration::from_millis(200 * transient_retries as u64);
                tokio::select! {
                    biased;
                    _ = worker_cancel.cancelled() => return exit_on_cancel(slot),
                    _ = tokio::time::sleep(backoff) => continue,
                }
            }
        };

        let status = resp.status().as_u16();
        if status == 429 || status == 503 {
            let ra = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            record_host_throttle_map(
                &ctx.host_throttle,
                &ctx.host,
                ra.as_deref(),
                ctx.desired_conns,
            );
            if transient_retries >= MAX_TRANSIENT_RETRIES {
                return WorkerExitReason::Failed(MhsError::RateLimited(format!(
                    "HTTP {status} from {}",
                    ctx.host
                )));
            }
            transient_retries += 1;
            continue;
        }

        if status == 401 || status == 403 {
            return WorkerExitReason::Failed(MhsError::HttpStatus {
                status,
                message: format!("HTTP {status}"),
            });
        }

        if status == 416 && ctx.resume_supported && ctx.table.total_downloaded() == 0 {
            return WorkerExitReason::Http200Fallback(None, None);
        }

        if status == 404
            && (is_browser_service_worker_virtual_url(&ctx.effective_url)
                || is_browser_service_worker_virtual_url(&ctx.origin_url))
        {
            return WorkerExitReason::Failed(MhsError::HttpStatus {
                status: 404,
                message: BROWSER_SW_VIRTUAL_DOWNLOAD_404_MSG.to_string(),
            });
        }

        if !(200..300).contains(&status) {
            let err = MhsError::HttpStatus {
                status,
                message: format!("HTTP {status}"),
            };
            if !ctx.resume_supported || status < 500 || transient_retries >= MAX_TRANSIENT_RETRIES {
                return WorkerExitReason::Failed(err);
            }
            transient_retries += 1;
            let backoff = Duration::from_millis(200 * transient_retries as u64);
            tokio::select! {
                biased;
                _ = worker_cancel.cancelled() => return exit_on_cancel(slot),
                _ = tokio::time::sleep(backoff) => continue,
            }
        }

        if status != 200 && status != 206 {
            return WorkerExitReason::Failed(MhsError::HttpStatus {
                status,
                message: format!("HTTP {status}"),
            });
        }

        // Handle server ignoring Range (HTTP 200 instead of 206 Partial Content).
        // Non-mobile googlevideo.com requests rewrite Range to `&range=start-end` and expect 200 OK slice bodies.
        let uses_gv_query_range = is_real_googlevideo_domain(&ctx.effective_url)
            && !is_direct_mobile_googlevideo_url(&ctx.effective_url)
            && req_start.is_some()
            && req_end.is_some();
        if ctx.resume_supported && status == 200 {
            if uses_gv_query_range {
                if let (Some(rs), Some(re)) = (req_start, req_end) {
                    let expected_span = re.saturating_sub(rs).saturating_add(1);
                    if let Some(cl) = resp.content_length()
                        && cl > expected_span
                    {
                        let pass_resp = if slot_idx == 0 { Some(resp) } else { None };
                        return WorkerExitReason::Http200Fallback(pass_resp, Some(cl));
                    }
                }
            } else {
                let cl_opt = resp.content_length();
                let pass_resp = if slot_idx == 0 { Some(resp) } else { None };
                return WorkerExitReason::Http200Fallback(pass_resp, cl_opt);
            }
        }

        if !ctx.resume_supported
            && status == 200
            && ctx.expected_total.is_none_or(|t| t == 0)
            && let Some(cl) = resp.content_length()
            && cl > 0
        {
            ctx.discovered_total.store(cl, Ordering::Release);
            ctx.state_notify.notify_one();
        }

        if !ctx.resume_supported && status == 206 {
            let cr_header = resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok());
            let Some((cr_start, cr_end, cr_total)) = cr_header.and_then(parse_content_range_header)
            else {
                return WorkerExitReason::Failed(MhsError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "server returned HTTP 206 without Range request and missing/invalid Content-Range: {:?}",
                        cr_header
                    ),
                )));
            };
            if cr_start != 0 || cr_total.is_some_and(|t| cr_end.saturating_add(1) != t) {
                return WorkerExitReason::Failed(MhsError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "server returned unexpected HTTP 206 Content-Range {cr_start}-{cr_end}/{cr_total:?} without Range request"
                    ),
                )));
            }
            if let Some(t) = cr_total
                && t > 0
                && ctx.expected_total.is_none_or(|e| e == 0)
            {
                ctx.discovered_total.store(t, Ordering::Release);
                ctx.state_notify.notify_one();
            }
        }

        if ctx.resume_supported && status == 206 {
            let Some(expected_start) = req_start else {
                return WorkerExitReason::Failed(MhsError::Internal(
                    "missing Range start offset on HTTP 206 response".into(),
                ));
            };
            let cr_header = resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok());
            let Some((cr_start, cr_end, cr_total)) = cr_header.and_then(parse_content_range_header)
            else {
                return WorkerExitReason::Failed(MhsError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "HTTP 206 missing or invalid Content-Range header: {:?}",
                        cr_header
                    ),
                )));
            };
            if cr_start != expected_start || cr_end < cr_start {
                return WorkerExitReason::Failed(MhsError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "HTTP 206 Content-Range offset mismatch: expected start {expected_start}, got {cr_start}-{cr_end}"
                    ),
                )));
            }
            if let (Some(srv_total), Some(exp_total)) = (cr_total, ctx.expected_total)
                && exp_total > 0
                && srv_total != exp_total
            {
                return WorkerExitReason::Failed(MhsError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "HTTP 206 Content-Range total mismatch: expected {exp_total}, got {srv_total}"
                    ),
                )));
            }
        }

        let resp_content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let resp_content_len = resp.content_length().map(|v| v as i64).unwrap_or(-1);

        // Verify 64-byte resume overlap prefix before appending payload bytes
        let mut leftover_after_overlap: Option<Bytes> = None;
        if let Some(expected) = expected_overlap {
            let want = expected.len();
            let mut wire_buf = Vec::with_capacity(want);
            while wire_buf.len() < want {
                let next_chunk = tokio::select! {
                    biased;
                    _ = worker_cancel.cancelled() => return exit_on_cancel(slot),
                    c = resp.chunk() => c,
                };
                match next_chunk {
                    Ok(Some(chunk)) => {
                        let need = want - wire_buf.len();
                        if chunk.len() <= need {
                            wire_buf.extend_from_slice(&chunk);
                        } else {
                            wire_buf.extend_from_slice(&chunk[..need]);
                            leftover_after_overlap = Some(chunk.slice(need..));
                        }
                    }
                    Ok(None) => {
                        return WorkerExitReason::OverlapMismatch;
                    }
                    Err(e) => {
                        if worker_cancel.is_cancelled() {
                            return exit_on_cancel(slot);
                        }
                        if !ctx.resume_supported || transient_retries >= MAX_TRANSIENT_RETRIES {
                            return WorkerExitReason::Failed(MhsError::Io(io::Error::other(
                                e.to_string(),
                            )));
                        }
                        transient_retries += 1;
                        let backoff = Duration::from_millis(200 * transient_retries as u64);
                        tokio::select! {
                            biased;
                            _ = worker_cancel.cancelled() => return exit_on_cancel(slot),
                            _ = tokio::time::sleep(backoff) => continue 'request_loop,
                        }
                    }
                }
            }
            if wire_buf != expected {
                return WorkerExitReason::OverlapMismatch;
            }
            overlap_verified = true;
        }

        // Stream payload chunks through GCRA limiters and double-buffered 256 KiB OverlappedDiskPool writes
        let mut sub_slice_read = 0u64;
        let mut boundary_end: Option<u64> = None;
        let mut check_html_on_first = start == 0 && existing_disk == 0;
        let mut pending_first_chunk = leftover_after_overlap;
        let mut saw_stream_error = false;

        loop {
            let incoming = if let Some(first) = pending_first_chunk.take() {
                first
            } else {
                let next_chunk = tokio::select! {
                    biased;
                    _ = worker_cancel.cancelled() => {
                        return finish_on_cancel(slot, &mut pending_write, &mut spare_buf).await;
                    }
                    c = resp.chunk() => c,
                };
                match next_chunk {
                    Ok(Some(c)) if c.is_empty() => continue,
                    Ok(Some(c)) => c,
                    Ok(None) => break,
                    Err(e) => {
                        if worker_cancel.is_cancelled() {
                            return finish_on_cancel(slot, &mut pending_write, &mut spare_buf)
                                .await;
                        }
                        if !ctx.resume_supported || transient_retries >= MAX_TRANSIENT_RETRIES {
                            let _ =
                                drain_pending_write(slot, &mut pending_write, &mut spare_buf).await;
                            return WorkerExitReason::Failed(MhsError::Io(io::Error::other(
                                e.to_string(),
                            )));
                        }
                        if let Err(disk_err) =
                            drain_pending_write(slot, &mut pending_write, &mut spare_buf).await
                        {
                            return WorkerExitReason::Failed(disk_err);
                        }
                        // Flush buffered valid bytes before retrying from updated durable downloaded offset
                        if !write_buf.is_empty()
                            && let Err(disk_err) = flush_chunk_buffer(
                                &ctx,
                                slot,
                                start,
                                &mut write_buf,
                                &mut spare_buf,
                                &mut pending_write,
                                &mut boundary_end,
                            )
                            .await
                        {
                            return WorkerExitReason::Failed(disk_err);
                        }
                        if let Err(disk_err) =
                            drain_pending_write(slot, &mut pending_write, &mut spare_buf).await
                        {
                            return WorkerExitReason::Failed(disk_err);
                        }
                        saw_stream_error = true;
                        break;
                    }
                }
            };

            if check_html_on_first {
                check_html_on_first = false;
                if is_unexpected_html_error_payload(
                    &ctx.file_name,
                    &resp_content_type,
                    resp_content_len,
                    &incoming,
                ) {
                    let _ = drain_pending_write(slot, &mut pending_write, &mut spare_buf).await;
                    return WorkerExitReason::Failed(MhsError::Io(io::Error::other(format!(
                        "Server returned an HTML error or login page instead of the requested file ({})",
                        ctx.file_name
                    ))));
                }
            }

            if !slot.first_byte_received.swap(true, Ordering::Release) {
                ctx.state_notify.notify_one();
            }

            if let Err(e) =
                apply_gcra_limit(ctx.item_limiter.as_deref(), incoming.len(), &worker_cancel).await
            {
                return match e {
                    MhsError::Cancelled => {
                        finish_on_cancel(slot, &mut pending_write, &mut spare_buf).await
                    }
                    other => {
                        let _ = drain_pending_write(slot, &mut pending_write, &mut spare_buf).await;
                        WorkerExitReason::Failed(other)
                    }
                };
            }
            if let Err(e) =
                apply_gcra_limit(Some(&ctx.global_limiter), incoming.len(), &worker_cancel).await
            {
                return match e {
                    MhsError::Cancelled => {
                        finish_on_cancel(slot, &mut pending_write, &mut spare_buf).await
                    }
                    other => {
                        let _ = drain_pending_write(slot, &mut pending_write, &mut spare_buf).await;
                        WorkerExitReason::Failed(other)
                    }
                };
            }

            sub_slice_read = sub_slice_read.saturating_add(incoming.len() as u64);

            // Update per-worker EWMA speed sample every >= 250 ms for slow-connection shedding
            bytes_since_speed_tick = bytes_since_speed_tick.saturating_add(incoming.len() as u64);
            let now = Instant::now();
            let dt_ms = now.saturating_duration_since(last_speed_tick).as_millis();
            if dt_ms >= 250 {
                let inst = (bytes_since_speed_tick as f64 * 1000.0) / (dt_ms.max(1) as f64);
                smoothed_worker_bps = if smoothed_worker_bps <= 1.0 {
                    inst
                } else {
                    (smoothed_worker_bps * 0.6) + (inst * 0.4)
                };
                slot.last_rate_bps
                    .store(smoothed_worker_bps.max(0.0) as u64, Ordering::Release);
                bytes_since_speed_tick = 0;
                last_speed_tick = now;
                ctx.state_notify.notify_one();
            }

            let mut slice = incoming.as_ref();
            while !slice.is_empty() {
                let space = DISK_WRITE_CHUNK_BYTES.saturating_sub(write_buf.len());
                if space > 0 {
                    let take = slice.len().min(space);
                    write_buf.extend_from_slice(&slice[..take]);
                    slice = &slice[take..];
                }
                if write_buf.len() >= DISK_WRITE_CHUNK_BYTES
                    || (write_buf.len() >= 65_536
                        && now.saturating_duration_since(last_flush_at)
                            >= Duration::from_millis(250))
                {
                    if let Err(disk_err) = flush_chunk_buffer(
                        &ctx,
                        slot,
                        start,
                        &mut write_buf,
                        &mut spare_buf,
                        &mut pending_write,
                        &mut boundary_end,
                    )
                    .await
                    {
                        return WorkerExitReason::Failed(disk_err);
                    }
                    last_flush_at = Instant::now();
                    if boundary_end.is_some() {
                        break;
                    }
                }
            }

            if boundary_end.is_some() {
                break;
            }
        }

        if let Err(disk_err) = drain_pending_write(slot, &mut pending_write, &mut spare_buf).await {
            return WorkerExitReason::Failed(disk_err);
        }

        if !write_buf.is_empty() && boundary_end.is_none() {
            if let Err(disk_err) = flush_chunk_buffer(
                &ctx,
                slot,
                start,
                &mut write_buf,
                &mut spare_buf,
                &mut pending_write,
                &mut boundary_end,
            )
            .await
            {
                return WorkerExitReason::Failed(disk_err);
            }
            if let Err(disk_err) =
                drain_pending_write(slot, &mut pending_write, &mut spare_buf).await
            {
                return WorkerExitReason::Failed(disk_err);
            }
        }

        if worker_cancel.is_cancelled() {
            return exit_on_cancel(slot);
        }

        if sub_slice_read > 0 && !saw_stream_error {
            transient_retries = 0;
        }

        let end_now = slot.end.load(Ordering::Acquire);
        let dl_now = slot.downloaded.load(Ordering::Acquire);
        if end_now != OPEN_END && start.saturating_add(dl_now) > end_now {
            return WorkerExitReason::Completed;
        }
        // If `boundary_end` was triggered by a concurrent steal that immediately rolled back,
        // `end_now > b_end`, so resume fetching the remaining range cleanly.
        if let Some(b_end) = boundary_end
            && end_now != OPEN_END
            && b_end < end_now
            && ctx.resume_supported
        {
            continue;
        }
        if !ctx.resume_supported
            || boundary_end.is_some()
            || sub_slice_read == 0
            || saw_stream_error
        {
            if end_now == OPEN_END {
                return WorkerExitReason::Completed;
            }
            // Bounded segment ended prematurely before reaching `end_now`
            if !ctx.resume_supported {
                return WorkerExitReason::Completed;
            }
            if transient_retries >= MAX_TRANSIENT_RETRIES {
                return WorkerExitReason::Failed(MhsError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "segment stream ended before expected boundary",
                )));
            }
            transient_retries += 1;
            continue;
        }

        // If GoogleVideo burst slicing capped this slice, loop to fetch next slice
        if ctx.gv_slice_cap.is_none() && end_now == OPEN_END {
            return WorkerExitReason::Completed;
        }
    }
}

async fn flush_chunk_buffer(
    ctx: &WorkerContext,
    slot: &AtomicSegmentSlot,
    start: u64,
    write_buf: &mut BytesMut,
    spare_buf: &mut BytesMut,
    pending_write: &mut Option<PendingWrite>,
    boundary_end: &mut Option<u64>,
) -> MhsResult<()> {
    if write_buf.is_empty() {
        return Ok(());
    }
    drain_pending_write(slot, pending_write, spare_buf).await?;

    let old_claimed = slot.claimed.load(Ordering::Relaxed);
    let n = write_buf.len() as u64;
    // Dekker store-load barrier paired with `try_steal_half` prevents overlapping writes on CAS bisection.
    slot.claimed
        .store(old_claimed.saturating_add(n), Ordering::SeqCst);
    let cur_end = slot.end.load(Ordering::SeqCst);

    let take = if cur_end == OPEN_END {
        n as usize
    } else {
        let allowed = cur_end
            .saturating_sub(start)
            .saturating_add(1)
            .saturating_sub(old_claimed);
        if allowed == 0 {
            slot.claimed.store(old_claimed, Ordering::Release);
            write_buf.clear();
            *boundary_end = Some(cur_end);
            return Ok(());
        }
        let clamped = n.min(allowed) as usize;
        if (clamped as u64) == allowed {
            *boundary_end = Some(cur_end);
        }
        if (clamped as u64) < n {
            slot.claimed.store(
                old_claimed.saturating_add(clamped as u64),
                Ordering::Release,
            );
        }
        clamped
    };

    let write_offset = start.saturating_add(old_claimed);
    if take == write_buf.len() && boundary_end.is_none() {
        if spare_buf.capacity() < DISK_WRITE_CHUNK_BYTES {
            spare_buf.reserve(DISK_WRITE_CHUNK_BYTES);
        }
        let next_active = std::mem::replace(spare_buf, BytesMut::new());
        let owned = std::mem::replace(write_buf, next_active);
        match ctx
            .disk_pool
            .start_write_reusable_at(ctx.part_file.clone(), write_offset, owned)
            .await
        {
            Ok(rx) => {
                // Keep `slot.downloaded` unchanged until `drain_pending_write` observes completion.
                *pending_write = Some(PendingWrite {
                    rx,
                    bytes: take as u64,
                });
                Ok(())
            }
            Err(e) => {
                slot.claimed
                    .store(slot.downloaded.load(Ordering::Acquire), Ordering::Release);
                Err(e)
            }
        }
    } else {
        let slice = write_buf.split_to(take).freeze();
        write_buf.clear();
        match ctx
            .disk_pool
            .write_at(ctx.part_file.clone(), write_offset, slice)
            .await
        {
            Ok(()) => {
                slot.downloaded.fetch_add(take as u64, Ordering::Release);
                Ok(())
            }
            Err(e) => {
                slot.claimed
                    .store(slot.downloaded.load(Ordering::Acquire), Ordering::Release);
                Err(e)
            }
        }
    }
}

async fn finish_on_cancel(
    slot: &AtomicSegmentSlot,
    pending_write: &mut Option<PendingWrite>,
    spare_buf: &mut BytesMut,
) -> WorkerExitReason {
    if let Err(disk_err) = drain_pending_write(slot, pending_write, spare_buf).await
        && slot.preempted.load(Ordering::Acquire)
    {
        return WorkerExitReason::Failed(disk_err);
    }
    exit_on_cancel(slot)
}

fn exit_on_cancel(slot: &AtomicSegmentSlot) -> WorkerExitReason {
    if slot.preempted.load(Ordering::Acquire) {
        WorkerExitReason::PreemptedOrShed
    } else {
        WorkerExitReason::Cancelled
    }
}

pub(crate) fn build_item_request_spec(item: &DownloadItem, url: &str) -> HttpRequestSpec {
    let mut spec = HttpRequestSpec::new(Method::GET, url);
    spec.cookies = if item.cookies.is_empty() {
        None
    } else {
        Some(item.cookies.expose().to_string())
    };
    spec.omit_cookies = item.omit_cookies;
    spec.referer = if item.referer.trim().is_empty() {
        None
    } else {
        Some(item.referer.trim().to_string())
    };
    spec.origin = if item.origin_header.trim().is_empty() {
        None
    } else {
        Some(item.origin_header.trim().to_string())
    };
    spec.auth_basic = if !item.auth_user.trim().is_empty() {
        Some((
            item.auth_user.clone(),
            item.auth_password.expose().to_string(),
        ))
    } else {
        None
    };
    spec.user_agent = if item.user_agent.trim().is_empty() {
        None
    } else {
        Some(item.user_agent.clone())
    };
    spec.post_body = if item.post_body.is_empty() {
        None
    } else {
        Some(Bytes::copy_from_slice(item.post_body.expose().as_bytes()))
    };
    spec.origin_url = Some(item.url.clone());
    spec
}

fn build_raw_request_spec(
    ctx: &WorkerContext,
    req_start: Option<u64>,
    req_end: Option<u64>,
    is_resume_sub_start: bool,
) -> HttpRequestSpec {
    let method = if ctx.post_body.is_some() && req_start.is_none_or(|s| s == 0) {
        Method::POST
    } else {
        Method::GET
    };
    let mut spec = HttpRequestSpec::new(method, &ctx.effective_url);
    spec.cookies = ctx.cookies.clone();
    spec.omit_cookies = ctx.omit_cookies;
    spec.referer = ctx.referer.clone();
    spec.origin = ctx.origin.clone();
    spec.auth_basic = ctx.auth_basic.clone();
    spec.user_agent = ctx.user_agent.clone();
    spec.post_body = ctx.post_body.clone();
    spec.origin_url = Some(ctx.origin_url.clone());
    spec.range = req_start.map(|s| (s as i64, req_end.map(|e| e as i64)));
    if is_resume_sub_start && !ctx.if_range_val.is_empty() {
        spec.if_range = Some(ctx.if_range_val.clone());
    }
    spec
}

async fn wait_host_cooldown_map(
    host_throttle: &Mutex<HashMap<String, HostAdaptiveState>>,
    host: &str,
    cancel: &CancellationToken,
) -> MhsResult<()> {
    let clean_host = host.trim().to_ascii_lowercase();
    if clean_host.is_empty() {
        return Ok(());
    }
    let until = {
        let map = host_throttle.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&clean_host).and_then(|e| e.cooldown_until)
    };
    let Some(deadline) = until else {
        return Ok(());
    };
    if Instant::now() >= deadline {
        return Ok(());
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(MhsError::Cancelled),
        _ = tokio::time::sleep_until(deadline) => Ok(()),
    }
}

fn record_host_throttle_map(
    host_throttle: &Mutex<HashMap<String, HostAdaptiveState>>,
    host: &str,
    retry_after: Option<&str>,
    current_desired: usize,
) {
    let clean_host = host.trim().to_ascii_lowercase();
    if clean_host.is_empty() {
        return;
    }
    let retry_sec = retry_after.and_then(parse_retry_after_secs).unwrap_or(2);
    let until = Instant::now() + Duration::from_secs(retry_sec);
    let mut map = host_throttle.lock().unwrap_or_else(|e| e.into_inner());
    if map.len() >= MAX_HOST_RATE_ENTRIES && !map.contains_key(&clean_host) {
        map.clear();
    }
    let entry = map.entry(clean_host).or_default();
    let prev = entry.cap.unwrap_or_else(|| current_desired.max(1)).max(1);
    entry.cap = Some((prev / 2).max(1));
    entry.cooldown_until = Some(match entry.cooldown_until {
        Some(existing) if existing > until => existing,
        _ => until,
    });
}

pub(crate) fn finalize_move(part_path: &Path, target_path: &Path) -> MhsResult<()> {
    if has_reparse_point_in_path(part_path) || has_reparse_point_in_path(target_path) {
        return Err(MhsError::PathUnsafe(
            "unsafe NTFS reparse point detected before atomic move".into(),
        ));
    }
    if let Some(parent) = target_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
        if has_reparse_point_in_path(target_path) {
            return Err(MhsError::PathUnsafe(format!(
                "unsafe NTFS reparse point in target directory: {}",
                target_path.display()
            )));
        }
    }
    if part_path != target_path
        && let Err(err) = move_file_atomic(part_path, target_path)
    {
        let is_cross_volume = matches!(&err, mhs_win32::Win32Error::Win32 { code: 17, .. })
            || matches!(
                &err,
                mhs_win32::Win32Error::Io { source, .. } if source.raw_os_error() == Some(17)
            );
        if is_cross_volume {
            let copy_tmp = target_path.with_extension(format!(
                "mhs-move-{}",
                &uuid::Uuid::new_v4().simple().to_string()[..8]
            ));
            if has_reparse_point_in_path(&copy_tmp) {
                return Err(MhsError::PathUnsafe(
                    "unsafe NTFS reparse point on cross-volume move temp path".into(),
                ));
            }
            std::fs::copy(part_path, &copy_tmp)?;
            if let Err(move_err) = move_file_atomic(&copy_tmp, target_path) {
                let _ = std::fs::remove_file(&copy_tmp);
                return Err(map_win32(move_err));
            }
            let _ = std::fs::remove_file(part_path);
        } else {
            return Err(map_win32(err));
        }
    }
    Ok(())
}

pub(crate) fn apply_completed_item_fields(
    item: &mut DownloadItem,
    sha256_hex: &str,
    total_len: u64,
    segments: Vec<mhs_core::models::SegmentChunk>,
) {
    let len_i64 = i64::try_from(total_len).unwrap_or(i64::MAX);
    item.total_bytes = len_i64;
    item.downloaded_bytes = len_i64;
    item.sha256_hex = sha256_hex.to_string();
    item.computed_checksum = format!("sha256:{sha256_hex}");
    item.checksum_status = "SHA-256 Computed".to_string();
    item.segments = segments;
    item.part_file_path.clear();
    item.set_status(DownloadStatus::Completed, "Complete");
}
