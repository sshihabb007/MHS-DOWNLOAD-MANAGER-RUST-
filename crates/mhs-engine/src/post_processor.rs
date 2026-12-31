use std::fs::{File, FileTimes, OpenOptions};
use std::io;
use std::os::windows::fs::FileTimesExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use bytes::BytesMut;
use chrono::{DateTime, NaiveDateTime, Utc};
use mhs_core::checksum::{
    ChecksumAlgo, compute_reader_checksum, parse_expected_checksum, verify_hex_constant_time,
};
use mhs_core::error::{MhsError, MhsResult};
use mhs_core::models::{AppConfig, DownloadItem, DownloadStatus};
use mhs_core::path_safety::{
    is_unc_or_device_path, resolve_path_strictly_under_root, sanitize_file_name,
};
use mhs_core::rate_limit::GcraLimiter;
use mhs_core::secret::SecretString;
use mhs_muxer::{
    ExtractRequest, ExtractResult, MuxOutcome, SafeArchiveExtractor, SubfolderMode,
    inspect_media_file, is_incomplete_split_volume, mux_media_auto,
};
use mhs_net::{
    HttpRequestSpec, MhsHttpClient, NetworkPolicyManager, is_any_adapter_spec,
    is_direct_mobile_googlevideo_url, is_real_googlevideo_domain, sanitize_media_cdn_url,
};
use mhs_storage::{SecretsVault, StateStore};
use mhs_win32::{
    ScopedJobObject, SparsePartFile, check_disk_preflight, get_long_path_no_verbatim,
    has_reparse_point_in_path, write_zone_identifier,
};
use tokio::io::AsyncWriteExt as _;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::disk_pool::{DISK_WRITE_CHUNK_BYTES, OverlappedDiskPool};
use crate::hls::HlsDownloader;
use crate::http_transfer::{
    ProgressCallback, TransferProgress, apply_gcra_limit, build_item_request_spec, finalize_move,
    googlevideo_burst_slice_bytes, is_googlevideo_url, sanitize_googlevideo_url,
};
use crate::relay_hub::{BrowserRelayHub, RelayJobRequest, RelayProgressCallback};
use crate::{
    ScopedTempDir, compute_file_sha256_and_len, ensure_safe_save_dir, ensure_unique_file_path,
    global_limiter_from_config, item_limiter_from_item, map_win32, sync_global_limiter_from_config,
};

const MAX_SAVED_ARCHIVE_PASSWORDS: usize = 25;
const AV_SCAN_TIMEOUT_MS: u32 = 60_000;
const COMPANION_AUDIO_MAX_WORKERS: usize = 4;
const COMPANION_AUDIO_PARALLEL_MIN_BYTES: u64 = 65_536;
const COMPANION_AUDIO_RETRIES: usize = 3;

/// Summary returned by [`DownloadPostProcessor::process`].
#[derive(Debug, Clone)]
pub struct PostProcessOutcome {
    pub final_path: PathBuf,
    pub total_bytes: u64,
    pub sha256_hex: String,
    pub mux_outcome: Option<MuxOutcome>,
    pub extract_result: Option<ExtractResult>,
    pub deferred_split_archive: bool,
    pub virus_scan_ran: bool,
    pub virus_scan_exit_code: Option<u32>,
    pub saved_archive_passwords_changed: bool,
}

/// Complete 9-stage post-download pipeline matching `MehediDownloadPostProcessor.cs`:
/// 1. Disk preflight (`128 MiB` safety margin + FAT32 `4 GiB` guard)
/// 2. DRM inspection (`inspect_media_file` -> deletes file & returns `MhsError::DrmProtected`)
/// 3. Deferred rename (`ShihabDeferredRenameTarget`, root-contained + reparse check)
/// 4. Companion audio download + lossless `mux_media_auto`
/// 5. Atomic move + SHA-256 + `ShihabExpectedChecksum` verification
/// 6. NTFS `:Zone.Identifier` Mark-of-the-Web
/// 7. Server `Last-Modified` / creation timestamp application
/// 8. Optional antivirus CLI scan (`ScopedJobObject`, strictly rooted non-UNC `.exe`, reparse check, bounded pipe drain)
/// 9. Safe archive auto-extract (split-volume deferral + MRU saved passwords)
pub struct DownloadPostProcessor {
    policy: Arc<NetworkPolicyManager>,
    hls_downloader: HlsDownloader,
    http_client: MhsHttpClient,
    global_limiter: Arc<GcraLimiter>,
    disk_pool: Option<Arc<OverlappedDiskPool>>,
    relay_hub: Option<Arc<BrowserRelayHub>>,
    vault: Option<SecretsVault>,
}

impl DownloadPostProcessor {
    /// Creates a [`DownloadPostProcessor`] bound to `policy`.
    pub fn new(policy: Arc<NetworkPolicyManager>) -> Self {
        let cfg = policy.config_snapshot();
        let global_limiter = global_limiter_from_config(&cfg);
        Self::with_global_limiter(policy, global_limiter)
    }

    pub fn with_global_limiter(
        policy: Arc<NetworkPolicyManager>,
        global_limiter: Arc<GcraLimiter>,
    ) -> Self {
        let hls_downloader =
            HlsDownloader::with_global_limiter(policy.clone(), global_limiter.clone());
        let http_client = MhsHttpClient::new(policy.clone());
        Self {
            policy,
            hls_downloader,
            http_client,
            global_limiter,
            disk_pool: None,
            relay_hub: None,
            vault: None,
        }
    }

    /// Attaches a shared [`OverlappedDiskPool`] for non-blocking parallel companion audio writes.
    pub fn with_disk_pool(mut self, disk_pool: Arc<OverlappedDiskPool>) -> Self {
        self.disk_pool = Some(disk_pool);
        self
    }

    /// Attaches a shared [`BrowserRelayHub`] for `401`/`403` companion audio browser-relay fallback.
    pub fn with_relay_hub(mut self, relay_hub: Arc<BrowserRelayHub>) -> Self {
        self.relay_hub = Some(relay_hub);
        self
    }

    /// Attaches a [`SecretsVault`] for unsealing/sealing saved archive passwords.
    pub fn with_vault(mut self, vault: SecretsVault) -> Self {
        self.vault = Some(vault);
        self
    }

    /// Attaches the [`SecretsVault`] from a [`StateStore`] for unsealing saved archive passwords.
    ///
    /// Promoted MRU passwords are reported via [`PostProcessOutcome::saved_archive_passwords_changed`]
    /// so the caller persists config updates through its synchronized config mutation path rather
    /// than overwriting `config.json` directly here.
    pub fn with_store(mut self, store: Arc<StateStore>) -> Self {
        if self.vault.is_none() {
            self.vault = Some(store.vault().clone());
        }
        self
    }

    /// Executes all 9 post-processing stages on `primary_assembled_path` and updates `item`/`cfg`.
    /// Sets `DownloadStatus::Completed` ONLY after all enabled stages succeed, and marks `DownloadStatus::Error`
    /// (or `Paused` on cancellation) if any stage fails.
    pub async fn process(
        &self,
        item: &mut DownloadItem,
        cfg: &mut AppConfig,
        primary_assembled_path: &Path,
        active_download_paths: &[PathBuf],
        cancel: CancellationToken,
        progress_cb: Option<ProgressCallback>,
    ) -> MhsResult<PostProcessOutcome> {
        match self
            .process_inner(
                item,
                cfg,
                primary_assembled_path,
                active_download_paths,
                cancel,
                progress_cb,
            )
            .await
        {
            Ok(outcome) => {
                item.set_status(DownloadStatus::Completed, "Complete");
                Ok(outcome)
            }
            Err(err) => {
                if matches!(err, MhsError::Cancelled) {
                    item.set_status(DownloadStatus::Paused, "Cancelled");
                } else {
                    item.set_status(DownloadStatus::Error, &err.to_string());
                }
                Err(err)
            }
        }
    }

    async fn process_inner(
        &self,
        item: &mut DownloadItem,
        cfg: &mut AppConfig,
        primary_assembled_path: &Path,
        active_download_paths: &[PathBuf],
        cancel: CancellationToken,
        progress_cb: Option<ProgressCallback>,
    ) -> MhsResult<PostProcessOutcome> {
        if cancel.is_cancelled() {
            return Err(MhsError::Cancelled);
        }

        sync_global_limiter_from_config(&self.global_limiter, cfg);

        // Stage 1: Disk preflight + path reparse safety
        let save_dir = ensure_safe_save_dir(&item.save_directory)?;
        if has_reparse_point_in_path(primary_assembled_path) {
            return Err(MhsError::PathUnsafe(format!(
                "unsafe NTFS reparse point in assembled source file: {}",
                primary_assembled_path.display()
            )));
        }
        let primary_len = std::fs::metadata(primary_assembled_path)?.len();
        let required_preflight = u64::try_from(item.total_bytes)
            .unwrap_or(0)
            .max(primary_len);
        check_disk_preflight(&save_dir, required_preflight).map_err(map_win32)?;

        // Stage 2: DRM inspection -> delete file safely & return Err(MhsError::DrmProtected)
        let primary_media = inspect_media_file(primary_assembled_path)?;
        if primary_media.is_encrypted_drm {
            if !has_reparse_point_in_path(primary_assembled_path) {
                let _ = std::fs::remove_file(primary_assembled_path);
            }
            return Err(MhsError::DrmProtected(
                "Protected/encrypted DRM stream cannot be downloaded (DRM protections are respected)."
                    .into(),
            ));
        }

        // Stage 3: Deferred rename (`ShihabDeferredRenameTarget`) strictly under save_dir
        let safe_name = sanitize_file_name(&item.file_name);
        let mut final_target_path = resolve_path_strictly_under_root(&save_dir, &safe_name)?;
        if has_reparse_point_in_path(&final_target_path) {
            return Err(MhsError::PathUnsafe(format!(
                "unsafe NTFS reparse point in target path: {}",
                final_target_path.display()
            )));
        }

        if !item.deferred_rename_target.trim().is_empty() {
            let raw_deferred = item.deferred_rename_target.trim();
            let validated = resolve_path_strictly_under_root(&save_dir, raw_deferred)?;
            if has_reparse_point_in_path(&validated) {
                return Err(MhsError::PathUnsafe(format!(
                    "unsafe NTFS reparse point in deferred rename target: {}",
                    validated.display()
                )));
            }
            let renamed_path =
                if validated.exists() && !same_windows_path(primary_assembled_path, &validated) {
                    let parent = validated.parent().unwrap_or(&save_dir);
                    let leaf = validated
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("renamed.bin");
                    ensure_unique_file_path(parent, leaf)?
                } else {
                    validated
                };
            if let Some(parent) = renamed_path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
                if has_reparse_point_in_path(&renamed_path) {
                    return Err(MhsError::PathUnsafe(format!(
                        "unsafe NTFS reparse point after creating deferred rename directory: {}",
                        renamed_path.display()
                    )));
                }
            }
            final_target_path = renamed_path;
            if let Some(leaf) = final_target_path.file_name().and_then(|s| s.to_str()) {
                item.file_name = leaf.to_string();
            }
            item.deferred_rename_target.clear();
        }

        // Stage 4: Optional companion audio download + lossless `mux_media_auto`
        let needs_audio_mux = !item.audio_companion_url.trim().is_empty()
            && !(primary_media.has_video && primary_media.has_audio);

        let mut mux_outcome: Option<MuxOutcome> = None;
        if needs_audio_mux {
            let mux_root = crate::resolve_staging_dir(cfg, &save_dir);
            let work_dir = mux_root.join(format!(
                ".mhs-mux-{}",
                &Uuid::new_v4().simple().to_string()[..8]
            ));
            let work_guard = ScopedTempDir::create(work_dir)?;
            let audio_temp_path = work_guard.path().join("companion_audio_raw.part");

            self.download_companion_audio(item, &audio_temp_path, &cancel, progress_cb.clone())
                .await?;
            if cancel.is_cancelled() {
                return Err(MhsError::Cancelled);
            }

            let audio_media = inspect_media_file(&audio_temp_path)?;
            if audio_media.is_encrypted_drm {
                let _ = std::fs::remove_file(&audio_temp_path);
                return Err(MhsError::DrmProtected(
                    "Protected/encrypted companion audio stream cannot be muxed (DRM protections are respected).".into(),
                ));
            }

            let audio_len = std::fs::metadata(&audio_temp_path)?.len();
            check_disk_preflight(&save_dir, primary_len.saturating_add(audio_len))
                .map_err(map_win32)?;

            emit_rebuild_stage_progress(item, progress_cb.as_ref(), "Merging video + audio...");
            let primary_p = primary_assembled_path.to_path_buf();
            let audio_p = audio_temp_path.clone();
            let target_p = final_target_path.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                mux_media_auto(&primary_p, &audio_p, &target_p)
            })
            .await
            .map_err(|e| MhsError::Internal(format!("mux task panicked: {e}")))??;

            final_target_path = outcome.output_path.clone();
            if let Some(leaf) = final_target_path.file_name().and_then(|s| s.to_str()) {
                item.file_name = leaf.to_string();
            }
            mux_outcome = Some(outcome);
            drop(work_guard);
            if !same_windows_path(primary_assembled_path, &final_target_path)
                && !has_reparse_point_in_path(primary_assembled_path)
            {
                let _ = std::fs::remove_file(primary_assembled_path);
            }
        } else if !same_windows_path(primary_assembled_path, &final_target_path) {
            // Stage 5a: Atomic move
            finalize_move(primary_assembled_path, &final_target_path)?;
        }

        // Stage 5b: SHA-256 + `ShihabExpectedChecksum` verification (do NOT mark Completed yet)
        emit_rebuild_stage_progress(item, progress_cb.as_ref(), "Verifying checksum...");
        let precomputed_valid = !needs_audio_mux
            && item.sha256_hex.len() == 64
            && item.sha256_hex.bytes().all(|b| b.is_ascii_hexdigit())
            && item.total_bytes >= 0;
        let (sha256_hex, final_bytes) = if precomputed_valid
            && let Ok(meta) = std::fs::metadata(&final_target_path)
            && meta.len() == item.total_bytes as u64
        {
            (item.sha256_hex.clone(), meta.len())
        } else {
            let hash_path = final_target_path.clone();
            tokio::task::spawn_blocking(move || compute_file_sha256_and_len(&hash_path))
                .await
                .map_err(|e| MhsError::Internal(format!("checksum task panicked: {e}")))??
        };
        let len_i64 = i64::try_from(final_bytes).unwrap_or(i64::MAX);
        item.total_bytes = len_i64;
        item.downloaded_bytes = len_i64;
        item.sha256_hex = sha256_hex.clone();
        item.part_file_path.clear();

        if !item.expected_checksum.trim().is_empty() {
            let spec = parse_expected_checksum(&item.expected_checksum)?;
            let actual_hex = if spec.algo == ChecksumAlgo::Sha256 {
                sha256_hex.clone()
            } else {
                let verify_path = final_target_path.clone();
                let algo = spec.algo;
                tokio::task::spawn_blocking(move || -> MhsResult<String> {
                    let mut f = File::open(&verify_path)?;
                    compute_reader_checksum(&mut f, algo)
                })
                .await
                .map_err(|e| MhsError::Internal(format!("checksum verify panicked: {e}")))??
            };
            item.computed_checksum = format!("{}:{}", spec.algo.prefix_name(), actual_hex);
            if !verify_hex_constant_time(&spec.hex, &actual_hex) {
                item.checksum_status = format!(
                    "Checksum mismatch ({}): expected {}, got {}",
                    spec.algo.display_name(),
                    spec.hex,
                    actual_hex
                );
                item.set_status(
                    DownloadStatus::Error,
                    &format!("Checksum mismatch ({})", spec.algo.display_name()),
                );
                return Err(MhsError::ChecksumMismatch {
                    algo: spec.algo.display_name().to_string(),
                    expected: spec.hex,
                    actual: actual_hex,
                });
            }
            item.checksum_status = format!("Verified ({})", spec.algo.display_name());
        } else {
            item.computed_checksum = format!("sha256:{sha256_hex}");
            item.checksum_status = "SHA-256 Computed".to_string();
        }

        // Stage 6: NTFS Mark-of-the-Web (`:Zone.Identifier`)
        if cfg.write_zone_identifier {
            write_zone_identifier(&final_target_path, &item.url, &item.referer)
                .map_err(map_win32)?;
        }

        // Stage 7: Server `Last-Modified` / creation timestamp application
        if (cfg.set_server_file_timestamp || cfg.set_server_creation_date)
            && !item.server_last_modified.trim().is_empty()
            && let Some(server_dt) = parse_server_timestamp(&item.server_last_modified)
        {
            let sys_time: SystemTime = server_dt.into();
            if let Ok(f) = OpenOptions::new().write(true).open(&final_target_path) {
                let mut times = FileTimes::new();
                if cfg.set_server_file_timestamp {
                    times = times.set_modified(sys_time);
                }
                if cfg.set_server_creation_date {
                    times = times.set_created(sys_time);
                }
                let _ = f.set_times(times);
            }
        }

        // Stage 8: Optional antivirus CLI scan inside `ScopedJobObject` (strictly BEFORE archive extraction)
        let mut virus_scan_ran = false;
        let mut virus_scan_exit_code: Option<u32> = None;
        if cfg.enable_virus_check && !cfg.virus_scanner_exe.trim().is_empty() {
            emit_rebuild_stage_progress(item, progress_cb.as_ref(), "Scanning with antivirus...");
            let code = self.run_antivirus_scan(cfg, &final_target_path).await?;
            virus_scan_ran = true;
            virus_scan_exit_code = Some(code);
        }

        // Stage 9: Safe archive auto-extract
        let mut extract_result: Option<ExtractResult> = None;
        let mut deferred_split_archive = false;
        let mut saved_archive_passwords_changed = false;
        if (item.auto_extract || cfg.auto_extract_archives)
            && is_supported_archive_file(&final_target_path)
        {
            if is_incomplete_split_volume(&final_target_path, active_download_paths) {
                deferred_split_archive = true;
            } else {
                let archive_to_extract =
                    resolve_primary_split_volume_for_extract(&final_target_path)
                        .unwrap_or_else(|| final_target_path.clone());
                if is_incomplete_split_volume(&archive_to_extract, active_download_paths) {
                    deferred_split_archive = true;
                } else {
                    emit_rebuild_stage_progress(
                        item,
                        progress_cb.as_ref(),
                        "Extracting archive...",
                    );
                    let passwords = self.collect_archive_passwords(item, cfg);
                    let subfolder_mode = parse_subfolder_mode(&cfg.extract_subfolder_mode);
                    let req = ExtractRequest {
                        archive_path: archive_to_extract,
                        dest_dir: save_dir.clone(),
                        subfolder_mode,
                        passwords: passwords.clone(),
                        write_motw: cfg.write_zone_identifier,
                        host_url: if cfg.write_zone_identifier {
                            item.url.clone()
                        } else {
                            String::new()
                        },
                        referrer_url: if cfg.write_zone_identifier {
                            item.referer.clone()
                        } else {
                            String::new()
                        },
                        delete_archive_on_success: cfg.delete_archive_after_extract,
                        use_hatch_zip_in_place: cfg.use_hatch_zip_in_place,
                        ..Default::default()
                    };
                    let res =
                        tokio::task::spawn_blocking(move || SafeArchiveExtractor::extract(req))
                            .await
                            .map_err(|e| {
                                MhsError::Internal(format!("archive extract panicked: {e}"))
                            })??;

                    if let Some(pwd_idx) = res.matched_password_index
                        && let Some(matched) = passwords.get(pwd_idx)
                        && !matched.is_empty()
                        && self.promote_saved_archive_password_mru(cfg, matched.as_str())
                    {
                        saved_archive_passwords_changed = true;
                    }
                    extract_result = Some(res);
                }
            }
        }

        Ok(PostProcessOutcome {
            final_path: final_target_path,
            total_bytes: final_bytes,
            sha256_hex,
            mux_outcome,
            extract_result,
            deferred_split_archive,
            virus_scan_ran,
            virus_scan_exit_code,
            saved_archive_passwords_changed,
        })
    }

    async fn download_companion_audio(
        &self,
        item: &mut DownloadItem,
        audio_temp_path: &Path,
        cancel: &CancellationToken,
        progress_cb: Option<ProgressCallback>,
    ) -> MhsResult<()> {
        let mut aux_url = sanitize_media_cdn_url(item.audio_companion_url.trim());
        if aux_url.to_ascii_lowercase().contains(".m3u8") {
            emit_rebuild_stage_progress(item, progress_cb.as_ref(), "Downloading audio...");
            let wrapped_cb: Option<ProgressCallback> = progress_cb.map(|pcb| {
                let wrapped: ProgressCallback = Arc::new(move |mut p: TransferProgress| {
                    p.preserve_byte_totals = true;
                    p.status = DownloadStatus::Rebuilding;
                    if p.status_text.trim().is_empty() {
                        p.status_text = "Downloading audio...".to_string();
                    }
                    pcb(p);
                });
                wrapped
            });
            let _ = self
                .hls_downloader
                .download_media_playlist_to_file(
                    &aux_url,
                    audio_temp_path,
                    "HLS Audio",
                    item,
                    false,
                    cancel.clone(),
                    wrapped_cb,
                )
                .await?;
            return Ok(());
        }

        let mut aux_total = u64::try_from(item.audio_companion_bytes)
            .ok()
            .filter(|&v| v > 0);
        let mut aux_total_authoritative = false;
        if is_googlevideo_url(&aux_url) {
            let (clean, clen) = sanitize_googlevideo_url(&aux_url);
            aux_url = clean;
            if let Some(c) = clen
                && c > 0
            {
                aux_total = Some(c);
                aux_total_authoritative = true;
            }
        }

        let has_relay_hub = self.relay_hub.is_some();
        let source_tab_id = item.source_tab_id;
        let can_relay_audio = |url: &str| {
            has_relay_hub && source_tab_id >= 0 && !is_direct_mobile_googlevideo_url(url)
        };
        let check_relay_allowed_by_vpn = || -> MhsResult<()> {
            let cfg_snap = self.policy.config_snapshot();
            if !is_any_adapter_spec(&cfg_snap.bound_network_adapter) {
                return Err(MhsError::VpnKillSwitch(
                    "VPN kill-switch blocked Browser Relay fallback for companion audio while a bound network adapter is active"
                        .into(),
                ));
            }
            Ok(())
        };

        let mut supports_ranges = is_real_googlevideo_domain(&aux_url);
        if !aux_total_authoritative || !supports_ranges {
            let probe_spec = build_companion_audio_spec(item, &aux_url);
            let probe_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(MhsError::Cancelled),
                res = self.http_client.probe_url_with_spec(probe_spec) => res,
            };
            if let Ok(meta) = probe_res {
                if !meta.success && matches!(meta.status_code, 401 | 403) {
                    if can_relay_audio(&aux_url) {
                        check_relay_allowed_by_vpn()?;
                        return self
                            .download_companion_audio_via_relay(
                                item,
                                &aux_url,
                                audio_temp_path,
                                aux_total,
                                cancel,
                                progress_cb.as_ref(),
                            )
                            .await;
                    }
                    return Err(MhsError::HttpStatus {
                        status: meta.status_code,
                        message: format!("HTTP {} downloading companion audio", meta.status_code),
                    });
                }
                if meta.success {
                    if meta.content_length > 0 {
                        aux_total = Some(meta.content_length as u64);
                        aux_total_authoritative = true;
                    }
                    if meta.accepts_ranges {
                        supports_ranges = true;
                    }
                    if !meta.final_url.trim().is_empty() && !is_real_googlevideo_domain(&aux_url) {
                        aux_url = sanitize_media_cdn_url(&meta.final_url);
                    }
                }
            }
        }

        if cancel.is_cancelled() {
            return Err(MhsError::Cancelled);
        }

        item.set_status(DownloadStatus::Rebuilding, "Downloading audio (0%)...");

        if supports_ranges
            && let Some(total_bytes) = aux_total
            && total_bytes > COMPANION_AUDIO_PARALLEL_MIN_BYTES
        {
            match self
                .download_companion_audio_parallel(
                    item,
                    &aux_url,
                    audio_temp_path,
                    total_bytes,
                    aux_total_authoritative,
                    cancel,
                    progress_cb.as_ref(),
                )
                .await
            {
                Ok(()) => return Ok(()),
                Err(CompanionRangeResult::Fatal(err)) => {
                    if matches!(
                        err,
                        MhsError::HttpStatus {
                            status: 401 | 403,
                            ..
                        }
                    ) && can_relay_audio(&aux_url)
                    {
                        check_relay_allowed_by_vpn()?;
                        let _ = std::fs::remove_file(audio_temp_path);
                        return self
                            .download_companion_audio_via_relay(
                                item,
                                &aux_url,
                                audio_temp_path,
                                aux_total,
                                cancel,
                                progress_cb.as_ref(),
                            )
                            .await;
                    }
                    return Err(err);
                }
                Err(CompanionRangeResult::ServerIgnoredRange) => {
                    let _ = std::fs::remove_file(audio_temp_path);
                }
            }
        }

        match self
            .download_companion_audio_single(
                item,
                &aux_url,
                audio_temp_path,
                aux_total,
                aux_total_authoritative,
                cancel,
                progress_cb.as_ref(),
            )
            .await
        {
            Ok(()) => Ok(()),
            Err(err)
                if matches!(
                    err,
                    MhsError::HttpStatus {
                        status: 401 | 403,
                        ..
                    }
                ) && can_relay_audio(&aux_url) =>
            {
                check_relay_allowed_by_vpn()?;
                let _ = std::fs::remove_file(audio_temp_path);
                self.download_companion_audio_via_relay(
                    item,
                    &aux_url,
                    audio_temp_path,
                    aux_total,
                    cancel,
                    progress_cb.as_ref(),
                )
                .await
            }
            Err(err) => Err(err),
        }
    }

    async fn download_companion_audio_via_relay(
        &self,
        item: &mut DownloadItem,
        aux_url: &str,
        audio_temp_path: &Path,
        known_total: Option<u64>,
        cancel: &CancellationToken,
        progress_cb: Option<&ProgressCallback>,
    ) -> MhsResult<()> {
        let cfg_snap = self.policy.config_snapshot();
        if !is_any_adapter_spec(&cfg_snap.bound_network_adapter) {
            return Err(MhsError::VpnKillSwitch(
                "VPN kill-switch blocked Browser Relay fallback for companion audio while a bound network adapter is active"
                    .into(),
            ));
        }
        let Some(ref relay_hub) = self.relay_hub else {
            return Err(MhsError::Internal(
                "companion audio relay requested without BrowserRelayHub".into(),
            ));
        };
        item.set_status(
            DownloadStatus::Rebuilding,
            "Downloading audio via Browser Bridge...",
        );
        emit_audio_progress(progress_cb, 0, known_total, 0.0, None, 1);

        let cb: Option<RelayProgressCallback> = progress_cb.cloned().map(|pcb| {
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
                let total_opt = u64::try_from(rep_total)
                    .ok()
                    .filter(|&v| v > 0)
                    .or(known_total);
                let eta = total_opt.and_then(|tot| {
                    if tot > got && speed_bps > 10.0 {
                        Some(((tot - got) as f64 / speed_bps) as i64)
                    } else {
                        None
                    }
                });
                emit_audio_progress(Some(&pcb), got, total_opt, speed_bps, eta, 1);
            });
            arc
        });

        let enable_sparse = self.policy.config_snapshot().enable_sparse_files;
        let res = relay_hub
            .execute_relay_download(
                RelayJobRequest {
                    url: aux_url.to_string(),
                    source_tab_id: item.source_tab_id,
                    referer: item.referer.clone(),
                    origin: item.origin_header.clone(),
                    omit_cookies: item.omit_cookies,
                    expected_total_bytes: known_total
                        .and_then(|v| i64::try_from(v).ok())
                        .unwrap_or(-1),
                },
                audio_temp_path,
                enable_sparse,
                cancel.clone(),
                cb,
            )
            .await;

        match res {
            Ok(relayed_bytes) => {
                emit_audio_progress(
                    progress_cb,
                    relayed_bytes,
                    Some(relayed_bytes),
                    0.0,
                    None,
                    0,
                );
                Ok(())
            }
            Err(err) => {
                let _ = std::fs::remove_file(audio_temp_path);
                Err(err)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_companion_audio_parallel(
        &self,
        item: &DownloadItem,
        aux_url: &str,
        audio_temp_path: &Path,
        total_bytes: u64,
        aux_total_authoritative: bool,
        cancel: &CancellationToken,
        progress_cb: Option<&ProgressCallback>,
    ) -> Result<(), CompanionRangeResult> {
        let burst_cap = googlevideo_burst_slice_bytes(aux_url)
            .unwrap_or(1_048_576)
            .clamp(65_536, 4_194_304);
        let slice_span = (total_bytes / COMPANION_AUDIO_MAX_WORKERS as u64)
            .max(65_536)
            .min(burst_cap);

        let mut slices = Vec::new();
        let mut cursor = 0u64;
        while cursor < total_bytes {
            let end = cursor
                .saturating_add(slice_span)
                .saturating_sub(1)
                .min(total_bytes - 1);
            slices.push((cursor, end));
            cursor = end.saturating_add(1);
        }

        let worker_count = slices
            .len()
            .min((item.max_connections.max(1) as usize).min(COMPANION_AUDIO_MAX_WORKERS))
            .max(1);

        let enable_sparse = self.policy.config_snapshot().enable_sparse_files;
        let part_file = if let Some(ref pool) = self.disk_pool {
            pool.open_or_create(
                audio_temp_path.to_path_buf(),
                Some(total_bytes),
                enable_sparse,
            )
            .await
            .map_err(CompanionRangeResult::Fatal)?
        } else {
            let path_owned = audio_temp_path.to_path_buf();
            let opened = tokio::task::spawn_blocking(move || {
                SparsePartFile::open_or_create(&path_owned, Some(total_bytes), enable_sparse)
                    .map_err(map_win32)
            })
            .await
            .map_err(|e| {
                CompanionRangeResult::Fatal(MhsError::Internal(format!(
                    "companion audio file open panicked: {e}"
                )))
            })?
            .map_err(CompanionRangeResult::Fatal)?;
            Arc::new(opened)
        };

        emit_audio_progress(progress_cb, 0, Some(total_bytes), 0.0, None, worker_count);

        let item_limiter = item_limiter_from_item(item);
        let next_slice = Arc::new(AtomicUsize::new(0));
        let shared_done = Arc::new(AtomicU64::new(0));
        let batch_cancel = cancel.child_token();
        let slices_arc = Arc::new(slices);
        let base_item = item.clone();
        let aux_url_owned = aux_url.to_string();

        let mut workers: JoinSet<Result<(), CompanionRangeResult>> = JoinSet::new();
        for _ in 0..worker_count {
            let client = self.http_client.clone();
            let disk_pool = self.disk_pool.clone();
            let pf = part_file.clone();
            let item_snap = base_item.clone();
            let url_str = aux_url_owned.clone();
            let slices_ref = slices_arc.clone();
            let next_i = next_slice.clone();
            let done_bytes = shared_done.clone();
            let item_lim = item_limiter.clone();
            let glob_lim = self.global_limiter.clone();
            let w_cancel = batch_cancel.clone();

            workers.spawn(async move {
                let is_real_gv = is_real_googlevideo_domain(&url_str);
                let uses_gv_query_range =
                    is_real_gv && !is_direct_mobile_googlevideo_url(&url_str);
                let mut buf = BytesMut::with_capacity(DISK_WRITE_CHUNK_BYTES);

                loop {
                    if w_cancel.is_cancelled() {
                        return Err(CompanionRangeResult::Fatal(MhsError::Cancelled));
                    }
                    let idx = next_i.fetch_add(1, Ordering::Relaxed);
                    let Some(&(start, end)) = slices_ref.get(idx) else {
                        return Ok(());
                    };
                    let expected_span = end.saturating_sub(start).saturating_add(1);

                    let mut slice_ok = false;
                    let mut last_err: Option<CompanionRangeResult> = None;

                    for attempt in 0..COMPANION_AUDIO_RETRIES {
                        if w_cancel.is_cancelled() {
                            return Err(CompanionRangeResult::Fatal(MhsError::Cancelled));
                        }
                        buf.clear();
                        let mut written_in_attempt = 0u64;

                        let mut spec = build_companion_audio_spec(&item_snap, &url_str);
                        spec.range = Some((start as i64, Some(end as i64)));

                        let resp_res = tokio::select! {
                            biased;
                            _ = w_cancel.cancelled() => {
                                return Err(CompanionRangeResult::Fatal(MhsError::Cancelled));
                            }
                            res = client.send(spec) => res,
                        };

                        let mut resp = match resp_res {
                            Ok(r) => r,
                            Err(err) => {
                                let non_retryable = matches!(
                                    err,
                                    MhsError::Cancelled
                                        | MhsError::SsrfBlocked(_)
                                        | MhsError::VpnKillSwitch(_)
                                        | MhsError::InvalidUrl(_)
                                );
                                last_err = Some(CompanionRangeResult::Fatal(err));
                                if non_retryable || attempt + 1 >= COMPANION_AUDIO_RETRIES {
                                    break;
                                }
                                let backoff = Duration::from_millis(150 * (attempt as u64 + 1));
                                tokio::select! {
                                    biased;
                                    _ = w_cancel.cancelled() => {
                                        return Err(CompanionRangeResult::Fatal(MhsError::Cancelled));
                                    }
                                    _ = tokio::time::sleep(backoff) => continue,
                                }
                            }
                        };

                        let status = resp.status().as_u16();
                        if status == 401 || status == 403 {
                            return Err(CompanionRangeResult::Fatal(MhsError::HttpStatus {
                                status,
                                message: format!("HTTP {status} downloading companion audio"),
                            }));
                        }
                        if status == 416 && !aux_total_authoritative {
                            return Err(CompanionRangeResult::ServerIgnoredRange);
                        }
                        if !(200..300).contains(&status) {
                            let err = MhsError::HttpStatus {
                                status,
                                message: format!("HTTP {status} downloading companion audio"),
                            };
                            let retryable = status == 429 || status >= 500;
                            last_err = Some(CompanionRangeResult::Fatal(err));
                            if !retryable || attempt + 1 >= COMPANION_AUDIO_RETRIES {
                                break;
                            }
                            let backoff = Duration::from_millis(150 * (attempt as u64 + 1));
                            tokio::select! {
                                biased;
                                _ = w_cancel.cancelled() => {
                                    return Err(CompanionRangeResult::Fatal(MhsError::Cancelled));
                                }
                                _ = tokio::time::sleep(backoff) => continue,
                            }
                        }

                        if status == 206 {
                            if let Some(cr) = resp
                                .headers()
                                .get(reqwest::header::CONTENT_RANGE)
                                .and_then(|v| v.to_str().ok())
                                && let Some((cr_start, cr_total)) =
                                    parse_content_range_start_and_total(cr)
                            {
                                if cr_start != start {
                                    return Err(CompanionRangeResult::Fatal(MhsError::Io(
                                        io::Error::new(
                                            io::ErrorKind::InvalidData,
                                            format!(
                                                "companion audio HTTP 206 offset mismatch: expected {start}, got {cr_start}"
                                            ),
                                        ),
                                    )));
                                }
                                if !aux_total_authoritative
                                    && let Some(srv_total) = cr_total
                                    && srv_total != total_bytes
                                {
                                    return Err(CompanionRangeResult::ServerIgnoredRange);
                                }
                            }
                        } else if status == 200 && !uses_gv_query_range {
                            if start > 0 {
                                return Err(CompanionRangeResult::ServerIgnoredRange);
                            }
                            if let Some(cl) = resp.content_length()
                                && cl > expected_span
                            {
                                return Err(CompanionRangeResult::ServerIgnoredRange);
                            }
                        }

                        let mut attempt_failed: Option<CompanionRangeResult> = None;
                        loop {
                            let buffered_total = written_in_attempt.saturating_add(buf.len() as u64);
                            if buffered_total >= expected_span {
                                break;
                            }
                            let next_chunk = tokio::select! {
                                biased;
                                _ = w_cancel.cancelled() => {
                                    if written_in_attempt > 0 {
                                        done_bytes.fetch_sub(written_in_attempt, Ordering::Relaxed);
                                    }
                                    return Err(CompanionRangeResult::Fatal(MhsError::Cancelled));
                                }
                                c = resp.chunk() => c,
                            };

                            let chunk = match next_chunk {
                                Ok(Some(c)) if c.is_empty() => continue,
                                Ok(Some(c)) => c,
                                Ok(None) => break,
                                Err(e) => {
                                    attempt_failed = Some(CompanionRangeResult::Fatal(
                                        MhsError::Io(io::Error::other(e.to_string())),
                                    ));
                                    break;
                                }
                            };

                            let rem = expected_span
                                .saturating_sub(written_in_attempt.saturating_add(buf.len() as u64));
                            let take = (chunk.len() as u64).min(rem) as usize;
                            if take == 0 {
                                break;
                            }

                            if let Err(err) =
                                apply_gcra_limit(item_lim.as_deref(), take, &w_cancel).await
                            {
                                if written_in_attempt > 0 {
                                    done_bytes.fetch_sub(written_in_attempt, Ordering::Relaxed);
                                }
                                return Err(CompanionRangeResult::Fatal(err));
                            }
                            if let Err(err) =
                                apply_gcra_limit(Some(&glob_lim), take, &w_cancel).await
                            {
                                if written_in_attempt > 0 {
                                    done_bytes.fetch_sub(written_in_attempt, Ordering::Relaxed);
                                }
                                return Err(CompanionRangeResult::Fatal(err));
                            }

                            buf.extend_from_slice(&chunk[..take]);
                            if buf.len() >= DISK_WRITE_CHUNK_BYTES {
                                let flush_len = buf.len() as u64;
                                let data = buf.split().freeze();
                                if let Err(err) = write_sparse_chunk(
                                    disk_pool.as_deref(),
                                    &pf,
                                    start.saturating_add(written_in_attempt),
                                    data,
                                )
                                .await
                                {
                                    if written_in_attempt > 0 {
                                        done_bytes.fetch_sub(written_in_attempt, Ordering::Relaxed);
                                    }
                                    return Err(CompanionRangeResult::Fatal(err));
                                }
                                written_in_attempt = written_in_attempt.saturating_add(flush_len);
                                done_bytes.fetch_add(flush_len, Ordering::Relaxed);
                            }
                        }

                        if attempt_failed.is_none() && !buf.is_empty() {
                            let flush_len = buf.len() as u64;
                            let data = buf.split().freeze();
                            if let Err(err) = write_sparse_chunk(
                                disk_pool.as_deref(),
                                &pf,
                                start.saturating_add(written_in_attempt),
                                data,
                            )
                            .await
                            {
                                if written_in_attempt > 0 {
                                    done_bytes.fetch_sub(written_in_attempt, Ordering::Relaxed);
                                }
                                return Err(CompanionRangeResult::Fatal(err));
                            }
                            written_in_attempt = written_in_attempt.saturating_add(flush_len);
                            done_bytes.fetch_add(flush_len, Ordering::Relaxed);
                        }

                        if attempt_failed.is_none() && written_in_attempt == expected_span {
                            slice_ok = true;
                            break;
                        }

                        if written_in_attempt > 0 {
                            done_bytes.fetch_sub(written_in_attempt, Ordering::Relaxed);
                        }
                        buf.clear();

                        if attempt_failed.is_none() && !aux_total_authoritative {
                            return Err(CompanionRangeResult::ServerIgnoredRange);
                        }

                        last_err = attempt_failed.or_else(|| {
                            Some(CompanionRangeResult::Fatal(MhsError::Io(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                format!(
                                    "incomplete companion audio slice ({written_in_attempt}/{expected_span} bytes)"
                                ),
                            ))))
                        });

                        if attempt + 1 >= COMPANION_AUDIO_RETRIES {
                            break;
                        }
                        let backoff = Duration::from_millis(150 * (attempt as u64 + 1));
                        tokio::select! {
                            biased;
                            _ = w_cancel.cancelled() => {
                                return Err(CompanionRangeResult::Fatal(MhsError::Cancelled));
                            }
                            _ = tokio::time::sleep(backoff) => {}
                        }
                    }

                    if !slice_ok {
                        return Err(last_err.unwrap_or_else(|| {
                            CompanionRangeResult::Fatal(MhsError::Internal(
                                "companion audio slice failed".into(),
                            ))
                        }));
                    }
                }
            });
        }

        let mut active_workers = worker_count;
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_tick_at = Instant::now();
        let mut last_tick_bytes = 0u64;
        let mut smoothed_bps = 0.0f64;
        let mut first_err: Option<CompanionRangeResult> = None;

        while active_workers > 0 {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    batch_cancel.cancel();
                    while workers.join_next().await.is_some() {}
                    drop(part_file);
                    return Err(CompanionRangeResult::Fatal(MhsError::Cancelled));
                }
                Some(res) = workers.join_next() => {
                    active_workers = active_workers.saturating_sub(1);
                    match res {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => {
                            if first_err.is_none() {
                                first_err = Some(err);
                                batch_cancel.cancel();
                            }
                        }
                        Err(join_err) => {
                            if first_err.is_none() {
                                first_err = Some(CompanionRangeResult::Fatal(MhsError::Internal(format!(
                                    "companion audio worker panicked: {join_err}"
                                ))));
                                batch_cancel.cancel();
                            }
                        }
                    }
                }
                _ = tick.tick() => {
                    let now = Instant::now();
                    let dt_ms = now.saturating_duration_since(last_tick_at).as_millis();
                    if dt_ms >= 200 {
                        let cur = shared_done.load(Ordering::Relaxed).min(total_bytes);
                        let delta = cur.saturating_sub(last_tick_bytes);
                        let inst = (delta as f64 * 1000.0) / (dt_ms.max(1) as f64);
                        smoothed_bps = if smoothed_bps <= 1.0 {
                            inst
                        } else {
                            (smoothed_bps * 0.65) + (inst * 0.35)
                        };
                        let eta = if total_bytes > cur && smoothed_bps > 10.0 {
                            Some(((total_bytes - cur) as f64 / smoothed_bps) as i64)
                        } else {
                            None
                        };
                        emit_audio_progress(
                            progress_cb,
                            cur,
                            Some(total_bytes),
                            smoothed_bps,
                            eta,
                            active_workers,
                        );
                        last_tick_at = now;
                        last_tick_bytes = cur;
                    }
                }
            }
        }

        if cancel.is_cancelled() {
            drop(part_file);
            return Err(CompanionRangeResult::Fatal(MhsError::Cancelled));
        }
        if let Some(err) = first_err {
            drop(part_file);
            return Err(err);
        }

        if let Some(ref pool) = self.disk_pool {
            pool.flush_all(part_file.clone())
                .await
                .map_err(CompanionRangeResult::Fatal)?;
        } else {
            let pf = part_file.clone();
            tokio::task::spawn_blocking(move || pf.flush_all().map_err(map_win32))
                .await
                .map_err(|e| {
                    CompanionRangeResult::Fatal(MhsError::Internal(format!(
                        "companion audio flush panicked: {e}"
                    )))
                })?
                .map_err(CompanionRangeResult::Fatal)?;
        }
        drop(part_file);

        let actual_len = std::fs::metadata(audio_temp_path)
            .map_err(|e| CompanionRangeResult::Fatal(MhsError::Io(e)))?
            .len();
        if actual_len != total_bytes {
            if !aux_total_authoritative {
                return Err(CompanionRangeResult::ServerIgnoredRange);
            }
            return Err(CompanionRangeResult::Fatal(MhsError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("companion audio size mismatch: expected {total_bytes}, got {actual_len}"),
            ))));
        }

        emit_audio_progress(progress_cb, total_bytes, Some(total_bytes), 0.0, None, 0);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_companion_audio_single(
        &self,
        item: &DownloadItem,
        aux_url: &str,
        audio_temp_path: &Path,
        known_total: Option<u64>,
        aux_total_authoritative: bool,
        cancel: &CancellationToken,
        progress_cb: Option<&ProgressCallback>,
    ) -> MhsResult<()> {
        let item_limiter = item_limiter_from_item(item);
        let mut last_err: Option<MhsError> = None;

        for attempt in 0..COMPANION_AUDIO_RETRIES {
            if cancel.is_cancelled() {
                return Err(MhsError::Cancelled);
            }
            let mut spec = build_companion_audio_spec(item, aux_url);
            if aux_total_authoritative
                && is_real_googlevideo_domain(aux_url)
                && let Some(tot) = known_total
                && tot > 0
            {
                spec.range = Some((0, Some((tot - 1) as i64)));
            }
            let resp_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(MhsError::Cancelled),
                res = self.http_client.send(spec) => res,
            };

            let mut resp = match resp_res {
                Ok(r) => r,
                Err(err) => {
                    let non_retryable = matches!(
                        err,
                        MhsError::Cancelled
                            | MhsError::SsrfBlocked(_)
                            | MhsError::VpnKillSwitch(_)
                            | MhsError::InvalidUrl(_)
                    );
                    last_err = Some(err);
                    if non_retryable || attempt + 1 >= COMPANION_AUDIO_RETRIES {
                        break;
                    }
                    let backoff = Duration::from_millis(150 * (attempt as u64 + 1));
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(MhsError::Cancelled),
                        _ = tokio::time::sleep(backoff) => continue,
                    }
                }
            };

            let code = resp.status().as_u16();
            if code == 401 || code == 403 {
                return Err(MhsError::HttpStatus {
                    status: code,
                    message: format!("HTTP {code} downloading companion audio"),
                });
            }
            if !resp.status().is_success() {
                let err = MhsError::HttpStatus {
                    status: code,
                    message: format!("HTTP {code} downloading companion audio"),
                };
                let retryable = code == 429 || code >= 500;
                last_err = Some(err);
                if !retryable || attempt + 1 >= COMPANION_AUDIO_RETRIES {
                    break;
                }
                let backoff = Duration::from_millis(150 * (attempt as u64 + 1));
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(MhsError::Cancelled),
                    _ = tokio::time::sleep(backoff) => continue,
                }
            }

            let eff_total = resp.content_length().filter(|&v| v > 0).or(known_total);
            emit_audio_progress(progress_cb, 0, eff_total, 0.0, None, 1);

            let out_file = tokio::fs::File::create(audio_temp_path).await?;
            let mut writer = tokio::io::BufWriter::with_capacity(256 * 1024, out_file);
            let mut got = 0u64;
            let mut last_tick_at = Instant::now();
            let mut last_tick_bytes = 0u64;
            let mut smoothed_bps = 0.0f64;
            let mut stream_err: Option<MhsError> = None;

            loop {
                let chunk_opt = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        drop(writer);
                        let _ = tokio::fs::remove_file(audio_temp_path).await;
                        return Err(MhsError::Cancelled);
                    }
                    c = resp.chunk() => c,
                };

                let chunk = match chunk_opt {
                    Ok(Some(c)) => c,
                    Ok(None) => break,
                    Err(e) => {
                        stream_err = Some(MhsError::Io(io::Error::other(e.to_string())));
                        break;
                    }
                };
                if chunk.is_empty() {
                    continue;
                }
                if let Err(err) =
                    apply_gcra_limit(item_limiter.as_deref(), chunk.len(), cancel).await
                {
                    drop(writer);
                    let _ = tokio::fs::remove_file(audio_temp_path).await;
                    return Err(err);
                }
                if let Err(err) =
                    apply_gcra_limit(Some(&self.global_limiter), chunk.len(), cancel).await
                {
                    drop(writer);
                    let _ = tokio::fs::remove_file(audio_temp_path).await;
                    return Err(err);
                }
                writer.write_all(&chunk).await?;
                got = got.saturating_add(chunk.len() as u64);

                let now = Instant::now();
                let dt_ms = now.saturating_duration_since(last_tick_at).as_millis();
                if dt_ms >= 250 {
                    let delta = got.saturating_sub(last_tick_bytes);
                    let inst = (delta as f64 * 1000.0) / (dt_ms.max(1) as f64);
                    smoothed_bps = if smoothed_bps <= 1.0 {
                        inst
                    } else {
                        (smoothed_bps * 0.65) + (inst * 0.35)
                    };
                    let eta = eff_total.and_then(|tot| {
                        if tot > got && smoothed_bps > 10.0 {
                            Some(((tot - got) as f64 / smoothed_bps) as i64)
                        } else {
                            None
                        }
                    });
                    emit_audio_progress(progress_cb, got, eff_total, smoothed_bps, eta, 1);
                    last_tick_at = now;
                    last_tick_bytes = got;
                }
            }

            if let Some(err) = stream_err {
                drop(writer);
                let _ = tokio::fs::remove_file(audio_temp_path).await;
                last_err = Some(err);
                if attempt + 1 >= COMPANION_AUDIO_RETRIES {
                    break;
                }
                let backoff = Duration::from_millis(150 * (attempt as u64 + 1));
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(MhsError::Cancelled),
                    _ = tokio::time::sleep(backoff) => continue,
                }
            }

            writer.flush().await?;
            let inner = writer.into_inner();
            inner.sync_all().await?;
            drop(inner);

            emit_audio_progress(progress_cb, got, eff_total.or(Some(got)), 0.0, None, 0);
            return Ok(());
        }

        Err(last_err
            .unwrap_or_else(|| MhsError::Io(io::Error::other("companion audio download failed"))))
    }

    fn collect_archive_passwords(
        &self,
        item: &DownloadItem,
        cfg: &AppConfig,
    ) -> Vec<Zeroizing<String>> {
        let mut out: Vec<Zeroizing<String>> = Vec::new();
        let mut push_unique = |val: &str| {
            if !out.iter().any(|p| p.as_str() == val) {
                out.push(Zeroizing::new(val.to_string()));
            }
        };

        let item_pwd = item.archive_password.expose();
        if !item_pwd.is_empty() {
            push_unique(item_pwd);
        } else if let Some(raw) = item.archive_password.raw_persisted()
            && let Some(ref vault) = self.vault
            && let Ok(plain) = vault.unprotect(raw)
            && !plain.expose().is_empty()
        {
            push_unique(plain.expose());
        }

        push_unique("");

        for saved in &cfg.saved_archive_passwords {
            let exposed = saved.expose();
            if !exposed.is_empty() {
                push_unique(exposed);
            } else if let Some(raw) = saved.raw_persisted()
                && let Some(ref vault) = self.vault
                && let Ok(plain) = vault.unprotect(raw)
                && !plain.expose().is_empty()
            {
                push_unique(plain.expose());
            }
        }
        out
    }

    fn promote_saved_archive_password_mru(
        &self,
        cfg: &mut AppConfig,
        plain_password: &str,
    ) -> bool {
        if plain_password.is_empty() {
            return false;
        }
        let existing_idx = cfg.saved_archive_passwords.iter().position(|s| {
            if !s.expose().is_empty() {
                s.expose() == plain_password
            } else if let (Some(raw), Some(vault)) = (s.raw_persisted(), self.vault.as_ref()) {
                vault
                    .unprotect(raw)
                    .is_ok_and(|p| p.expose() == plain_password)
            } else {
                false
            }
        });

        let mut changed = false;
        match existing_idx {
            Some(0) => {}
            Some(idx) => {
                let entry = cfg.saved_archive_passwords.remove(idx);
                cfg.saved_archive_passwords.insert(0, entry);
                changed = true;
            }
            None => {
                cfg.saved_archive_passwords
                    .insert(0, SecretString::new_plain(plain_password.to_string()));
                while cfg.saved_archive_passwords.len() > MAX_SAVED_ARCHIVE_PASSWORDS {
                    cfg.saved_archive_passwords.pop();
                }
                changed = true;
            }
        }

        changed
    }

    async fn run_antivirus_scan(&self, cfg: &AppConfig, target_path: &Path) -> MhsResult<u32> {
        let raw_exe = cfg.virus_scanner_exe.trim().trim_matches('"');
        if raw_exe.is_empty() || is_unc_or_device_path(raw_exe) {
            return Err(MhsError::PathUnsafe(format!(
                "rejected unsafe or UNC antivirus scanner path: {raw_exe:?}"
            )));
        }

        let scanner_path = Path::new(raw_exe);
        if !is_rooted_non_unc_windows_path(scanner_path) {
            return Err(MhsError::PathUnsafe(format!(
                "antivirus scanner path must be strictly rooted non-UNC local path: {raw_exe:?}"
            )));
        }
        let full_scanner = std::path::absolute(scanner_path)?;
        if has_reparse_point_in_path(&full_scanner) {
            return Err(MhsError::PathUnsafe(format!(
                "unsafe NTFS reparse point in antivirus scanner path: {}",
                full_scanner.display()
            )));
        }
        let ext_ok = full_scanner
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
        if !ext_ok {
            return Err(MhsError::PathUnsafe(format!(
                "antivirus scanner must be a .exe executable: {}",
                full_scanner.display()
            )));
        }
        let meta = std::fs::symlink_metadata(&full_scanner).map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                MhsError::NotFound(format!(
                    "antivirus scanner executable not found: {}",
                    full_scanner.display()
                ))
            } else {
                MhsError::Io(e)
            }
        })?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(MhsError::PathUnsafe(format!(
                "antivirus scanner path is not a regular file: {}",
                full_scanner.display()
            )));
        }
        if has_reparse_point_in_path(target_path) || !target_path.is_file() {
            return Err(MhsError::PathUnsafe(format!(
                "unsafe or missing target file for antivirus scan: {}",
                target_path.display()
            )));
        }

        let args = build_av_scanner_args(&cfg.virus_scanner_args, target_path);
        tokio::task::spawn_blocking(move || -> MhsResult<u32> {
            let job = ScopedJobObject::new().map_err(map_win32)?;
            let mut child = job
                .spawn_command_in_job(&full_scanner, &args, &[], None)
                .map_err(map_win32)?;
            drop(child.take_stdin());
            let stdout_drain = spawn_bounded_pipe_drain(child.take_stdout());
            let stderr_drain = spawn_bounded_pipe_drain(child.take_stderr());
            let wait_res = child.wait_timeout(AV_SCAN_TIMEOUT_MS).map_err(map_win32)?;
            if wait_res.is_none() {
                let _ = job.terminate(1);
            }
            finish_pipe_drain(stdout_drain);
            finish_pipe_drain(stderr_drain);
            match wait_res {
                Some(code) => Ok(code),
                None => Err(MhsError::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "antivirus scan timed out",
                ))),
            }
        })
        .await
        .map_err(|e| MhsError::Internal(format!("antivirus scan task panicked: {e}")))?
    }
}

fn finish_pipe_drain(handle: Option<std::thread::JoinHandle<Vec<u8>>>) {
    if let Some(h) = handle {
        let _ = h.join();
    }
}

fn spawn_bounded_pipe_drain(pipe: Option<File>) -> Option<std::thread::JoinHandle<Vec<u8>>> {
    let mut reader = pipe?;
    Some(std::thread::spawn(move || {
        use std::io::Read as _;
        const MAX_PIPE_CAPTURE_BYTES: usize = 64 * 1024;
        let mut captured = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if captured.len() < MAX_PIPE_CAPTURE_BYTES {
                        let room = MAX_PIPE_CAPTURE_BYTES - captured.len();
                        captured.extend_from_slice(&buf[..n.min(room)]);
                    }
                }
            }
        }
        captured
    }))
}

fn same_windows_path(a: &Path, b: &Path) -> bool {
    let la = get_long_path_no_verbatim(a).unwrap_or_else(|_| a.to_path_buf());
    let lb = get_long_path_no_verbatim(b).unwrap_or_else(|_| b.to_path_buf());
    la.to_string_lossy()
        .eq_ignore_ascii_case(&lb.to_string_lossy())
}

fn parse_server_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc2822(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, "%a, %d %b %Y %H:%M:%S GMT") {
        return Some(naive.and_utc());
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S") {
        return Some(naive.and_utc());
    }
    None
}

fn parse_subfolder_mode(raw: &str) -> SubfolderMode {
    let t = raw.trim();
    if t.eq_ignore_ascii_case("Always") {
        SubfolderMode::Always
    } else if t.eq_ignore_ascii_case("Never") {
        SubfolderMode::Never
    } else {
        SubfolderMode::Smart
    }
}

fn is_supported_archive_file(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if name.ends_with(".zip")
        || name.ends_with(".tar")
        || name.ends_with(".tar.gz")
        || name.ends_with(".tgz")
        || name.ends_with(".gz")
        || name.ends_with(".7z")
        || name.ends_with(".rar")
        || name.ends_with(".tar.xz")
        || name.ends_with(".txz")
    {
        return true;
    }
    if let Some((_, tail)) = name.rsplit_once('.')
        && tail.len() == 3
    {
        if tail.bytes().all(|b| b.is_ascii_digit())
            && (name.contains(".zip.") || name.contains(".7z."))
        {
            return true;
        }
        if tail.starts_with('r') && tail[1..].bytes().all(|b| b.is_ascii_digit()) {
            return true;
        }
    }
    false
}

fn resolve_primary_split_volume_for_extract(path: &Path) -> Option<PathBuf> {
    let dir = path.parent()?;
    let name = path.file_name()?.to_str()?;
    let lower = name.to_ascii_lowercase();

    if lower.ends_with(".rar")
        && let Some(before_rar) = name.get(..name.len() - 4)
        && let Some(part_pos) = before_rar.to_ascii_lowercase().rfind(".part")
    {
        let digits = &before_rar[part_pos + 5..];
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            let num: u32 = digits.parse().unwrap_or(1);
            if num > 1 {
                let prefix = &before_rar[..part_pos];
                for suffix in [".part1.rar", ".part01.rar", ".part001.rar", ".part0001.rar"] {
                    let cand = dir.join(format!("{prefix}{suffix}"));
                    if cand.exists() {
                        return Some(cand);
                    }
                }
            }
        }
    }

    if let Some((base, tail)) = name.rsplit_once('.')
        && tail.len() == 3
    {
        if tail.bytes().all(|b| b.is_ascii_digit())
            && tail != "001"
            && (base.to_ascii_lowercase().ends_with(".zip")
                || base.to_ascii_lowercase().ends_with(".7z"))
        {
            let cand = dir.join(format!("{base}.001"));
            if cand.exists() {
                return Some(cand);
            }
        }
        if tail.starts_with('r') && tail[1..].bytes().all(|b| b.is_ascii_digit()) {
            let cand = dir.join(format!("{base}.rar"));
            if cand.exists() {
                return Some(cand);
            }
        }
    }
    None
}

fn is_rooted_non_unc_windows_path(path: &Path) -> bool {
    let Some(s) = path.to_str() else {
        return false;
    };
    let bytes = s.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

fn build_av_scanner_args(template: &str, target_path: &Path) -> Vec<String> {
    let target_str = target_path.to_string_lossy().into_owned();
    let trimmed = template.trim();
    if trimmed.is_empty() || trimmed == "%1" || trimmed == "\"%1\"" {
        return vec![target_str];
    }

    let tokens = split_arg_tokens(trimmed);
    let mut out = Vec::with_capacity(tokens.len().max(1));
    let mut replaced = false;
    for tok in tokens {
        if tok.contains("%1") {
            out.push(tok.replace("%1", &target_str));
            replaced = true;
        } else {
            out.push(tok);
        }
    }
    if !replaced {
        out.push(target_str);
    }
    out
}

fn split_arg_tokens(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for ch in input.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
            }
            c if c.is_whitespace() && !in_quotes => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

enum CompanionRangeResult {
    ServerIgnoredRange,
    Fatal(MhsError),
}

fn build_companion_audio_spec(item: &DownloadItem, aux_url: &str) -> HttpRequestSpec {
    let mut spec = build_item_request_spec(item, aux_url);
    // Preserve the primary download's origin URL so `MhsHttpClient` strips cookies, Basic Auth,
    // Authorization, Referer, and Origin if `aux_url` crosses origins/clusters or downgrades
    // from HTTPS to HTTP.
    spec.origin_url = Some(item.url.clone());
    spec.post_body = None;
    spec.retry_own_ua_on_403_412 = true;
    spec
}

fn parse_content_range_start_and_total(raw: &str) -> Option<(u64, Option<u64>)> {
    let trimmed = raw.trim();
    if !trimmed.get(..5)?.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let rest = trimmed[5..].trim_start();
    let (range_part, total_part) = rest.split_once('/')?;
    if range_part.trim() == "*" {
        return None;
    }
    let (s_str, _) = range_part.split_once('-')?;
    let start = s_str.trim().parse::<u64>().ok()?;
    let total = if total_part.trim() == "*" {
        None
    } else {
        total_part.trim().parse::<u64>().ok()
    };
    Some((start, total))
}

async fn write_sparse_chunk(
    disk_pool: Option<&OverlappedDiskPool>,
    part_file: &Arc<SparsePartFile>,
    offset: u64,
    data: bytes::Bytes,
) -> MhsResult<()> {
    if let Some(pool) = disk_pool {
        pool.write_at(part_file.clone(), offset, data).await
    } else {
        let pf = part_file.clone();
        tokio::task::spawn_blocking(move || pf.write_all_at(offset, &data).map_err(map_win32))
            .await
            .map_err(|e| MhsError::Internal(format!("companion audio write panicked: {e}")))?
    }
}

fn emit_audio_progress(
    progress_cb: Option<&ProgressCallback>,
    downloaded: u64,
    total_opt: Option<u64>,
    speed_bps: f64,
    eta_seconds: Option<i64>,
    active_workers: usize,
) {
    let Some(pcb) = progress_cb else {
        return;
    };
    let status_text = match total_opt {
        Some(tot) if tot > 0 => {
            let pct = ((downloaded as f64 * 100.0) / tot as f64).clamp(0.0, 100.0);
            format!("Downloading audio ({pct:.0}%)...")
        }
        _ => "Downloading audio...".to_string(),
    };
    pcb(TransferProgress {
        downloaded_bytes: downloaded,
        total_bytes: total_opt,
        speed_bps,
        eta_seconds,
        active_workers,
        status: DownloadStatus::Rebuilding,
        status_text,
        resume_supported: None,
        server_ip: None,
        server_country_code: None,
        segments: None,
        preserve_byte_totals: true,
    });
}

fn emit_rebuild_stage_progress(
    item: &mut DownloadItem,
    progress_cb: Option<&ProgressCallback>,
    label: &str,
) {
    item.set_status(DownloadStatus::Rebuilding, label);
    if let Some(pcb) = progress_cb {
        let dl = u64::try_from(item.downloaded_bytes).unwrap_or(0);
        let tot = u64::try_from(item.total_bytes).ok().filter(|&v| v > 0);
        pcb(TransferProgress {
            downloaded_bytes: dl,
            total_bytes: tot,
            speed_bps: 0.0,
            eta_seconds: None,
            active_workers: 0,
            status: DownloadStatus::Rebuilding,
            status_text: label.to_string(),
            resume_supported: None,
            server_ip: None,
            server_country_code: None,
            segments: None,
            preserve_byte_totals: true,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn companion_audio_spec_preserves_primary_origin_url() {
        let item = DownloadItem {
            url: "https://video.example.com/stream/video.mp4".to_string(),
            cookies: SecretString::new_plain("sid=topsecret".to_string()),
            auth_user: "alice".to_string(),
            auth_password: SecretString::new_plain("pw123".to_string()),
            ..Default::default()
        };
        let aux = "http://evil.other.example/audio.m4a";
        let spec = build_companion_audio_spec(&item, aux);
        assert_eq!(spec.url, aux);
        assert_eq!(
            spec.origin_url.as_deref(),
            Some("https://video.example.com/stream/video.mp4"),
            "origin_url must remain the primary download URL so MhsHttpClient strips creds cross-origin or on downgrade"
        );
    }

    #[test]
    fn promote_saved_archive_password_mru_reports_change_without_writing_store() {
        let policy = NetworkPolicyManager::new(AppConfig::default());
        let pp = DownloadPostProcessor::new(policy);
        let mut cfg = AppConfig::default();

        assert!(
            !pp.promote_saved_archive_password_mru(&mut cfg, ""),
            "empty password must not mutate saved_archive_passwords"
        );
        assert!(
            pp.promote_saved_archive_password_mru(&mut cfg, "alpha"),
            "first password insertion must report changed=true"
        );
        assert!(
            !pp.promote_saved_archive_password_mru(&mut cfg, "alpha"),
            "password already at index 0 must report changed=false"
        );
        assert!(
            pp.promote_saved_archive_password_mru(&mut cfg, "beta"),
            "second password insertion must report changed=true"
        );
        assert_eq!(cfg.saved_archive_passwords.len(), 2);
        assert_eq!(cfg.saved_archive_passwords[0].expose(), "beta");
        assert_eq!(cfg.saved_archive_passwords[1].expose(), "alpha");

        assert!(
            pp.promote_saved_archive_password_mru(&mut cfg, "alpha"),
            "promoting non-head password to MRU head must report changed=true"
        );
        assert_eq!(cfg.saved_archive_passwords[0].expose(), "alpha");
        assert_eq!(cfg.saved_archive_passwords[1].expose(), "beta");
    }
}
