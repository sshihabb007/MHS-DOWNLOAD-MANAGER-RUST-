//! Layer 2 lock-free dynamic segment engine, overlapped sparse disk pool, BrowserRelayHub, parallel HLS, FTP, scheduler and post-processor.

pub mod disk_pool;
pub mod ftp;
pub mod hls;
pub mod http_transfer;
pub mod post_processor;
pub mod relay_hub;
pub mod scheduler;
pub mod segment_table;

pub use disk_pool::{DEFAULT_DISK_QUEUE_CAPACITY, DISK_WRITE_CHUNK_BYTES, OverlappedDiskPool};
pub use ftp::{
    FtpDownloader, FtpProbeResult, FtpTlsMode, FtpTransferOutcome, MAX_FTP_CONNECTIONS,
    MIN_FTP_MULTI_SEGMENT_BYTES, parse_epsv_response, parse_pasv_response,
    validate_ftp_command_token, validate_ftp_url,
};
pub use hls::{
    HLS_SEGMENT_RETRIES, HlsDownloader, HlsTransferOutcome, MAX_HLS_PLAYLIST_BYTES,
    MAX_HLS_WORKERS, has_encrypted_hls_key_tag, is_safe_hls_subresource_uri,
};
pub use http_transfer::{
    DynamicSegmentEngine, ProgressCallback, TransferOutcome, TransferProgress,
    googlevideo_burst_slice_bytes, is_direct_mobile_googlevideo_url, is_googlevideo_url,
    is_real_googlevideo_domain, parse_retry_after_secs, sanitize_googlevideo_url,
    sanitize_media_cdn_url,
};
pub use post_processor::{DownloadPostProcessor, PostProcessOutcome};
pub use relay_hub::{
    BrowserRelayHub, MAX_RELAY_CHUNK_BYTES, MAX_RELAY_REPORTED_BYTES, MAX_RELAY_SEEK_GAP_BYTES,
    MAX_RELAY_TOTAL_BYTES, MAX_RELAY_WAIT, RELAY_ABANDONED_TIMEOUT, RELAY_IDLE_ACTIVE_TIMEOUT,
    RELAY_IDLE_NO_BYTES_TIMEOUT, RELAY_UNCLAIMED_TIMEOUT, RelayChunkStatus, RelayJobDto,
    RelayJobHandle, RelayJobRequest, RelayProgressCallback, RelayTimeouts,
};
pub use scheduler::{
    DEFAULT_PERIODIC_SYNC_MINUTES, MAIN_QUEUE_NAME, MAX_RETRY_BACKOFF_SECS,
    MIN_PERIODIC_SYNC_MINUTES, QueueCompletionActions, QueueScheduler, SYNC_QUEUE_NAME,
    SchedulerTickResult, compute_retry_backoff_secs, current_quota_window_bytes, is_quota_exceeded,
    is_remote_sync_update_available, next_scheduled_wake_time, record_quota_bytes,
    resolve_canonical_queue_name, validate_post_queue_command,
};
pub use segment_table::{
    AtomicSegmentSlot, DEFAULT_MAX_CONNECTIONS, DEFAULT_MAX_DYNAMIC_SEGMENTS, DONOR_FLOOR_BYTES,
    MIN_MULTI_SEGMENT_BYTES, MIN_STEAL_REMAINING_BYTES, OPEN_END, PAGE_ALIGNMENT_BYTES,
    SLOT_ACTIVE, SLOT_CANCELLED, SLOT_COMPLETED, SLOT_ERROR, SLOT_FREE, SLOT_PENDING,
    SLOT_RESERVED, SegmentTable, UNLOCKED_MAX_CONNECTIONS, UNLOCKED_MAX_DYNAMIC_SEGMENTS,
};

use std::fmt::Write as _;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mhs_core::checksum::{ChecksumAlgo, compute_reader_checksum};
use mhs_core::error::{MhsError, MhsResult};
use mhs_core::models::{AppConfig, DownloadItem};
use mhs_core::path_safety::{resolve_path_strictly_under_root, sanitize_file_name};
use mhs_core::rate_limit::GcraLimiter;
use mhs_win32::{Win32Error, has_reparse_point_in_path, safe_delete_dir_no_follow};

pub(crate) fn map_win32(err: Win32Error) -> MhsError {
    match err {
        Win32Error::Io { source, .. } => MhsError::Io(source),
        Win32Error::ReparsePointDetected(p) => MhsError::PathUnsafe(format!(
            "unsafe NTFS reparse point or junction detected: {p}"
        )),
        Win32Error::PathUnsafe(msg) => MhsError::PathUnsafe(msg),
        Win32Error::Fat32FileTooLarge {
            filesystem,
            root,
            required_bytes,
        } => MhsError::Io(std::io::Error::other(format!(
            "file size ({required_bytes} bytes) exceeds 4 GiB-1 limit on {filesystem} volume {root}"
        ))),
        Win32Error::InsufficientDiskSpace {
            root,
            available_bytes,
            required_with_margin_bytes,
        } => MhsError::Io(std::io::Error::other(format!(
            "insufficient disk space on {root}: {available_bytes} bytes available, {required_with_margin_bytes} bytes required"
        ))),
        other => MhsError::Io(std::io::Error::other(other.to_string())),
    }
}

pub(crate) const GLOBAL_LIMITER_MIN_FLOOR_BPS: u64 = 8_192;
pub(crate) const ITEM_LIMITER_MIN_FLOOR_BPS: u64 = 4_096;

pub(crate) fn ensure_safe_save_dir(save_dir_raw: &str) -> MhsResult<PathBuf> {
    let trimmed = save_dir_raw.trim();
    if trimmed.is_empty() {
        return Err(MhsError::PathUnsafe("empty save_directory".into()));
    }
    let save_dir = PathBuf::from(trimmed);
    if has_reparse_point_in_path(&save_dir) {
        return Err(MhsError::PathUnsafe(format!(
            "unsafe NTFS reparse point in save_directory: {}",
            save_dir.display()
        )));
    }
    std::fs::create_dir_all(&save_dir)?;
    if has_reparse_point_in_path(&save_dir) {
        return Err(MhsError::PathUnsafe(format!(
            "unsafe NTFS reparse point in save_directory: {}",
            save_dir.display()
        )));
    }
    Ok(save_dir)
}

pub(crate) fn global_limiter_from_config(cfg: &AppConfig) -> Arc<GcraLimiter> {
    let initial_bps = if cfg.global_speed_limiter_enabled && cfg.global_speed_limit_kb > 0 {
        (cfg.global_speed_limit_kb as u64).saturating_mul(1024)
    } else {
        0
    };
    Arc::new(GcraLimiter::new(initial_bps, GLOBAL_LIMITER_MIN_FLOOR_BPS))
}

pub fn create_shared_global_limiter(cfg: &AppConfig) -> Arc<GcraLimiter> {
    global_limiter_from_config(cfg)
}

pub(crate) fn resolve_staging_dir(cfg: &AppConfig, save_dir: &Path) -> PathBuf {
    let raw = cfg.temporary_directory.trim();
    if raw.is_empty() || raw.starts_with(r"\\") || raw.contains('\0') {
        return save_dir.to_path_buf();
    }
    let cand = PathBuf::from(raw);
    if !cand.is_absolute() || has_reparse_point_in_path(&cand) {
        return save_dir.to_path_buf();
    }
    if std::fs::create_dir_all(&cand).is_ok() && !has_reparse_point_in_path(&cand) {
        cand
    } else {
        save_dir.to_path_buf()
    }
}

pub(crate) fn sync_global_limiter_from_config(limiter: &GcraLimiter, cfg: &AppConfig) {
    let bps = if cfg.global_speed_limiter_enabled && cfg.global_speed_limit_kb > 0 {
        (cfg.global_speed_limit_kb as u64).saturating_mul(1024)
    } else {
        0
    };
    limiter.set_rate(bps);
}

pub(crate) fn item_limiter_from_item(item: &DownloadItem) -> Option<Arc<GcraLimiter>> {
    if item.use_item_speed_limit && item.item_speed_limit_kb > 0 {
        Some(Arc::new(GcraLimiter::new(
            (item.item_speed_limit_kb as u64).saturating_mul(1024),
            ITEM_LIMITER_MIN_FLOOR_BPS,
        )))
    } else {
        None
    }
}

pub(crate) fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

pub(crate) fn strip_prefix_ascii_ci<'a>(haystack: &'a str, prefix: &str) -> Option<&'a str> {
    if haystack.len() < prefix.len() {
        return None;
    }
    if haystack.get(..prefix.len())?.eq_ignore_ascii_case(prefix) {
        Some(&haystack[prefix.len()..])
    } else {
        None
    }
}

/// RAII temporary directory guard that removes the directory safely without following symlinks on drop.
pub(crate) struct ScopedTempDir {
    path: PathBuf,
}

impl ScopedTempDir {
    pub(crate) fn create(path: PathBuf) -> MhsResult<Self> {
        if has_reparse_point_in_path(&path) {
            return Err(MhsError::PathUnsafe(format!(
                "unsafe NTFS reparse point in temp directory: {}",
                path.display()
            )));
        }
        std::fs::create_dir_all(&path)?;
        if has_reparse_point_in_path(&path) {
            let _ = safe_delete_dir_no_follow(&path);
            return Err(MhsError::PathUnsafe(format!(
                "unsafe NTFS reparse point after creating temp directory: {}",
                path.display()
            )));
        }
        Ok(Self { path })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ScopedTempDir {
    fn drop(&mut self) {
        if !self.path.as_os_str().is_empty() && safe_delete_dir_no_follow(&self.path).is_err() {
            std::thread::yield_now();
            let _ = safe_delete_dir_no_follow(&self.path);
        }
    }
}

pub(crate) fn hex_encode_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub(crate) fn compute_file_sha256_and_len(path: &Path) -> MhsResult<(String, u64)> {
    if has_reparse_point_in_path(path) {
        return Err(MhsError::PathUnsafe(format!(
            "unsafe NTFS reparse point in file path: {}",
            path.display()
        )));
    }
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let hex = compute_reader_checksum(&mut file, ChecksumAlgo::Sha256)?;
    Ok((hex, len))
}

pub(crate) fn ensure_unique_file_path(dir: &Path, raw_name: &str) -> MhsResult<PathBuf> {
    let safe = sanitize_file_name(raw_name);
    let initial = resolve_path_strictly_under_root(dir, &safe)?;
    if !initial.exists() {
        return Ok(initial);
    }
    let (stem, ext) = match safe.rfind('.') {
        Some(dot) if dot > 0 => (&safe[..dot], &safe[dot..]),
        _ => (safe.as_str(), ""),
    };
    for idx in 1..10_000usize {
        let candidate_name = format!("{stem} ({idx}){ext}");
        let candidate = resolve_path_strictly_under_root(dir, &candidate_name)?;
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    Err(MhsError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("exhausted unique file names for {safe}"),
    )))
}
