use std::collections::HashMap;
use std::io::{self, BufWriter, ErrorKind, Read, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use mhs_core::error::{MhsError, MhsResult};
use mhs_core::models::{DownloadItem, DownloadStatus};
use mhs_core::path_safety::{resolve_path_strictly_under_root, sanitize_file_name};
use mhs_core::rate_limit::GcraLimiter;
use mhs_core::ssrf::{
    is_always_blocked_ssrf_hostname, is_routable_private_lan_hostname, is_routable_private_lan_ip,
    validate_external_uri,
};
use mhs_muxer::{ContainerKind, inspect_media_file, mux_media_auto};
use mhs_net::{LoopbackPolicy, MhsHttpClient, NetworkPolicyManager, is_same_http_origin};
use mhs_win32::{check_disk_preflight, has_reparse_point_in_path, write_zone_identifier};
use sha2::{Digest, Sha256};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

use crate::http_transfer::{
    ProgressCallback, TransferProgress, apply_completed_item_fields, apply_gcra_limit,
    build_item_request_spec, finalize_move,
};
use crate::{
    ScopedTempDir, compute_file_sha256_and_len, contains_ascii_ci, ensure_safe_save_dir,
    ensure_unique_file_path, global_limiter_from_config, hex_encode_lower, item_limiter_from_item,
    map_win32, strip_prefix_ascii_ci, sync_global_limiter_from_config,
};

/// Maximum HLS playlist size accepted (`16 MiB`, matching `MaxHlsPlaylistBytes`).
pub const MAX_HLS_PLAYLIST_BYTES: usize = 16 * 1024 * 1024;
/// Maximum parallel segment worker tasks per HLS playlist (`8`).
pub const MAX_HLS_WORKERS: usize = 8;
/// Maximum download attempts per HLS media segment (`3`).
pub const HLS_SEGMENT_RETRIES: usize = 3;

const HLS_IO_BUFFER_BYTES: usize = 64 * 1024;

/// Completion metadata returned by [`HlsDownloader::download_item`].
#[derive(Debug, Clone)]
pub struct HlsTransferOutcome {
    pub target_path: PathBuf,
    pub total_bytes: u64,
    pub sha256_hex: String,
    pub segment_count: usize,
    pub is_fmp4: bool,
    pub muxed_audio: bool,
}

#[derive(Debug, Clone)]
struct HlsSegmentSpec {
    url: String,
    range_start: Option<u64>,
    range_end: Option<u64>,
}

/// Returns `true` if `manifest` contains an encrypted `#EXT-X-KEY` or `#EXT-X-SESSION-KEY`
/// tag whose `METHOD` is missing or anything other than `NONE`.
pub fn has_encrypted_hls_key_tag(manifest: &str) -> bool {
    for raw_line in manifest.lines() {
        let line = raw_line.trim();
        let attrs = if let Some(rest) = strip_prefix_ascii_ci(line, "#EXT-X-KEY:") {
            rest
        } else if let Some(rest) = strip_prefix_ascii_ci(line, "#EXT-X-SESSION-KEY:") {
            rest
        } else {
            continue;
        };

        let method = find_hls_attr(attrs, "METHOD").map(|v| v.trim().trim_matches('"').to_string());
        match method {
            Some(m) if m.eq_ignore_ascii_case("NONE") => {}
            _ => return true,
        }
    }
    false
}

/// Bounded-concurrency HLS downloader enforcing DRM rejection, SSRF subresource checks,
/// inline SHA-256 assembly, `.m3u8`/`.ts` -> `.mp4` rewrite for fMP4, and companion audio muxing.
pub struct HlsDownloader {
    policy: Arc<NetworkPolicyManager>,
    http_client: MhsHttpClient,
    global_limiter: Arc<GcraLimiter>,
}

impl HlsDownloader {
    /// Creates an [`HlsDownloader`] bound to `policy`.
    pub fn new(policy: Arc<NetworkPolicyManager>) -> Self {
        let cfg = policy.config_snapshot();
        let http_client = MhsHttpClient::new(policy.clone());
        Self {
            policy,
            http_client,
            global_limiter: global_limiter_from_config(&cfg),
        }
    }

    /// Creates an [`HlsDownloader`] sharing an existing global [`GcraLimiter`].
    pub fn with_global_limiter(
        policy: Arc<NetworkPolicyManager>,
        global_limiter: Arc<GcraLimiter>,
    ) -> Self {
        let http_client = MhsHttpClient::new(policy.clone());
        Self {
            policy,
            http_client,
            global_limiter,
        }
    }

    /// Downloads an HLS stream (`master` or `media` playlist) into `item.save_directory`,
    /// rejecting DRM-protected streams and muxing separate fMP4 audio tracks losslessly.
    pub async fn download_item(
        &self,
        item: &mut DownloadItem,
        cancel: CancellationToken,
        progress_cb: Option<ProgressCallback>,
    ) -> MhsResult<HlsTransferOutcome> {
        if cancel.is_cancelled() {
            return Err(MhsError::Cancelled);
        }

        let cfg = self.policy.config_snapshot();
        sync_global_limiter_from_config(&self.global_limiter, &cfg);

        let save_dir = ensure_safe_save_dir(&item.save_directory)?;

        let required_hint = u64::try_from(item.total_bytes).unwrap_or(0);
        check_disk_preflight(&save_dir, required_hint).map_err(map_win32)?;

        let playlist_url = item.url.trim().to_string();
        let (manifest_text, manifest_base_url, master_resolved_is_private_lan) = self
            .download_playlist_text(&playlist_url, item, &cancel)
            .await?;
        if cancel.is_cancelled() {
            return Err(MhsError::Cancelled);
        }
        if has_encrypted_hls_key_tag(&manifest_text) {
            return Err(MhsError::DrmProtected(
                "Protected/encrypted HLS stream cannot be downloaded (DRM/encryption measures are respected).".into(),
            ));
        }

        let mut active_video_playlist_url = manifest_base_url.to_string();
        let mut discovered_audio_playlist_url = item.audio_companion_url.trim().to_string();

        if contains_ascii_ci(&manifest_text, "#EXT-X-STREAM-INF") {
            let (best_variant, matched_audio) = select_highest_bandwidth_variant(
                &self.policy,
                &manifest_text,
                &manifest_base_url,
                master_resolved_is_private_lan,
            )?;
            if !best_variant.is_empty() {
                active_video_playlist_url = best_variant;
            }
            if discovered_audio_playlist_url.is_empty() && !matched_audio.is_empty() {
                discovered_audio_playlist_url = matched_audio;
            }
        }

        let master_is_public = self.policy.resolver().allows_routable_private_lan()
            && !master_resolved_is_private_lan
            && !(self.policy.resolver().loopback_policy() == LoopbackPolicy::AllowLoopbackLiteral
                && is_loopback_host(manifest_base_url.host_str().unwrap_or("")));
        if master_is_public {
            for sub_url in [&active_video_playlist_url, &discovered_audio_playlist_url] {
                if !sub_url.is_empty()
                    && let Ok(parsed_sub) = Url::parse(sub_url)
                    && !self.policy.uses_remote_dns_proxy_for_url(&parsed_sub)
                    && let Some(sub_host) = parsed_sub.host_str()
                {
                    self.policy
                        .resolver()
                        .resolve_ips_for_host_strict(sub_host)
                        .await?;
                }
            }
        }

        let has_separate_audio = !discovered_audio_playlist_url.is_empty()
            && !discovered_audio_playlist_url.eq_ignore_ascii_case(&active_video_playlist_url);

        let work_dir_name = format!(".mhs-hls-{}", &Uuid::new_v4().simple().to_string()[..8]);
        let work_dir = save_dir.join(work_dir_name);
        let work_guard = ScopedTempDir::create(work_dir)?;

        let video_part_path = work_guard.path().join("hls_video_raw.part");
        let (inline_video_sha, inline_video_bytes, video_seg_count) = self
            .download_media_playlist_to_file(
                &active_video_playlist_url,
                &video_part_path,
                "HLS",
                item,
                true,
                cancel.clone(),
                progress_cb.clone(),
            )
            .await?;
        if cancel.is_cancelled() {
            return Err(MhsError::Cancelled);
        }

        let vid_probe = inspect_media_file(&video_part_path)?;
        if vid_probe.is_encrypted_drm {
            let _ = std::fs::remove_file(&video_part_path);
            return Err(MhsError::DrmProtected(
                "Protected/encrypted HLS fMP4 stream cannot be downloaded (DRM protections are respected).".into(),
            ));
        }

        let is_fmp4 = vid_probe.container == ContainerKind::Mp4;
        let safe_name = sanitize_file_name(&item.file_name);
        let needs_ext_rewrite = ends_with_ascii_ci(&safe_name, ".m3u8")
            || (is_fmp4 && ends_with_ascii_ci(&safe_name, ".ts"));
        let target_name = if needs_ext_rewrite {
            let new_ext = if is_fmp4 { ".mp4" } else { ".ts" };
            let stem = Path::new(&safe_name)
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("hls_video");
            let desired = format!("{stem}{new_ext}");
            let unique_path = ensure_unique_file_path(&save_dir, &desired)?;
            unique_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&desired)
                .to_string()
        } else {
            safe_name
        };

        let mut target_full = resolve_path_strictly_under_root(&save_dir, &target_name)?;
        if has_reparse_point_in_path(&target_full) {
            return Err(MhsError::PathUnsafe(format!(
                "unsafe NTFS reparse point in HLS target path: {}",
                target_full.display()
            )));
        }
        item.file_name = target_name;

        let mut muxed_audio = false;
        let mut total_seg_count = video_seg_count;

        if has_separate_audio {
            let audio_part_path = work_guard.path().join("hls_audio_raw.part");
            let (_, _, audio_seg_count) = self
                .download_media_playlist_to_file(
                    &discovered_audio_playlist_url,
                    &audio_part_path,
                    "HLS Audio",
                    item,
                    false,
                    cancel.clone(),
                    progress_cb.clone(),
                )
                .await?;
            total_seg_count = total_seg_count.saturating_add(audio_seg_count);
            if cancel.is_cancelled() {
                return Err(MhsError::Cancelled);
            }

            let aud_probe = inspect_media_file(&audio_part_path)?;
            if aud_probe.is_encrypted_drm {
                let _ = std::fs::remove_file(&audio_part_path);
                return Err(MhsError::DrmProtected(
                    "Protected/encrypted HLS audio stream cannot be downloaded (DRM protections are respected).".into(),
                ));
            }

            if is_fmp4 && aud_probe.container == ContainerKind::Mp4 {
                item.set_status(DownloadStatus::Rebuilding, "Merging HLS video + audio...");
                if let Some(ref cb) = progress_cb {
                    cb(TransferProgress {
                        status: DownloadStatus::Rebuilding,
                        status_text: "Merging HLS video + audio...".to_string(),
                        resume_supported: Some(false),
                        preserve_byte_totals: true,
                        ..Default::default()
                    });
                }
                let vid_clone = video_part_path.clone();
                let aud_clone = audio_part_path.clone();
                let tgt_clone = target_full.clone();
                let mux_outcome = tokio::task::spawn_blocking(move || {
                    mux_media_auto(&vid_clone, &aud_clone, &tgt_clone)
                })
                .await
                .map_err(|e| MhsError::Internal(format!("HLS mux task panicked: {e}")))??;
                target_full = mux_outcome.output_path;
                if let Some(leaf) = target_full.file_name().and_then(|s| s.to_str()) {
                    item.file_name = leaf.to_string();
                }
                muxed_audio = true;
            } else {
                finalize_move(&video_part_path, &target_full)?;
            }
        } else {
            finalize_move(&video_part_path, &target_full)?;
        }

        let (final_sha256, final_bytes) = if !muxed_audio && !inline_video_sha.is_empty() {
            (inline_video_sha, inline_video_bytes)
        } else {
            if let Some(ref cb) = progress_cb {
                cb(TransferProgress {
                    status: DownloadStatus::Rebuilding,
                    status_text: "Finalizing...".to_string(),
                    resume_supported: Some(false),
                    preserve_byte_totals: true,
                    ..Default::default()
                });
            }
            let sha_path = target_full.clone();
            tokio::task::spawn_blocking(move || compute_file_sha256_and_len(&sha_path))
                .await
                .map_err(|e| MhsError::Internal(format!("HLS SHA-256 task panicked: {e}")))??
        };

        if cfg.write_zone_identifier {
            write_zone_identifier(&target_full, &item.url, &item.referer).map_err(map_win32)?;
        }

        drop(work_guard);
        apply_completed_item_fields(item, &final_sha256, final_bytes, Vec::new());

        Ok(HlsTransferOutcome {
            target_path: target_full,
            total_bytes: final_bytes,
            sha256_hex: final_sha256,
            segment_count: total_seg_count,
            is_fmp4,
            muxed_audio,
        })
    }

    /// Downloads a media playlist (with bounded parallel workers, 3 retries × `300*(attempt+1)` ms backoff,
    /// `#EXT-X-MAP`, `#EXT-X-BYTERANGE`, and inline SHA-256 assembly) into `output_file_path`.
    #[allow(clippy::too_many_arguments)]
    pub async fn download_media_playlist_to_file(
        &self,
        media_playlist_url: &str,
        output_file_path: &Path,
        label_prefix: &str,
        item: &mut DownloadItem,
        update_main_bytes: bool,
        cancel: CancellationToken,
        progress_cb: Option<ProgressCallback>,
    ) -> MhsResult<(String, u64, usize)> {
        if cancel.is_cancelled() {
            return Err(MhsError::Cancelled);
        }
        if has_reparse_point_in_path(output_file_path) {
            return Err(MhsError::PathUnsafe(format!(
                "unsafe NTFS reparse point in HLS output path: {}",
                output_file_path.display()
            )));
        }

        let (manifest_text, base_uri, base_resolved_is_private_lan) = self
            .download_playlist_text(media_playlist_url, item, &cancel)
            .await?;
        if cancel.is_cancelled() {
            return Err(MhsError::Cancelled);
        }
        if has_encrypted_hls_key_tag(&manifest_text) {
            return Err(MhsError::DrmProtected(
                "Protected/encrypted HLS stream cannot be downloaded (DRM/encryption measures are respected).".into(),
            ));
        }

        let segments = parse_media_playlist(
            &self.policy,
            &manifest_text,
            &base_uri,
            base_resolved_is_private_lan,
        )?;
        let enforce_strict_public_segments = self.policy.resolver().allows_routable_private_lan()
            && !base_resolved_is_private_lan
            && !(self.policy.resolver().loopback_policy() == LoopbackPolicy::AllowLoopbackLiteral
                && is_loopback_host(base_uri.host_str().unwrap_or("")));
        let seg_count = segments.len();
        let concurrency = (item.max_connections.max(1) as usize)
            .min(MAX_HLS_WORKERS)
            .min(seg_count);

        item.set_status(
            DownloadStatus::Downloading,
            &format!("{label_prefix} 0/{seg_count}"),
        );

        let out_parent = output_file_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| {
                MhsError::PathUnsafe("HLS output path missing parent directory".into())
            })?;
        std::fs::create_dir_all(out_parent)?;

        let seg_work_dir = PathBuf::from(format!(
            "{}_hlssegs_{}",
            output_file_path.display(),
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        let seg_dir_guard = ScopedTempDir::create(seg_work_dir)?;

        let item_limiter = item_limiter_from_item(item);

        let next_idx = Arc::new(AtomicUsize::new(0));
        let completed_count = Arc::new(AtomicUsize::new(0));
        let accumulated_bytes = Arc::new(AtomicU64::new(0));
        let last_progress_ms = Arc::new(AtomicU64::new(0));
        let started_at = Instant::now();
        let batch_cancel = cancel.child_token();

        let segs_arc = Arc::new(segments);
        let base_item_snapshot = item.clone();

        let mut workers: JoinSet<MhsResult<()>> = JoinSet::new();
        for _ in 0..concurrency {
            let client = self.http_client.clone();
            let segs = segs_arc.clone();
            let item_snap = base_item_snapshot.clone();
            let work_dir = seg_dir_guard.path().to_path_buf();
            let next_i = next_idx.clone();
            let done_cnt = completed_count.clone();
            let acc_bytes = accumulated_bytes.clone();
            let last_prog_ms = last_progress_ms.clone();
            let item_lim = item_limiter.clone();
            let glob_lim = self.global_limiter.clone();
            let w_cancel = batch_cancel.clone();
            let pcb = progress_cb.clone();
            let label = label_prefix.to_string();
            let upd_main = update_main_bytes;

            workers.spawn(async move {
                loop {
                    if w_cancel.is_cancelled() {
                        return Err(MhsError::Cancelled);
                    }
                    let idx = next_i.fetch_add(1, Ordering::Relaxed);
                    if idx >= segs.len() {
                        return Ok(());
                    }

                    let seg = &segs[idx];
                    let seg_path = work_dir.join(format!("seg_{idx:06}.bin"));

                    let mut last_err: Option<MhsError> = None;
                    let mut succeeded = false;

                    for attempt in 0..HLS_SEGMENT_RETRIES {
                        if w_cancel.is_cancelled() {
                            return Err(MhsError::Cancelled);
                        }
                        let attempt_res = fetch_hls_segment_to_file(
                            &client,
                            &item_snap,
                            seg,
                            &seg_path,
                            item_lim.as_deref(),
                            &glob_lim,
                            &acc_bytes,
                            enforce_strict_public_segments,
                            &w_cancel,
                        )
                        .await;

                        match attempt_res {
                            Ok(()) => {
                                succeeded = true;
                                break;
                            }
                            Err(err) => {
                                let _ = std::fs::remove_file(&seg_path);
                                let non_retryable = matches!(
                                    err,
                                    MhsError::Cancelled
                                        | MhsError::SsrfBlocked(_)
                                        | MhsError::VpnKillSwitch(_)
                                        | MhsError::InvalidUrl(_)
                                        | MhsError::DrmProtected(_)
                                        | MhsError::PathUnsafe(_)
                                ) || matches!(
                                    err,
                                    MhsError::HttpStatus {
                                        status: 401 | 403 | 404 | 410,
                                        ..
                                    }
                                );
                                if non_retryable || attempt + 1 >= HLS_SEGMENT_RETRIES {
                                    last_err = Some(err);
                                    break;
                                }
                                last_err = Some(err);
                                let backoff_ms = 300u64.saturating_mul((attempt + 1) as u64);
                                tokio::select! {
                                    biased;
                                    _ = w_cancel.cancelled() => return Err(MhsError::Cancelled),
                                    _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                                }
                            }
                        }
                    }

                    if !succeeded {
                        return Err(last_err.unwrap_or_else(|| {
                            MhsError::Internal("HLS segment download failed".into())
                        }));
                    }

                    let done_now = done_cnt.fetch_add(1, Ordering::AcqRel) + 1;
                    if let Some(ref cb) = pcb {
                        let elapsed = started_at.elapsed();
                        let elapsed_ms = (elapsed.as_millis() as u64).max(1);
                        let is_boundary = done_now == 1 || done_now == segs.len();
                        let should_emit = if is_boundary {
                            last_prog_ms.store(elapsed_ms, Ordering::Relaxed);
                            true
                        } else {
                            let prev = last_prog_ms.load(Ordering::Relaxed);
                            elapsed_ms.saturating_sub(prev) >= 200
                                && last_prog_ms
                                    .compare_exchange(
                                        prev,
                                        elapsed_ms,
                                        Ordering::AcqRel,
                                        Ordering::Relaxed,
                                    )
                                    .is_ok()
                        };
                        if should_emit {
                            let acc_now = acc_bytes.load(Ordering::Acquire);
                            let elapsed_sec = elapsed.as_secs_f64().max(0.2);
                            let est_total = ((acc_now as f64 / done_now as f64) * segs.len() as f64)
                                .round() as u64;
                            cb(TransferProgress {
                                downloaded_bytes: acc_now,
                                total_bytes: Some(est_total.max(acc_now)),
                                speed_bps: acc_now as f64 / elapsed_sec,
                                eta_seconds: None,
                                active_workers: concurrency,
                                status: if upd_main {
                                    DownloadStatus::Downloading
                                } else {
                                    DownloadStatus::Rebuilding
                                },
                                status_text: format!(
                                    "{label} {done_now}/{} ({concurrency}x)",
                                    segs.len()
                                ),
                                resume_supported: Some(false),
                                preserve_byte_totals: !upd_main,
                                ..Default::default()
                            });
                        }
                    }
                }
            });
        }

        let mut first_err: Option<MhsError> = None;
        while let Some(res) = workers.join_next().await {
            match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                        batch_cancel.cancel();
                    }
                }
                Err(join_err) => {
                    if first_err.is_none() {
                        first_err = Some(MhsError::Internal(format!(
                            "HLS worker panicked: {join_err}"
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

        let asm_status = format!("Assembling {seg_count} segments...");
        item.set_status(DownloadStatus::Rebuilding, &asm_status);
        if let Some(ref cb) = progress_cb {
            cb(TransferProgress {
                status: DownloadStatus::Rebuilding,
                status_text: asm_status,
                resume_supported: Some(false),
                preserve_byte_totals: true,
                ..Default::default()
            });
        }

        let temp_assembling = PathBuf::from(format!("{}.assembling", output_file_path.display()));
        if has_reparse_point_in_path(&temp_assembling) {
            return Err(MhsError::PathUnsafe(format!(
                "unsafe NTFS reparse point in assembling path: {}",
                temp_assembling.display()
            )));
        }

        let seg_work_dir_path = seg_dir_guard.path().to_path_buf();
        let temp_asm_clone = temp_assembling.clone();
        let cancel_clone = cancel.clone();
        let asm_res = tokio::task::spawn_blocking(move || {
            assemble_segments_with_sha256(
                &seg_work_dir_path,
                seg_count,
                &temp_asm_clone,
                &cancel_clone,
            )
        })
        .await
        .map_err(|e| MhsError::Internal(format!("HLS assembly task panicked: {e}")))?;

        let (sha256_hex, assembled_bytes) = match asm_res {
            Ok(v) => v,
            Err(e) => {
                let _ = std::fs::remove_file(&temp_assembling);
                return Err(e);
            }
        };

        if let Err(e) = finalize_move(&temp_assembling, output_file_path) {
            let _ = std::fs::remove_file(&temp_assembling);
            return Err(e);
        }

        if update_main_bytes {
            let bytes_i64 = i64::try_from(assembled_bytes).unwrap_or(i64::MAX);
            item.downloaded_bytes = bytes_i64;
            item.total_bytes = bytes_i64;
        }
        let done_status = if update_main_bytes {
            DownloadStatus::Downloading
        } else {
            DownloadStatus::Rebuilding
        };
        item.set_status(
            done_status,
            &format!("{label_prefix} {seg_count}/{seg_count}"),
        );

        drop(seg_dir_guard);
        Ok((sha256_hex, assembled_bytes, seg_count))
    }

    async fn is_url_private_lan(&self, url: &Url) -> bool {
        if !self.policy.resolver().allows_routable_private_lan() {
            return false;
        }
        let host = url.host_str().unwrap_or("");
        if is_routable_private_lan_hostname(host) {
            return true;
        }
        if self.policy.uses_remote_dns_proxy_for_url(url) {
            return false;
        }
        match self.policy.resolver().resolve_ips_for_host(host).await {
            Ok(ips) => !ips.is_empty() && ips.iter().all(|ip| is_routable_private_lan_ip(*ip)),
            Err(_) => false,
        }
    }

    async fn download_playlist_text(
        &self,
        raw_url: &str,
        item: &DownloadItem,
        cancel: &CancellationToken,
    ) -> MhsResult<(String, Url, bool)> {
        let parsed = validate_external_uri(raw_url, false)?;
        if !parsed.scheme().eq_ignore_ascii_case("http")
            && !parsed.scheme().eq_ignore_ascii_case("https")
        {
            return Err(MhsError::InvalidUrl(format!(
                "unsupported HLS scheme: {}",
                parsed.scheme()
            )));
        }
        let host = parsed.host_str().unwrap_or("");
        self.policy.resolver().validate_target_host(host)?;

        let mut spec = build_item_request_spec(item, parsed.as_str());
        spec.retry_own_ua_on_403_412 = true;

        let mut resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(MhsError::Cancelled),
            res = self.http_client.send(spec) => res?,
        };

        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            return Err(MhsError::HttpStatus {
                status,
                message: format!("HTTP {status} fetching HLS playlist"),
            });
        }

        if let Some(cl) = resp.content_length()
            && cl > MAX_HLS_PLAYLIST_BYTES as u64
        {
            return Err(MhsError::Io(io::Error::new(
                ErrorKind::InvalidData,
                format!("HLS playlist exceeds 16 MiB cap ({cl} bytes)"),
            )));
        }

        let final_url = resp.url().clone();
        let resolved_is_private_lan = self.is_url_private_lan(&final_url).await;
        let mut buf = Vec::new();
        loop {
            let next_chunk = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(MhsError::Cancelled),
                c = resp.chunk() => c,
            };
            match next_chunk {
                Ok(Some(chunk)) => {
                    if buf.len().saturating_add(chunk.len()) > MAX_HLS_PLAYLIST_BYTES {
                        return Err(MhsError::Io(io::Error::new(
                            ErrorKind::InvalidData,
                            "HLS playlist exceeds 16 MiB cap",
                        )));
                    }
                    buf.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(e) => return Err(MhsError::Io(io::Error::other(e.to_string()))),
            }
        }

        Ok((
            String::from_utf8_lossy(&buf).into_owned(),
            final_url,
            resolved_is_private_lan,
        ))
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_hls_segment_to_file(
    client: &MhsHttpClient,
    item: &DownloadItem,
    seg: &HlsSegmentSpec,
    seg_path: &Path,
    item_limiter: Option<&GcraLimiter>,
    global_limiter: &GcraLimiter,
    accumulated_bytes: &AtomicU64,
    enforce_strict_public_segments: bool,
    cancel: &CancellationToken,
) -> MhsResult<()> {
    if enforce_strict_public_segments
        && let Ok(parsed_seg) = Url::parse(&seg.url)
        && !client.policy().uses_remote_dns_proxy_for_url(&parsed_seg)
        && let Some(seg_host) = parsed_seg.host_str()
    {
        client
            .policy()
            .resolver()
            .resolve_ips_for_host_strict(seg_host)
            .await?;
    }

    let mut spec = build_item_request_spec(item, &seg.url);
    if let Some(start) = seg.range_start {
        spec.range = Some((start as i64, seg.range_end.map(|e| e as i64)));
    }
    spec.retry_own_ua_on_403_412 = true;

    let mut resp = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(MhsError::Cancelled),
        res = client.send(spec) => res?,
    };

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        return Err(MhsError::HttpStatus {
            status,
            message: format!("HTTP {status} fetching HLS segment"),
        });
    }

    let file = tokio::fs::File::create(seg_path).await?;
    let mut writer = tokio::io::BufWriter::with_capacity(HLS_IO_BUFFER_BYTES, file);
    loop {
        let chunk_opt = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(MhsError::Cancelled),
            c = resp.chunk() => c.map_err(|e| MhsError::Io(io::Error::other(e.to_string())))?,
        };
        let Some(chunk) = chunk_opt else {
            break;
        };
        if chunk.is_empty() {
            continue;
        }
        apply_gcra_limit(item_limiter, chunk.len(), cancel).await?;
        apply_gcra_limit(Some(global_limiter), chunk.len(), cancel).await?;

        use tokio::io::AsyncWriteExt as _;
        writer.write_all(&chunk).await?;
        accumulated_bytes.fetch_add(chunk.len() as u64, Ordering::Relaxed);
    }

    use tokio::io::AsyncWriteExt as _;
    writer.flush().await?;
    Ok(())
}

fn assemble_segments_with_sha256(
    seg_work_dir: &Path,
    seg_count: usize,
    temp_assembling: &Path,
    cancel: &CancellationToken,
) -> MhsResult<(String, u64)> {
    let out_file = std::fs::File::create(temp_assembling)?;
    let mut writer = BufWriter::with_capacity(HLS_IO_BUFFER_BYTES, out_file);
    let mut hasher = Sha256::new();
    let mut copy_buf = vec![0u8; HLS_IO_BUFFER_BYTES];
    let mut total_bytes = 0u64;

    for idx in 0..seg_count {
        if cancel.is_cancelled() {
            return Err(MhsError::Cancelled);
        }
        let seg_path = seg_work_dir.join(format!("seg_{idx:06}.bin"));
        if has_reparse_point_in_path(&seg_path) {
            return Err(MhsError::PathUnsafe(format!(
                "unsafe NTFS reparse point in segment file: {}",
                seg_path.display()
            )));
        }
        let mut in_file = std::fs::File::open(&seg_path).map_err(|e| {
            MhsError::Io(io::Error::new(
                e.kind(),
                format!("missing or unreadable HLS segment #{idx}: {e}"),
            ))
        })?;

        loop {
            let n = in_file.read(&mut copy_buf)?;
            if n == 0 {
                break;
            }
            writer.write_all(&copy_buf[..n])?;
            hasher.update(&copy_buf[..n]);
            total_bytes = total_bytes.saturating_add(n as u64);
        }
        drop(in_file);
        let _ = std::fs::remove_file(&seg_path);
    }

    writer.flush()?;
    let inner = writer
        .into_inner()
        .map_err(|e| MhsError::Io(e.into_error()))?;
    inner.sync_all()?;

    let sha256_hex = hex_encode_lower(&hasher.finalize());
    Ok((sha256_hex, total_bytes))
}

/// Validates an HLS variant, audio, map, or media segment subresource URI against SSRF rules.
pub fn is_safe_hls_subresource_uri(
    policy: &NetworkPolicyManager,
    base_uri: &Url,
    candidate_uri: &Url,
    base_resolved_is_private_lan: bool,
) -> MhsResult<()> {
    let validated = validate_external_uri(candidate_uri.as_str(), false)?;
    if !validated.scheme().eq_ignore_ascii_case("http")
        && !validated.scheme().eq_ignore_ascii_case("https")
    {
        return Err(MhsError::SsrfBlocked(format!(
            "blocked non-HTTP(S) HLS subresource scheme: {}",
            validated.scheme()
        )));
    }
    let host = validated.host_str().unwrap_or("");
    let clean_host = host.trim().trim_matches(['[', ']']).trim_end_matches('.');
    if clean_host.is_empty() {
        return Err(MhsError::SsrfBlocked(
            "blocked empty HLS subresource host".into(),
        ));
    }

    let base_host = base_uri.host_str().unwrap_or("");
    let allow_loopback_literal =
        policy.resolver().loopback_policy() == LoopbackPolicy::AllowLoopbackLiteral;
    let base_is_loopback = is_loopback_host(base_host);
    let target_is_loopback = is_loopback_host(clean_host);

    if is_always_blocked_ssrf_hostname(clean_host)
        && !(allow_loopback_literal && base_is_loopback && target_is_loopback)
    {
        return Err(MhsError::SsrfBlocked(format!(
            "blocked internal/loopback/metadata HLS subresource host: {clean_host}"
        )));
    }

    policy.resolver().validate_target_host(host)?;

    if is_routable_private_lan_hostname(clean_host) {
        let base_is_private_lan =
            base_resolved_is_private_lan || is_routable_private_lan_hostname(base_host);
        if !policy.resolver().allows_routable_private_lan()
            || (!base_is_private_lan && !(allow_loopback_literal && base_is_loopback))
        {
            return Err(MhsError::SsrfBlocked(format!(
                "blocked cross-boundary HLS subresource pivot to private LAN host: {clean_host}"
            )));
        }
    }

    if !is_same_http_origin(base_uri, &validated) && !base_is_loopback && target_is_loopback {
        return Err(MhsError::SsrfBlocked(format!(
            "blocked cross-origin HLS subresource pivot to loopback host: {clean_host}"
        )));
    }
    Ok(())
}

fn is_loopback_host(host: &str) -> bool {
    let clean = host.trim().trim_matches(['[', ']']).trim_end_matches('.');
    let lower = clean.to_ascii_lowercase();
    lower == "localhost"
        || lower.ends_with(".localhost")
        || clean.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn select_highest_bandwidth_variant(
    policy: &NetworkPolicyManager,
    master_text: &str,
    master_base_uri: &Url,
    base_resolved_is_private_lan: bool,
) -> MhsResult<(String, String)> {
    let lines: Vec<&str> = master_text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();

    let mut audio_group_uris: HashMap<String, String> = HashMap::new();
    for &line in &lines {
        if let Some(attrs) = strip_prefix_ascii_ci(line, "#EXT-X-MEDIA:")
            && contains_ascii_ci(attrs, "TYPE=AUDIO")
            && let (Some(group_id), Some(uri_raw)) = (
                find_hls_attr(attrs, "GROUP-ID").map(|v| v.trim_matches('"')),
                find_hls_attr(attrs, "URI").map(|v| v.trim_matches('"')),
            )
            && !group_id.is_empty()
            && !uri_raw.is_empty()
        {
            let resolved = master_base_uri.join(uri_raw)?;
            is_safe_hls_subresource_uri(
                policy,
                master_base_uri,
                &resolved,
                base_resolved_is_private_lan,
            )?;
            let is_default = find_hls_attr(attrs, "DEFAULT")
                .is_some_and(|v| v.trim().trim_matches('"').eq_ignore_ascii_case("YES"));
            let key = group_id.to_ascii_lowercase();
            if !audio_group_uris.contains_key(&key) || is_default {
                audio_group_uris.insert(key, resolved.to_string());
            }
        }
    }

    let mut best_bw: Option<u64> = None;
    let mut best_uri = String::new();
    let mut best_audio_group = String::new();

    let mut idx = 0usize;
    while idx + 1 < lines.len() {
        let line = lines[idx];
        if let Some(attrs) = strip_prefix_ascii_ci(line, "#EXT-X-STREAM-INF:")
            .or_else(|| strip_prefix_ascii_ci(line, "#EXT-X-STREAM-INF"))
        {
            let bw = find_hls_attr(attrs, "BANDWIDTH")
                .and_then(|v| v.trim().trim_matches('"').parse::<u64>().ok())
                .unwrap_or(0);
            let audio_grp = find_hls_attr(attrs, "AUDIO")
                .map(|v| v.trim().trim_matches('"').to_string())
                .unwrap_or_default();

            let mut next_idx = idx + 1;
            let mut hit_next_stream_inf = false;
            while next_idx < lines.len() {
                let peek = lines[next_idx];
                if strip_prefix_ascii_ci(peek, "#EXT-X-STREAM-INF").is_some() {
                    hit_next_stream_inf = true;
                    break;
                }
                if peek.starts_with('#') {
                    next_idx += 1;
                    continue;
                }
                break;
            }
            if hit_next_stream_inf {
                idx = next_idx;
                continue;
            }
            if next_idx >= lines.len() {
                break;
            }
            let uri_line = lines[next_idx];
            idx = next_idx + 1;
            if !uri_line.starts_with('#') {
                let resolved = master_base_uri.join(uri_line)?;
                is_safe_hls_subresource_uri(
                    policy,
                    master_base_uri,
                    &resolved,
                    base_resolved_is_private_lan,
                )?;
                if best_bw.is_none_or(|cur| bw >= cur) {
                    best_bw = Some(bw);
                    best_uri = resolved.to_string();
                    best_audio_group = audio_grp;
                }
            }
            continue;
        }
        idx += 1;
    }

    let matched_audio = if !best_audio_group.is_empty() {
        audio_group_uris
            .get(&best_audio_group.to_ascii_lowercase())
            .cloned()
            .unwrap_or_default()
    } else {
        String::new()
    };

    Ok((best_uri, matched_audio))
}

fn parse_media_playlist(
    policy: &NetworkPolicyManager,
    manifest_text: &str,
    base_uri: &Url,
    base_resolved_is_private_lan: bool,
) -> MhsResult<Vec<HlsSegmentSpec>> {
    let mut segments = Vec::new();
    let mut next_range_start: Option<u64> = None;
    let mut next_range_end: Option<u64> = None;
    let mut prev_byte_range_end: u64 = 0;

    for raw_line in manifest_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        if let Some(attrs) = strip_prefix_ascii_ci(line, "#EXT-X-MAP:") {
            if let Some(uri_raw) = find_hls_attr(attrs, "URI").map(|v| v.trim_matches('"'))
                && !uri_raw.is_empty()
            {
                let resolved = base_uri.join(uri_raw)?;
                is_safe_hls_subresource_uri(
                    policy,
                    base_uri,
                    &resolved,
                    base_resolved_is_private_lan,
                )?;
                let (map_start, map_end) = if let Some(br_raw) =
                    find_hls_attr(attrs, "BYTERANGE").map(|v| v.trim_matches('"'))
                {
                    if let Some((s, e)) = parse_hls_byterange(br_raw, 0) {
                        (Some(s), Some(e))
                    } else {
                        (None, None)
                    }
                } else {
                    (None, None)
                };
                segments.push(HlsSegmentSpec {
                    url: resolved.to_string(),
                    range_start: map_start,
                    range_end: map_end,
                });
            }
            continue;
        }

        if let Some(br_raw) = strip_prefix_ascii_ci(line, "#EXT-X-BYTERANGE:") {
            if let Some((s, e)) = parse_hls_byterange(br_raw.trim(), prev_byte_range_end) {
                next_range_start = Some(s);
                next_range_end = Some(e);
                prev_byte_range_end = e.saturating_add(1);
            }
            continue;
        }

        if line.starts_with('#') {
            continue;
        }

        let resolved = base_uri.join(line)?;
        is_safe_hls_subresource_uri(policy, base_uri, &resolved, base_resolved_is_private_lan)?;
        segments.push(HlsSegmentSpec {
            url: resolved.to_string(),
            range_start: next_range_start.take(),
            range_end: next_range_end.take(),
        });
    }

    if segments.is_empty() {
        return Err(MhsError::Io(io::Error::new(
            ErrorKind::InvalidData,
            "No media segments found in M3U8 playlist.",
        )));
    }
    Ok(segments)
}

fn parse_hls_byterange(raw: &str, default_offset: u64) -> Option<(u64, u64)> {
    let trimmed = raw.trim();
    let (len_str, off_opt) = match trimmed.split_once('@') {
        Some((l, o)) => (l.trim(), Some(o.trim())),
        None => (trimmed, None),
    };
    let len: u64 = len_str.parse().ok()?;
    if len == 0 {
        return None;
    }
    let off = match off_opt {
        Some(o) => o.parse::<u64>().ok()?,
        None => default_offset,
    };
    let end = off.checked_add(len - 1)?;
    Some((off, end))
}

fn find_hls_attr<'a>(attrs: &'a str, target_key: &str) -> Option<&'a str> {
    let bytes = attrs.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() {
        while pos < bytes.len() && (bytes[pos] == b',' || bytes[pos].is_ascii_whitespace()) {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        let key_start = pos;
        while pos < bytes.len() && bytes[pos] != b'=' && bytes[pos] != b',' {
            pos += 1;
        }
        let key = attrs[key_start..pos].trim();
        if pos >= bytes.len() || bytes[pos] != b'=' {
            continue;
        }
        pos += 1; // skip '='
        let val_start = pos;
        let val_end = if pos < bytes.len() && bytes[pos] == b'"' {
            pos += 1;
            while pos < bytes.len() && bytes[pos] != b'"' {
                pos += 1;
            }
            if pos < bytes.len() {
                pos += 1;
            }
            pos
        } else {
            while pos < bytes.len() && bytes[pos] != b',' {
                pos += 1;
            }
            pos
        };
        if key.eq_ignore_ascii_case(target_key) {
            return Some(attrs[val_start..val_end].trim());
        }
    }
    None
}

fn ends_with_ascii_ci(haystack: &str, suffix: &str) -> bool {
    haystack.len() >= suffix.len()
        && haystack
            .get(haystack.len() - suffix.len()..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix))
}
