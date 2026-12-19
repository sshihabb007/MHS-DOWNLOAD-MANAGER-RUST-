use std::io::{self, ErrorKind};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::windows::io::AsRawSocket as _;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use chrono::NaiveDateTime;
use mhs_core::error::{MhsError, MhsResult};
use mhs_core::format::wildcard_matches;
use mhs_core::models::{AppConfig, DownloadItem, DownloadStatus, SegmentChunk};
use mhs_core::path_safety::{resolve_path_strictly_under_root, sanitize_file_name};
use mhs_core::rate_limit::GcraLimiter;
use mhs_core::ssrf::{
    is_always_blocked_ssrf_ip, is_routable_private_lan_ip, validate_external_uri,
};
use mhs_net::{
    IpFamily, LoopbackPolicy, NetworkPolicyManager, ResolvedNicBinding, dial_tcp_bound,
    lookup_geoip_code,
};
use mhs_win32::{
    check_disk_preflight, disable_handle_inheritance, has_reparse_point_in_path,
    write_zone_identifier,
};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio_native_tls::TlsStream;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::disk_pool::{DISK_WRITE_CHUNK_BYTES, OverlappedDiskPool};
use crate::http_transfer::{
    ProgressCallback, TransferProgress, apply_completed_item_fields, apply_gcra_limit,
    finalize_move,
};
use crate::{
    ensure_safe_save_dir, global_limiter_from_config, item_limiter_from_item, map_win32,
    strip_prefix_ascii_ci, sync_global_limiter_from_config,
};

/// Minimum file size (`512 KiB`) before FTP transfers split into multiple `REST` segments.
pub const MIN_FTP_MULTI_SEGMENT_BYTES: u64 = 524_288;
/// Maximum concurrent segment connections for a single FTP transfer (`8`).
pub const MAX_FTP_CONNECTIONS: usize = 8;

const FTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const FTP_IO_TIMEOUT: Duration = Duration::from_secs(30);
const FTP_QUIT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_FTP_REPLY_LINES: usize = 256;
const MAX_FTP_REPLY_LINE_BYTES: usize = 8 * 1024;

/// TLS negotiation mode for FTP transfers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FtpTlsMode {
    Plain,
    Implicit,
    Explicit,
}

/// Probe metadata returned by [`FtpDownloader::probe_url`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FtpProbeResult {
    pub normalized_url: String,
    pub tls_mode: FtpTlsMode,
    pub content_length: Option<u64>,
    pub last_modified: Option<String>,
    pub accepts_ranges: bool,
    pub server_ip: String,
    pub server_country_code: String,
}

/// Completion metadata returned by [`FtpDownloader::download_item`].
#[derive(Debug, Clone)]
pub struct FtpTransferOutcome {
    pub target_path: PathBuf,
    pub total_bytes: u64,
    pub sha256_hex: String,
    pub used_multi_segment: bool,
    pub segments_used: usize,
    pub tls_mode: FtpTlsMode,
}

use std::path::{Path, PathBuf};

/// Rejects `\r`, `\n`, and `\0` to prevent FTP control-channel command injection.
pub fn validate_ftp_command_token(label: &str, value: &str) -> MhsResult<()> {
    if value.contains('\r') || value.contains('\n') || value.contains('\0') {
        return Err(MhsError::InvalidUrl(format!(
            "rejected FTP command injection control characters in {label}"
        )));
    }
    Ok(())
}

/// Validates and normalizes `ftp://`, `ftps://`, and `ftpes://` URLs, failing closed on
/// control chars, percent-encoded CRLF/NUL injection, or disallowed schemes.
pub fn validate_ftp_url(raw_url: &str) -> MhsResult<(Url, FtpTlsMode)> {
    validate_ftp_command_token("FTP URL", raw_url)?;
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err(MhsError::InvalidUrl("empty FTP URL".into()));
    }

    let (tls_mode, norm_str) = if let Some(rest) = strip_prefix_ascii_ci(trimmed, "ftpes://") {
        (FtpTlsMode::Explicit, format!("ftp://{rest}"))
    } else if strip_prefix_ascii_ci(trimmed, "ftps://").is_some() {
        (FtpTlsMode::Implicit, trimmed.to_string())
    } else if strip_prefix_ascii_ci(trimmed, "ftp://").is_some() {
        (FtpTlsMode::Plain, trimmed.to_string())
    } else {
        return Err(MhsError::InvalidUrl(format!(
            "unsupported FTP scheme in URL: {trimmed}"
        )));
    };

    let parsed = validate_external_uri(&norm_str, true)?;
    let decoded_path = percent_decode_str(parsed.path());
    validate_ftp_command_token("FTP remote path", &decoded_path)?;
    if decoded_path.is_empty() || decoded_path == "/" {
        return Err(MhsError::InvalidUrl(
            "FTP URL missing remote file path".into(),
        ));
    }

    let decoded_user = percent_decode_str(parsed.username());
    validate_ftp_command_token("FTP URL username", &decoded_user)?;
    if let Some(pw) = parsed.password() {
        let decoded_pass = percent_decode_str(pw);
        validate_ftp_command_token("FTP URL password", &decoded_pass)?;
    }

    Ok((parsed, tls_mode))
}

/// Parses an RFC 959 `227` `PASV` reply `(h1,h2,h3,h4,p1,p2)` into IPv4 address and port.
pub fn parse_pasv_response(reply_text: &str) -> MhsResult<(Ipv4Addr, u16)> {
    let open = reply_text.find('(');
    let close = open.and_then(|s| reply_text[s + 1..].find(')').map(|e| s + 1 + e));
    let inner = match (open, close) {
        (Some(s), Some(e)) => &reply_text[s + 1..e],
        _ => reply_text.trim(),
    };

    let nums: Vec<u8> = inner
        .split(',')
        .filter_map(|part| {
            let trimmed = part.trim().trim_end_matches(|c: char| !c.is_ascii_digit());
            trimmed.parse::<u8>().ok()
        })
        .collect();
    if nums.len() < 6 {
        return Err(MhsError::Io(io::Error::new(
            ErrorKind::InvalidData,
            format!("malformed FTP PASV response: {reply_text:?}"),
        )));
    }
    let ip = Ipv4Addr::new(nums[0], nums[1], nums[2], nums[3]);
    let port = (u16::from(nums[4]) << 8) | u16::from(nums[5]);
    if port == 0 {
        return Err(MhsError::Io(io::Error::new(
            ErrorKind::InvalidData,
            "FTP PASV returned zero data port",
        )));
    }
    Ok((ip, port))
}

/// Parses an RFC 2428 `229` `EPSV` reply `(|||port|)` into a TCP port.
pub fn parse_epsv_response(reply_text: &str) -> MhsResult<u16> {
    let open = reply_text.find('(').ok_or_else(|| {
        MhsError::Io(io::Error::new(
            ErrorKind::InvalidData,
            "missing '(' in EPSV reply",
        ))
    })?;
    let rel_close = reply_text[open + 1..].find(')').ok_or_else(|| {
        MhsError::Io(io::Error::new(
            ErrorKind::InvalidData,
            "missing ')' in EPSV reply",
        ))
    })?;
    let inner = &reply_text[open + 1..open + 1 + rel_close];
    let mut chars = inner.chars();
    let delim = chars
        .next()
        .ok_or_else(|| MhsError::Io(io::Error::new(ErrorKind::InvalidData, "empty EPSV tuple")))?;
    let parts: Vec<&str> = inner.split(delim).collect();
    if parts.len() < 5 {
        return Err(MhsError::Io(io::Error::new(
            ErrorKind::InvalidData,
            format!("malformed EPSV response: {reply_text:?}"),
        )));
    }
    let port: u16 = parts[3].trim().parse().map_err(|_| {
        MhsError::Io(io::Error::new(
            ErrorKind::InvalidData,
            format!("invalid EPSV port in {reply_text:?}"),
        ))
    })?;
    if port == 0 {
        return Err(MhsError::Io(io::Error::new(
            ErrorKind::InvalidData,
            "FTP EPSV returned zero data port",
        )));
    }
    Ok(port)
}

/// Async RFC 959/2428/4217 FTP/FTPS/FTPES downloader bound to [`NetworkPolicyManager`]
/// (enforcing SSRF & VPN NIC binding via `dial_tcp_bound`) and [`OverlappedDiskPool`].
pub struct FtpDownloader {
    policy: Arc<NetworkPolicyManager>,
    disk_pool: Arc<OverlappedDiskPool>,
    global_limiter: Arc<GcraLimiter>,
    custom_ca_cert: Option<native_tls::Certificate>,
}

impl FtpDownloader {
    /// Creates an [`FtpDownloader`] wired to `policy` and `disk_pool`.
    pub fn new(policy: Arc<NetworkPolicyManager>, disk_pool: Arc<OverlappedDiskPool>) -> Self {
        let cfg = policy.config_snapshot();
        let global_limiter = global_limiter_from_config(&cfg);
        Self {
            policy,
            disk_pool,
            global_limiter,
            custom_ca_cert: None,
        }
    }

    /// Shares an existing global [`GcraLimiter`] with this FTP downloader.
    pub fn with_global_limiter(mut self, limiter: Arc<GcraLimiter>) -> Self {
        self.global_limiter = limiter;
        self
    }

    /// Installs an explicit root CA certificate for SChannel FTPS/FTPES verification.
    pub fn with_custom_ca_cert(mut self, cert: native_tls::Certificate) -> Self {
        self.custom_ca_cert = Some(cert);
        self
    }

    /// Probes an FTP/FTPS/FTPES resource with `TYPE I`, `SIZE`, and `MDTM`.
    pub async fn probe_url(
        &self,
        raw_url: &str,
        item: Option<&DownloadItem>,
        cancel: CancellationToken,
    ) -> MhsResult<FtpProbeResult> {
        if cancel.is_cancelled() {
            return Err(MhsError::Cancelled);
        }
        let cfg = self.policy.config_snapshot();
        let (parsed, scheme_tls) = validate_ftp_url(raw_url)?;
        let effective_tls = match scheme_tls {
            FtpTlsMode::Implicit => FtpTlsMode::Implicit,
            FtpTlsMode::Explicit => FtpTlsMode::Explicit,
            FtpTlsMode::Plain if cfg.ftp_enable_tls => FtpTlsMode::Explicit,
            FtpTlsMode::Plain => FtpTlsMode::Plain,
        };
        let (user, pass) = resolve_ftp_credentials(&parsed, effective_tls, item, &cfg)?;
        let remote_path = remote_ftp_path(&parsed)?;

        let mut client = FtpControlSession::connect(
            &self.policy,
            &parsed,
            effective_tls,
            &user,
            &pass,
            self.custom_ca_cert.as_ref(),
            &cancel,
        )
        .await?;

        let content_length = client.size(&remote_path, &cancel).await?;
        let last_modified = client.mdtm(&remote_path, &cancel).await.ok().flatten();
        let server_ip = client.peer_ip.to_string();
        let server_cc = lookup_geoip_code(client.peer_ip).to_string();
        let _ = client.quit().await;

        Ok(FtpProbeResult {
            normalized_url: parsed.to_string(),
            tls_mode: effective_tls,
            content_length,
            last_modified,
            accepts_ranges: content_length.is_some_and(|s| s > 0),
            server_ip,
            server_country_code: server_cc,
        })
    }

    /// Executes an FTP/FTPS/FTPES transfer, splitting files `>= 524_288` bytes across up to
    /// 8 4 KiB-aligned `REST` connections into a shared [`SparsePartFile`] via [`OverlappedDiskPool`].
    pub async fn download_item(
        &self,
        item: &mut DownloadItem,
        cancel: CancellationToken,
        progress_cb: Option<ProgressCallback>,
    ) -> MhsResult<FtpTransferOutcome> {
        if cancel.is_cancelled() {
            return Err(MhsError::Cancelled);
        }

        let cfg = self.policy.config_snapshot();
        sync_global_limiter_from_config(&self.global_limiter, &cfg);

        let (parsed, scheme_tls) = validate_ftp_url(&item.url)?;
        let effective_tls = match scheme_tls {
            FtpTlsMode::Implicit => FtpTlsMode::Implicit,
            FtpTlsMode::Explicit => FtpTlsMode::Explicit,
            FtpTlsMode::Plain if cfg.ftp_enable_tls => FtpTlsMode::Explicit,
            FtpTlsMode::Plain => FtpTlsMode::Plain,
        };
        let (user, pass) = resolve_ftp_credentials(&parsed, effective_tls, Some(item), &cfg)?;
        let remote_path = remote_ftp_path(&parsed)?;

        let save_dir = ensure_safe_save_dir(&item.save_directory)?;

        let safe_name = sanitize_file_name(&item.file_name);
        let target_path = resolve_path_strictly_under_root(&save_dir, &safe_name)?;
        if has_reparse_point_in_path(&target_path) {
            return Err(MhsError::PathUnsafe(format!(
                "unsafe NTFS reparse point in target path: {}",
                target_path.display()
            )));
        }
        let staging_dir = crate::resolve_staging_dir(&cfg, &save_dir);
        let part_path = if !item.part_file_path.trim().is_empty()
            && Path::new(item.part_file_path.trim()).is_file()
            && !has_reparse_point_in_path(Path::new(item.part_file_path.trim()))
        {
            PathBuf::from(item.part_file_path.trim())
        } else {
            resolve_path_strictly_under_root(&staging_dir, &format!("{safe_name}.mhs.part"))?
        };
        if has_reparse_point_in_path(&part_path) {
            return Err(MhsError::PathUnsafe(format!(
                "unsafe NTFS reparse point in .mhs.part path: {}",
                part_path.display()
            )));
        }
        item.part_file_path = part_path.to_string_lossy().into_owned();

        // Probe SIZE & MDTM if total_bytes or server_last_modified is not yet populated
        if item.total_bytes <= 0 || item.server_last_modified.trim().is_empty() {
            let probe = self
                .probe_url(&item.url, Some(item), cancel.clone())
                .await?;
            if item.total_bytes <= 0
                && let Some(sz) = probe.content_length
                && let Ok(sz_i64) = i64::try_from(sz)
            {
                item.total_bytes = sz_i64;
                item.resume_supported = sz > 0;
            }
            if item.server_last_modified.trim().is_empty()
                && let Some(ref lm) = probe.last_modified
            {
                item.server_last_modified = lm.clone();
            }
            if item.server_ip.is_empty() {
                item.server_ip = probe.server_ip;
                item.server_country_code = probe.server_country_code;
            }
        }

        let total_opt = if item.total_bytes >= 0 {
            Some(item.total_bytes as u64)
        } else {
            None
        };
        check_disk_preflight(&save_dir, total_opt.unwrap_or(0)).map_err(map_win32)?;

        let item_limiter = item_limiter_from_item(item);

        let requested_conns = if item.max_connections > 0 {
            item.max_connections as usize
        } else {
            4
        };
        let desired_conns = requested_conns.clamp(1, MAX_FTP_CONNECTIONS);
        let use_passive = cfg.ftp_use_passive_mode;

        let (used_multi_segment, segments_used, part_file) = if let Some(total_bytes) = total_opt
            && total_bytes >= MIN_FTP_MULTI_SEGMENT_BYTES
            && desired_conns > 1
        {
            let segments_valid = is_valid_contiguous_ftp_segments(&item.segments, total_bytes)
                && item.segments.len() == desired_conns;
            let max_resumed_end = item
                .segments
                .iter()
                .filter(|s| s.downloaded_bytes > 0)
                .filter_map(|s| {
                    u64::try_from(s.start_byte)
                        .ok()
                        .zip(u64::try_from(s.downloaded_bytes).ok())
                        .and_then(|(st, dl)| st.checked_add(dl))
                })
                .max()
                .unwrap_or(0);
            let pre_open_len = std::fs::symlink_metadata(&part_path)
                .ok()
                .filter(|m| m.is_file())
                .map(|m| m.len());
            let resumable = segments_valid
                && max_resumed_end > 0
                && pre_open_len.is_some_and(|len| len >= max_resumed_end);

            let pf = if resumable {
                let opened = self
                    .disk_pool
                    .open_or_create(
                        part_path.clone(),
                        Some(total_bytes),
                        cfg.enable_sparse_files,
                    )
                    .await?;
                if pre_open_len != Some(total_bytes) {
                    self.disk_pool.set_len(opened.clone(), total_bytes).await?;
                }
                opened
            } else {
                item.segments.clear();
                let mut base_span = ((total_bytes / desired_conns as u64) + 4095) & !4095;
                if base_span == 0
                    || base_span.saturating_mul((desired_conns - 1) as u64) >= total_bytes
                {
                    base_span = total_bytes / desired_conns as u64;
                }
                let mut cursor = 0u64;
                for s_idx in 1..=desired_conns {
                    let seg_end = if s_idx == desired_conns {
                        total_bytes - 1
                    } else {
                        (cursor + base_span - 1).min(total_bytes - 1)
                    };
                    item.segments.push(SegmentChunk {
                        segment_index: s_idx as i32,
                        start_byte: cursor as i64,
                        end_byte: seg_end as i64,
                        downloaded_bytes: 0,
                        segment_state: "Connecting...".to_string(),
                        part_file_path: item.part_file_path.clone(),
                        ..Default::default()
                    });
                    cursor = seg_end + 1;
                }
                let opened = self
                    .disk_pool
                    .open_or_create(part_path.clone(), Some(0), cfg.enable_sparse_files)
                    .await?;
                self.disk_pool.set_len(opened.clone(), 0).await?;
                self.disk_pool.set_len(opened.clone(), total_bytes).await?;
                opened
            };

            item.resume_supported = true;
            item.set_status(
                DownloadStatus::Downloading,
                "Receiving multi-segment FTP data...",
            );

            let server_ip_opt = (!item.server_ip.is_empty()).then(|| item.server_ip.clone());
            let server_cc_opt =
                (!item.server_country_code.is_empty()).then(|| item.server_country_code.clone());
            let total_downloaded = Arc::new(AtomicU64::new(
                item.segments
                    .iter()
                    .map(|s| s.downloaded_bytes.max(0) as u64)
                    .sum(),
            ));
            let seg_downloaded: Arc<Vec<AtomicU64>> = Arc::new(
                item.segments
                    .iter()
                    .map(|s| AtomicU64::new(s.downloaded_bytes.max(0) as u64))
                    .collect(),
            );
            let seg_progress_state = Arc::new(std::sync::Mutex::new(item.segments.clone()));
            let last_progress_ms = Arc::new(AtomicU64::new(0));
            if let Some(ref cb) = progress_cb {
                let init_dl = total_downloaded.load(Ordering::Acquire);
                cb(TransferProgress {
                    downloaded_bytes: init_dl,
                    total_bytes: Some(total_bytes),
                    speed_bps: 0.0,
                    eta_seconds: None,
                    active_workers: desired_conns,
                    status: DownloadStatus::Downloading,
                    status_text: "Downloading".to_string(),
                    resume_supported: Some(true),
                    server_ip: server_ip_opt.clone(),
                    server_country_code: server_cc_opt.clone(),
                    segments: Some(item.segments.clone()),
                    preserve_byte_totals: false,
                });
            }

            let batch_cancel = cancel.child_token();
            let started_at = Instant::now();
            let mut join_set: JoinSet<MhsResult<(usize, u64)>> = JoinSet::new();

            for (seg_vec_idx, seg) in item.segments.iter().enumerate() {
                let start_off = (seg.start_byte.max(0) as u64)
                    .saturating_add(seg.downloaded_bytes.max(0) as u64);
                let end_off = seg.end_byte.max(0) as u64;
                if start_off > end_off {
                    continue;
                }

                let policy = self.policy.clone();
                let disk_pool = self.disk_pool.clone();
                let pf_clone = pf.clone();
                let parsed_url = parsed.clone();
                let user_c = user.clone();
                let pass_c = pass.clone();
                let rpath_c = remote_path.clone();
                let ca_cert = self.custom_ca_cert.clone();
                let item_lim = item_limiter.clone();
                let glob_lim = self.global_limiter.clone();
                let dl_counter = total_downloaded.clone();
                let seg_dl_counters = seg_downloaded.clone();
                let seg_state = seg_progress_state.clone();
                let last_emit = last_progress_ms.clone();
                let w_server_ip = server_ip_opt.clone();
                let w_server_cc = server_cc_opt.clone();
                let w_cancel = batch_cancel.clone();
                let pcb = progress_cb.clone();

                join_set.spawn(async move {
                    let mut ctrl = FtpControlSession::connect(
                        &policy,
                        &parsed_url,
                        effective_tls,
                        &user_c,
                        &pass_c,
                        ca_cert.as_ref(),
                        &w_cancel,
                    )
                    .await?;

                    let mut data_stream = ctrl
                        .open_retr_data_stream(&rpath_c, start_off, use_passive, &w_cancel)
                        .await?;

                    let remaining = end_off - start_off + 1;
                    let mut cursor = start_off;
                    let mut read_buf = vec![0u8; 64 * 1024];
                    let mut write_buf = BytesMut::with_capacity(DISK_WRITE_CHUNK_BYTES);
                    let mut spare_buf = BytesMut::with_capacity(DISK_WRITE_CHUNK_BYTES);
                    let mut pending_write: Option<oneshot::Receiver<MhsResult<BytesMut>>> = None;

                    let transfer_res: MhsResult<()> = async {
                        while cursor <= end_off {
                            if w_cancel.is_cancelled() {
                                return Err(MhsError::Cancelled);
                            }
                            let want = read_buf.len().min((end_off - cursor + 1) as usize);
                            let n = tokio::select! {
                                biased;
                                _ = w_cancel.cancelled() => return Err(MhsError::Cancelled),
                                res = tokio::time::timeout(FTP_IO_TIMEOUT, data_stream.read(&mut read_buf[..want])) => {
                                    res.map_err(|_| MhsError::Io(io::Error::new(ErrorKind::TimedOut, "FTP data read timed out")))??
                                }
                            };
                            if n == 0 {
                                return Err(MhsError::Io(io::Error::new(
                                    ErrorKind::UnexpectedEof,
                                    format!("FTP segment {seg_vec_idx} ended prematurely at {cursor}/{end_off}"),
                                )));
                            }
                            apply_gcra_limit(item_lim.as_deref(), n, &w_cancel).await?;
                            apply_gcra_limit(Some(&glob_lim), n, &w_cancel).await?;

                            write_buf.extend_from_slice(&read_buf[..n]);
                            cursor = cursor.saturating_add(n as u64);
                            if let Some(seg_counter) = seg_dl_counters.get(seg_vec_idx) {
                                seg_counter.fetch_add(n as u64, Ordering::Relaxed);
                            }
                            let cur_total = dl_counter.fetch_add(n as u64, Ordering::Relaxed) + n as u64;

                            if write_buf.len() >= DISK_WRITE_CHUNK_BYTES {
                                drain_ftp_pending_write(&mut pending_write, &mut spare_buf).await?;
                                let write_off = cursor - write_buf.len() as u64;
                                let next_buf = std::mem::take(&mut spare_buf);
                                let owned = std::mem::replace(&mut write_buf, next_buf);
                                pending_write = Some(
                                    disk_pool
                                        .start_write_reusable_at(pf_clone.clone(), write_off, owned)
                                        .await?,
                                );
                            }

                            if let Some(ref cb) = pcb {
                                let elapsed = started_at.elapsed();
                                let elapsed_ms = (elapsed.as_millis() as u64).max(1);
                                let prev = last_emit.load(Ordering::Relaxed);
                                if (prev == 0 || elapsed_ms.saturating_sub(prev) >= 200)
                                    && last_emit
                                        .compare_exchange(
                                            prev,
                                            elapsed_ms,
                                            Ordering::AcqRel,
                                            Ordering::Relaxed,
                                        )
                                        .is_ok()
                                {
                                    let segs = {
                                        let mut guard = seg_state.lock().unwrap_or_else(|e| e.into_inner());
                                        for (idx, seg_entry) in guard.iter_mut().enumerate() {
                                            if let Some(c) = seg_dl_counters.get(idx) {
                                                let dl = c.load(Ordering::Relaxed);
                                                seg_entry.downloaded_bytes = dl as i64;
                                                let seg_len = seg_entry
                                                    .end_byte
                                                    .saturating_sub(seg_entry.start_byte)
                                                    .saturating_add(1)
                                                    .max(0) as u64;
                                                seg_entry.segment_state = if seg_len > 0 && dl >= seg_len {
                                                    "Completed.".to_string()
                                                } else if dl > 0 {
                                                    "FTP Receiving...".to_string()
                                                } else {
                                                    "Connecting...".to_string()
                                                };
                                            }
                                        }
                                        guard.clone()
                                    };
                                    let elapsed_secs = elapsed.as_secs_f64().max(0.2);
                                    let speed_bps = cur_total as f64 / elapsed_secs;
                                    let eta_seconds = if speed_bps > 1.0 && total_bytes > cur_total {
                                        Some(((total_bytes - cur_total) as f64 / speed_bps).round() as i64)
                                    } else {
                                        None
                                    };
                                    cb(TransferProgress {
                                        downloaded_bytes: cur_total,
                                        total_bytes: Some(total_bytes),
                                        speed_bps,
                                        eta_seconds,
                                        active_workers: desired_conns,
                                        status: DownloadStatus::Downloading,
                                        status_text: "Downloading".to_string(),
                                        resume_supported: Some(true),
                                        server_ip: w_server_ip.clone(),
                                        server_country_code: w_server_cc.clone(),
                                        segments: Some(segs),
                                        preserve_byte_totals: false,
                                    });
                                }
                            }
                        }
                        Ok(())
                    }
                    .await;

                    let drain_res = drain_ftp_pending_write(&mut pending_write, &mut spare_buf).await;
                    transfer_res?;
                    drain_res?;

                    if !write_buf.is_empty() {
                        let write_off = cursor - write_buf.len() as u64;
                        let _ = disk_pool.write_reusable_at(pf_clone.clone(), write_off, write_buf).await?;
                    }
                    drop(data_stream);
                    let _ = ctrl.quit().await;
                    Ok((seg_vec_idx, remaining))
                });
            }

            let mut first_err: Option<MhsError> = None;
            while let Some(res) = join_set.join_next().await {
                match res {
                    Ok(Ok((seg_idx, added))) => {
                        if let Some(seg) = item.segments.get_mut(seg_idx) {
                            seg.downloaded_bytes =
                                seg.downloaded_bytes.saturating_add(added as i64);
                            seg.segment_state = "Completed.".to_string();
                        }
                    }
                    Ok(Err(e)) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                            batch_cancel.cancel();
                        }
                    }
                    Err(join_err) => {
                        if first_err.is_none() {
                            first_err = Some(MhsError::Internal(format!(
                                "FTP worker panicked: {join_err}"
                            )));
                            batch_cancel.cancel();
                        }
                    }
                }
            }

            if cancel.is_cancelled() {
                return Err(MhsError::Cancelled);
            }
            if let Some(err) = first_err {
                return Err(err);
            }

            (true, desired_conns, pf)
        } else {
            let mut resume_offset = 0u64;
            let has_single = item.segments.len() == 1
                && item.downloaded_bytes > 0
                && item.downloaded_bytes <= item.segments[0].downloaded_bytes + 65_536;
            let pf = if has_single && part_path.exists() {
                let opened = self
                    .disk_pool
                    .open_or_create(part_path.clone(), None, cfg.enable_sparse_files)
                    .await?;
                let disk_len = opened.len().map_err(map_win32)?;
                resume_offset = disk_len.min(item.segments[0].downloaded_bytes.max(0) as u64);
                if let Some(tot) = total_opt
                    && resume_offset >= tot
                {
                    resume_offset = 0;
                }
                if resume_offset > 0 {
                    self.disk_pool
                        .set_len(opened.clone(), resume_offset)
                        .await?;
                }
                opened
            } else {
                let opened = self
                    .disk_pool
                    .open_or_create(part_path.clone(), Some(0), cfg.enable_sparse_files)
                    .await?;
                if resume_offset == 0 {
                    self.disk_pool.set_len(opened.clone(), 0).await?;
                }
                opened
            };

            item.segments.clear();
            item.segments.push(SegmentChunk {
                segment_index: 1,
                start_byte: 0,
                end_byte: total_opt.map_or(-1, |t| (t as i64) - 1),
                downloaded_bytes: resume_offset as i64,
                segment_state: "FTP Receiving...".to_string(),
                part_file_path: item.part_file_path.clone(),
                ..Default::default()
            });
            item.downloaded_bytes = resume_offset as i64;
            item.set_status(DownloadStatus::Downloading, "Receiving FTP data...");

            let mut ctrl = FtpControlSession::connect(
                &self.policy,
                &parsed,
                effective_tls,
                &user,
                &pass,
                self.custom_ca_cert.as_ref(),
                &cancel,
            )
            .await?;

            let mut data_stream = ctrl
                .open_retr_data_stream(&remote_path, resume_offset, use_passive, &cancel)
                .await?;

            let mut cursor = resume_offset;
            let mut read_buf = vec![0u8; 64 * 1024];
            let mut write_buf = BytesMut::with_capacity(DISK_WRITE_CHUNK_BYTES);
            let mut spare_buf = BytesMut::with_capacity(DISK_WRITE_CHUNK_BYTES);
            let mut pending_write: Option<oneshot::Receiver<MhsResult<BytesMut>>> = None;
            let started_at = Instant::now();
            let mut last_progress_emit = started_at
                .checked_sub(Duration::from_secs(1))
                .unwrap_or(started_at);
            let server_ip_opt = (!item.server_ip.is_empty()).then(|| item.server_ip.clone());
            let server_cc_opt =
                (!item.server_country_code.is_empty()).then(|| item.server_country_code.clone());
            if let Some(ref cb) = progress_cb {
                cb(TransferProgress {
                    downloaded_bytes: cursor,
                    total_bytes: total_opt,
                    speed_bps: 0.0,
                    eta_seconds: None,
                    active_workers: 1,
                    status: DownloadStatus::Downloading,
                    status_text: "Receiving FTP data...".to_string(),
                    resume_supported: Some(item.resume_supported),
                    server_ip: server_ip_opt.clone(),
                    server_country_code: server_cc_opt.clone(),
                    segments: Some(item.segments.clone()),
                    preserve_byte_totals: false,
                });
            }

            let single_res: MhsResult<()> = async {
                loop {
                    if cancel.is_cancelled() {
                        return Err(MhsError::Cancelled);
                    }
                    let n = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(MhsError::Cancelled),
                        res = tokio::time::timeout(FTP_IO_TIMEOUT, data_stream.read(&mut read_buf)) => {
                            res.map_err(|_| MhsError::Io(io::Error::new(ErrorKind::TimedOut, "FTP data read timed out")))??
                        }
                    };
                    if n == 0 {
                        break;
                    }
                    apply_gcra_limit(item_limiter.as_deref(), n, &cancel).await?;
                    apply_gcra_limit(Some(&self.global_limiter), n, &cancel).await?;

                    write_buf.extend_from_slice(&read_buf[..n]);
                    cursor = cursor.saturating_add(n as u64);

                    if write_buf.len() >= DISK_WRITE_CHUNK_BYTES {
                        drain_ftp_pending_write(&mut pending_write, &mut spare_buf).await?;
                        let write_off = cursor - write_buf.len() as u64;
                        let next_buf = std::mem::take(&mut spare_buf);
                        let owned = std::mem::replace(&mut write_buf, next_buf);
                        pending_write = Some(
                            self.disk_pool
                                .start_write_reusable_at(pf.clone(), write_off, owned)
                                .await?,
                        );
                    }

                    if let Some(ref cb) = progress_cb {
                        let now = Instant::now();
                        if now.saturating_duration_since(last_progress_emit)
                            >= Duration::from_millis(200)
                        {
                            last_progress_emit = now;
                            if let Some(seg) = item.segments.first_mut() {
                                seg.downloaded_bytes = cursor as i64;
                            }
                            let elapsed = now
                                .saturating_duration_since(started_at)
                                .as_secs_f64()
                                .max(0.2);
                            let speed_bps = cursor.saturating_sub(resume_offset) as f64 / elapsed;
                            let eta_seconds = if speed_bps > 1.0
                                && let Some(tot) = total_opt
                                && tot > cursor
                            {
                                Some(((tot - cursor) as f64 / speed_bps).round() as i64)
                            } else {
                                None
                            };
                            cb(TransferProgress {
                                downloaded_bytes: cursor,
                                total_bytes: total_opt,
                                speed_bps,
                                eta_seconds,
                                active_workers: 1,
                                status: DownloadStatus::Downloading,
                                status_text: "Receiving FTP data...".to_string(),
                                resume_supported: Some(item.resume_supported),
                                server_ip: server_ip_opt.clone(),
                                server_country_code: server_cc_opt.clone(),
                                segments: Some(item.segments.clone()),
                                preserve_byte_totals: false,
                            });
                        }
                    }
                }
                Ok(())
            }
            .await;

            let drain_res = drain_ftp_pending_write(&mut pending_write, &mut spare_buf).await;
            single_res?;
            drain_res?;

            if !write_buf.is_empty() {
                let write_off = cursor - write_buf.len() as u64;
                let _ = self
                    .disk_pool
                    .write_reusable_at(pf.clone(), write_off, write_buf)
                    .await?;
            }
            drop(data_stream);
            ctrl.finish_retr_reply(&cancel).await?;
            let _ = ctrl.quit().await;

            if let Some(expected_total) = total_opt
                && cursor < expected_total
            {
                return Err(MhsError::Io(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    format!("FTP transfer ended at {cursor}/{expected_total} bytes"),
                )));
            }

            if let Some(seg) = item.segments.first_mut() {
                seg.downloaded_bytes = cursor as i64;
                seg.segment_state = "Completed.".to_string();
            }
            (false, 1, pf)
        };

        if let Some(ref cb) = progress_cb {
            let dl_sum: u64 = item
                .segments
                .iter()
                .map(|s| s.downloaded_bytes.max(0) as u64)
                .sum();
            cb(TransferProgress {
                downloaded_bytes: dl_sum,
                total_bytes: total_opt.or(Some(dl_sum)),
                speed_bps: 0.0,
                eta_seconds: None,
                active_workers: 0,
                status: DownloadStatus::Rebuilding,
                status_text: "Finalizing...".to_string(),
                resume_supported: Some(item.resume_supported),
                server_ip: (!item.server_ip.is_empty()).then(|| item.server_ip.clone()),
                server_country_code: (!item.server_country_code.is_empty())
                    .then(|| item.server_country_code.clone()),
                segments: Some(item.segments.clone()),
                preserve_byte_totals: false,
            });
        }

        self.disk_pool.flush_all(part_file.clone()).await?;
        let (sha256_hex, final_len) = self
            .disk_pool
            .compute_sha256_and_len(part_file.clone())
            .await?;
        drop(part_file);

        finalize_move(&part_path, &target_path)?;
        if cfg.write_zone_identifier {
            write_zone_identifier(&target_path, &item.url, &item.referer).map_err(map_win32)?;
        }

        let final_segments = item.segments.clone();
        apply_completed_item_fields(item, &sha256_hex, final_len, final_segments);

        Ok(FtpTransferOutcome {
            target_path,
            total_bytes: final_len,
            sha256_hex,
            used_multi_segment,
            segments_used,
            tls_mode: effective_tls,
        })
    }
}

enum FtpStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl FtpStream {
    fn into_plain(self) -> MhsResult<TcpStream> {
        match self {
            Self::Plain(s) => Ok(s),
            Self::Tls(_) => Err(MhsError::Internal("FTP stream is already TLS".into())),
        }
    }
}

impl AsyncRead for FtpStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for FtpStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

struct FtpControlSession {
    reader: BufReader<FtpStream>,
    policy: Arc<NetworkPolicyManager>,
    binding: Option<ResolvedNicBinding>,
    host: String,
    peer_ip: IpAddr,
    local_ip: IpAddr,
    tls_mode: FtpTlsMode,
    custom_ca_cert: Option<native_tls::Certificate>,
}

impl FtpControlSession {
    async fn connect(
        policy: &Arc<NetworkPolicyManager>,
        parsed: &Url,
        tls_mode: FtpTlsMode,
        user: &str,
        pass: &str,
        custom_ca_cert: Option<&native_tls::Certificate>,
        cancel: &CancellationToken,
    ) -> MhsResult<Self> {
        validate_ftp_command_token("FTP username", user)?;
        validate_ftp_command_token("FTP password", pass)?;

        let host = parsed
            .host_str()
            .ok_or_else(|| MhsError::InvalidUrl("FTP URL missing host".into()))?
            .trim_matches(['[', ']'])
            .to_string();
        let default_port = match tls_mode {
            FtpTlsMode::Implicit => 990,
            FtpTlsMode::Plain | FtpTlsMode::Explicit => 21,
        };
        let port = parsed.port().unwrap_or(default_port);

        let addrs = policy.resolver().resolve_socket_addrs(&host, port).await?;
        let binding = policy.nic_manager().resolve_active_binding()?;

        let tcp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(MhsError::Cancelled),
            res = dial_tcp_bound(&addrs, binding.as_ref(), FTP_CONNECT_TIMEOUT) => res?,
        };
        let peer_ip = tcp.peer_addr()?.ip();
        let local_ip = tcp.local_addr()?.ip();

        let stream = if tls_mode == FtpTlsMode::Implicit {
            FtpStream::Tls(Box::new(
                upgrade_to_tls(tcp, &host, custom_ca_cert, cancel).await?,
            ))
        } else {
            FtpStream::Plain(tcp)
        };

        let mut sess = Self {
            reader: BufReader::new(stream),
            policy: policy.clone(),
            binding,
            host,
            peer_ip,
            local_ip,
            tls_mode,
            custom_ca_cert: custom_ca_cert.cloned(),
        };

        let (code, msg) = sess.read_reply(cancel).await?;
        if code != 220 {
            return Err(MhsError::Io(io::Error::other(format!(
                "unexpected FTP greeting {code}: {msg}"
            ))));
        }

        if tls_mode == FtpTlsMode::Explicit {
            let (auth_code, auth_msg) = sess.command("AUTH TLS", cancel).await?;
            if auth_code != 234 {
                return Err(MhsError::Io(io::Error::other(format!(
                    "FTP AUTH TLS rejected ({auth_code}): {auth_msg}"
                ))));
            }
            let inner = sess.reader.into_inner().into_plain()?;
            let tls =
                upgrade_to_tls(inner, &sess.host, sess.custom_ca_cert.as_ref(), cancel).await?;
            sess.reader = BufReader::new(FtpStream::Tls(Box::new(tls)));
        }

        let (u_code, u_msg) = sess.command(&format!("USER {user}"), cancel).await?;
        match u_code {
            230 => {}
            331 => {
                let (p_code, p_msg) = sess.command(&format!("PASS {pass}"), cancel).await?;
                if p_code != 230 && p_code != 202 {
                    return Err(MhsError::AuthRequired(format!(
                        "FTP login rejected ({p_code}): {p_msg}"
                    )));
                }
            }
            332 | 530 => {
                return Err(MhsError::AuthRequired(format!(
                    "FTP USER rejected ({u_code}): {u_msg}"
                )));
            }
            _ => {
                return Err(MhsError::Io(io::Error::other(format!(
                    "FTP USER unexpected status ({u_code}): {u_msg}"
                ))));
            }
        }

        if tls_mode != FtpTlsMode::Plain {
            let (pbsz_code, pbsz_msg) = sess.command("PBSZ 0", cancel).await?;
            if pbsz_code != 200 {
                return Err(MhsError::Io(io::Error::other(format!(
                    "FTP PBSZ 0 failed ({pbsz_code}): {pbsz_msg}"
                ))));
            }
            let (prot_code, prot_msg) = sess.command("PROT P", cancel).await?;
            if prot_code != 200 {
                return Err(MhsError::Io(io::Error::other(format!(
                    "FTP PROT P failed ({prot_code}): {prot_msg}"
                ))));
            }
        }

        let (type_code, type_msg) = sess.command("TYPE I", cancel).await?;
        if type_code != 200 {
            return Err(MhsError::Io(io::Error::other(format!(
                "FTP TYPE I failed ({type_code}): {type_msg}"
            ))));
        }

        Ok(sess)
    }

    async fn size(
        &mut self,
        remote_path: &str,
        cancel: &CancellationToken,
    ) -> MhsResult<Option<u64>> {
        validate_ftp_command_token("FTP SIZE path", remote_path)?;
        let (code, msg) = self.command(&format!("SIZE {remote_path}"), cancel).await?;
        if code == 213 {
            let parsed = msg.trim().parse::<u64>().map_err(|_| {
                MhsError::Io(io::Error::new(
                    ErrorKind::InvalidData,
                    format!("invalid FTP SIZE reply: {msg:?}"),
                ))
            })?;
            Ok(Some(parsed))
        } else {
            Ok(None)
        }
    }

    async fn mdtm(
        &mut self,
        remote_path: &str,
        cancel: &CancellationToken,
    ) -> MhsResult<Option<String>> {
        validate_ftp_command_token("FTP MDTM path", remote_path)?;
        let (code, msg) = self.command(&format!("MDTM {remote_path}"), cancel).await?;
        if code == 213 {
            Ok(parse_mdtm_http_date(&msg))
        } else {
            Ok(None)
        }
    }

    async fn open_retr_data_stream(
        &mut self,
        remote_path: &str,
        start_offset: u64,
        use_passive: bool,
        cancel: &CancellationToken,
    ) -> MhsResult<FtpStream> {
        validate_ftp_command_token("FTP RETR path", remote_path)?;

        if use_passive {
            let data_addr = self.negotiate_passive_addr(cancel).await?;
            let data_addrs = [data_addr];
            let data_tcp = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(MhsError::Cancelled),
                res = dial_tcp_bound(&data_addrs, self.binding.as_ref(), FTP_CONNECT_TIMEOUT) => res?,
            };
            if start_offset > 0 {
                let (rc, rmsg) = self
                    .command(&format!("REST {start_offset}"), cancel)
                    .await?;
                if rc != 350 && !(200..300).contains(&rc) {
                    return Err(MhsError::Io(io::Error::other(format!(
                        "FTP REST {start_offset} rejected ({rc}): {rmsg}"
                    ))));
                }
            }
            let (retr_code, retr_msg) =
                self.command(&format!("RETR {remote_path}"), cancel).await?;
            if retr_code != 150 && retr_code != 125 {
                return Err(MhsError::Io(io::Error::other(format!(
                    "FTP RETR failed ({retr_code}): {retr_msg}"
                ))));
            }
            if self.tls_mode != FtpTlsMode::Plain {
                let tls =
                    upgrade_to_tls(data_tcp, &self.host, self.custom_ca_cert.as_ref(), cancel)
                        .await?;
                Ok(FtpStream::Tls(Box::new(tls)))
            } else {
                Ok(FtpStream::Plain(data_tcp))
            }
        } else {
            let domain = if self.local_ip.is_ipv6() {
                Domain::IPV6
            } else {
                Domain::IPV4
            };
            let sock = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
            sock.set_no_inherit(true)?;
            let _ = disable_handle_inheritance(sock.as_raw_socket() as isize);
            sock.set_nonblocking(true)?;
            sock.bind(&SocketAddr::new(self.local_ip, 0).into())?;
            sock.listen(1)?;
            let std_listener: std::net::TcpListener = sock.into();
            let listener = TcpListener::from_std(std_listener)?;
            let local_port = listener.local_addr()?.port();
            self.send_active_port_cmd(local_port, cancel).await?;

            if start_offset > 0 {
                let (rc, rmsg) = self
                    .command(&format!("REST {start_offset}"), cancel)
                    .await?;
                if rc != 350 && !(200..300).contains(&rc) {
                    return Err(MhsError::Io(io::Error::other(format!(
                        "FTP REST {start_offset} rejected ({rc}): {rmsg}"
                    ))));
                }
            }
            let (retr_code, retr_msg) =
                self.command(&format!("RETR {remote_path}"), cancel).await?;
            if retr_code != 150 && retr_code != 125 {
                return Err(MhsError::Io(io::Error::other(format!(
                    "FTP RETR failed ({retr_code}): {retr_msg}"
                ))));
            }

            let (data_tcp, accepted_peer) = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(MhsError::Cancelled),
                res = tokio::time::timeout(FTP_CONNECT_TIMEOUT, listener.accept()) => {
                    res.map_err(|_| MhsError::Io(io::Error::new(ErrorKind::TimedOut, "FTP active data accept timed out")))??
                }
            };
            let _ = disable_handle_inheritance(data_tcp.as_raw_socket() as isize);
            if accepted_peer.ip() != self.peer_ip {
                return Err(MhsError::SsrfBlocked(format!(
                    "blocked unexpected active FTP data peer {} (expected {})",
                    accepted_peer.ip(),
                    self.peer_ip
                )));
            }
            if self.tls_mode != FtpTlsMode::Plain {
                let tls =
                    upgrade_to_tls(data_tcp, &self.host, self.custom_ca_cert.as_ref(), cancel)
                        .await?;
                Ok(FtpStream::Tls(Box::new(tls)))
            } else {
                Ok(FtpStream::Plain(data_tcp))
            }
        }
    }

    async fn negotiate_passive_addr(
        &mut self,
        cancel: &CancellationToken,
    ) -> MhsResult<SocketAddr> {
        let (epsv_code, epsv_msg) = self.command("EPSV", cancel).await?;
        if epsv_code == 229 {
            let port = parse_epsv_response(&epsv_msg)?;
            return Ok(SocketAddr::new(self.peer_ip, port));
        }
        if !matches!(epsv_code, 500 | 501 | 502 | 504 | 522) {
            return Err(MhsError::Io(io::Error::other(format!(
                "FTP EPSV failed ({epsv_code}): {epsv_msg}"
            ))));
        }

        let (pasv_code, pasv_msg) = self.command("PASV", cancel).await?;
        if pasv_code != 227 {
            return Err(MhsError::Io(io::Error::other(format!(
                "FTP PASV failed ({pasv_code}): {pasv_msg}"
            ))));
        }
        let (pasv_ip, pasv_port) = parse_pasv_response(&pasv_msg)?;
        if pasv_ip.is_unspecified() {
            return Err(MhsError::SsrfBlocked(
                "FTP PASV returned unspecified IP 0.0.0.0".into(),
            ));
        }

        let ip_addr = IpAddr::V4(pasv_ip);
        let allow_loopback_pasv = self.policy.resolver().loopback_policy()
            == LoopbackPolicy::AllowLoopbackLiteral
            && self.peer_ip.is_loopback()
            && ip_addr.is_loopback();
        if is_always_blocked_ssrf_ip(ip_addr) && !allow_loopback_pasv {
            return Err(MhsError::SsrfBlocked(format!(
                "blocked FTP PASV bounce to always-blocked IP {pasv_ip} from control peer {}",
                self.peer_ip
            )));
        }
        if !is_routable_private_lan_ip(self.peer_ip)
            && !self.peer_ip.is_loopback()
            && is_routable_private_lan_ip(ip_addr)
        {
            return Err(MhsError::SsrfBlocked(format!(
                "blocked FTP PASV private-LAN bounce {pasv_ip} from public control peer {}",
                self.peer_ip
            )));
        }
        // Validate PASV IP through HickorySsrfResolver (SSRF policy + PrivateNetworkPolicy +
        // LoopbackPolicy + VPN NIC family check).
        self.policy
            .resolver()
            .resolve_ips_for_host(&pasv_ip.to_string())
            .await?;

        if let Some(ref b) = self.binding
            && !b.supports_family(IpFamily::V4)
        {
            return Err(MhsError::VpnKillSwitch(format!(
                "VPN kill-switch blocked PASV IPv4 endpoint {}: bound adapter '{}' lacks IPv4",
                pasv_ip, b.adapter_name
            )));
        }

        Ok(SocketAddr::new(ip_addr, pasv_port))
    }

    async fn send_active_port_cmd(
        &mut self,
        local_port: u16,
        cancel: &CancellationToken,
    ) -> MhsResult<()> {
        let proto = match self.local_ip {
            IpAddr::V4(_) => 1,
            IpAddr::V6(_) => 2,
        };
        let (eprt_code, eprt_msg) = self
            .command(
                &format!("EPRT |{proto}|{}|{local_port}|", self.local_ip),
                cancel,
            )
            .await?;
        if eprt_code == 200 {
            return Ok(());
        }
        if let IpAddr::V4(v4) = self.local_ip
            && matches!(eprt_code, 500 | 501 | 502 | 504)
        {
            let [a, b, c, d] = v4.octets();
            let p1 = local_port >> 8;
            let p2 = local_port & 0xFF;
            let (pc, pm) = self
                .command(&format!("PORT {a},{b},{c},{d},{p1},{p2}"), cancel)
                .await?;
            if pc == 200 {
                return Ok(());
            }
            return Err(MhsError::Io(io::Error::other(format!(
                "FTP PORT failed ({pc}): {pm}"
            ))));
        }
        Err(MhsError::Io(io::Error::other(format!(
            "FTP EPRT failed ({eprt_code}): {eprt_msg}"
        ))))
    }

    async fn finish_retr_reply(&mut self, cancel: &CancellationToken) -> MhsResult<()> {
        let (code, msg) = self.read_reply(cancel).await?;
        if (200..300).contains(&code) {
            Ok(())
        } else {
            Err(MhsError::Io(io::Error::other(format!(
                "FTP transfer completion failed ({code}): {msg}"
            ))))
        }
    }

    async fn quit(&mut self) -> MhsResult<()> {
        let _ = tokio::time::timeout(FTP_QUIT_TIMEOUT, async {
            self.reader.get_mut().write_all(b"QUIT\r\n").await?;
            self.reader.get_mut().flush().await
        })
        .await;
        Ok(())
    }

    async fn command(&mut self, cmd: &str, cancel: &CancellationToken) -> MhsResult<(u16, String)> {
        validate_ftp_command_token("FTP command", cmd)?;
        let line = format!("{cmd}\r\n");
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(MhsError::Cancelled),
            res = tokio::time::timeout(FTP_IO_TIMEOUT, async {
                self.reader.get_mut().write_all(line.as_bytes()).await?;
                self.reader.get_mut().flush().await
            }) => {
                res.map_err(|_| MhsError::Io(io::Error::new(ErrorKind::TimedOut, "FTP command write timed out")))??
            }
        }
        self.read_reply(cancel).await
    }

    async fn read_reply(&mut self, cancel: &CancellationToken) -> MhsResult<(u16, String)> {
        let mut lines_read = 0usize;
        let mut expected_code: Option<[u8; 3]> = None;
        let mut body = String::new();

        loop {
            lines_read += 1;
            if lines_read > MAX_FTP_REPLY_LINES {
                return Err(MhsError::Io(io::Error::new(
                    ErrorKind::InvalidData,
                    "FTP reply exceeded maximum line count",
                )));
            }
            let mut line_buf = Vec::new();
            let mut limited = (&mut self.reader).take((MAX_FTP_REPLY_LINE_BYTES + 1) as u64);
            let n = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(MhsError::Cancelled),
                res = tokio::time::timeout(
                    FTP_IO_TIMEOUT,
                    limited.read_until(b'\n', &mut line_buf),
                ) => {
                    res.map_err(|_| MhsError::Io(io::Error::new(ErrorKind::TimedOut, "FTP reply read timed out")))??
                }
            };
            if n == 0 {
                return Err(MhsError::Io(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "FTP server closed control connection",
                )));
            }
            if line_buf.len() > MAX_FTP_REPLY_LINE_BYTES {
                return Err(MhsError::Io(io::Error::new(
                    ErrorKind::InvalidData,
                    "FTP reply line exceeded 8 KiB cap",
                )));
            }
            let raw_line = String::from_utf8_lossy(&line_buf);
            let trimmed = raw_line.trim_end_matches(['\r', '\n']);
            let bytes = trimmed.as_bytes();

            if let Some(code_bytes) = expected_code {
                if !body.is_empty() {
                    body.push('\n');
                }
                if bytes.len() >= 4 && bytes[..3] == code_bytes && bytes[3] == b' ' {
                    body.push_str(trimmed[4..].trim());
                    let code_num = std::str::from_utf8(&code_bytes)
                        .ok()
                        .and_then(|s| s.parse::<u16>().ok())
                        .unwrap_or(0);
                    return Ok((code_num, body));
                }
                body.push_str(trimmed);
                continue;
            }

            if bytes.len() < 3 || !bytes[..3].iter().all(u8::is_ascii_digit) {
                return Err(MhsError::Io(io::Error::new(
                    ErrorKind::InvalidData,
                    format!("malformed FTP reply line: {trimmed:?}"),
                )));
            }
            let code_bytes = [bytes[0], bytes[1], bytes[2]];
            let code_num = std::str::from_utf8(&code_bytes)
                .ok()
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(0);

            if bytes.len() >= 4 && bytes[3] == b'-' {
                expected_code = Some(code_bytes);
                body.push_str(trimmed[4..].trim());
            } else if bytes.len() >= 4 && bytes[3] != b' ' {
                return Err(MhsError::Io(io::Error::new(
                    ErrorKind::InvalidData,
                    format!("malformed FTP reply line: {trimmed:?}"),
                )));
            } else {
                let text = if bytes.len() > 4 {
                    trimmed[4..].trim().to_string()
                } else {
                    String::new()
                };
                return Ok((code_num, text));
            }
        }
    }
}

fn is_valid_contiguous_ftp_segments(segments: &[SegmentChunk], total_bytes: u64) -> bool {
    if segments.is_empty() || total_bytes == 0 {
        return false;
    }
    let mut expected_start = 0u64;
    for seg in segments {
        let Ok(st) = u64::try_from(seg.start_byte) else {
            return false;
        };
        let Ok(en) = u64::try_from(seg.end_byte) else {
            return false;
        };
        let Ok(dl) = u64::try_from(seg.downloaded_bytes) else {
            return false;
        };
        if st != expected_start || en < st || st.saturating_add(dl) > en.saturating_add(1) {
            return false;
        }
        expected_start = en.saturating_add(1);
    }
    expected_start == total_bytes
}

async fn upgrade_to_tls(
    stream: TcpStream,
    host: &str,
    custom_ca_cert: Option<&native_tls::Certificate>,
    cancel: &CancellationToken,
) -> MhsResult<TlsStream<TcpStream>> {
    let mut builder = native_tls::TlsConnector::builder();
    if let Some(cert) = custom_ca_cert {
        builder.add_root_certificate(cert.clone());
    }
    let native = builder
        .build()
        .map_err(|e| MhsError::Internal(format!("SChannel TLS builder failed: {e}")))?;
    let connector = tokio_native_tls::TlsConnector::from(native);
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(MhsError::Cancelled),
        res = tokio::time::timeout(FTP_CONNECT_TIMEOUT, connector.connect(host, stream)) => {
            match res {
                Ok(Ok(tls)) => Ok(tls),
                Ok(Err(e)) => Err(MhsError::Io(io::Error::other(format!("FTPS TLS handshake failed: {e}")))),
                Err(_) => Err(MhsError::Io(io::Error::new(ErrorKind::TimedOut, "FTPS TLS handshake timed out"))),
            }
        }
    }
}

async fn drain_ftp_pending_write(
    pending_write: &mut Option<oneshot::Receiver<MhsResult<BytesMut>>>,
    spare_buf: &mut BytesMut,
) -> MhsResult<()> {
    if let Some(rx) = pending_write.take() {
        let returned = rx
            .await
            .map_err(|_| MhsError::Internal("disk pool worker dropped reply".into()))??;
        *spare_buf = returned;
    }
    Ok(())
}

fn resolve_ftp_credentials(
    parsed: &Url,
    effective_tls: FtpTlsMode,
    item: Option<&DownloadItem>,
    cfg: &AppConfig,
) -> MhsResult<(String, String)> {
    let mut user = item.map(|i| i.auth_user.clone()).unwrap_or_default();
    let mut pass = item
        .map(|i| i.auth_password.expose().to_string())
        .unwrap_or_default();

    if user.trim().is_empty() && !parsed.username().is_empty() {
        user = percent_decode_str(parsed.username());
        if let Some(pw) = parsed.password() {
            pass = percent_decode_str(pw);
        }
    }

    if user.trim().is_empty()
        && let Some((saved_user, saved_pass)) =
            find_site_credential_for_url(parsed, effective_tls, cfg)
    {
        user = saved_user;
        pass = saved_pass;
    }

    if user.trim().is_empty() {
        user = "anonymous".to_string();
        if pass.is_empty() {
            pass = "anonymous@example.com".to_string();
        }
    }

    validate_ftp_command_token("FTP username", &user)?;
    validate_ftp_command_token("FTP password", &pass)?;
    Ok((user, pass))
}

fn find_site_credential_for_url(
    target: &Url,
    effective_tls: FtpTlsMode,
    cfg: &AppConfig,
) -> Option<(String, String)> {
    let target_host = target.host_str()?.to_ascii_lowercase();
    let target_scheme = target.scheme().to_ascii_lowercase();
    let target_path = if target.path().is_empty() {
        "/"
    } else {
        target.path()
    }
    .to_ascii_lowercase();

    for cred in &cfg.site_logins {
        let raw_pat = cred.server_pattern.trim().to_ascii_lowercase();
        if raw_pat.is_empty() {
            continue;
        }
        let (required_scheme, pat) = match raw_pat.split_once("://") {
            Some((scheme, rest)) => (scheme, rest),
            None => ("", raw_pat.as_str()),
        };
        // Never send `https://`, `http://`, or bare-host credentials over plaintext `ftp://`
        // (or explicit-TLS `ftp://`/`ftpes://` which negotiates in cleartext prior to AUTH TLS).
        // Require an explicit matching FTP scheme prefix in `site_logins`.
        match effective_tls {
            FtpTlsMode::Plain => {
                if required_scheme != "ftp" {
                    continue;
                }
            }
            FtpTlsMode::Explicit => {
                if required_scheme != "ftp" && required_scheme != "ftpes" {
                    continue;
                }
            }
            FtpTlsMode::Implicit => {
                if !required_scheme.is_empty() && required_scheme != target_scheme {
                    continue;
                }
            }
        }
        let (mut pat_host, pat_path) = match pat.split_once('/') {
            Some((h, p)) => (h.trim_end_matches(':').to_string(), format!("/{p}")),
            None => (pat.trim_end_matches(':').to_string(), String::new()),
        };
        if let Some(colon) = pat_host.rfind(':')
            && !pat_host.contains(']')
            && let Ok(explicit_port) = pat_host[colon + 1..].parse::<u16>()
        {
            if target.port_or_known_default() != Some(explicit_port) {
                continue;
            }
            pat_host.truncate(colon);
        }
        if pat_host.is_empty() {
            continue;
        }
        let host_matches = if let Some(suffix) = pat_host.strip_prefix('*') {
            target_host.ends_with(suffix)
                || target_host == suffix.trim_start_matches('.')
                || wildcard_matches(&target_host, &pat_host)
        } else {
            target_host == pat_host
        };
        if !host_matches {
            continue;
        }
        if !pat_path.is_empty() && pat_path != "/" {
            let norm = pat_path.trim_end_matches('/');
            if target_path != norm && !target_path.starts_with(&format!("{norm}/")) {
                continue;
            }
        }
        return Some((cred.user_name.clone(), cred.password.expose().to_string()));
    }
    None
}

fn remote_ftp_path(parsed: &Url) -> MhsResult<String> {
    let decoded = percent_decode_str(parsed.path());
    validate_ftp_command_token("FTP path", &decoded)?;
    let trimmed = decoded.strip_prefix('/').unwrap_or(&decoded);
    if trimmed.is_empty() {
        return Err(MhsError::InvalidUrl(
            "FTP URL missing remote file path".into(),
        ));
    }
    Ok(trimmed.to_string())
}

fn parse_mdtm_http_date(raw: &str) -> Option<String> {
    let token = raw.split_whitespace().next()?.trim();
    let base14 = token.split('.').next()?.trim();
    if base14.len() != 14 {
        return None;
    }
    let dt = NaiveDateTime::parse_from_str(base14, "%Y%m%d%H%M%S").ok()?;
    Some(dt.and_utc().format("%a, %d %b %Y %H:%M:%S GMT").to_string())
}

fn percent_decode_str(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mhs_core::models::SiteLoginCredential;
    use mhs_core::secret::SecretString;

    fn site_cred(pattern: &str, user: &str, pass: &str) -> SiteLoginCredential {
        SiteLoginCredential {
            server_pattern: pattern.to_string(),
            user_name: user.to_string(),
            password: SecretString::new_plain(pass.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn plaintext_ftp_requires_explicit_ftp_scheme_in_site_logins() {
        let ftp_url = Url::parse("ftp://files.example.com/pub/archive.bin").unwrap();
        let ftps_url = Url::parse("ftps://files.example.com/pub/archive.bin").unwrap();

        let cfg_non_ftp = AppConfig {
            site_logins: vec![
                site_cred("https://files.example.com", "https_user", "secret1"),
                site_cred("http://files.example.com", "http_user", "secret2"),
                site_cred("ftps://files.example.com", "ftps_user", "secret3"),
                site_cred("files.example.com", "bare_user", "secret4"),
            ],
            ..Default::default()
        };

        assert_eq!(
            find_site_credential_for_url(&ftp_url, FtpTlsMode::Plain, &cfg_non_ftp),
            None,
            "plaintext ftp:// must reject https://, http://, ftps://, and bare-host site_logins"
        );
        assert_eq!(
            find_site_credential_for_url(&ftp_url, FtpTlsMode::Explicit, &cfg_non_ftp),
            None,
            "explicit FTPS must reject https:// and bare-host site_logins"
        );
        assert_eq!(
            find_site_credential_for_url(&ftps_url, FtpTlsMode::Implicit, &cfg_non_ftp),
            Some(("ftps_user".to_string(), "secret3".to_string())),
            "implicit ftps:// should match explicit ftps:// credential"
        );

        let cfg_ftp = AppConfig {
            site_logins: vec![
                site_cred("https://files.example.com", "https_user", "secret1"),
                site_cred("ftp://files.example.com", "ftp_user", "ftp_pass"),
            ],
            ..Default::default()
        };
        assert_eq!(
            find_site_credential_for_url(&ftp_url, FtpTlsMode::Plain, &cfg_ftp),
            Some(("ftp_user".to_string(), "ftp_pass".to_string())),
            "plaintext ftp:// should match explicit ftp:// credential"
        );
    }
}
