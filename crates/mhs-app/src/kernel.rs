use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, Utc};
use mhs_core::error::{MhsError, MhsResult};
use mhs_core::models::{
    AppConfig, BridgeStatusReply, CategoryRule, DEFAULT_CONTEXT_MENU_CSV, DebridAccount,
    DownloadItem, DownloadStatus,
};
use mhs_core::path_safety::{
    is_unc_or_device_path, resolve_path_strictly_under_root, sanitize_file_name,
    strip_verbatim_prefix,
};
use mhs_core::rate_limit::GcraLimiter;
use mhs_core::secret::SecretString;
use mhs_core::ssrf::validate_external_uri;
use mhs_engine::{
    BrowserRelayHub, DownloadPostProcessor, DynamicSegmentEngine, FtpDownloader, HlsDownloader,
    MAIN_QUEUE_NAME, OverlappedDiskPool, ProgressCallback, QueueScheduler, TransferProgress,
    create_shared_global_limiter, is_direct_mobile_googlevideo_url, is_googlevideo_url,
    is_quota_exceeded, is_real_googlevideo_domain, is_remote_sync_update_available,
    record_quota_bytes, resolve_canonical_queue_name, sanitize_googlevideo_url,
    sanitize_media_cdn_url,
};
use mhs_media::{
    AutoUpdater, DebridManager, GoogleDriveResolver, HelperDownloadUpdate, HelperTool, InstallMode,
    MediaHelpersManager, PinnedVerifiedInstaller, ReleaseCatalogEntry, ReleaseCatalogResult,
    ReleaseCheckOptions, RssFeedManager, UpdateCheckResult, UpdateCleanupReport, UpdateIntent,
    UpdateNotificationDecision, VersionHistoryFile, VersionSwitchDirection,
    YouTubeInnerTubeResolver, YouTubeStreamsReply, apply_portable_in_place_swap,
    classify_version_switch, compare_semver, evaluate_auto_update_notification, is_newer_version,
    is_poisoned_web_googlevideo_url, load_version_history, measure_update_staging_bytes,
    normalize_version_string, previous_switch_version, record_version_switch, save_version_history,
    schedule_delete_tree_on_reboot, select_best_stream_pair, stamp_last_update_check_utc,
    tidy_old_update_artifacts,
};
use mhs_muxer::{ExtractRequest, SafeArchiveExtractor, SubfolderMode};
use mhs_net::{
    HttpRequestSpec, LoopbackPolicy, MhsHttpClient, NetworkEvent, NetworkPolicyManager,
    NicBindingManager, PrivateNetworkPolicy, SiteGrabberPreset, SiteGrabberRequest, crawl_site,
    enumerate_live_adapters, extract_filename_from_url, is_same_http_origin,
};
use mhs_storage::{SecretsVault, StateStore, ThemePreset, ThemeRegistry};
#[cfg(feature = "torrent")]
use mhs_torrent::{
    AddTorrentRequest, CreateTorrentRequest, TorrentMetadata, TorrentService, TorrentSessionStatus,
    TorrentTelemetrySnapshot, create_torrent_file, inspect_torrent_file, parse_magnet_uri,
};
use mhs_win32::{
    CHROMIUM_NATIVE_HOST_KEYS, FIREFOX_EXTENSION_ID, GECKO_NATIVE_HOST_KEYS,
    NATIVE_MESSAGING_HOST_NAME, apply_restricted_file_acl, get_available_disk_bytes,
    get_long_path_no_verbatim, has_reparse_point_in_path, preview_sound, remove_run_startup_entry,
    run_post_queue_command, set_run_startup_entry, spawn_detached_shell_execute,
    write_native_host_keys, write_zone_identifier,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::sync::{Notify, broadcast, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use url::Url;
use zeroize::Zeroizing;

use crate::snapshot::{
    CommandOutcome, DownloadRowView, EngineCommand, FREE_DISK_CACHE_TTL_MS, GrabbedUrlView,
    NetworkAdapterView, NetworkDiagnosticsReport, QueueSummaryView, RssEntryView, SnapshotBus,
    SnapshotWakeupHook, TorrentFileRowView, TorrentPeerRowView, TorrentTrackerRowView, UiEvent,
    UiSnapshot, UpdateInstallState, UpdateStatusView,
};

const MAX_LOCAL_TORRENT_BYTES: u64 = 32 * 1024 * 1024;
const DEBOUNCED_SAVE_MS: u64 = 400;
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(3);

/// Request payload to capture and enqueue/start a single download item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddDownloadRequest {
    pub url: String,
    pub file_name: Option<String>,
    pub save_directory: Option<String>,
    pub category: Option<String>,
    pub queue: Option<String>,
    pub referer: Option<String>,
    pub cookies: Option<String>,
    pub user_agent: Option<String>,
    pub origin: Option<String>,
    pub omit_cookies: bool,
    pub mime_type: Option<String>,
    pub file_size: Option<i64>,
    pub tab_title: Option<String>,
    pub audio_url: Option<String>,
    pub audio_size: Option<i64>,
    pub tab_id: i32,
    pub quality_label: Option<String>,
    pub post_body: Option<String>,
    pub expected_checksum: Option<String>,
    pub deferred_rename: Option<String>,
    pub incognito: bool,
    pub kind: Option<String>,
    pub format_selector: Option<String>,
    pub audio_only: bool,
    pub limit_kb: Option<i32>,
    pub start_immediately: bool,
    pub silent_mode: bool,
    #[serde(default)]
    pub open_progress_popup: bool,
    pub exit_when_done: bool,
    pub keep_seeding: Option<bool>,
    pub sequential: Option<bool>,
    pub create_subfolder: Option<bool>,
    pub selected_torrent_files: Vec<i32>,
    pub auto_extract: Option<bool>,
    pub archive_password: Option<String>,
    pub auth_user: Option<String>,
    pub auth_password: Option<String>,
    pub max_connections: Option<i32>,
    #[serde(default)]
    pub resume_supported: Option<bool>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub bypass_debrid: bool,
    #[serde(default)]
    pub proxy_override: Option<String>,
    #[serde(default)]
    pub use_debrid_for_torrent: bool,
    #[serde(default)]
    pub subtitle_languages: Option<String>,
    #[serde(default)]
    pub embed_subtitles: bool,
    #[serde(default)]
    pub embed_chapters: bool,
    #[serde(default)]
    pub audio_extract_format: Option<String>,
}

impl Default for AddDownloadRequest {
    fn default() -> Self {
        Self {
            url: String::new(),
            file_name: None,
            save_directory: None,
            category: None,
            queue: None,
            referer: None,
            cookies: None,
            user_agent: None,
            origin: None,
            omit_cookies: false,
            mime_type: None,
            file_size: None,
            tab_title: None,
            audio_url: None,
            audio_size: None,
            tab_id: -1,
            quality_label: None,
            post_body: None,
            expected_checksum: None,
            deferred_rename: None,
            incognito: false,
            kind: None,
            format_selector: None,
            audio_only: false,
            limit_kb: None,
            start_immediately: true,
            silent_mode: false,
            open_progress_popup: false,
            exit_when_done: false,
            keep_seeding: None,
            sequential: None,
            create_subfolder: None,
            selected_torrent_files: Vec::new(),
            auto_extract: None,
            archive_password: None,
            auth_user: None,
            auth_password: None,
            max_connections: None,
            resume_supported: None,
            description: None,
            bypass_debrid: false,
            proxy_override: None,
            use_debrid_for_torrent: false,
            subtitle_languages: None,
            embed_subtitles: false,
            embed_chapters: true,
            audio_extract_format: None,
        }
    }
}

/// Single link entry in a browser batch capture request (`MehediBatchLinkEntryDto`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchLinkEntry {
    pub url: String,
    pub text: String,
    pub file_type: String,
    pub referer: String,
}

/// Batch capture payload (`ShihabBatchCaptureDto`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchCaptureRequest {
    pub page_url: String,
    pub page_title: String,
    pub cookies: String,
    pub user_agent: String,
    pub links: Vec<BatchLinkEntry>,
    pub start_immediately: bool,
    #[serde(default)]
    pub incognito: bool,
    #[serde(default)]
    pub save_directory: Option<String>,
}

/// Filter options for [`AppKernel::status_items`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusFilter {
    pub id: Option<String>,
    pub status: Option<String>,
    pub search: Option<String>,
    pub category: Option<String>,
    pub queue: Option<String>,
    pub limit: Option<usize>,
    pub include_private: bool,
}

impl Default for StatusFilter {
    fn default() -> Self {
        Self {
            id: None,
            status: None,
            search: None,
            category: None,
            queue: None,
            limit: None,
            include_private: true,
        }
    }
}

/// Read-only status projection matching `/shihab/api/status`, LAN Remote, MCP, and CLI rows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatusItemView {
    pub id: String,
    #[serde(rename = "fileName")]
    pub file_name: String,
    #[serde(skip)]
    pub status: DownloadStatus,
    #[serde(rename = "status")]
    pub status_text: String,
    pub percent: f64,
    #[serde(rename = "totalBytes")]
    pub total_bytes: i64,
    #[serde(rename = "downloadedBytes")]
    pub downloaded_bytes: i64,
    #[serde(rename = "speedBps")]
    pub speed_bps: f64,
    #[serde(rename = "checksumStatus")]
    pub checksum_status: String,
    pub url: String,
    #[serde(rename = "uploadedBytes")]
    pub uploaded_bytes: i64,
    #[serde(rename = "uploadSpeedBps")]
    pub upload_speed_bps: f64,
    #[serde(rename = "activePeers")]
    pub active_peers: i32,
    #[serde(rename = "listenPort")]
    pub listen_port: i32,
    pub category: String,
    pub queue: String,
    #[serde(rename = "saveDir")]
    pub save_dir: String,
    pub private: bool,
    #[serde(rename = "freeSpaceBytes")]
    pub free_space_bytes: i64,
}

/// Outcome returned by [`AppKernel::apply_action`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionOutcome {
    pub action: String,
    pub affected: usize,
    pub matched_ids: Vec<String>,
}

struct ActiveTransferEntry {
    run_id: u64,
    cancel: CancellationToken,
    live_stop_signal: Option<Arc<AtomicBool>>,
    speed_bps: f64,
    upload_speed_bps: f64,
    active_peers: i32,
    listen_port: i32,
    eta_seconds: i64,
    active_workers: usize,
    last_quota_bytes: u64,
    torrent_pieces: Vec<u8>,
    join_handle: Option<JoinHandle<()>>,
}

struct TransferRegistry {
    active: HashMap<String, ActiveTransferEntry>,
    latest_run_ids: HashMap<String, u64>,
}

impl TransferRegistry {
    fn new() -> Self {
        Self {
            active: HashMap::new(),
            latest_run_ids: HashMap::new(),
        }
    }

    fn is_superseded_or_removed(&self, item_id: &str, run_id: u64) -> bool {
        self.active.get(item_id).is_some_and(|e| e.run_id != run_id)
            || self.latest_run_ids.get(item_id) != Some(&run_id)
    }
}

struct CachedFreeSpace {
    free_bytes: i64,
    updated_at: Instant,
}

struct FreeDiskCache {
    entries: Mutex<HashMap<String, CachedFreeSpace>>,
}

impl FreeDiskCache {
    fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn get_free_bytes(&self, dir_path: &Path) -> i64 {
        let key = volume_cache_key(dir_path);
        let now = Instant::now();
        {
            let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = guard.get(&key)
                && now.saturating_duration_since(cached.updated_at)
                    < Duration::from_millis(FREE_DISK_CACHE_TTL_MS)
            {
                return cached.free_bytes;
            }
        }

        let free_bytes = match get_available_disk_bytes(dir_path) {
            Ok(bytes) => i64::try_from(bytes).unwrap_or(i64::MAX),
            Err(_) => -1,
        };

        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= 64 && !guard.contains_key(&key) {
            guard.clear();
        }
        guard.insert(
            key,
            CachedFreeSpace {
                free_bytes,
                updated_at: now,
            },
        );
        free_bytes
    }
}

fn volume_cache_key(path: &Path) -> String {
    let s = path.to_string_lossy();
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        format!("{}:\\", (bytes[0] as char).to_ascii_uppercase())
    } else {
        s.to_ascii_lowercase()
    }
}

struct DebounceState {
    dirty: bool,
    seq: u64,
    worker_running: bool,
}

struct PersistDebouncer {
    state: Mutex<DebounceState>,
    flush_notify: Arc<Notify>,
}

impl PersistDebouncer {
    fn new() -> Self {
        Self {
            state: Mutex::new(DebounceState {
                dirty: false,
                seq: 0,
                worker_running: false,
            }),
            flush_notify: Arc::new(Notify::new()),
        }
    }

    fn clear_pending(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.dirty = false;
        st.seq = st.seq.wrapping_add(1);
        self.flush_notify.notify_one();
    }
}

struct ItemStore {
    items: Vec<DownloadItem>,
    index_by_id: HashMap<String, usize>,
}

impl ItemStore {
    fn from_vec(items: Vec<DownloadItem>) -> Self {
        let mut store = Self {
            items,
            index_by_id: HashMap::new(),
        };
        store.rebuild_index();
        store
    }

    fn rebuild_index(&mut self) {
        self.index_by_id.clear();
        self.index_by_id.reserve(self.items.len());
        for (idx, it) in self.items.iter().enumerate() {
            self.index_by_id.insert(it.id.clone(), idx);
        }
    }

    fn len(&self) -> usize {
        self.items.len()
    }

    fn as_slice(&self) -> &[DownloadItem] {
        &self.items
    }

    fn as_mut_slice(&mut self) -> &mut [DownloadItem] {
        &mut self.items
    }

    fn iter(&self) -> std::slice::Iter<'_, DownloadItem> {
        self.items.iter()
    }

    fn clone_vec(&self) -> Vec<DownloadItem> {
        self.items.clone()
    }

    fn get(&self, id: &str) -> Option<&DownloadItem> {
        self.index_by_id
            .get(id)
            .and_then(|&idx| self.items.get(idx))
    }

    fn get_mut(&mut self, id: &str) -> Option<&mut DownloadItem> {
        self.index_by_id
            .get(id)
            .copied()
            .and_then(|idx| self.items.get_mut(idx))
    }

    fn get_ci(&self, id: &str) -> Option<&DownloadItem> {
        if let Some(exact) = self.get(id) {
            return Some(exact);
        }
        self.items.iter().find(|it| it.id.eq_ignore_ascii_case(id))
    }

    fn insert_front(&mut self, item: DownloadItem) {
        self.items.insert(0, item);
        self.rebuild_index();
    }

    fn retain<F>(&mut self, f: F)
    where
        F: FnMut(&DownloadItem) -> bool,
    {
        self.items.retain(f);
        self.rebuild_index();
    }
}

/// Central Layer 3 composition root owning storage, network policy, transfer engines,
/// queue scheduler, post-processor, theme registry, and the 60 Hz `ArcSwap<UiSnapshot>` bus.
pub struct AppKernel {
    store: Arc<StateStore>,
    vault: SecretsVault,
    config: Arc<RwLock<AppConfig>>,
    items: Arc<RwLock<ItemStore>>,
    policy: Arc<NetworkPolicyManager>,
    download_policy: Arc<NetworkPolicyManager>,
    global_limiter: Arc<GcraLimiter>,
    disk_pool: Arc<OverlappedDiskPool>,
    http_engine: Arc<DynamicSegmentEngine>,
    hls_downloader: Arc<HlsDownloader>,
    ftp_downloader: Arc<FtpDownloader>,
    relay_hub: Arc<BrowserRelayHub>,
    youtube_resolver: Arc<YouTubeInnerTubeResolver>,
    media_helpers: Arc<MediaHelpersManager>,
    debrid_manager: Arc<DebridManager>,
    rss_manager: Arc<RssFeedManager>,
    auto_updater: Arc<AutoUpdater>,
    #[cfg(feature = "torrent")]
    torrent_service: Arc<TorrentService>,
    scheduler: Arc<Mutex<QueueScheduler>>,
    post_processor: Arc<DownloadPostProcessor>,
    theme_registry: ThemeRegistry,
    active_tokens: Arc<Mutex<TransferRegistry>>,
    next_run_id: AtomicU64,
    snapshot_bus: Arc<SnapshotBus>,
    free_disk_cache: FreeDiskCache,
    update_status: RwLock<UpdateStatusView>,
    latest_update_result: RwLock<Option<UpdateCheckResult>>,
    update_check_in_flight: AtomicBool,
    release_catalog_in_flight: AtomicBool,
    update_install_in_flight: AtomicBool,
    update_cancel_token: Mutex<Option<CancellationToken>>,
    crawl_cancel_tokens: Mutex<HashMap<u64, Arc<AtomicBool>>>,
    force_recheck_ids: Mutex<HashSet<String>>,
    prior_crash_info: RwLock<Option<(String, String)>>,
    persist_debouncer: PersistDebouncer,
    persist_lock: Mutex<()>,
    recent_captured_urls: Mutex<HashMap<String, Instant>>,
    shutting_down: AtomicBool,
    runtime_handle: Option<tokio::runtime::Handle>,
    self_weak: OnceLock<Weak<Self>>,
}

impl AppKernel {
    /// Opens the production `AppKernel` backed by `custom_config_dir` (or `%LOCALAPPDATA%\ShihabMehediIDM`).
    pub fn open(custom_config_dir: Option<&Path>) -> MhsResult<Arc<Self>> {
        let store = Arc::new(StateStore::new(custom_config_dir)?);
        Self::with_store(store, LoopbackPolicy::Deny)
    }

    /// Initializes `AppKernel` using an explicit [`StateStore`] and [`LoopbackPolicy`].
    pub fn with_store(
        store: Arc<StateStore>,
        loopback_policy: LoopbackPolicy,
    ) -> MhsResult<Arc<Self>> {
        let runtime_handle = tokio::runtime::Handle::try_current().ok();
        Self::with_store_and_runtime(store, loopback_policy, runtime_handle)
    }

    /// Initializes `AppKernel` using an explicit [`StateStore`], [`LoopbackPolicy`], and optional Tokio runtime handle.
    pub fn with_store_and_runtime(
        store: Arc<StateStore>,
        loopback_policy: LoopbackPolicy,
        runtime_handle: Option<tokio::runtime::Handle>,
    ) -> MhsResult<Arc<Self>> {
        Self::with_store_runtime_and_updater(store, loopback_policy, runtime_handle, None)
    }

    /// Initializes `AppKernel` with an explicit [`AutoUpdater`] factory override (useful for
    /// deterministic mock-server integration tests).
    pub fn with_store_runtime_and_updater(
        store: Arc<StateStore>,
        loopback_policy: LoopbackPolicy,
        runtime_handle: Option<tokio::runtime::Handle>,
        auto_updater_override: Option<Arc<AutoUpdater>>,
    ) -> MhsResult<Arc<Self>> {
        let mut cfg = store.load_config()?;
        let items = store.load_downloads()?;
        let vault = store.vault().clone();
        let _ = vault.seal_config_in_place(&mut cfg);
        if cfg
            .complete_dialog_snooze_until_utc
            .trim()
            .eq_ignore_ascii_case("RESTART")
        {
            cfg.complete_dialog_snooze_until_utc.clear();
            let _ = store.save_config(&cfg);
        }

        let prior_crash = detect_prior_crash_marker(store.base_dir());

        let nic_manager = Arc::new(NicBindingManager::new(cfg.bound_network_adapter.clone()));
        let policy = NetworkPolicyManager::with_components_and_private_policy(
            cfg.clone(),
            nic_manager.clone(),
            loopback_policy,
            PrivateNetworkPolicy::Deny,
        );
        let download_policy = NetworkPolicyManager::with_components_and_private_policy(
            cfg.clone(),
            nic_manager.clone(),
            loopback_policy,
            PrivateNetworkPolicy::AllowRoutableLan,
        );
        let unseal_vault = vault.clone();
        let unsealer: mhs_net::SecretUnsealer = Arc::new(move |raw| {
            unseal_vault
                .unprotect(raw)
                .ok()
                .map(|p| p.expose().to_string())
        });
        policy.set_secret_unsealer(unsealer.clone());
        download_policy.set_secret_unsealer(unsealer);

        let global_limiter = create_shared_global_limiter(&cfg);
        let disk_pool = Arc::new(OverlappedDiskPool::default_pool()?);
        let relay_hub = Arc::new(BrowserRelayHub::new(disk_pool.clone()));
        let http_engine = Arc::new(DynamicSegmentEngine::with_global_limiter(
            download_policy.clone(),
            disk_pool.clone(),
            relay_hub.clone(),
            global_limiter.clone(),
        ));
        let hls_downloader = Arc::new(HlsDownloader::with_global_limiter(
            download_policy.clone(),
            global_limiter.clone(),
        ));
        let ftp_downloader = Arc::new(
            FtpDownloader::new(download_policy.clone(), disk_pool.clone())
                .with_global_limiter(global_limiter.clone()),
        );
        let youtube_resolver = Arc::new(YouTubeInnerTubeResolver::new(policy.clone()));
        let media_helpers = Arc::new(MediaHelpersManager::new(store.base_dir(), policy.clone()));
        let debrid_manager = Arc::new(DebridManager::new(policy.clone(), vault.clone()));
        let rss_manager = Arc::new(RssFeedManager::new(policy.clone()));
        let auto_updater =
            auto_updater_override.unwrap_or_else(|| Arc::new(AutoUpdater::new(policy.clone())));
        #[cfg(feature = "torrent")]
        let torrent_service = Arc::new(TorrentService::with_policy_and_limiter(
            cfg.clone(),
            policy.clone(),
            global_limiter.clone(),
        ));
        let post_processor = Arc::new(
            DownloadPostProcessor::with_global_limiter(
                download_policy.clone(),
                global_limiter.clone(),
            )
            .with_store(store.clone())
            .with_disk_pool(disk_pool.clone())
            .with_relay_hub(relay_hub.clone()),
        );

        let mut scheduler = QueueScheduler::new();
        scheduler.initialize_periodic_sync_on_startup(&cfg, &items, Utc::now());
        let _ = scheduler.sync_wake_timer(&cfg.queues, Local::now());

        let theme_registry = ThemeRegistry::new(Some(store.base_dir()));
        let free_disk_cache = FreeDiskCache::new();
        let mut update_status = UpdateStatusView {
            current_version: auto_updater.current_version(),
            ..UpdateStatusView::default()
        };
        let initial_history = load_version_history(store.base_dir());
        update_status.install_mode = auto_updater.install_mode();
        update_status.staging_bytes = std::env::current_exe()
            .ok()
            .map(|exe| measure_update_staging_bytes(&exe, store.base_dir()))
            .unwrap_or(0);
        update_status.previous_version =
            previous_switch_version(&initial_history, &update_status.current_version);
        update_status.rolled_back_mode = initial_history.rolled_back_mode;
        update_status.rollback_baseline_version =
            (!initial_history.rollback_baseline_version.trim().is_empty())
                .then(|| initial_history.rollback_baseline_version.clone());

        let kernel = Arc::new(Self {
            store,
            vault,
            config: Arc::new(RwLock::new(cfg)),
            items: Arc::new(RwLock::new(ItemStore::from_vec(items))),
            policy,
            download_policy,
            global_limiter,
            disk_pool,
            http_engine,
            hls_downloader,
            ftp_downloader,
            relay_hub,
            youtube_resolver,
            media_helpers,
            debrid_manager,
            rss_manager,
            auto_updater,
            #[cfg(feature = "torrent")]
            torrent_service,
            scheduler: Arc::new(Mutex::new(scheduler)),
            post_processor,
            theme_registry,
            active_tokens: Arc::new(Mutex::new(TransferRegistry::new())),
            next_run_id: AtomicU64::new(1),
            snapshot_bus: Arc::new(SnapshotBus::new(UiSnapshot::default())),
            free_disk_cache,
            update_status: RwLock::new(update_status),
            latest_update_result: RwLock::new(None),
            update_check_in_flight: AtomicBool::new(false),
            release_catalog_in_flight: AtomicBool::new(false),
            update_install_in_flight: AtomicBool::new(false),
            update_cancel_token: Mutex::new(None),
            crawl_cancel_tokens: Mutex::new(HashMap::new()),
            force_recheck_ids: Mutex::new(HashSet::new()),
            prior_crash_info: RwLock::new(prior_crash.clone()),
            persist_debouncer: PersistDebouncer::new(),
            persist_lock: Mutex::new(()),
            recent_captured_urls: Mutex::new(HashMap::new()),
            shutting_down: AtomicBool::new(false),
            runtime_handle,
            self_weak: OnceLock::new(),
        });

        let _ = kernel.self_weak.set(Arc::downgrade(&kernel));
        if let Some(rt) = kernel.effective_runtime_handle() {
            let _ = nic_manager.start_os_watcher();
            let mut net_rx = nic_manager.subscribe();
            let weak_k = Arc::downgrade(&kernel);
            rt.spawn(async move {
                loop {
                    match net_rx.recv().await {
                        Ok(NetworkEvent::NetworkRestored { .. }) => {
                            let Some(k) = weak_k.upgrade() else {
                                break;
                            };
                            if k.config_snapshot().auto_resume_on_network_restore {
                                let _ = k.resume_downloads_after_network_restore();
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                        _ => {}
                    }
                }
            });
        }
        if let Some((marker_path, summary)) = prior_crash {
            kernel.snapshot_bus.emit_event(UiEvent::PriorCrashDetected {
                dirty_marker_path: marker_path,
                summary,
            });
        }
        kernel.publish_snapshot_immediate();
        Ok(kernel)
    }

    pub fn take_prior_crash_info(&self) -> Option<(String, String)> {
        self.prior_crash_info
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    pub fn resume_downloads_after_network_restore(&self) -> usize {
        let ids: Vec<String> = {
            let items = self.items.read().unwrap_or_else(|e| e.into_inner());
            items
                .iter()
                .filter(|it| matches!(it.status(), DownloadStatus::Error))
                .map(|it| it.id.clone())
                .collect()
        };
        let mut resumed = 0usize;
        for id in ids {
            self.start_item_by_id(&id);
            resumed += 1;
        }
        if resumed > 0 {
            self.snapshot_bus.advance_state_epoch();
            self.publish_snapshot_immediate();
        }
        resumed
    }

    /// Returns the lock-free current [`UiSnapshot`].
    pub fn snapshot(&self) -> Arc<UiSnapshot> {
        self.snapshot_bus.load()
    }

    /// Subscribes to immediate/coalesced snapshot generation notifications (`watch::Receiver<u64>`).
    pub fn subscribe_ui_wakeup(&self) -> watch::Receiver<u64> {
        self.snapshot_bus.subscribe_watch()
    }

    /// Subscribes to lifecycle & UI wakeup events (`broadcast::Receiver<UiEvent>`).
    pub fn subscribe_events(&self) -> broadcast::Receiver<UiEvent> {
        self.snapshot_bus.subscribe_events()
    }

    /// Emits a [`UiEvent`] to all subscribers and triggers the UI wakeup hook.
    pub fn emit_ui_event(&self, event: UiEvent) {
        self.snapshot_bus.emit_event(event);
        self.snapshot_bus.trigger_wakeup();
    }

    /// Installs or clears a synchronous wakeup callback invoked whenever a new [`UiSnapshot`] is committed.
    pub fn set_snapshot_wakeup_hook(&self, hook: Option<SnapshotWakeupHook>) {
        self.snapshot_bus.set_wakeup_hook(hook);
    }

    /// Publishes a coalesced (max 60 Hz) [`UiSnapshot`] update if the 16.667 ms gate allows or schedules trailing edge.
    pub fn publish_snapshot_coalesced(&self) {
        let Some(this) = self.upgrade_self() else {
            self.snapshot_bus
                .publish_immediate_with(|| self.build_snapshot());
            return;
        };
        let rt_owned = self.effective_runtime_handle();
        self.snapshot_bus
            .publish_coalesced(move || this.build_snapshot(), rt_owned.as_ref());
    }

    /// Publishes an immediate [`UiSnapshot`] update bypassing the 60 Hz progress throttle,
    /// serialized with snapshot construction so stale snapshots cannot overwrite newer epochs.
    pub fn publish_snapshot_immediate(&self) -> u64 {
        self.snapshot_bus
            .publish_immediate_with(|| self.build_snapshot())
    }

    pub fn store(&self) -> &Arc<StateStore> {
        &self.store
    }

    pub fn vault(&self) -> &SecretsVault {
        &self.vault
    }

    pub fn policy(&self) -> &Arc<NetworkPolicyManager> {
        &self.policy
    }

    pub fn download_policy(&self) -> &Arc<NetworkPolicyManager> {
        &self.download_policy
    }

    pub fn disk_pool(&self) -> &Arc<OverlappedDiskPool> {
        &self.disk_pool
    }

    pub fn http_engine(&self) -> &Arc<DynamicSegmentEngine> {
        &self.http_engine
    }

    pub fn hls_downloader(&self) -> &Arc<HlsDownloader> {
        &self.hls_downloader
    }

    pub fn ftp_downloader(&self) -> &Arc<FtpDownloader> {
        &self.ftp_downloader
    }

    pub fn relay_hub(&self) -> &Arc<BrowserRelayHub> {
        &self.relay_hub
    }

    pub fn youtube_resolver(&self) -> &Arc<YouTubeInnerTubeResolver> {
        &self.youtube_resolver
    }

    pub fn media_helpers(&self) -> &Arc<MediaHelpersManager> {
        &self.media_helpers
    }

    pub fn debrid_manager(&self) -> &Arc<DebridManager> {
        &self.debrid_manager
    }

    pub fn rss_manager(&self) -> &Arc<RssFeedManager> {
        &self.rss_manager
    }

    pub fn auto_updater(&self) -> &Arc<AutoUpdater> {
        &self.auto_updater
    }

    /// Returns the most recent full [`UpdateCheckResult`] produced by [`Self::check_for_updates`].
    pub fn latest_update_result(&self) -> Option<UpdateCheckResult> {
        self.latest_update_result
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Marks the kernel as shutting down, publishes an immediate snapshot, and emits
    /// [`UiEvent::ShutdownRequested`] so UI/service loops exit cleanly and
    /// `RunningServices::shutdown()` can perform the sole async transfer drain via
    /// [`Self::shutdown_cleanly_async`].
    pub fn request_ui_shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        self.snapshot_bus.advance_state_epoch();
        self.publish_snapshot_immediate();
        self.snapshot_bus.emit_event(UiEvent::ShutdownRequested);
        self.snapshot_bus.trigger_wakeup();
    }

    #[cfg(feature = "torrent")]
    pub fn torrent_service(&self) -> &Arc<TorrentService> {
        &self.torrent_service
    }

    pub fn theme_registry(&self) -> &ThemeRegistry {
        &self.theme_registry
    }

    /// Returns a cloned snapshot of the active [`AppConfig`].
    pub fn config_snapshot(&self) -> AppConfig {
        self.config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Returns a cloned snapshot of all [`DownloadItem`] entries.
    pub fn items_snapshot(&self) -> Vec<DownloadItem> {
        self.items
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone_vec()
    }

    /// Resolves the active [`ThemePreset`] from [`ThemeRegistry`] matching `cfg.theme_name`.
    pub fn active_theme(&self) -> ThemePreset {
        let name = self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .theme_name
            .clone();
        self.theme_registry.resolve(&name)
    }

    /// Executes an [`EngineCommand`] on the central command bus.
    pub fn dispatch(&self, cmd: EngineCommand) -> MhsResult<CommandOutcome> {
        match cmd {
            EngineCommand::AddDownload(req) => {
                let added = self.add_capture(*req)?;
                Ok(CommandOutcome::Added(Box::new(added)))
            }
            EngineCommand::AddBatch(req) => {
                let added = self.add_batch(*req)?;
                Ok(CommandOutcome::AddedBatch(added))
            }
            EngineCommand::ProbeCaptureUrl {
                request_id,
                url,
                referer,
                cookies,
                user_agent,
                origin,
                omit_cookies,
            } => {
                self.spawn_capture_probe(
                    request_id,
                    url,
                    referer,
                    cookies,
                    user_agent,
                    origin,
                    omit_cookies,
                );
                Ok(CommandOutcome::None)
            }
            EngineCommand::RequestShowProgressPopup { id } => {
                self.snapshot_bus
                    .emit_event(UiEvent::ProgressPopupRequested { id });
                self.snapshot_bus.trigger_wakeup();
                Ok(CommandOutcome::None)
            }
            EngineCommand::Pause { target } => {
                let count = self.pause(&target)?;
                Ok(CommandOutcome::AffectedCount(count))
            }
            EngineCommand::Resume { target } => {
                let count = self.resume(&target)?;
                Ok(CommandOutcome::AffectedCount(count))
            }
            EngineCommand::Remove { id, delete_file } => {
                let count = self.remove(&id, delete_file)?;
                Ok(CommandOutcome::AffectedCount(count))
            }
            EngineCommand::StartQueue { queue_name } => {
                let started = self.start_queue(&queue_name)?;
                Ok(CommandOutcome::StartedItems(started))
            }
            EngineCommand::StopQueue { queue_name } => {
                let paused = self.stop_queue(&queue_name)?;
                Ok(CommandOutcome::PausedItems(paused))
            }
            EngineCommand::SetGlobalSpeedLimit {
                enabled,
                limit_kbps,
            } => {
                self.set_global_speed_limit(enabled, limit_kbps)?;
                Ok(CommandOutcome::None)
            }
            EngineCommand::UpdateConfig(cfg) => {
                self.update_config(*cfg)?;
                Ok(CommandOutcome::None)
            }
            EngineCommand::ToggleIntegration => {
                let enabled = self.toggle_integration()?;
                Ok(CommandOutcome::IntegrationEnabled(enabled))
            }
            EngineCommand::TriggerUpdateCheck => {
                self.snapshot_bus.emit_event(UiEvent::UpdateCheckRequested);
                Ok(CommandOutcome::None)
            }
            EngineCommand::CheckForUpdates { force } => {
                if let (Some(rt), Some(kernel)) =
                    (self.effective_runtime_handle(), self.upgrade_self())
                {
                    if self
                        .update_check_in_flight
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        rt.spawn(async move {
                            let _guard = AtomicFlagResetGuard(&kernel.update_check_in_flight);
                            let _ = kernel.check_for_updates(force).await;
                        });
                    }
                } else {
                    self.snapshot_bus.emit_event(UiEvent::UpdateCheckRequested);
                }
                Ok(CommandOutcome::None)
            }
            EngineCommand::ApplyVerifiedUpdate => {
                let (Some(rt), Some(kernel)) =
                    (self.effective_runtime_handle(), self.upgrade_self())
                else {
                    return Err(MhsError::Internal(
                        "background runtime unavailable for update installation".into(),
                    ));
                };
                if self
                    .update_install_in_flight
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    rt.spawn(async move {
                        let _guard = AtomicFlagResetGuard(&kernel.update_install_in_flight);
                        let _ = kernel.apply_verified_update_async().await;
                    });
                }
                Ok(CommandOutcome::None)
            }
            EngineCommand::FetchReleaseCatalog {
                include_prereleases,
            } => {
                if let (Some(rt), Some(kernel)) =
                    (self.effective_runtime_handle(), self.upgrade_self())
                    && self
                        .release_catalog_in_flight
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    rt.spawn(async move {
                        let _guard = AtomicFlagResetGuard(&kernel.release_catalog_in_flight);
                        let _ = kernel
                            .fetch_release_catalog_async(include_prereleases)
                            .await;
                    });
                }
                Ok(CommandOutcome::None)
            }
            EngineCommand::SwitchToVersion {
                tag_name,
                allow_reinstall,
            } => {
                let (Some(rt), Some(kernel)) =
                    (self.effective_runtime_handle(), self.upgrade_self())
                else {
                    return Err(MhsError::Internal(
                        "background runtime unavailable for version switch".into(),
                    ));
                };
                if self
                    .update_install_in_flight
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    rt.spawn(async move {
                        let _guard = AtomicFlagResetGuard(&kernel.update_install_in_flight);
                        let _ = kernel
                            .switch_to_version_async(&tag_name, allow_reinstall)
                            .await;
                    });
                }
                Ok(CommandOutcome::None)
            }
            EngineCommand::CleanUpdateStaging => {
                let _ = self.clean_update_staging();
                Ok(CommandOutcome::None)
            }
            EngineCommand::ShowMainWindow => {
                self.snapshot_bus
                    .emit_event(UiEvent::ShowMainWindowRequested);
                Ok(CommandOutcome::None)
            }
            EngineCommand::OpenUpdater => {
                self.snapshot_bus.emit_event(UiEvent::OpenUpdaterRequested);
                Ok(CommandOutcome::None)
            }
            EngineCommand::Shutdown => {
                self.request_ui_shutdown();
                Ok(CommandOutcome::None)
            }
            EngineCommand::UpdateDownloadProperties {
                id,
                url,
                file_name,
                save_directory,
                category_name,
                queue_name,
                referer,
                description,
                auth_user,
                auth_password,
                archive_password,
                expected_checksum,
                deferred_rename_target,
                max_connections,
                auto_extract,
                bypass_debrid,
                open_when_complete,
                exit_app_on_complete,
            } => {
                let mut found = false;
                {
                    let mut items = self.items.write().unwrap_or_else(|e| e.into_inner());
                    if let Some(it) = items.get_mut(&id) {
                        found = true;
                        if let Some(u) = url.filter(|s| !s.trim().is_empty()) {
                            it.url = u.trim().to_string();
                        }
                        if let Some(f) = file_name.filter(|s| !s.trim().is_empty()) {
                            it.file_name = sanitize_file_name(&f);
                        }
                        if let Some(sd) = save_directory
                            && let Some(norm) =
                                normalize_safe_capture_save_directory(&sd, self.store.base_dir())
                        {
                            it.save_directory = norm;
                        }
                        if let Some(cat) = category_name.filter(|s| !s.trim().is_empty()) {
                            it.category_name = cat;
                        }
                        if let Some(q) = queue_name {
                            it.queue_name = if q.trim().is_empty() {
                                String::new()
                            } else {
                                resolve_canonical_queue_name(&q)
                            };
                        }
                        if let Some(r) = referer {
                            it.referer = r;
                        }
                        if let Some(d) = description {
                            it.description = d;
                        }
                        if let Some(u) = auth_user {
                            it.auth_user = u;
                        }
                        if let Some(pw) = auth_password {
                            it.auth_password = SecretString::new_plain(pw);
                        }
                        if let Some(apw) = archive_password {
                            it.archive_password = SecretString::new_plain(apw);
                        }
                        if let Some(ck) = expected_checksum {
                            it.expected_checksum = ck;
                        }
                        if let Some(dr) = deferred_rename_target {
                            it.deferred_rename_target = dr.trim().to_string();
                        }
                        if let Some(mc) = max_connections.filter(|&v| v > 0) {
                            it.max_connections = mc;
                        }
                        if let Some(ae) = auto_extract {
                            it.auto_extract = ae;
                        }
                        if let Some(bd) = bypass_debrid {
                            it.bypass_debrid = bd;
                        }
                        if let Some(owc) = open_when_complete {
                            it.open_when_complete = owc;
                        }
                        if let Some(eoc) = exit_app_on_complete {
                            it.exit_app_on_complete = eoc;
                        }
                        let _ = self.vault.seal_download_in_place(it);
                    }
                }
                if !found {
                    return Err(MhsError::NotFound(format!("download not found: {id}")));
                }
                self.snapshot_bus.advance_state_epoch();
                self.schedule_downloads_save();
                self.publish_snapshot_immediate();
                Ok(CommandOutcome::AffectedCount(1))
            }
            EngineCommand::RefreshDownloadAddress {
                id,
                new_url,
                new_referer,
                new_cookies,
                resume_now,
            } => {
                let trimmed = new_url.trim();
                let _ = validate_external_uri(trimmed, true)?;
                let mut found = false;
                {
                    let mut items = self.items.write().unwrap_or_else(|e| e.into_inner());
                    if let Some(it) = items.get_mut(&id) {
                        found = true;
                        it.url = trimmed.to_string();
                        if let Some(r) = new_referer {
                            it.referer = r;
                        }
                        if let Some(c) = new_cookies {
                            it.cookies = SecretString::new_plain(c);
                            let _ = self.vault.seal_download_in_place(it);
                        }
                        if it.status() == DownloadStatus::WaitingRefresh
                            || it.status() == DownloadStatus::Error
                        {
                            it.set_status(DownloadStatus::Paused, "Address refreshed");
                        }
                    }
                }
                if !found {
                    return Err(MhsError::NotFound(format!("download not found: {id}")));
                }
                self.snapshot_bus.advance_state_epoch();
                self.schedule_downloads_save();
                self.publish_snapshot_immediate();
                if resume_now {
                    self.start_item_by_id(&id);
                }
                Ok(CommandOutcome::AffectedCount(1))
            }
            EngineCommand::SetItemSpeedLimit {
                id,
                enabled,
                limit_kbps,
            } => {
                let clamped = limit_kbps.clamp(1, 1_000_000);
                let mut found = false;
                {
                    let mut items = self.items.write().unwrap_or_else(|e| e.into_inner());
                    if let Some(it) = items.get_mut(&id) {
                        found = true;
                        it.use_item_speed_limit = enabled;
                        if limit_kbps > 0 {
                            it.item_speed_limit_kb = clamped;
                        }
                    }
                }
                if !found {
                    return Err(MhsError::NotFound(format!("download not found: {id}")));
                }
                #[cfg(feature = "torrent")]
                {
                    let eff = if enabled { clamped as u64 } else { 0 };
                    self.torrent_service.set_session_speed_limit_kbps(&id, eff);
                }
                self.snapshot_bus.advance_state_epoch();
                self.schedule_downloads_save();
                self.publish_snapshot_immediate();
                Ok(CommandOutcome::AffectedCount(1))
            }
            EngineCommand::UpdateItemCompletionOptions {
                id,
                open_when_complete,
                show_complete_dialog,
                exit_app_on_complete,
                auto_extract,
            } => {
                let mut found = false;
                {
                    let mut items = self.items.write().unwrap_or_else(|e| e.into_inner());
                    if let Some(it) = items.get_mut(&id) {
                        found = true;
                        if let Some(v) = open_when_complete {
                            it.open_when_complete = v;
                        }
                        if let Some(v) = show_complete_dialog {
                            it.show_complete_dialog = v;
                        }
                        if let Some(v) = exit_app_on_complete {
                            it.exit_app_on_complete = v;
                        }
                        if let Some(v) = auto_extract {
                            it.auto_extract = v;
                        }
                    }
                }
                if !found {
                    return Err(MhsError::NotFound(format!("download not found: {id}")));
                }
                self.snapshot_bus.advance_state_epoch();
                self.schedule_downloads_save();
                self.publish_snapshot_immediate();
                Ok(CommandOutcome::AffectedCount(1))
            }
            EngineCommand::StopLiveRecording { target } => {
                let count = self.request_live_stream_stop(&target)?;
                Ok(CommandOutcome::AffectedCount(count))
            }
            EngineCommand::MoveQueueItemOrder { id, delta } => {
                let moved = self.move_queue_item_order(&id, delta);
                Ok(CommandOutcome::AffectedCount(usize::from(moved)))
            }
            EngineCommand::AssignQueue { id, queue_name } => {
                let mut found = false;
                {
                    let mut items = self.items.write().unwrap_or_else(|e| e.into_inner());
                    if let Some(it) = items.get_mut(&id) {
                        found = true;
                        it.queue_name = if queue_name.trim().is_empty() {
                            String::new()
                        } else {
                            resolve_canonical_queue_name(&queue_name)
                        };
                    }
                }
                if !found {
                    return Err(MhsError::NotFound(format!("download not found: {id}")));
                }
                self.snapshot_bus.advance_state_epoch();
                self.schedule_downloads_save();
                self.publish_snapshot_immediate();
                Ok(CommandOutcome::AffectedCount(1))
            }
            EngineCommand::RedownloadInPlace { id } => {
                let _ = self.pause(&id);
                let mut found = false;
                {
                    let mut items = self.items.write().unwrap_or_else(|e| e.into_inner());
                    if let Some(it) = items.get_mut(&id) {
                        found = true;
                        if !it.part_file_path.trim().is_empty() {
                            let p = Path::new(it.part_file_path.trim());
                            if p.is_file() && !has_reparse_point_in_path(p) {
                                let _ = std::fs::remove_file(p);
                            }
                        }
                        it.part_file_path.clear();
                        it.segments.clear();
                        it.downloaded_bytes = 0;
                        it.sha256_hex.clear();
                        it.computed_checksum.clear();
                        it.checksum_status.clear();
                        it.etag.clear();
                        it.etag_host.clear();
                        it.set_status(DownloadStatus::Queued, "Queued");
                    }
                }
                if !found {
                    return Err(MhsError::NotFound(format!("download not found: {id}")));
                }
                self.snapshot_bus.advance_state_epoch();
                self.schedule_downloads_save();
                self.publish_snapshot_immediate();
                self.start_item_by_id(&id);
                Ok(CommandOutcome::AffectedCount(1))
            }
            EngineCommand::ForceRecheckTorrent { id } => {
                let _ = self.pause(&id);
                {
                    let mut set = self
                        .force_recheck_ids
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    set.insert(id.clone());
                }
                self.start_item_by_id(&id);
                Ok(CommandOutcome::AffectedCount(1))
            }
            EngineCommand::CreateTorrent {
                request_id,
                source_path,
                output_path,
                trackers,
                web_seeds,
                is_private,
                piece_length,
                comment,
            } => {
                self.spawn_create_torrent(
                    request_id,
                    source_path,
                    output_path,
                    trackers,
                    web_seeds,
                    is_private,
                    piece_length,
                    comment,
                );
                Ok(CommandOutcome::None)
            }
            EngineCommand::CrawlSite {
                request_id,
                start_url,
                max_depth,
                same_domain_only,
                preset_index,
                custom_regex,
            } => {
                self.spawn_site_crawl(
                    request_id,
                    start_url,
                    max_depth,
                    same_domain_only,
                    preset_index,
                    custom_regex,
                );
                Ok(CommandOutcome::None)
            }
            EngineCommand::CancelSiteCrawl { request_id } => {
                let guard = self
                    .crawl_cancel_tokens
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(flag) = guard.get(&request_id) {
                    flag.store(true, Ordering::Release);
                }
                Ok(CommandOutcome::None)
            }
            EngineCommand::FetchRssFeed {
                request_id,
                feed_url,
            } => {
                self.spawn_fetch_rss_feed(request_id, feed_url);
                Ok(CommandOutcome::None)
            }
            EngineCommand::ProbeMedia {
                request_id,
                url,
                is_playlist,
            } => {
                self.spawn_probe_media(request_id, url, is_playlist);
                Ok(CommandOutcome::None)
            }
            EngineCommand::InstallMediaHelper { request_id, tool } => {
                self.spawn_install_media_helper(request_id, tool);
                Ok(CommandOutcome::None)
            }
            EngineCommand::ExtractArchive {
                request_id,
                archive_path,
                dest_dir,
                subfolder_mode,
                password,
                delete_archive,
            } => {
                self.spawn_extract_archive(
                    request_id,
                    archive_path,
                    dest_dir,
                    subfolder_mode,
                    password,
                    delete_archive,
                );
                Ok(CommandOutcome::None)
            }
            EngineCommand::CancelUpdate => {
                if let Some(tok) = self
                    .update_cancel_token
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                {
                    tok.cancel();
                }
                {
                    let mut st = self
                        .update_status
                        .write()
                        .unwrap_or_else(|e| e.into_inner());
                    st.checking = false;
                    st.install_state = UpdateInstallState::Idle;
                    st.last_error = None;
                    st.target_version = None;
                    st.target_direction = None;
                }
                self.snapshot_bus.advance_state_epoch();
                self.publish_snapshot_immediate();
                Ok(CommandOutcome::None)
            }
            EngineCommand::RegisterNativeHost {
                request_id,
                extension_id,
            } => {
                let res = self.register_native_host_for_current_user(extension_id.as_deref());
                match res {
                    Ok(msg) => {
                        self.snapshot_bus.emit_event(UiEvent::NativeHostRegistered {
                            request_id,
                            ok: true,
                            message: msg,
                        });
                    }
                    Err(err) => {
                        self.snapshot_bus.emit_event(UiEvent::NativeHostRegistered {
                            request_id,
                            ok: false,
                            message: err.to_string(),
                        });
                    }
                }
                self.snapshot_bus.trigger_wakeup();
                Ok(CommandOutcome::None)
            }
            EngineCommand::RestartBridge => {
                self.snapshot_bus
                    .emit_event(UiEvent::BridgeRestartRequested);
                Ok(CommandOutcome::None)
            }
            EngineCommand::VerifyDebridAccount {
                request_id,
                provider,
                api_token,
            } => {
                self.spawn_verify_debrid_account(request_id, provider, api_token);
                Ok(CommandOutcome::None)
            }
            EngineCommand::ForgetAllSignIns => {
                self.forget_all_sign_ins()?;
                Ok(CommandOutcome::None)
            }
            EngineCommand::ResetSkippedVersion => {
                let _ = self.modify_config(|cfg| {
                    cfg.skipped_update_version.clear();
                });
                let data_dir = self.store.base_dir();
                let mut history = load_version_history(data_dir);
                let changed = !history.rollback_notified_version.is_empty()
                    || !history.last_update_notification_utc.is_empty()
                    || !history.last_notified_version.is_empty();
                if changed {
                    history.rollback_notified_version.clear();
                    history.last_update_notification_utc.clear();
                    history.last_notified_version.clear();
                    let _ = save_version_history(data_dir, &history);
                }
                self.hydrate_update_status_from_disk(std::env::current_exe().ok().as_deref());
                Ok(CommandOutcome::None)
            }
            EngineCommand::RunNetworkDiagnostics { request_id } => {
                self.spawn_network_diagnostics(request_id);
                Ok(CommandOutcome::None)
            }
            EngineCommand::RunSpeedTest { request_id } => {
                self.spawn_speed_test(request_id);
                Ok(CommandOutcome::None)
            }
            EngineCommand::ProbeBatchSizes { request_id, urls } => {
                self.spawn_probe_batch_sizes(request_id, urls);
                Ok(CommandOutcome::None)
            }
            EngineCommand::PreviewSound { wav_path, is_error } => {
                let _ = preview_sound(wav_path.as_deref(), is_error);
                Ok(CommandOutcome::None)
            }
            EngineCommand::ExecuteQueueCompletionActions(actions) => {
                self.snapshot_bus
                    .emit_event(UiEvent::QueueCompletionConfirmed(actions));
                Ok(CommandOutcome::None)
            }
        }
    }

    /// Validates, normalizes, persists, and optionally starts a single captured download.
    pub fn add_capture(&self, req: AddDownloadRequest) -> MhsResult<DownloadRowView> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(MhsError::Cancelled);
        }

        let raw_url = req.url.trim();
        let local_torrent = try_validate_local_torrent_file_path(raw_url);
        let validated_url = if let Some(ref tor_path) = local_torrent {
            tor_path.clone()
        } else {
            let parsed = validate_external_uri(raw_url, true)?;
            let scheme = parsed.scheme();
            if !(scheme.eq_ignore_ascii_case("http")
                || scheme.eq_ignore_ascii_case("https")
                || scheme.eq_ignore_ascii_case("ftp")
                || scheme.eq_ignore_ascii_case("ftps")
                || scheme.eq_ignore_ascii_case("magnet"))
            {
                return Err(MhsError::InvalidUrl(format!(
                    "unsupported download URL scheme: {scheme}"
                )));
            }
            raw_url.to_string()
        };

        let validated_audio_url = match req.audio_url.as_deref().map(str::trim) {
            Some(raw_audio) if !raw_audio.is_empty() => {
                let parsed_audio = validate_external_uri(raw_audio, false)?;
                let audio_scheme = parsed_audio.scheme();
                if !(audio_scheme.eq_ignore_ascii_case("http")
                    || audio_scheme.eq_ignore_ascii_case("https"))
                {
                    return Err(MhsError::InvalidUrl(format!(
                        "unsupported companion audio URL scheme: {audio_scheme}"
                    )));
                }
                Some(raw_audio.to_string())
            }
            _ => None,
        };

        let cfg = self.config_snapshot();
        let mut item = DownloadItem {
            url: validated_url.clone(),
            ..Default::default()
        };

        let kind_lower = req
            .kind
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let is_local_torrent = local_torrent.is_some();
        let is_magnet_or_torrent = is_local_torrent
            || kind_lower == "torrent"
            || is_magnet_or_torrent_input(&validated_url);

        let initial_name = match req.file_name.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => sanitize_file_name(name),
            _ if is_local_torrent => Path::new(&validated_url)
                .file_name()
                .and_then(|s| s.to_str())
                .map(sanitize_file_name)
                .unwrap_or_else(|| "download.torrent".to_string()),
            _ if validated_url
                .get(..7)
                .is_some_and(|p| p.eq_ignore_ascii_case("magnet:")) =>
            {
                "magnet_download.torrent".to_string()
            }
            _ => extract_filename_from_url(&validated_url),
        };
        item.file_name = initial_name;

        if kind_lower == "ytdlp" || kind_lower == "video" || kind_lower == "playlist" {
            item.is_ytdlp_job = true;
            item.ytdlp_format_selector = req.format_selector.clone().unwrap_or_default();
            if req.audio_only {
                item.extra.insert(
                    "ShihabAudioOnlyExtract".to_string(),
                    serde_json::Value::Bool(true),
                );
            }
        } else if kind_lower == "gallery" {
            item.is_gallery_job = true;
        } else if is_magnet_or_torrent {
            item.is_torrent = true;
            item.torrent_magnet_or_path = validated_url.clone();
            item.torrent_keep_seeding =
                req.keep_seeding.unwrap_or(cfg.torrent_keep_seeding_default);
            item.torrent_sequential = req.sequential.unwrap_or(cfg.torrent_sequential_default);
            item.torrent_create_subfolder = req.create_subfolder.unwrap_or(true);
            item.selected_torrent_files = req.selected_torrent_files.clone();
        }

        if req
            .mime_type
            .as_deref()
            .is_some_and(|m| contains_ascii_ci(m, "mpegurl"))
            || contains_ascii_ci(&validated_url, ".m3u8")
        {
            item.is_hls_stream = true;
        }

        let cat_probe_name = if item.is_torrent {
            "download.torrent"
        } else {
            &item.file_name
        };
        let resolved_cat = resolve_category_for_file(&cfg, cat_probe_name, self.store.base_dir());
        item.category_name = req
            .category
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| resolved_cat.name.clone());

        let safe_save_dir = req
            .save_directory
            .as_deref()
            .and_then(|d| normalize_safe_capture_save_directory(d, self.store.base_dir()));
        let explicit_save_dir_for_remember = safe_save_dir.clone();
        let effective_save_dir = safe_save_dir
            .or_else(|| {
                let df = resolved_cat.default_folder.trim();
                if df.is_empty() {
                    None
                } else {
                    Some(df.to_string())
                }
            })
            .unwrap_or_else(|| {
                default_downloads_root(self.store.base_dir())
                    .to_string_lossy()
                    .into_owned()
            });
        item.save_directory = effective_save_dir.clone();

        if let Some(chosen_dir) = explicit_save_dir_for_remember
            && resolved_cat.remember_last_save_path
            && !chosen_dir.eq_ignore_ascii_case(resolved_cat.default_folder.trim())
        {
            let target_cat_name = item.category_name.clone();
            let _ = self.modify_config(|live_cfg| {
                if let Some(cat) = live_cfg
                    .categories
                    .iter_mut()
                    .find(|c| c.name.eq_ignore_ascii_case(&target_cat_name))
                    && cat.remember_last_save_path
                {
                    cat.default_folder = chosen_dir;
                }
            });
        }

        if !item.is_torrent && cfg.duplicate_file_mode != 1 {
            item.file_name =
                ensure_unique_filename_in_dir(Path::new(&item.save_directory), &item.file_name);
        }

        if let Some(ref q) = req.queue
            && !q.trim().is_empty()
        {
            item.queue_name = resolve_canonical_queue_name(q);
        } else if !req.start_immediately {
            item.queue_name = MAIN_QUEUE_NAME.to_string();
        }

        if let Some(sz) = req.file_size
            && sz >= 0
        {
            item.total_bytes = sz;
        }
        if let Some(resume) = req.resume_supported {
            item.resume_supported = resume;
        }
        if let Some(ref r) = req.referer {
            item.referer = r.clone();
        }
        if let Some(ref ua) = req.user_agent
            && !ua.trim().is_empty()
        {
            item.user_agent = ua.clone();
        }
        if let Some(ref origin) = req.origin {
            item.origin_header = origin.clone();
        }
        item.omit_cookies = req.omit_cookies;
        if let Some(audio_url) = validated_audio_url {
            item.audio_companion_url = audio_url;
        }
        if let Some(audio_sz) = req.audio_size {
            item.audio_companion_bytes = audio_sz;
        }
        item.source_tab_id = req.tab_id;
        if let Some(ref ql) = req.quality_label {
            item.quality_label = ql.clone();
        }
        if let Some(ref cksum) = req.expected_checksum {
            item.expected_checksum = cksum.clone();
        }
        if let Some(ref def_ren) = req.deferred_rename {
            item.deferred_rename_target = def_ren.trim().to_string();
        }
        item.is_private_incognito = req.incognito;
        item.exit_app_on_complete = req.exit_when_done;
        item.auto_extract = req.auto_extract.unwrap_or(cfg.auto_extract_archives);
        if let Some(ref desc) = req.description {
            item.description = desc.clone();
        }
        item.bypass_debrid = req.bypass_debrid;
        item.use_debrid_for_torrent = req.use_debrid_for_torrent;
        if let Some(ref sub_langs) = req.subtitle_languages {
            item.subtitle_languages = sub_langs.clone();
        }
        item.embed_subtitles = req.embed_subtitles;
        item.embed_chapters = req.embed_chapters;
        if let Some(ref afmt) = req.audio_extract_format
            && !afmt.trim().is_empty()
        {
            item.audio_extract_format = afmt.trim().to_string();
        }
        if let Some(ref proxy_ov) = req.proxy_override
            && !proxy_ov.trim().is_empty()
        {
            item.extra.insert(
                "ShihabProxyOverride".to_string(),
                serde_json::Value::String(proxy_ov.trim().to_string()),
            );
        }
        if let Some(conns) = req.max_connections
            && conns > 0
        {
            item.max_connections = conns;
        } else {
            item.max_connections = cfg.default_max_connections.max(1);
        }
        if let Some(limit_kb) = req.limit_kb
            && limit_kb > 0
        {
            item.use_item_speed_limit = true;
            item.item_speed_limit_kb = limit_kb.min(1_000_000);
        }
        if let Some(ref user) = req.auth_user {
            item.auth_user = user.clone();
        }
        if let Some(ref c) = req.cookies
            && !c.is_empty()
        {
            item.cookies = SecretString::new_plain(c.clone());
        }
        if let Some(ref pw) = req.auth_password
            && !pw.is_empty()
        {
            item.auth_password = SecretString::new_plain(pw.clone());
        }
        if let Some(ref apw) = req.archive_password
            && !apw.is_empty()
        {
            item.archive_password = SecretString::new_plain(apw.clone());
        }
        if let Some(ref pb) = req.post_body
            && !pb.is_empty()
        {
            item.post_body = SecretString::new_plain(pb.clone());
        }
        let _ = self.vault.seal_download_in_place(&mut item);

        item.set_status(DownloadStatus::Queued, "Queued");
        let item_id = item.id.clone();

        {
            let mut list = self.items.write().unwrap_or_else(|e| e.into_inner());
            list.insert_front(item.clone());
        }

        self.snapshot_bus.advance_state_epoch();
        if !item.is_private_incognito || cfg.keep_private_downloads {
            self.schedule_downloads_save();
        }
        self.publish_snapshot_immediate();

        if req.start_immediately {
            self.start_item_by_id(&item_id);
        }
        if req.open_progress_popup && !req.silent_mode && cfg.show_download_progress_dialog {
            self.snapshot_bus
                .emit_event(UiEvent::ProgressPopupRequested {
                    id: item_id.clone(),
                });
            self.snapshot_bus.trigger_wakeup();
        }

        let view = self
            .items
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&item_id)
            .map(|it| self.project_row(it, None))
            .unwrap_or_else(|| self.project_row(&item, None));
        Ok(view)
    }

    /// Evaluates an interactive or silent browser extension capture request.
    ///
    /// - Enforces a 4.0-second deduplication window on identical normalized URLs.
    /// - `addToQueueOnly` (`!start_immediately`) assigns `"Main Download Queue"` and enqueues without a popup.
    /// - `silent_mode` or `!cfg.show_start_download_dialog` starts/enqueues immediately (opening a
    ///   progress popup only if `!silent_mode && cfg.show_download_progress_dialog`).
    /// - Interactive browser captures emit [`UiEvent::CaptureDialogRequested`] and wake the GUI,
    ///   returning `Ok(None)` until the user confirms `"Start Download"` or `"Download Later"`.
    pub fn request_browser_capture(
        &self,
        mut req: AddDownloadRequest,
    ) -> MhsResult<Option<String>> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(MhsError::Cancelled);
        }

        let raw_url = req.url.trim();
        let local_torrent = try_validate_local_torrent_file_path(raw_url);
        let validated_url = if let Some(ref tor_path) = local_torrent {
            tor_path.clone()
        } else {
            let parsed = validate_external_uri(raw_url, true)?;
            let scheme = parsed.scheme();
            if !(scheme.eq_ignore_ascii_case("http")
                || scheme.eq_ignore_ascii_case("https")
                || scheme.eq_ignore_ascii_case("ftp")
                || scheme.eq_ignore_ascii_case("ftps")
                || scheme.eq_ignore_ascii_case("magnet"))
            {
                return Err(MhsError::InvalidUrl(format!(
                    "unsupported download URL scheme: {scheme}"
                )));
            }
            raw_url.to_string()
        };
        req.url = validated_url.clone();

        {
            let now = Instant::now();
            let mut guard = self
                .recent_captured_urls
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.retain(|_, ts| now.saturating_duration_since(*ts) <= Duration::from_secs(10));
            if let Some(&prev) = guard.get(&validated_url)
                && now.saturating_duration_since(prev) < Duration::from_secs(4)
            {
                return Ok(None);
            }
            guard.insert(validated_url, now);
        }

        let cfg = self.config_snapshot();
        if !req.start_immediately {
            req.queue = Some(MAIN_QUEUE_NAME.to_string());
            req.open_progress_popup = false;
            let view = self.add_capture(req)?;
            return Ok(Some(view.id));
        }

        if req.silent_mode || !cfg.show_start_download_dialog {
            req.open_progress_popup = cfg.show_download_progress_dialog && !req.silent_mode;
            let view = self.add_capture(req)?;
            return Ok(Some(view.id));
        }

        self.snapshot_bus
            .emit_event(UiEvent::CaptureDialogRequested(Box::new(req)));
        self.snapshot_bus.trigger_wakeup();
        Ok(None)
    }

    /// Requests the standalone "Download All Links" batch capture dialog for non-empty link batches.
    pub fn request_browser_batch_capture(&self, req: BatchCaptureRequest) {
        if req.links.is_empty() || self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        self.snapshot_bus
            .emit_event(UiEvent::BatchCaptureDialogRequested(Box::new(req)));
        self.snapshot_bus.trigger_wakeup();
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_capture_probe(
        &self,
        request_id: u64,
        url: String,
        referer: String,
        cookies: String,
        user_agent: String,
        origin: String,
        omit_cookies: bool,
    ) {
        let Some(rt) = self.effective_runtime_handle() else {
            self.snapshot_bus.emit_event(UiEvent::ProbeUrlResult {
                request_id,
                total_bytes: -1,
                resume_supported: false,
                suggested_file_name: None,
                error: Some("background runtime unavailable".to_string()),
            });
            self.snapshot_bus.trigger_wakeup();
            return;
        };
        let Some(kernel) = self.upgrade_self() else {
            return;
        };

        rt.spawn(async move {
            let trimmed = url.trim().to_string();
            let policy = kernel.download_policy.clone();
            let result_event = match tokio::time::timeout(Duration::from_secs(8), async move {
                let Ok(parsed) = validate_external_uri(&trimmed, true) else {
                    return UiEvent::ProbeUrlResult {
                        request_id,
                        total_bytes: -1,
                        resume_supported: false,
                        suggested_file_name: None,
                        error: Some("Unsupported or invalid URL".to_string()),
                    };
                };
                let scheme = parsed.scheme().to_ascii_lowercase();
                if scheme != "http" && scheme != "https" {
                    return UiEvent::ProbeUrlResult {
                        request_id,
                        total_bytes: -1,
                        resume_supported: false,
                        suggested_file_name: None,
                        error: Some(format!("HTTP probe not applicable to {scheme}://")),
                    };
                }

                let (probe_url, query_clen) = if is_googlevideo_url(&trimmed) {
                    sanitize_googlevideo_url(&trimmed)
                } else {
                    (sanitize_media_cdn_url(&trimmed), None)
                };

                let mut spec = HttpRequestSpec::probe_get(probe_url);
                spec.omit_cookies = omit_cookies;
                if !omit_cookies && !cookies.trim().is_empty() {
                    spec.cookies = Some(cookies);
                }
                if !referer.trim().is_empty() {
                    spec.referer = Some(referer);
                }
                if !user_agent.trim().is_empty() {
                    spec.user_agent = Some(user_agent);
                }
                if !origin.trim().is_empty() {
                    spec.origin = Some(origin);
                }

                let client = MhsHttpClient::new(policy);
                match client.probe_url_with_spec(spec).await {
                    Ok(meta) if meta.success => {
                        let clen_fallback =
                            query_clen.and_then(|v| i64::try_from(v).ok()).unwrap_or(-1);
                        let total_bytes = if meta.content_length > 0 {
                            meta.content_length
                        } else {
                            clen_fallback
                        };
                        let suggested = (!meta.suggested_file_name.trim().is_empty()
                            && meta.suggested_file_name != "download.bin")
                            .then_some(meta.suggested_file_name);
                        UiEvent::ProbeUrlResult {
                            request_id,
                            total_bytes,
                            resume_supported: meta.accepts_ranges,
                            suggested_file_name: suggested,
                            error: None,
                        }
                    }
                    Ok(meta) => UiEvent::ProbeUrlResult {
                        request_id,
                        total_bytes: query_clen.and_then(|v| i64::try_from(v).ok()).unwrap_or(-1),
                        resume_supported: false,
                        suggested_file_name: None,
                        error: meta
                            .error_message
                            .or_else(|| Some("HTTP probe failed".to_string())),
                    },
                    Err(err) => UiEvent::ProbeUrlResult {
                        request_id,
                        total_bytes: query_clen.and_then(|v| i64::try_from(v).ok()).unwrap_or(-1),
                        resume_supported: false,
                        suggested_file_name: None,
                        error: Some(err.to_string()),
                    },
                }
            })
            .await
            {
                Ok(ev) => ev,
                Err(_) => UiEvent::ProbeUrlResult {
                    request_id,
                    total_bytes: -1,
                    resume_supported: false,
                    suggested_file_name: None,
                    error: Some("Probe timed out after 8s".to_string()),
                },
            };

            kernel.snapshot_bus.emit_event(result_event);
            kernel.snapshot_bus.trigger_wakeup();
        });
    }

    /// Validates and enqueues a batch of captured page links.
    ///
    /// Scopes `req.cookies` strictly to links that are same-origin or same-site HTTPS with
    /// `req.page_url` (never downgrading `https -> http` or leaking cookies to third-party hosts),
    /// and propagates `req.incognito` to every created download item (HIGH-02 / AUD-P2-03 / HIGH-04).
    pub fn add_batch(&self, req: BatchCaptureRequest) -> MhsResult<Vec<DownloadRowView>> {
        let parsed_page_url = Url::parse(req.page_url.trim()).ok();
        let mut added = Vec::new();
        for link in req.links {
            let trimmed = link.url.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(parsed) = validate_external_uri(trimmed, true) else {
                continue;
            };
            let scheme = parsed.scheme();
            if !(scheme.eq_ignore_ascii_case("http")
                || scheme.eq_ignore_ascii_case("https")
                || scheme.eq_ignore_ascii_case("ftp")
                || scheme.eq_ignore_ascii_case("ftps")
                || scheme.eq_ignore_ascii_case("magnet"))
            {
                continue;
            }

            let referer = if !link.referer.trim().is_empty() {
                Some(link.referer)
            } else if !req.page_url.trim().is_empty() {
                Some(req.page_url.clone())
            } else {
                None
            };

            let scoped_cookies = if !req.cookies.is_empty()
                && should_attach_batch_cookies(parsed_page_url.as_ref(), &parsed)
            {
                Some(req.cookies.clone())
            } else {
                None
            };

            let row = self.add_capture(AddDownloadRequest {
                url: trimmed.to_string(),
                save_directory: req.save_directory.clone(),
                cookies: scoped_cookies,
                user_agent: if req.user_agent.trim().is_empty() {
                    None
                } else {
                    Some(req.user_agent.clone())
                },
                referer,
                tab_title: if req.page_title.is_empty() {
                    None
                } else {
                    Some(req.page_title.clone())
                },
                incognito: req.incognito,
                start_immediately: req.start_immediately,
                ..Default::default()
            })?;
            added.push(row);
        }

        if added.is_empty() {
            return Err(MhsError::InvalidUrl("No valid links supplied".into()));
        }
        Ok(added)
    }

    /// Filters download items for Bridge `/shihab/api/status`, LAN Remote, MCP, and CLI `status`/`list`.
    pub fn status_items(&self, filter: &StatusFilter) -> Vec<StatusItemView> {
        let cfg = self.config_snapshot();
        let default_folder = cfg
            .categories
            .first()
            .map(|c| c.default_folder.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| default_downloads_root(self.store.base_dir()));
        let default_free = self.free_disk_cache.get_free_bytes(&default_folder);

        let f_id = filter.id.as_deref().map(str::trim).unwrap_or("");
        let f_status = filter.status.as_deref().map(str::trim).unwrap_or("");
        let f_search = filter.search.as_deref().map(str::trim).unwrap_or("");
        let f_cat = filter.category.as_deref().map(str::trim).unwrap_or("");
        let f_queue = filter.queue.as_deref().map(str::trim).unwrap_or("");
        let limit = filter.limit.filter(|&n| n > 0);

        let mut out = Vec::new();
        {
            let items = self.items.read().unwrap_or_else(|e| e.into_inner());
            let active = self.active_tokens.lock().unwrap_or_else(|e| e.into_inner());

            for it in items.iter() {
                if !filter.include_private && it.is_private_incognito {
                    continue;
                }
                if !f_id.is_empty() && !starts_with_ascii_ci(&it.id, f_id) {
                    continue;
                }
                if !f_status.is_empty()
                    && !contains_ascii_ci(&it.status_text, f_status)
                    && !contains_ascii_ci(status_canonical_label(it.status()), f_status)
                {
                    continue;
                }
                if !f_cat.is_empty() && !it.category_name.trim().eq_ignore_ascii_case(f_cat) {
                    continue;
                }
                if !f_queue.is_empty() && !it.queue_name.trim().eq_ignore_ascii_case(f_queue) {
                    continue;
                }
                if !f_search.is_empty()
                    && !contains_ascii_ci(&it.file_name, f_search)
                    && !contains_ascii_ci(&it.url, f_search)
                {
                    continue;
                }

                let live = active.active.get(&it.id);
                out.push(StatusItemView {
                    id: it.id.clone(),
                    file_name: it.file_name.clone(),
                    status: it.status(),
                    status_text: it.status_text.clone(),
                    percent: (it.percent() * 10.0).round() / 10.0,
                    total_bytes: it.total_bytes,
                    downloaded_bytes: it.downloaded_bytes,
                    speed_bps: live.map_or(0.0, |l| l.speed_bps),
                    checksum_status: it.checksum_status.clone(),
                    url: it.url.clone(),
                    uploaded_bytes: it.torrent_uploaded_bytes,
                    upload_speed_bps: live.map_or(0.0, |l| l.upload_speed_bps),
                    active_peers: live.map_or(0, |l| l.active_peers),
                    listen_port: live.map_or(0, |l| l.listen_port),
                    category: it.category_name.clone(),
                    queue: it.queue_name.clone(),
                    save_dir: it.save_directory.clone(),
                    private: it.is_private_incognito,
                    free_space_bytes: default_free,
                });

                if let Some(max_items) = limit
                    && out.len() >= max_items
                {
                    break;
                }
            }
        }

        // Resolve volume free space after dropping `items` and `active_tokens` locks (M-3).
        for row in &mut out {
            let dir = row.save_dir.trim();
            if !dir.is_empty() {
                let fb = self.free_disk_cache.get_free_bytes(Path::new(dir));
                if fb >= 0 {
                    row.free_space_bytes = fb;
                }
            }
        }
        out
    }

    /// Strictly resolves `selector` to matching download item IDs (`"all"`, exact ID, or unique prefix `>= 6` chars).
    ///
    /// Fails closed on empty selector, wildcard `"all"` when `!allow_all` (destructive disk delete),
    /// prefixes shorter than 6 chars, ambiguous prefixes matching `>= 2` items, or unmatched non-`"all"` IDs.
    pub fn resolve_item_ids(&self, selector: &str, allow_all: bool) -> MhsResult<Vec<String>> {
        self.resolve_item_ids_scoped(selector, allow_all, true)
    }

    /// Scoped variant of [`Self::resolve_item_ids`] that hides `is_private_incognito` items when
    /// `include_private == false` (MED-04).
    pub fn resolve_item_ids_scoped(
        &self,
        selector: &str,
        allow_all: bool,
        include_private: bool,
    ) -> MhsResult<Vec<String>> {
        let trimmed = selector.trim();
        if trimmed.is_empty() {
            return Err(MhsError::Internal(
                "download id selector is required".into(),
            ));
        }

        if trimmed.eq_ignore_ascii_case("all") {
            if !allow_all {
                return Err(MhsError::Internal(
                    "Explicit download IDs are required for destructive disk deletion; wildcard id 'all' is disallowed for action 'delete'.".into(),
                ));
            }
            let items = self.items.read().unwrap_or_else(|e| e.into_inner());
            return Ok(items
                .iter()
                .filter(|it| include_private || !it.is_private_incognito)
                .map(|it| it.id.clone())
                .collect());
        }

        let items = self.items.read().unwrap_or_else(|e| e.into_inner());
        if let Some(exact) = items.get_ci(trimmed)
            && (include_private || !exact.is_private_incognito)
        {
            return Ok(vec![exact.id.clone()]);
        }

        if trimmed.chars().count() < 6 {
            return Err(MhsError::Internal(format!(
                "download ID prefix '{trimmed}' must be at least 6 characters"
            )));
        }

        let matches: Vec<String> = items
            .iter()
            .filter(|it| {
                (include_private || !it.is_private_incognito)
                    && starts_with_ascii_ci(&it.id, trimmed)
            })
            .map(|it| it.id.clone())
            .collect();

        match matches.len() {
            0 => Err(MhsError::NotFound(format!(
                "no download found matching '{trimmed}'"
            ))),
            1 => Ok(matches),
            n => Err(MhsError::Internal(format!(
                "ambiguous download ID prefix '{trimmed}' matched {n} items"
            ))),
        }
    }

    /// Executes an action (`pause`, `start`, `resume`, `remove`, `delete`, `start_queue`, `stop_queue`)
    /// with fail-closed `delete`+`all` rejection and unique `>= 6` char prefix matching.
    pub fn apply_action(
        &self,
        action: &str,
        target: &str,
        queue: Option<&str>,
    ) -> MhsResult<ActionOutcome> {
        self.apply_action_scoped(action, target, queue, true)
    }

    /// Scoped variant of [`Self::apply_action`] that excludes `is_private_incognito` items from
    /// lookup and queue operations when `include_private == false` (MED-04).
    pub fn apply_action_scoped(
        &self,
        action: &str,
        target: &str,
        queue: Option<&str>,
        include_private: bool,
    ) -> MhsResult<ActionOutcome> {
        let act = action.trim().to_ascii_lowercase();
        let queue_name = queue
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(MAIN_QUEUE_NAME);

        match act.as_str() {
            "start_queue" => {
                let started = self.start_queue_scoped(queue_name, include_private)?;
                Ok(ActionOutcome {
                    action: act,
                    affected: started.len(),
                    matched_ids: started,
                })
            }
            "stop_queue" => {
                let paused = self.stop_queue_scoped(queue_name, include_private)?;
                Ok(ActionOutcome {
                    action: act,
                    affected: paused.len(),
                    matched_ids: paused,
                })
            }
            "pause" => {
                let ids = self.resolve_item_ids_scoped(target, true, include_private)?;
                let count = self.pause_resolved_ids(&ids, true);
                Ok(ActionOutcome {
                    action: act,
                    affected: count,
                    matched_ids: ids,
                })
            }
            "start" | "resume" => {
                let ids = self.resolve_item_ids_scoped(target, true, include_private)?;
                let count = self.resume_resolved_ids(&ids);
                Ok(ActionOutcome {
                    action: act,
                    affected: count,
                    matched_ids: ids,
                })
            }
            "remove" => {
                let ids = self.resolve_item_ids_scoped(target, true, include_private)?;
                let count = self.remove_resolved_ids(&ids, false)?;
                Ok(ActionOutcome {
                    action: act,
                    affected: count,
                    matched_ids: ids,
                })
            }
            "delete" => {
                let ids = self.resolve_item_ids_scoped(target, false, include_private)?;
                let count = self.remove_resolved_ids(&ids, true)?;
                Ok(ActionOutcome {
                    action: act,
                    affected: count,
                    matched_ids: ids,
                })
            }
            _ => Err(MhsError::Internal(format!(
                "unsupported bridge action: {action}"
            ))),
        }
    }

    /// Pauses downloads matching `target` (`"all"`, exact ID, or unique `>= 6` char prefix).
    pub fn pause(&self, target: &str) -> MhsResult<usize> {
        let ids = self.resolve_item_ids(target, true)?;
        Ok(self.pause_resolved_ids(&ids, true))
    }

    /// Starts or resumes downloads matching `target` (`"all"`, exact ID, or unique `>= 6` char prefix).
    pub fn resume(&self, target: &str) -> MhsResult<usize> {
        let ids = self.resolve_item_ids(target, true)?;
        Ok(self.resume_resolved_ids(&ids))
    }

    /// Alias for [`Self::resume`].
    pub fn start(&self, target: &str) -> MhsResult<usize> {
        self.resume(target)
    }

    /// Removes downloads matching `target` (fail-closed rejection of `"all"` when `delete_file == true`).
    pub fn remove(&self, target: &str, delete_file: bool) -> MhsResult<usize> {
        let ids = self.resolve_item_ids(target, !delete_file)?;
        self.remove_resolved_ids(&ids, delete_file)
    }

    /// Toggles browser integration (`browser_integration_enabled`), persists config, and emits `UiEvent`.
    pub fn toggle_integration(&self) -> MhsResult<bool> {
        let enabled = self.modify_config(|cfg| {
            cfg.browser_integration_enabled = !cfg.browser_integration_enabled;
            cfg.browser_integration_enabled
        })?;
        self.snapshot_bus
            .emit_event(UiEvent::IntegrationToggled { enabled });
        Ok(enabled)
    }

    /// Updates global speed limit settings, syncs GCRA limiter, persists config, and refreshes snapshot.
    pub fn set_global_speed_limit(&self, enabled: bool, limit_kbps: i32) -> MhsResult<()> {
        self.modify_config(|cfg| {
            cfg.global_speed_limiter_enabled = enabled;
            if limit_kbps > 0 {
                cfg.global_speed_limit_kb = limit_kbps.min(1_000_000);
            }
        })
    }

    /// Applies an updated [`AppConfig`], seals secrets, updates network policy & GCRA limiter, and saves atomically.
    pub fn update_config(&self, new_cfg: AppConfig) -> MhsResult<()> {
        self.apply_config_change(new_cfg)
    }

    /// Starts a named queue (or alias), returning started item IDs.
    pub fn start_queue(&self, queue_name: &str) -> MhsResult<Vec<String>> {
        self.start_queue_scoped(queue_name, true)
    }

    fn start_queue_scoped(
        &self,
        queue_name: &str,
        include_private: bool,
    ) -> MhsResult<Vec<String>> {
        let cfg = self.config_snapshot();
        let (items_to_start, sync_probes_due) = {
            let mut items = self.items.write().unwrap_or_else(|e| e.into_inner());
            let mut sched = self.scheduler.lock().unwrap_or_else(|e| e.into_inner());
            if include_private {
                let res = sched.start_queue(queue_name, &cfg, items.as_mut_slice(), Utc::now());
                (res.items_to_start, res.sync_probes_due)
            } else {
                let mut visible: Vec<DownloadItem> = items
                    .iter()
                    .filter(|it| !it.is_private_incognito)
                    .cloned()
                    .collect();
                let res = sched.start_queue(queue_name, &cfg, &mut visible, Utc::now());
                for vis in &visible {
                    if let Some(live) = items.get_mut(&vis.id)
                        && !live.is_private_incognito
                        && live.queue_name != vis.queue_name
                    {
                        live.queue_name = vis.queue_name.clone();
                    }
                }
                (res.items_to_start, res.sync_probes_due)
            }
        };

        for id in &items_to_start {
            self.start_item_by_id(id);
        }
        for sync_queue in sync_probes_due {
            self.spawn_periodic_sync_probe(sync_queue);
        }

        self.snapshot_bus.advance_state_epoch();
        self.schedule_downloads_save();
        self.publish_snapshot_immediate();
        Ok(items_to_start)
    }

    /// Stops a named queue (or `"all"` queues), pausing active items in that queue.
    pub fn stop_queue(&self, queue_name: &str) -> MhsResult<Vec<String>> {
        self.stop_queue_scoped(queue_name, true)
    }

    fn stop_queue_scoped(&self, queue_name: &str, include_private: bool) -> MhsResult<Vec<String>> {
        let cfg = self.config_snapshot();
        let trimmed = queue_name.trim();
        let to_pause = {
            let items = self.items.read().unwrap_or_else(|e| e.into_inner());
            let mut sched = self.scheduler.lock().unwrap_or_else(|e| e.into_inner());
            let visible_owned: Option<Vec<DownloadItem>> = if include_private {
                None
            } else {
                Some(
                    items
                        .iter()
                        .filter(|it| !it.is_private_incognito)
                        .cloned()
                        .collect(),
                )
            };
            let slice: &[DownloadItem] = match visible_owned.as_deref() {
                Some(vis) => vis,
                None => items.as_slice(),
            };
            if trimmed.eq_ignore_ascii_case("all") {
                let mut all_ids = Vec::new();
                for q in &cfg.queues {
                    all_ids.extend(sched.stop_queue(&q.queue_name, slice));
                }
                all_ids
            } else {
                sched.stop_queue(trimmed, slice)
            }
        };

        self.pause_resolved_ids(&to_pause, false);
        Ok(to_pause)
    }

    /// Evaluates periodic/cron queue schedules, quotas, and completion actions.
    pub fn tick_scheduler(&self) {
        let mut cfg = self.config_snapshot();
        let tick_res = {
            let mut items = self.items.write().unwrap_or_else(|e| e.into_inner());
            let mut sched = self.scheduler.lock().unwrap_or_else(|e| e.into_inner());
            sched.tick_at_with_vault(
                &mut cfg,
                items.as_mut_slice(),
                Local::now(),
                Utc::now(),
                Some(&self.vault),
            )
        };

        if tick_res.config_mutated {
            let queues = cfg.queues.clone();
            let quota_history = cfg.quota_history.clone();
            let _ = self.modify_config(|live_cfg| {
                live_cfg.queues = queues;
                if quota_history.len() >= live_cfg.quota_history.len() {
                    live_cfg.quota_history = quota_history;
                }
            });
        }
        if tick_res.wake_timer_updated {
            let latest_cfg = self.config_snapshot();
            let mut sched = self.scheduler.lock().unwrap_or_else(|e| e.into_inner());
            let _ = sched.sync_wake_timer(&latest_cfg.queues, Local::now());
        }
        if !tick_res.items_to_pause.is_empty() {
            self.pause_resolved_ids(&tick_res.items_to_pause, false);
        }
        for id in &tick_res.items_to_start {
            self.start_item_by_id(id);
        }
        for sync_queue in tick_res.sync_probes_due {
            self.spawn_periodic_sync_probe(sync_queue);
        }
        for completion in tick_res.completed_queues {
            if let Some(ref raw_cmd) = completion.run_command_when_done
                && !raw_cmd.trim().is_empty()
            {
                let _ = run_post_queue_command(raw_cmd);
            }
            let needs_countdown = completion.exit_app_when_done
                || completion.hang_up_when_done
                || (!completion.system_power_action_when_done.trim().is_empty()
                    && !completion
                        .system_power_action_when_done
                        .trim()
                        .eq_ignore_ascii_case("None"));
            if needs_countdown {
                self.snapshot_bus
                    .emit_event(UiEvent::QueueCompletionCountdown {
                        actions: completion.clone(),
                        countdown_secs: 30,
                    });
            }
            self.snapshot_bus
                .emit_event(UiEvent::QueueCompleted(completion));
        }
        self.snapshot_bus.advance_state_epoch();
        self.publish_snapshot_immediate();
    }

    /// Clears all persisted sign-ins, credentials, paired devices, and download secrets, rotating `bridge.token`.
    pub fn forget_all_sign_ins(&self) -> MhsResult<()> {
        {
            let _persist_guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
            let mut cfg = self.config_snapshot();
            let mut items = self.items.write().unwrap_or_else(|e| e.into_inner());
            SecretsVault::forget_all_sign_ins(&self.store, &mut cfg, items.as_mut_slice())?;
            drop(items);

            *self.config.write().unwrap_or_else(|e| e.into_inner()) = cfg.clone();
            self.policy.update_config(cfg.clone());
            self.download_policy.update_config(cfg.clone());
            #[cfg(feature = "torrent")]
            self.torrent_service.update_config(cfg.clone());
            self.http_engine.set_global_speed_limit_kb(
                cfg.global_speed_limiter_enabled,
                cfg.global_speed_limit_kb,
            );
            self.snapshot_bus.advance_state_epoch();
        }
        self.publish_snapshot_immediate();
        Ok(())
    }

    /// Builds the exact 22-key camelCase `BridgeStatusReply` matching `/shihab/ping` & `bridge_ping_golden.json`.
    pub fn build_bridge_status_reply(&self, message: &str) -> BridgeStatusReply {
        let cfg = self.config_snapshot();
        let active_count = self
            .active_tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
            .len();
        let upd = self
            .update_status
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let cur_ver = upd.current_version.clone();

        let prevent_key = if cfg.prevent_key_name.trim().is_empty() {
            "Alt".to_string()
        } else {
            cfg.prevent_key_name.clone()
        };
        let force_key = if cfg.force_key_name.trim().is_empty() {
            "Ins".to_string()
        } else {
            cfg.force_key_name.clone()
        };
        let ctx_menu = if cfg.context_menu_items_csv.is_empty() {
            DEFAULT_CONTEXT_MENU_CSV.to_string()
        } else {
            cfg.context_menu_items_csv.clone()
        };

        BridgeStatusReply {
            ok: true,
            app: Some("MHS Download Manager".to_string()),
            version: Some(cur_ver.clone()),
            integration_enabled: cfg.browser_integration_enabled,
            show_video_panel: cfg.show_video_floating_panel,
            panel_mini_mode: cfg.panel_mini_mode,
            panel_skip_auto_start: cfg.panel_skip_auto_start,
            min_video_size_kb: cfg.min_video_size_kb,
            auto_capture_extensions: Some(cfg.auto_capture_extensions),
            excluded_sites: Some(cfg.excluded_sites_space_separated),
            excluded_addresses: Some(cfg.excluded_addresses_space_separated),
            prevent_key: Some(prevent_key),
            force_key: Some(force_key),
            capture_opened_files: cfg.capture_opened_files,
            capture_min_size_kb: cfg.capture_min_size_kb,
            context_menu_items: Some(ctx_menu),
            active_downloads: active_count as i32,
            pending_relay_count: self.relay_hub.pending_unclaimed_count() as i32,
            update_available: upd.update_available,
            latest_version: Some(if upd.update_available {
                upd.latest_version.unwrap_or(cur_ver)
            } else {
                cur_ver
            }),
            latest_html_url: Some(if upd.update_available {
                upd.latest_html_url.unwrap_or_default()
            } else {
                String::new()
            }),
            message: Some(message.to_string()),
        }
    }

    /// Builds an unauthenticated/error 22-key `BridgeStatusReply` matching `BuildShihabErrorReply`.
    pub fn build_bridge_error_reply(&self, message: &str) -> BridgeStatusReply {
        let cur_ver = self
            .update_status
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .current_version
            .clone();
        BridgeStatusReply {
            ok: false,
            app: Some("MHS Download Manager".to_string()),
            version: Some(cur_ver),
            message: Some(message.to_string()),
            ..Default::default()
        }
    }

    /// Updates cached release update status and republishes the UI snapshot.
    pub fn set_update_status(&self, status: UpdateStatusView) {
        *self
            .update_status
            .write()
            .unwrap_or_else(|e| e.into_inner()) = status;
        self.snapshot_bus.advance_state_epoch();
        self.publish_snapshot_immediate();
    }

    /// Cancels all active transfers synchronously, releases OS power guard, and flushes state atomically to disk.
    pub fn shutdown_cleanly(&self) -> MhsResult<()> {
        self.shutting_down.store(true, Ordering::Release);
        self.persist_debouncer.clear_pending();

        let cancelled_ids = {
            let mut active = self.active_tokens.lock().unwrap_or_else(|e| e.into_inner());
            let mut ids = Vec::with_capacity(active.active.len());
            for (id, entry) in active.active.drain() {
                entry.cancel.cancel();
                ids.push(id);
            }
            active.latest_run_ids.clear();
            ids
        };

        if !cancelled_ids.is_empty() {
            let cfg = self.config_snapshot();
            {
                let mut sched = self.scheduler.lock().unwrap_or_else(|e| e.into_inner());
                for id in &cancelled_ids {
                    sched.mark_item_finished(id, &cfg);
                }
            }
            {
                let mut items = self.items.write().unwrap_or_else(|e| e.into_inner());
                for id in &cancelled_ids {
                    if let Some(it) = items.get_mut(id)
                        && it.status() != DownloadStatus::Completed
                    {
                        let label = format!("Paused ({:.1}%)", it.percent());
                        it.set_status(DownloadStatus::Paused, &label);
                    }
                }
            }
        }

        self.flush_downloads_now()?;
        self.flush_config_now()?;
        self.snapshot_bus.advance_state_epoch();
        self.snapshot_bus.emit_event(UiEvent::ShutdownRequested);
        self.snapshot_bus.trigger_wakeup();
        self.publish_snapshot_immediate();
        Ok(())
    }

    /// Async shutdown variant awaiting active transfer `JoinHandle`s up to 3s (aborting stragglers)
    /// before flushing persistence off the Tokio reactor.
    pub async fn shutdown_cleanly_async(&self) -> MhsResult<()> {
        self.shutting_down.store(true, Ordering::Release);
        self.persist_debouncer.clear_pending();
        self.snapshot_bus.emit_event(UiEvent::ShutdownRequested);
        self.snapshot_bus.trigger_wakeup();

        let (cancelled_ids, handles) = {
            let mut active = self.active_tokens.lock().unwrap_or_else(|e| e.into_inner());
            let mut ids = Vec::with_capacity(active.active.len());
            let mut handles = Vec::with_capacity(active.active.len());
            for (id, mut entry) in active.active.drain() {
                entry.cancel.cancel();
                ids.push(id);
                if let Some(h) = entry.join_handle.take() {
                    handles.push(h);
                }
            }
            active.latest_run_ids.clear();
            (ids, handles)
        };

        if !handles.is_empty() {
            let mut pending = handles;
            let _ = tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, async {
                for h in &mut pending {
                    let _ = h.await;
                }
            })
            .await;
            for h in pending {
                if !h.is_finished() {
                    h.abort();
                }
            }
        }

        #[cfg(feature = "torrent")]
        {
            let _ =
                tokio::time::timeout(Duration::from_secs(2), self.torrent_service.shutdown()).await;
        }

        if !cancelled_ids.is_empty() {
            let cfg = self.config_snapshot();
            {
                let mut sched = self.scheduler.lock().unwrap_or_else(|e| e.into_inner());
                for id in &cancelled_ids {
                    sched.mark_item_finished(id, &cfg);
                }
            }
            {
                let mut items = self.items.write().unwrap_or_else(|e| e.into_inner());
                for id in &cancelled_ids {
                    if let Some(it) = items.get_mut(id)
                        && it.status() != DownloadStatus::Completed
                    {
                        let label = format!("Paused ({:.1}%)", it.percent());
                        it.set_status(DownloadStatus::Paused, &label);
                    }
                }
            }
        }

        if let Some(kernel) = self.upgrade_self() {
            kernel.flush_downloads_async().await?;
            let k_cfg = Arc::clone(&kernel);
            match tokio::task::spawn_blocking(move || k_cfg.flush_config_now()).await {
                Ok(res) => res?,
                Err(err) => {
                    return Err(MhsError::Internal(format!(
                        "config persistence worker failed: {err}"
                    )));
                }
            }
        } else {
            self.flush_downloads_now()?;
            self.flush_config_now()?;
        }
        self.snapshot_bus.advance_state_epoch();
        self.publish_snapshot_immediate();
        Ok(())
    }

    /// Immediately writes `mehedi_downloads.json` atomically under `persist_lock`.
    pub fn flush_downloads_now(&self) -> MhsResult<()> {
        let _guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        let keep_private = self.config_snapshot().keep_private_downloads;
        let items = self.items_snapshot();
        self.store.save_downloads(&items, keep_private)
    }

    async fn flush_downloads_async(self: &Arc<Self>) -> MhsResult<()> {
        let kernel = Arc::clone(self);
        match tokio::task::spawn_blocking(move || kernel.flush_downloads_now()).await {
            Ok(res) => res,
            Err(err) => Err(MhsError::Internal(format!(
                "downloads persistence worker failed: {err}"
            ))),
        }
    }

    fn flush_config_now(&self) -> MhsResult<()> {
        let _guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut cfg = self.config_snapshot();
        self.vault.seal_config_in_place(&mut cfg)?;
        self.store.save_config(&cfg)
    }

    fn apply_config_change(&self, new_cfg: AppConfig) -> MhsResult<()> {
        self.modify_config(|cfg| {
            *cfg = new_cfg;
        })
    }

    /// Serializes the full `AppConfig` read-modify-write cycle (read -> mutate -> seal -> disk save ->
    /// in-memory swap -> subsystem sync) under `persist_lock` in strict global lock order.
    pub fn modify_config<F, R>(&self, mutate: F) -> MhsResult<R>
    where
        F: FnOnce(&mut AppConfig) -> R,
    {
        self.try_modify_config(|cfg| Ok((true, mutate(cfg))))
    }

    /// Conditionally performs an atomic `AppConfig` read-modify-write under `persist_lock`.
    ///
    /// When `mutate` returns `Ok((true, value))`, the mutated config is sealed, written atomically,
    /// swapped into memory, synced across subsystems, and published. When `Ok((false, value))` or
    /// `Err(...)` is returned, disk and in-memory state remain unmodified.
    pub fn try_modify_config<F, R>(&self, mutate: F) -> MhsResult<R>
    where
        F: FnOnce(&mut AppConfig) -> MhsResult<(bool, R)>,
    {
        let (committed, result, services_changed) = {
            let _persist_guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
            let prev_cfg = self.config_snapshot();
            let mut new_cfg = prev_cfg.clone();
            let (should_commit, result) = mutate(&mut new_cfg)?;
            let mut services_changed = false;
            if should_commit {
                self.vault.seal_config_in_place(&mut new_cfg)?;
                self.store.save_config(&new_cfg)?;
                *self.config.write().unwrap_or_else(|e| e.into_inner()) = new_cfg.clone();
                self.policy.update_config(new_cfg.clone());
                self.download_policy.update_config(new_cfg.clone());
                #[cfg(feature = "torrent")]
                self.torrent_service.update_config(new_cfg.clone());
                let global_bps =
                    if new_cfg.global_speed_limiter_enabled && new_cfg.global_speed_limit_kb > 0 {
                        (new_cfg.global_speed_limit_kb as u64).saturating_mul(1024)
                    } else {
                        0
                    };
                self.global_limiter.set_rate(global_bps);
                if prev_cfg.launch_on_startup != new_cfg.launch_on_startup {
                    if new_cfg.launch_on_startup {
                        if let Ok(exe) = std::env::current_exe() {
                            let _ = set_run_startup_entry(&exe);
                        }
                    } else {
                        let _ = remove_run_startup_entry();
                    }
                }
                services_changed = prev_cfg.remote_web_enabled != new_cfg.remote_web_enabled
                    || prev_cfg.remote_web_port != new_cfg.remote_web_port
                    || prev_cfg.enable_click_n_load != new_cfg.enable_click_n_load
                    || prev_cfg.click_n_load_port != new_cfg.click_n_load_port
                    || prev_cfg.local_bridge_port != new_cfg.local_bridge_port;
                {
                    let mut sched = self.scheduler.lock().unwrap_or_else(|e| e.into_inner());
                    sched.sync_power_guard(&new_cfg);
                    let _ = sched.sync_wake_timer(&new_cfg.queues, Local::now());
                }
                self.snapshot_bus.advance_state_epoch();
            }
            (should_commit, result, services_changed)
        };
        if committed {
            self.publish_snapshot_immediate();
            if services_changed {
                self.snapshot_bus
                    .emit_event(UiEvent::ConfigServicesSyncRequested);
            }
        }
        Ok(result)
    }

    fn schedule_downloads_save(&self) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let rt = self.effective_runtime_handle();
        let this = self.upgrade_self();
        let can_spawn = rt.is_some() && this.is_some();

        let should_spawn = {
            let mut st = self
                .persist_debouncer
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            st.dirty = true;
            st.seq = st.seq.wrapping_add(1);
            if !st.worker_running && can_spawn {
                st.worker_running = true;
                true
            } else {
                false
            }
        };

        if should_spawn && let (Some(rt_handle), Some(kernel)) = (rt, this) {
            rt_handle.spawn(async move {
                loop {
                    let start_seq = {
                        let st = kernel
                            .persist_debouncer
                            .state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        st.seq
                    };

                    tokio::select! {
                        biased;
                        _ = kernel.persist_debouncer.flush_notify.notified() => {}
                        _ = tokio::time::sleep(Duration::from_millis(DEBOUNCED_SAVE_MS)) => {}
                    }

                    if kernel.shutting_down.load(Ordering::Acquire) {
                        let mut st = kernel
                            .persist_debouncer
                            .state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        st.worker_running = false;
                        break;
                    }

                    let do_save = {
                        let mut st = kernel
                            .persist_debouncer
                            .state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if st.dirty {
                            st.dirty = false;
                            true
                        } else {
                            false
                        }
                    };

                    if do_save {
                        let _ = kernel.flush_downloads_async().await;
                    }

                    let should_exit = {
                        let mut st = kernel
                            .persist_debouncer
                            .state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if !st.dirty && st.seq == start_seq {
                            st.worker_running = false;
                            true
                        } else {
                            false
                        }
                    };
                    if should_exit {
                        break;
                    }
                }
            });
            return;
        }

        if !can_spawn {
            self.persist_debouncer.clear_pending();
            let _ = self.flush_downloads_now();
        }
    }

    fn start_item_by_id(&self, id: &str) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let cfg = self.config_snapshot();
        if is_quota_exceeded(&cfg, Utc::now()) {
            {
                let mut items = self.items.write().unwrap_or_else(|e| e.into_inner());
                if let Some(it) = items.get_mut(id)
                    && it.status() != DownloadStatus::Completed
                {
                    it.set_status(DownloadStatus::Paused, "Paused (Quota limit reached)");
                }
            }
            self.snapshot_bus.advance_state_epoch();
            self.schedule_downloads_save();
            self.publish_snapshot_immediate();
            return;
        }

        // Verify runtime & kernel handle BEFORE mutating active_tokens/scheduler/items so an
        // unavailable runtime never strands an item in Connecting/active state (H-2).
        let (Some(rt), Some(kernel)) = (self.effective_runtime_handle(), self.upgrade_self())
        else {
            return;
        };

        let work_item_opt = {
            let mut items = self.items.write().unwrap_or_else(|e| e.into_inner());
            let Some(it) = items.get_mut(id) else {
                return;
            };
            if it.status() == DownloadStatus::Completed {
                return;
            }

            let mut active = self.active_tokens.lock().unwrap_or_else(|e| e.into_inner());
            if active.active.contains_key(id) {
                return;
            }

            let run_id = self.next_run_id.fetch_add(1, Ordering::AcqRel);
            let cancel = CancellationToken::new();
            let initial_bytes = it.downloaded_bytes.max(0) as u64;
            active.latest_run_ids.insert(id.to_string(), run_id);
            active.active.insert(
                id.to_string(),
                ActiveTransferEntry {
                    run_id,
                    cancel: cancel.clone(),
                    live_stop_signal: None,
                    speed_bps: 0.0,
                    upload_speed_bps: 0.0,
                    active_peers: 0,
                    listen_port: 0,
                    eta_seconds: -1,
                    active_workers: 0,
                    last_quota_bytes: initial_bytes,
                    torrent_pieces: Vec::new(),
                    join_handle: None,
                },
            );
            drop(active);

            {
                let mut sched = self.scheduler.lock().unwrap_or_else(|e| e.into_inner());
                sched.mark_item_active(id, &cfg);
            }

            it.last_try_date = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
            it.set_status(DownloadStatus::Connecting, "Connecting...");
            Some((it.clone(), run_id, cancel))
        };

        let Some((work_item, run_id, cancel)) = work_item_opt else {
            return;
        };

        self.snapshot_bus.advance_state_epoch();
        self.publish_snapshot_immediate();

        let id_owned = id.to_string();
        let handle = rt.spawn(async move {
            kernel.run_transfer_task(work_item, run_id, cancel).await;
        });
        let mut active = self.active_tokens.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = active.active.get_mut(&id_owned)
            && entry.run_id == run_id
        {
            entry.join_handle = Some(handle);
        }
    }

    async fn run_transfer_task(
        self: Arc<Self>,
        mut work_item: DownloadItem,
        run_id: u64,
        cancel: CancellationToken,
    ) {
        let item_id = work_item.id.clone();
        let initial_file_name = work_item.file_name.clone();
        let initial_deferred_rename = work_item.deferred_rename_target.clone();
        let mut work_cfg = self.config_snapshot();

        if work_item.save_directory.trim().is_empty() {
            let cat = resolve_category_for_file(
                &work_cfg,
                if work_item.is_torrent {
                    "download.torrent"
                } else {
                    &work_item.file_name
                },
                self.store.base_dir(),
            );
            work_item.category_name = cat.name;
            work_item.save_directory = cat.default_folder;
        }

        let transfer_res = self
            .execute_transfer_pipeline(&mut work_item, &mut work_cfg, run_id, &cancel)
            .await;

        let (was_current, superseded_or_removed) = {
            let mut active = self.active_tokens.lock().unwrap_or_else(|e| e.into_inner());
            let current = match active.active.get(&item_id) {
                Some(entry) if entry.run_id == run_id => {
                    active.active.remove(&item_id);
                    true
                }
                _ => false,
            };
            let stale = active.is_superseded_or_removed(&item_id, run_id);
            (current, stale)
        };

        let cfg_latest = self.config_snapshot();

        match transfer_res {
            Ok(_final_path) => {
                if !was_current || superseded_or_removed {
                    return;
                }

                let updated = {
                    let mut items = self.items.write().unwrap_or_else(|e| e.into_inner());
                    let still_latest = {
                        let active = self.active_tokens.lock().unwrap_or_else(|e| e.into_inner());
                        !active.is_superseded_or_removed(&item_id, run_id)
                    };
                    if !still_latest {
                        None
                    } else {
                        {
                            let mut sched =
                                self.scheduler.lock().unwrap_or_else(|e| e.into_inner());
                            sched.mark_item_finished(&item_id, &cfg_latest);
                        }
                        if let Some(it) = items.get_mut(&item_id) {
                            sync_completed_transfer_fields(
                                it,
                                &work_item,
                                &initial_file_name,
                                &initial_deferred_rename,
                            );
                            let final_label = if work_item.status() == DownloadStatus::Completed
                                && !work_item.status_text.trim().is_empty()
                                && !work_item.status_text.eq_ignore_ascii_case("Complete")
                            {
                                work_item.status_text.clone()
                            } else {
                                "Complete".to_string()
                            };
                            it.set_status(DownloadStatus::Completed, &final_label);
                            Some((
                                it.file_name.clone(),
                                it.save_directory.clone(),
                                it.open_when_complete,
                                it.show_complete_dialog,
                                it.exit_app_on_complete,
                            ))
                        } else {
                            None
                        }
                    }
                };
                let Some((
                    file_name,
                    save_directory,
                    open_when_complete,
                    show_complete_dialog,
                    exit_on_done,
                )) = updated
                else {
                    return;
                };

                self.persist_debouncer.clear_pending();
                let _ = self.flush_downloads_async().await;
                self.snapshot_bus.advance_state_epoch();
                self.publish_snapshot_immediate();
                self.snapshot_bus.emit_event(UiEvent::DownloadCompleted {
                    id: item_id,
                    file_name,
                    save_directory,
                    open_when_complete,
                    show_complete_dialog,
                    exit_app_on_complete: exit_on_done,
                });
            }
            Err(err) => {
                let is_cancelled = matches!(err, MhsError::Cancelled) || cancel.is_cancelled();
                if is_cancelled {
                    if superseded_or_removed {
                        return;
                    }
                    let updated = {
                        let mut items = self.items.write().unwrap_or_else(|e| e.into_inner());
                        let still_latest = {
                            let active =
                                self.active_tokens.lock().unwrap_or_else(|e| e.into_inner());
                            !active.is_superseded_or_removed(&item_id, run_id)
                        };
                        if !still_latest {
                            false
                        } else if let Some(it) = items.get_mut(&item_id) {
                            if was_current {
                                let mut sched =
                                    self.scheduler.lock().unwrap_or_else(|e| e.into_inner());
                                sched.mark_item_finished(&item_id, &cfg_latest);
                            }
                            sync_partial_transfer_fields(it, &work_item, &initial_file_name);
                            if it.status() != DownloadStatus::Paused
                                && it.status() != DownloadStatus::Completed
                            {
                                let label = format!("Paused ({:.1}%)", it.percent());
                                it.set_status(DownloadStatus::Paused, &label);
                            }
                            true
                        } else {
                            false
                        }
                    };
                    if !updated {
                        return;
                    }
                    let _ = self.flush_downloads_async().await;
                    self.snapshot_bus.advance_state_epoch();
                    self.publish_snapshot_immediate();
                    return;
                }

                if !was_current || superseded_or_removed {
                    return;
                }

                let err_msg = err.to_string();
                let updated_name = {
                    let mut items = self.items.write().unwrap_or_else(|e| e.into_inner());
                    let still_latest = {
                        let active = self.active_tokens.lock().unwrap_or_else(|e| e.into_inner());
                        !active.is_superseded_or_removed(&item_id, run_id)
                    };
                    if !still_latest {
                        None
                    } else if let Some(it) = items.get_mut(&item_id) {
                        {
                            let mut sched =
                                self.scheduler.lock().unwrap_or_else(|e| e.into_inner());
                            sched.mark_item_failed(it, &cfg_latest, Utc::now());
                        }
                        sync_partial_transfer_fields(it, &work_item, &initial_file_name);
                        let label = if work_item.status() == DownloadStatus::Error
                            && !work_item.status_text.is_empty()
                        {
                            work_item.status_text.clone()
                        } else {
                            format!("Error: {err_msg}")
                        };
                        it.set_status(DownloadStatus::Error, &label);
                        Some(it.file_name.clone())
                    } else {
                        None
                    }
                };
                let Some(file_name) = updated_name else {
                    return;
                };

                self.persist_debouncer.clear_pending();
                let _ = self.flush_downloads_async().await;
                self.snapshot_bus.advance_state_epoch();
                self.publish_snapshot_immediate();
                self.snapshot_bus.emit_event(UiEvent::DownloadFailed {
                    id: item_id,
                    file_name,
                    error: err_msg,
                });
            }
        }
    }

    /// Resolves direct YouTube InnerTube streams (`VISIONOS -> ANDROID -> IOS` with 15-min TTL cache).
    pub async fn resolve_youtube_streams(
        &self,
        video_id: &str,
        visitor_data: &str,
        force_refresh: bool,
    ) -> YouTubeStreamsReply {
        self.youtube_resolver
            .resolve_streams(video_id, visitor_data, force_refresh)
            .await
    }

    /// Probes video or playlist metadata via managed `yt-dlp --dump-single-json`.
    pub async fn query_video_or_playlist_info(
        &self,
        url: &str,
        is_playlist: bool,
    ) -> MhsResult<serde_json::Value> {
        let cfg = self.config_snapshot();
        self.media_helpers
            .query_video_or_playlist_info(url, is_playlist, &cfg)
            .await
    }

    /// Refreshes local disk metadata (`install_mode`, `staging_bytes`, `previous_version`,
    /// `rolled_back_mode`, `rollback_baseline_version`) inside [`UpdateStatusView`] and publishes a snapshot.
    pub fn hydrate_update_status_from_disk(&self, exe_path: Option<&Path>) {
        let data_dir = self.store.base_dir();
        let history = load_version_history(data_dir);
        let install_mode = self.auto_updater.install_mode();
        let staging_bytes = exe_path
            .map(|exe| measure_update_staging_bytes(exe, data_dir))
            .unwrap_or_else(|| {
                std::env::current_exe()
                    .ok()
                    .map(|exe| measure_update_staging_bytes(&exe, data_dir))
                    .unwrap_or(0)
            });
        {
            let mut st = self
                .update_status
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let cur_ver = st.current_version.clone();
            st.install_mode = install_mode;
            st.staging_bytes = staging_bytes;
            st.previous_version = previous_switch_version(&history, &cur_ver);
            st.rolled_back_mode = history.rolled_back_mode;
            st.rollback_baseline_version = (!history.rollback_baseline_version.trim().is_empty())
                .then(|| history.rollback_baseline_version.clone());
        }
        self.snapshot_bus.advance_state_epoch();
        self.publish_snapshot_immediate();
    }

    /// Purges leftover update staging directories and `*.old` binaries for the running executable,
    /// refreshes `staging_bytes` in [`UpdateStatusView`], and publishes an immediate snapshot.
    pub fn clean_update_staging(&self) -> UpdateCleanupReport {
        if let Ok(exe) = std::env::current_exe() {
            self.clean_update_staging_for_exe(&exe)
        } else {
            let fallback = self.store.base_dir().join("mdm.exe");
            self.clean_update_staging_for_exe(&fallback)
        }
    }

    /// Purges leftover update staging directories and `*.old` binaries relative to `exe_path`,
    /// refreshes `staging_bytes` in [`UpdateStatusView`], and publishes an immediate snapshot.
    pub fn clean_update_staging_for_exe(&self, exe_path: &Path) -> UpdateCleanupReport {
        let data_dir = self.store.base_dir();
        let report = tidy_old_update_artifacts(exe_path, data_dir);
        let remaining_bytes = measure_update_staging_bytes(exe_path, data_dir);
        {
            let mut st = self
                .update_status
                .write()
                .unwrap_or_else(|e| e.into_inner());
            st.staging_bytes = remaining_bytes;
        }
        self.snapshot_bus.advance_state_epoch();
        self.publish_snapshot_immediate();
        report
    }

    /// Queries GitHub Releases for updates, updates `UpdateStatusView`, enforces the notification
    /// cadence policy (1x per new release for rolled-back users; 4-day gap for latest-track users;
    /// always immediate on manual check), and stamps `last_update_check_utc`.
    pub async fn check_for_updates(&self, ignore_skipped: bool) -> MhsResult<UpdateCheckResult> {
        self.check_for_updates_at(ignore_skipped, Utc::now()).await
    }

    /// Deterministic-timestamp variant of [`Self::check_for_updates`] for policy evaluation and tests.
    pub async fn check_for_updates_at(
        &self,
        ignore_skipped: bool,
        now_utc: DateTime<Utc>,
    ) -> MhsResult<UpdateCheckResult> {
        let prev_status = self
            .update_status
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        self.set_update_status(UpdateStatusView {
            checking: true,
            last_error: None,
            install_state: UpdateInstallState::Idle,
            ..prev_status
        });

        let cfg = self.config_snapshot();
        let res = match self
            .auto_updater
            .check_for_updates(
                &cfg,
                ReleaseCheckOptions {
                    ignore_skipped_version: ignore_skipped,
                    include_prereleases: None,
                },
            )
            .await
        {
            Ok(res) => res,
            Err(err) => {
                let msg = err.to_string();
                let current_status = self
                    .update_status
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                self.set_update_status(UpdateStatusView {
                    checking: false,
                    last_error: Some(msg.clone()),
                    install_state: UpdateInstallState::Failed(msg),
                    ..current_status
                });
                return Err(err);
            }
        };

        *self
            .latest_update_result
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(res.clone());

        let data_dir = self.store.base_dir();
        let mut history = load_version_history(data_dir);
        let history_before = history.clone();
        let mut should_notify = false;
        if res.ok && !res.latest_version.trim().is_empty() {
            let is_not_skipped_up_to_date =
                !is_newer_version(&res.latest_version, &res.current_version);
            if res.update_available || is_not_skipped_up_to_date {
                let decision = evaluate_auto_update_notification(
                    &mut history,
                    &res.current_version,
                    &res.latest_version,
                    now_utc,
                    ignore_skipped,
                );
                if history != history_before {
                    let _ = save_version_history(data_dir, &history);
                }
                should_notify =
                    res.update_available && decision == UpdateNotificationDecision::Notify;
            }
        }

        let current_status = self
            .update_status
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        self.set_update_status(UpdateStatusView {
            update_available: res.update_available,
            current_version: res.current_version.clone(),
            latest_version: (!res.latest_version.is_empty()).then(|| res.latest_version.clone()),
            latest_html_url: (!res.html_url.is_empty()).then(|| res.html_url.clone()),
            checking: false,
            last_error: (!res.error_message.is_empty()).then(|| res.error_message.clone()),
            latest_result: Some(res.clone()),
            install_state: if res.ok {
                UpdateInstallState::Idle
            } else {
                UpdateInstallState::Failed(res.error_message.clone())
            },
            install_mode: res.install_mode,
            previous_version: previous_switch_version(&history, &res.current_version),
            rolled_back_mode: history.rolled_back_mode,
            rollback_baseline_version: (!history.rollback_baseline_version.trim().is_empty())
                .then(|| history.rollback_baseline_version.clone()),
            ..current_status
        });
        let _ = self.modify_config(|live_cfg| {
            stamp_last_update_check_utc(live_cfg);
        });
        if should_notify {
            self.snapshot_bus
                .emit_event(UiEvent::UpdateAvailableNotified {
                    latest_version: res.latest_version.clone(),
                    html_url: res.html_url.clone(),
                    release_notes: res.release_notes.clone(),
                });
        }
        Ok(res)
    }

    /// Fetches the multi-release GitHub catalog and populates [`UpdateStatusView`] with
    /// available releases, install mode, staging footprint, and version history state.
    pub async fn fetch_release_catalog_async(
        &self,
        include_prereleases: Option<bool>,
    ) -> MhsResult<ReleaseCatalogResult> {
        {
            let mut st = self
                .update_status
                .write()
                .unwrap_or_else(|e| e.into_inner());
            st.fetching_releases = true;
            st.last_error = None;
        }
        self.snapshot_bus.advance_state_epoch();
        self.publish_snapshot_immediate();

        let cfg = self.config_snapshot();
        let catalog = match self
            .auto_updater
            .list_releases(&cfg, include_prereleases)
            .await
        {
            Ok(cat) => cat,
            Err(err) => {
                let msg = err.to_string();
                {
                    let mut st = self
                        .update_status
                        .write()
                        .unwrap_or_else(|e| e.into_inner());
                    st.fetching_releases = false;
                    st.last_error = Some(msg);
                }
                self.snapshot_bus.advance_state_epoch();
                self.publish_snapshot_immediate();
                return Err(err);
            }
        };

        let data_dir = self.store.base_dir();
        let history = load_version_history(data_dir);
        let staging_bytes = std::env::current_exe()
            .ok()
            .map(|exe| measure_update_staging_bytes(&exe, data_dir))
            .unwrap_or(0);

        {
            let mut st = self
                .update_status
                .write()
                .unwrap_or_else(|e| e.into_inner());
            st.fetching_releases = false;
            st.current_version = catalog.current_version.clone();
            st.install_mode = catalog.install_mode;
            st.staging_bytes = staging_bytes;
            st.previous_version = previous_switch_version(&history, &catalog.current_version);
            st.rolled_back_mode = history.rolled_back_mode;
            st.rollback_baseline_version = (!history.rollback_baseline_version.trim().is_empty())
                .then(|| history.rollback_baseline_version.clone());
            if catalog.ok {
                st.available_releases = catalog.releases.clone();
                st.last_error = None;
            } else if !catalog.error_message.is_empty() {
                st.last_error = Some(catalog.error_message.clone());
            }
        }
        self.snapshot_bus.advance_state_epoch();
        self.publish_snapshot_immediate();
        Ok(catalog)
    }

    /// Downloads, verifies (`SEC-10`), and explicitly switches to any official GitHub release
    /// (`Upgrade`, `Rollback`, or `Reinstall`) with zero-bloat Portable swap or Setup handoff.
    pub async fn switch_to_version_async(
        &self,
        tag_name: &str,
        allow_reinstall: bool,
    ) -> MhsResult<String> {
        let trimmed_tag = tag_name.trim();
        if trimmed_tag.is_empty() {
            let msg = "Target release tag cannot be empty.".to_string();
            self.set_update_install_state(
                UpdateInstallState::Failed(msg.clone()),
                Some(msg.clone()),
            );
            return Err(MhsError::Internal(msg));
        }

        let mut catalog_entries = self
            .update_status
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .available_releases
            .clone();
        let mut selected = find_catalog_entry(&catalog_entries, trimmed_tag).cloned();
        if selected.is_none() {
            let fetched = self.fetch_release_catalog_async(None).await?;
            if fetched.ok {
                catalog_entries = fetched.releases;
                selected = find_catalog_entry(&catalog_entries, trimmed_tag).cloned();
            }
            if selected.is_none() && !self.config_snapshot().update_include_prereleases {
                let fetched_pre = self.fetch_release_catalog_async(Some(true)).await?;
                if fetched_pre.ok {
                    catalog_entries = fetched_pre.releases;
                    selected = find_catalog_entry(&catalog_entries, trimmed_tag).cloned();
                }
            }
        }

        let Some(entry) = selected else {
            let msg = format!("Release '{trimmed_tag}' was not found in GitHub Releases.");
            self.set_update_install_state(
                UpdateInstallState::Failed(msg.clone()),
                Some(msg.clone()),
            );
            return Err(MhsError::NotFound(msg));
        };

        let current_ver = normalize_version_string(&self.auto_updater.current_version());
        let direction = entry
            .direction
            .unwrap_or_else(|| classify_version_switch(&entry.version, &current_ver));
        if direction == VersionSwitchDirection::Reinstall && !allow_reinstall {
            let msg = format!(
                "Version v{} is already installed; enable reinstall to proceed.",
                entry.version
            );
            self.set_update_install_state(
                UpdateInstallState::Failed(msg.clone()),
                Some(msg.clone()),
            );
            return Err(MhsError::Internal(msg));
        }
        if entry.primary_asset.is_none() {
            let msg = format!(
                "Release {} does not contain a compatible {:?} package asset.",
                entry.tag_name, entry.install_mode
            );
            self.set_update_install_state(
                UpdateInstallState::Failed(msg.clone()),
                Some(msg.clone()),
            );
            return Err(MhsError::NotFound(msg));
        }

        let total_expected = entry
            .primary_asset
            .as_ref()
            .and_then(|a| u64::try_from(a.size).ok())
            .unwrap_or(0);
        {
            let mut st = self
                .update_status
                .write()
                .unwrap_or_else(|e| e.into_inner());
            st.checking = false;
            st.target_version = Some(entry.version.clone());
            st.target_direction = Some(direction);
            st.install_state = UpdateInstallState::Downloading {
                bytes_received: 0,
                total_bytes: total_expected,
            };
            st.last_error = None;
        }
        self.snapshot_bus.advance_state_epoch();
        self.publish_snapshot_immediate();

        let cancel_tok = CancellationToken::new();
        {
            let mut guard = self
                .update_cancel_token
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = guard.replace(cancel_tok.clone()) {
                prev.cancel();
            }
        }

        let cfg = self.config_snapshot();
        let progress_cb = self.make_update_progress_callback();
        let dl_fut = self.auto_updater.download_catalog_entry_with_intent(
            &entry,
            &cfg,
            self.store.base_dir(),
            UpdateIntent::ExplicitVersionSwitch {
                target_tag: &entry.tag_name,
            },
            Some(&progress_cb),
        );
        let pinned = tokio::select! {
            biased;
            _ = cancel_tok.cancelled() => {
                {
                    let mut st = self
                        .update_status
                        .write()
                        .unwrap_or_else(|e| e.into_inner());
                    st.checking = false;
                    st.install_state = UpdateInstallState::Idle;
                    st.last_error = None;
                    st.target_version = None;
                    st.target_direction = None;
                }
                self.snapshot_bus.advance_state_epoch();
                self.publish_snapshot_immediate();
                return Err(MhsError::Cancelled);
            }
            res = dl_fut => match res {
                Ok(p) => p,
                Err(err) => {
                    let msg = err.to_string();
                    self.set_update_install_state(UpdateInstallState::Failed(msg.clone()), Some(msg));
                    return Err(err);
                }
            }
        };
        let _ = self
            .update_cancel_token
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();

        if let Err(err) = self.prepare_for_version_handoff().await {
            let msg = err.to_string();
            self.set_update_install_state(UpdateInstallState::Failed(msg.clone()), Some(msg));
            return Err(err);
        }

        self.set_update_install_state(UpdateInstallState::Swapping, None);
        self.snapshot_bus
            .emit_event(UiEvent::UpdateDownloadProgress {
                bytes_received: total_expected,
                total_bytes: total_expected,
                stage: "Swapping".to_string(),
            });

        let latest_known = self.compute_latest_known_version(&catalog_entries, &current_ver);
        let launched_path = match execute_verified_package_handoff_raw(
            pinned,
            entry.install_mode,
            &current_ver,
            &entry.version,
            direction,
            Some(&latest_known),
            self.store.base_dir(),
            |history| self.sync_skipped_version_after_switch(history, direction),
        ) {
            Ok((path, history)) => {
                let remaining_bytes = std::env::current_exe()
                    .ok()
                    .map(|exe| measure_update_staging_bytes(&exe, self.store.base_dir()))
                    .unwrap_or(0);
                let mut st = self
                    .update_status
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                st.staging_bytes = remaining_bytes;
                st.previous_version = previous_switch_version(&history, &current_ver);
                st.rolled_back_mode = history.rolled_back_mode;
                st.rollback_baseline_version =
                    (!history.rollback_baseline_version.trim().is_empty())
                        .then(|| history.rollback_baseline_version.clone());
                path
            }
            Err(err) => {
                let msg = err.to_string();
                self.set_update_install_state(UpdateInstallState::Failed(msg.clone()), Some(msg));
                return Err(err);
            }
        };

        self.set_update_install_state(UpdateInstallState::ReadyToRestart, None);
        self.request_ui_shutdown();
        Ok(format!(
            "Version v{} ({direction:?}) verified and launched ({}).",
            entry.version,
            launched_path.display()
        ))
    }

    /// Downloads, verifies SHA-256 over a pinned handle (`SEC-10`), and launches the verified
    /// update installer asynchronously while streaming progress into [`UpdateStatusView`].
    pub async fn apply_verified_update_async(&self) -> MhsResult<String> {
        let cfg = self.config_snapshot();
        let check = if let Some(cached) = self
            .latest_update_result()
            .filter(|r| r.ok && r.update_available && r.primary_asset.is_some())
        {
            cached
        } else {
            self.check_for_updates(true).await?
        };

        if !check.ok {
            let msg = if check.error_message.is_empty() {
                "Update check failed".to_string()
            } else {
                check.error_message.clone()
            };
            self.set_update_install_state(
                UpdateInstallState::Failed(msg.clone()),
                Some(msg.clone()),
            );
            return Err(MhsError::Internal(msg));
        }

        if !check.update_available {
            self.set_update_install_state(UpdateInstallState::Idle, None);
            return Ok(format!(
                "Already running latest version v{}.",
                check.current_version
            ));
        }

        let total_expected = check
            .primary_asset
            .as_ref()
            .and_then(|a| u64::try_from(a.size).ok())
            .unwrap_or(0);
        {
            let mut st = self
                .update_status
                .write()
                .unwrap_or_else(|e| e.into_inner());
            st.checking = false;
            st.target_version = Some(check.latest_version.clone());
            st.target_direction = Some(VersionSwitchDirection::Upgrade);
            st.install_state = UpdateInstallState::Downloading {
                bytes_received: 0,
                total_bytes: total_expected,
            };
            st.last_error = None;
        }
        self.snapshot_bus.advance_state_epoch();
        self.publish_snapshot_immediate();

        let cancel_tok = CancellationToken::new();
        {
            let mut guard = self
                .update_cancel_token
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = guard.replace(cancel_tok.clone()) {
                prev.cancel();
            }
        }

        let progress_cb = self.make_update_progress_callback();
        let dl_fut = self.auto_updater.download_and_verify_with_progress(
            &check,
            &cfg,
            self.store.base_dir(),
            Some(&progress_cb),
        );
        let pinned = tokio::select! {
            biased;
            _ = cancel_tok.cancelled() => {
                self.set_update_install_state(UpdateInstallState::Idle, None);
                return Err(MhsError::Cancelled);
            }
            res = dl_fut => match res {
                Ok(p) => p,
                Err(err) => {
                    let msg = err.to_string();
                    self.set_update_install_state(UpdateInstallState::Failed(msg.clone()), Some(msg));
                    return Err(err);
                }
            }
        };
        let _ = self
            .update_cancel_token
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();

        if let Err(err) = self.prepare_for_version_handoff().await {
            let msg = err.to_string();
            self.set_update_install_state(UpdateInstallState::Failed(msg.clone()), Some(msg));
            return Err(err);
        }

        self.set_update_install_state(UpdateInstallState::Swapping, None);
        self.snapshot_bus
            .emit_event(UiEvent::UpdateDownloadProgress {
                bytes_received: total_expected,
                total_bytes: total_expected,
                stage: "Swapping".to_string(),
            });

        let launched_path = match execute_verified_package_handoff_raw(
            pinned,
            check.install_mode,
            &check.current_version,
            &check.latest_version,
            VersionSwitchDirection::Upgrade,
            Some(&check.latest_version),
            self.store.base_dir(),
            |history| {
                self.sync_skipped_version_after_switch(history, VersionSwitchDirection::Upgrade)
            },
        ) {
            Ok((path, history)) => {
                let remaining_bytes = std::env::current_exe()
                    .ok()
                    .map(|exe| measure_update_staging_bytes(&exe, self.store.base_dir()))
                    .unwrap_or(0);
                let mut st = self
                    .update_status
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                st.staging_bytes = remaining_bytes;
                st.previous_version = previous_switch_version(&history, &check.current_version);
                st.rolled_back_mode = history.rolled_back_mode;
                st.rollback_baseline_version =
                    (!history.rollback_baseline_version.trim().is_empty())
                        .then(|| history.rollback_baseline_version.clone());
                path
            }
            Err(err) => {
                let msg = err.to_string();
                self.set_update_install_state(UpdateInstallState::Failed(msg.clone()), Some(msg));
                return Err(err);
            }
        };

        self.set_update_install_state(UpdateInstallState::ReadyToRestart, None);
        self.request_ui_shutdown();
        Ok(format!(
            "Update v{} verified ({}) and launched.",
            check.latest_version,
            launched_path.display()
        ))
    }

    fn make_update_progress_callback(&self) -> impl Fn(u64, u64) + Send + Sync + 'static {
        let kernel_weak = self.self_weak.get().cloned();
        move |bytes_received: u64, total_bytes: u64| {
            if let Some(ref weak) = kernel_weak
                && let Some(kernel) = weak.upgrade()
            {
                let is_verifying = total_bytes > 0 && bytes_received >= total_bytes;
                {
                    let mut st = kernel
                        .update_status
                        .write()
                        .unwrap_or_else(|e| e.into_inner());
                    st.install_state = if is_verifying {
                        UpdateInstallState::VerifyingSha256
                    } else {
                        UpdateInstallState::Downloading {
                            bytes_received,
                            total_bytes,
                        }
                    };
                    st.last_error = None;
                }
                kernel
                    .snapshot_bus
                    .emit_event(UiEvent::UpdateDownloadProgress {
                        bytes_received,
                        total_bytes,
                        stage: if is_verifying {
                            "VerifyingSha256".to_string()
                        } else {
                            "Downloading".to_string()
                        },
                    });
                kernel.publish_snapshot_coalesced();
            }
        }
    }

    async fn prepare_for_version_handoff(&self) -> MhsResult<()> {
        self.persist_debouncer.clear_pending();

        let (cancelled_ids, handles) = {
            let mut active = self.active_tokens.lock().unwrap_or_else(|e| e.into_inner());
            let mut ids = Vec::with_capacity(active.active.len());
            let mut handles = Vec::with_capacity(active.active.len());
            for (id, mut entry) in active.active.drain() {
                entry.cancel.cancel();
                ids.push(id);
                if let Some(h) = entry.join_handle.take() {
                    handles.push(h);
                }
            }
            active.latest_run_ids.clear();
            (ids, handles)
        };

        if !handles.is_empty() {
            let mut pending = handles;
            let _ = tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, async {
                for h in &mut pending {
                    let _ = h.await;
                }
            })
            .await;
            for h in pending {
                if !h.is_finished() {
                    h.abort();
                }
            }
        }

        if !cancelled_ids.is_empty() {
            let cfg = self.config_snapshot();
            {
                let mut sched = self.scheduler.lock().unwrap_or_else(|e| e.into_inner());
                for id in &cancelled_ids {
                    sched.mark_item_finished(id, &cfg);
                }
            }
            {
                let mut items = self.items.write().unwrap_or_else(|e| e.into_inner());
                for id in &cancelled_ids {
                    if let Some(it) = items.get_mut(id)
                        && it.status() != DownloadStatus::Completed
                    {
                        let label = format!("Paused ({:.1}%)", it.percent());
                        it.set_status(DownloadStatus::Paused, &label);
                    }
                }
            }
        }

        self.flush_downloads_now()?;
        self.flush_config_now()?;
        self.snapshot_bus.advance_state_epoch();
        self.publish_snapshot_immediate();
        Ok(())
    }

    fn sync_skipped_version_after_switch(
        &self,
        history: &VersionHistoryFile,
        direction: VersionSwitchDirection,
    ) {
        match direction {
            VersionSwitchDirection::Rollback => {
                if !history.rollback_baseline_version.trim().is_empty() {
                    let baseline = history.rollback_baseline_version.clone();
                    let _ = self.modify_config(|cfg| {
                        cfg.skipped_update_version = baseline;
                    });
                }
            }
            VersionSwitchDirection::Upgrade => {
                if !history.rolled_back_mode {
                    let _ = self.modify_config(|cfg| {
                        cfg.skipped_update_version.clear();
                    });
                }
            }
            VersionSwitchDirection::Reinstall => {}
        }
    }

    fn compute_latest_known_version(
        &self,
        catalog_entries: &[ReleaseCatalogEntry],
        current_ver: &str,
    ) -> String {
        let mut best = normalize_version_string(current_ver);
        for entry in catalog_entries {
            if !entry.is_prerelease
                && compare_semver(&entry.version, &best) == std::cmp::Ordering::Greater
            {
                best = normalize_version_string(&entry.version);
            }
        }
        if let Some(ref latest) = self.latest_update_result()
            && !latest.latest_version.trim().is_empty()
            && compare_semver(&latest.latest_version, &best) == std::cmp::Ordering::Greater
        {
            best = normalize_version_string(&latest.latest_version);
        }
        best
    }

    fn set_update_install_state(
        &self,
        install_state: UpdateInstallState,
        last_error: Option<String>,
    ) {
        {
            let mut st = self
                .update_status
                .write()
                .unwrap_or_else(|e| e.into_inner());
            st.checking = false;
            st.install_state = install_state;
            st.last_error = last_error;
        }
        self.snapshot_bus.advance_state_epoch();
        self.publish_snapshot_immediate();
    }

    /// Polls due RSS subscriptions, persists updated tracking/dedup state, and enqueues matched items.
    pub async fn poll_rss_feeds_once(&self) -> MhsResult<usize> {
        let mut poll_cfg = self.config_snapshot();
        if poll_cfg.rss_feeds.is_empty() {
            return Ok(0);
        }
        let outcome = self.rss_manager.poll_due_feeds(&mut poll_cfg).await;
        if outcome.config_dirty {
            let updated_feeds = poll_cfg.rss_feeds;
            self.modify_config(|live_cfg| {
                for upd in &updated_feeds {
                    if let Some(target) = live_cfg
                        .rss_feeds
                        .iter_mut()
                        .find(|f| !upd.feed_id.is_empty() && f.feed_id == upd.feed_id)
                    {
                        target.title = upd.title.clone();
                        target.last_checked = upd.last_checked.clone();
                        target.seen_item_guids = upd.seen_item_guids.clone();
                        target.initial_backlog_seeded = upd.initial_backlog_seeded;
                        target.downloaded_episode_keys = upd.downloaded_episode_keys.clone();
                    }
                }
            })?;
        }

        let mut enqueued = 0usize;
        for matched in outcome.matched_enqueues {
            let clean_title = sanitize_file_name(if matched.entry.title.trim().is_empty() {
                "rss_item"
            } else {
                &matched.entry.title
            });
            let save_dir = (!matched.feed.save_directory.trim().is_empty())
                .then(|| matched.feed.save_directory.clone());
            let category = (!matched.feed.category_name.trim().is_empty())
                .then(|| matched.feed.category_name.clone());
            let req = AddDownloadRequest {
                url: matched.entry.download_url,
                file_name: (!clean_title.is_empty()).then_some(clean_title),
                save_directory: save_dir,
                category,
                file_size: (matched.entry.size_bytes > 0).then_some(matched.entry.size_bytes),
                start_immediately: true,
                ..Default::default()
            };
            if self.add_capture(req).is_ok() {
                enqueued += 1;
            }
        }
        Ok(enqueued)
    }

    /// Signals active live-stream `yt-dlp`/`ffmpeg` recordings matching `target` to stop gracefully
    /// via stdin `q\n` and save/remux to MP4.
    pub fn request_live_stream_stop(&self, target: &str) -> MhsResult<usize> {
        let ids = self.resolve_item_ids(target, true)?;
        let active = self.active_tokens.lock().unwrap_or_else(|e| e.into_inner());
        let mut signaled = 0usize;
        for id in &ids {
            if let Some(entry) = active.active.get(id)
                && let Some(ref sig) = entry.live_stop_signal
            {
                sig.store(true, Ordering::Release);
                signaled += 1;
            }
        }
        Ok(signaled)
    }

    fn persist_saved_archive_passwords_if_changed(&self, changed: bool, work_cfg: &AppConfig) {
        if changed {
            let pwds = work_cfg.saved_archive_passwords.clone();
            let _ = self.modify_config(|c| c.saved_archive_passwords = pwds);
        }
    }

    async fn execute_transfer_pipeline(
        self: &Arc<Self>,
        work_item: &mut DownloadItem,
        work_cfg: &mut AppConfig,
        run_id: u64,
        cancel: &CancellationToken,
    ) -> MhsResult<PathBuf> {
        ensure_safe_directory_exists(Path::new(work_item.save_directory.trim()))?;

        let item_id = work_item.id.clone();
        let progress_cb = self.make_progress_callback(item_id.clone(), run_id, cancel.clone());

        if work_item.is_torrent {
            if work_item.use_debrid_for_torrent && !work_item.bypass_debrid {
                let unlocked = self
                    .debrid_manager
                    .try_unlock_torrent_or_magnet(
                        if work_item.torrent_magnet_or_path.trim().is_empty() {
                            &work_item.url
                        } else {
                            &work_item.torrent_magnet_or_path
                        },
                        work_cfg,
                        cancel,
                    )
                    .await
                    .ok_or_else(|| {
                        MhsError::Io(std::io::Error::other(
                            "Debrid torrent/magnet cloud unlock failed (refusing silent fallback to direct P2P swarm to protect privacy).",
                        ))
                    })?;
                work_item.is_torrent = false;
                work_item.url = unlocked.unrestricted_url;
                if !unlocked.file_name.trim().is_empty() {
                    let next_name = if work_cfg.duplicate_file_mode == 1 {
                        sanitize_file_name(&unlocked.file_name)
                    } else {
                        ensure_unique_filename_in_dir(
                            Path::new(work_item.save_directory.trim()),
                            &unlocked.file_name,
                        )
                    };
                    work_item.file_name = next_name;
                }
                if unlocked.max_chunks > 0 {
                    work_item.max_connections =
                        work_item.max_connections.min(unlocked.max_chunks).max(1);
                }
                self.sync_live_item_metadata(&item_id, run_id, work_item);
            } else {
                #[cfg(feature = "torrent")]
                {
                    let tor_path = self
                        .execute_torrent_transfer(work_item, work_cfg, run_id, cancel)
                        .await?;
                    if tor_path.is_file() {
                        let active_paths = self.collect_active_target_paths(&item_id);
                        let post = self
                            .post_processor
                            .process(
                                work_item,
                                work_cfg,
                                &tor_path,
                                &active_paths,
                                cancel.clone(),
                                Some(progress_cb),
                            )
                            .await?;
                        self.persist_saved_archive_passwords_if_changed(
                            post.saved_archive_passwords_changed,
                            work_cfg,
                        );
                        return Ok(post.final_path);
                    }
                    if tor_path.is_dir() && work_cfg.write_zone_identifier {
                        let motw_dir = tor_path.clone();
                        let host_url = work_item.url.clone();
                        let ref_url = work_item.referer.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            apply_motw_dir_recursively(&motw_dir, &host_url, &ref_url);
                        })
                        .await;
                    }
                    return Ok(tor_path);
                }
                #[cfg(not(feature = "torrent"))]
                {
                    return Err(MhsError::Internal(
                        "BitTorrent support is disabled in this build".into(),
                    ));
                }
            }
        }

        if work_item.is_ytdlp_job {
            let live_stop = Arc::new(AtomicBool::new(false));
            {
                let mut active = self.active_tokens.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = active.active.get_mut(&item_id)
                    && entry.run_id == run_id
                {
                    entry.live_stop_signal = Some(live_stop.clone());
                }
            }
            let cookies_plain = Zeroizing::new(work_item.cookies.expose().to_string());
            let rate_limit_bps = resolve_ytdlp_rate_limit_bps(work_item, work_cfg);
            let helper_cb =
                self.make_helper_progress_callback(item_id.clone(), run_id, progress_cb.clone());
            let res = self
                .media_helpers
                .execute_ytdlp_download(
                    work_item,
                    work_cfg,
                    &cookies_plain,
                    rate_limit_bps,
                    Some(live_stop),
                    cancel,
                    Some(helper_cb),
                )
                .await?;
            work_item.file_name = res.file_name.clone();
            work_item.total_bytes = res.total_bytes;
            work_item.downloaded_bytes = res.total_bytes;
            work_item.audio_companion_url.clear();
            let active_paths = self.collect_active_target_paths(&item_id);
            let post = self
                .post_processor
                .process(
                    work_item,
                    work_cfg,
                    &res.final_file_path,
                    &active_paths,
                    cancel.clone(),
                    Some(progress_cb),
                )
                .await?;
            self.persist_saved_archive_passwords_if_changed(
                post.saved_archive_passwords_changed,
                work_cfg,
            );
            return Ok(post.final_path);
        }

        if work_item.is_gallery_job {
            let helper_cb =
                self.make_helper_progress_callback(item_id.clone(), run_id, progress_cb);
            let res = self
                .media_helpers
                .execute_gallery_download(work_item, work_cfg, cancel, Some(helper_cb))
                .await?;
            work_item.total_bytes = res.total_bytes;
            work_item.downloaded_bytes = res.total_bytes;
            work_item.set_status(
                DownloadStatus::Completed,
                &format!("Complete ({} files)", res.files_saved),
            );
            return Ok(res.target_folder);
        }

        let lower_url = work_item.url.trim().to_ascii_lowercase();
        let is_http_like = lower_url.starts_with("http://") || lower_url.starts_with("https://");
        if is_http_like && !work_item.is_hls_stream && !lower_url.contains(".m3u8") {
            if let Some(gd) = GoogleDriveResolver::try_resolve_url(&work_item.url) {
                work_item.url = gd.direct_url;
                if is_placeholder_file_name(&work_item.file_name)
                    && let Some(ref name) = gd.suggested_file_name
                {
                    work_item.file_name = ensure_unique_filename_in_dir(
                        Path::new(work_item.save_directory.trim()),
                        name,
                    );
                }
                self.sync_live_item_metadata(&item_id, run_id, work_item);
            }
            if !work_item.bypass_debrid
                && !work_cfg.debrid_accounts.is_empty()
                && let Some(unlocked) = self
                    .debrid_manager
                    .try_unrestrict_url_with_cancel(&work_item.url, "", work_cfg, cancel)
                    .await
            {
                work_item.url = unlocked.unrestricted_url;
                if is_placeholder_file_name(&work_item.file_name)
                    && !unlocked.file_name.trim().is_empty()
                {
                    work_item.file_name = ensure_unique_filename_in_dir(
                        Path::new(work_item.save_directory.trim()),
                        &unlocked.file_name,
                    );
                }
                if unlocked.max_chunks > 0 {
                    work_item.max_connections =
                        work_item.max_connections.min(unlocked.max_chunks).max(1);
                }
                self.sync_live_item_metadata(&item_id, run_id, work_item);
            }
            let needs_youtube_pre_heal = (is_real_googlevideo_domain(&work_item.url)
                && is_poisoned_web_googlevideo_url(&work_item.url))
                || YouTubeInnerTubeResolver::try_extract_watch_video_id(&work_item.url).is_some();
            if needs_youtube_pre_heal
                && let Some(refreshed) = self.try_refresh_googlevideo_url(work_item, false).await
            {
                apply_refreshed_youtube_stream(work_item, refreshed, true);
                self.sync_live_item_metadata(&item_id, run_id, work_item);
            }
        }

        let lower_url = work_item.url.trim().to_ascii_lowercase();

        let primary_path = if work_item.is_hls_stream || lower_url.contains(".m3u8") {
            work_item.is_hls_stream = true;
            let outcome = self
                .hls_downloader
                .download_item(work_item, cancel.clone(), Some(progress_cb.clone()))
                .await?;
            outcome.target_path
        } else if lower_url.starts_with("ftp://")
            || lower_url.starts_with("ftps://")
            || lower_url.starts_with("ftpes://")
        {
            let outcome = self
                .ftp_downloader
                .download_item(work_item, cancel.clone(), Some(progress_cb.clone()))
                .await?;
            outcome.target_path
        } else {
            let outcome = match self
                .http_engine
                .download_item(work_item, cancel.clone(), Some(progress_cb.clone()))
                .await
            {
                Ok(outcome) => outcome,
                Err(err) => {
                    let mut recovered_url: Option<String> = None;
                    let mut refreshed_yt = false;
                    if is_google_drive_host(&work_item.url)
                        && matches!(err, MhsError::Io(_))
                        && let Some(confirmed) =
                            self.try_resolve_gdrive_confirm_page(&work_item.url).await
                    {
                        recovered_url = Some(confirmed);
                    } else if is_googlevideo_url(&work_item.url)
                        && matches!(
                            err,
                            MhsError::HttpStatus {
                                status: 401 | 403,
                                ..
                            }
                        )
                        && let Some(refreshed) =
                            self.try_refresh_googlevideo_url(work_item, true).await
                    {
                        apply_refreshed_youtube_stream(work_item, refreshed, true);
                        refreshed_yt = true;
                    }

                    if refreshed_yt {
                        self.sync_live_item_metadata(&item_id, run_id, work_item);
                        self.http_engine
                            .download_item(work_item, cancel.clone(), Some(progress_cb.clone()))
                            .await?
                    } else if let Some(next_url) = recovered_url {
                        work_item.url = next_url;
                        self.sync_live_item_metadata(&item_id, run_id, work_item);
                        self.http_engine
                            .download_item(work_item, cancel.clone(), Some(progress_cb.clone()))
                            .await?
                    } else if is_real_googlevideo_domain(&work_item.url)
                        && matches!(
                            err,
                            MhsError::HttpStatus {
                                status: 401 | 403,
                                ..
                            }
                        )
                        && work_item.source_tab_id >= 0
                        && !is_direct_mobile_googlevideo_url(&work_item.url)
                    {
                        self.http_engine
                            .download_item_with_relay_policy(
                                work_item,
                                cancel.clone(),
                                Some(progress_cb.clone()),
                                true,
                            )
                            .await?
                    } else {
                        return Err(err);
                    }
                }
            };

            if let Some(hls_url) = outcome.redirected_hls_url {
                work_item.url = hls_url;
                work_item.is_hls_stream = true;
                self.sync_live_item_metadata(&item_id, run_id, work_item);
                let hls_outcome = self
                    .hls_downloader
                    .download_item(work_item, cancel.clone(), Some(progress_cb.clone()))
                    .await?;
                hls_outcome.target_path
            } else {
                outcome.target_path
            }
        };

        let active_paths = self.collect_active_target_paths(&item_id);
        let post = match self
            .post_processor
            .process(
                work_item,
                work_cfg,
                &primary_path,
                &active_paths,
                cancel.clone(),
                Some(progress_cb.clone()),
            )
            .await
        {
            Ok(post) => post,
            Err(MhsError::HttpStatus {
                status: err_status @ (401 | 403),
                ..
            }) if !cancel.is_cancelled()
                && is_googlevideo_url(&work_item.audio_companion_url)
                && primary_path.is_file() =>
            {
                if let Some(refreshed) = self.try_refresh_googlevideo_url(work_item, true).await
                    && let Some(next_audio) = refreshed.audio_url
                    && !next_audio.trim().is_empty()
                {
                    work_item.audio_companion_url = next_audio;
                    work_item.audio_companion_bytes = if refreshed.audio_bytes > 0 {
                        refreshed.audio_bytes
                    } else {
                        -1
                    };
                    if !refreshed.user_agent.trim().is_empty() {
                        work_item.user_agent = refreshed.user_agent;
                    }
                    if is_direct_mobile_googlevideo_url(&work_item.audio_companion_url) {
                        work_item.omit_cookies = true;
                        work_item.origin_header.clear();
                    }
                    self.sync_live_item_metadata(&item_id, run_id, work_item);
                    let active_paths_retry = self.collect_active_target_paths(&item_id);
                    self.post_processor
                        .process(
                            work_item,
                            work_cfg,
                            &primary_path,
                            &active_paths_retry,
                            cancel.clone(),
                            Some(progress_cb),
                        )
                        .await?
                } else {
                    return Err(MhsError::HttpStatus {
                        status: err_status,
                        message: format!(
                            "HTTP {err_status} Forbidden fetching companion audio stream"
                        ),
                    });
                }
            }
            Err(err) => return Err(err),
        };
        self.persist_saved_archive_passwords_if_changed(
            post.saved_archive_passwords_changed,
            work_cfg,
        );
        Ok(post.final_path)
    }

    #[cfg(feature = "torrent")]
    async fn execute_torrent_transfer(
        self: &Arc<Self>,
        work_item: &mut DownloadItem,
        _work_cfg: &AppConfig,
        run_id: u64,
        cancel: &CancellationToken,
    ) -> MhsResult<PathBuf> {
        let target_str = if work_item.torrent_magnet_or_path.trim().is_empty() {
            work_item.url.trim().to_string()
        } else {
            work_item.torrent_magnet_or_path.trim().to_string()
        };
        let save_dir = PathBuf::from(work_item.save_directory.trim());
        let file_name_override = (!is_placeholder_file_name(&work_item.file_name)
            && !work_item
                .file_name
                .eq_ignore_ascii_case("magnet_download.torrent"))
        .then(|| work_item.file_name.clone());
        let selected_files = (!work_item.selected_torrent_files.is_empty()).then(|| {
            work_item
                .selected_torrent_files
                .iter()
                .filter_map(|&v| usize::try_from(v).ok())
                .collect()
        });

        let force_recheck = self
            .force_recheck_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&work_item.id);
        let speed_limit_kbps =
            if work_item.use_item_speed_limit && work_item.item_speed_limit_kb > 0 {
                work_item.item_speed_limit_kb as u64
            } else {
                0
            };
        let req = AddTorrentRequest {
            target: Some(target_str.clone()),
            metadata: None,
            save_directory: save_dir.clone(),
            file_name_override,
            selected_files,
            sequential: work_item.torrent_sequential,
            first_last_piece_priority: false,
            keep_seeding: work_item.torrent_keep_seeding,
            create_subfolder: work_item.torrent_create_subfolder,
            target_share_ratio: work_item.torrent_target_share_ratio,
            max_seed_minutes: u32::try_from(work_item.torrent_max_seed_minutes.max(0)).unwrap_or(0),
            max_seed_duration: None,
            force_recheck,
            item_id: Some(work_item.id.clone()),
            direct_peers: Vec::new(),
            speed_limit_kbps,
        };

        let handle = match self.torrent_service.add_torrent(req.clone()).await {
            Ok(h) => h,
            Err(MhsError::Io(ref io_err)) if io_err.kind() == std::io::ErrorKind::AlreadyExists => {
                if let Ok(meta) = self.torrent_service.inspect_target(&target_str).await {
                    let _ = self
                        .torrent_service
                        .remove(&meta.info_hash_hex, false)
                        .await;
                }
                self.torrent_service.add_torrent(req).await?
            }
            Err(err) => return Err(err),
        };

        let info_hash = handle.info_hash_hex.clone();
        let item_id = work_item.id.clone();

        loop {
            let snap = handle.telemetry();
            self.apply_torrent_telemetry(&item_id, run_id, work_item, &snap, cancel);

            match snap.status {
                TorrentSessionStatus::Completed => {
                    let _ = self.torrent_service.remove(&info_hash, false).await;
                    if snap.uploaded_bytes > 0 {
                        work_item.set_status(
                            DownloadStatus::Completed,
                            &format!("Complete (Seeded {:.2}x)", snap.share_ratio),
                        );
                    } else if snap.files.len() > 1 {
                        work_item.set_status(
                            DownloadStatus::Completed,
                            &format!("Complete ({} files)", snap.files.len()),
                        );
                    }
                    let safe_leaf = sanitize_file_name(if snap.name.trim().is_empty() {
                        &work_item.file_name
                    } else {
                        &snap.name
                    });
                    let out_path = resolve_path_strictly_under_root(&save_dir, &safe_leaf)
                        .unwrap_or_else(|_| save_dir.join(&safe_leaf));
                    return Ok(out_path);
                }
                TorrentSessionStatus::Error => {
                    let _ = self.torrent_service.remove(&info_hash, false).await;
                    let msg = snap
                        .error_message
                        .unwrap_or_else(|| "BitTorrent transfer failed".to_string());
                    return Err(MhsError::Io(std::io::Error::other(msg)));
                }
                TorrentSessionStatus::Stopped | TorrentSessionStatus::Paused => {
                    let _ = self.torrent_service.remove(&info_hash, false).await;
                    return Err(MhsError::Cancelled);
                }
                _ => {}
            }

            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    let _ = self.torrent_service.pause(&info_hash).await;
                    let _ = self.torrent_service.remove(&info_hash, false).await;
                    return Err(MhsError::Cancelled);
                }
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
        }
    }

    #[cfg(feature = "torrent")]
    fn apply_torrent_telemetry(
        self: &Arc<Self>,
        item_id: &str,
        run_id: u64,
        work_item: &mut DownloadItem,
        snap: &TorrentTelemetrySnapshot,
        cancel: &CancellationToken,
    ) {
        if !snap.name.trim().is_empty() {
            let clean = sanitize_file_name(&snap.name);
            if !clean.is_empty() {
                work_item.file_name = clean;
            }
        }
        work_item.total_bytes = i64::try_from(snap.total_bytes).unwrap_or(i64::MAX);
        work_item.downloaded_bytes = i64::try_from(snap.downloaded_bytes).unwrap_or(i64::MAX);
        work_item.torrent_uploaded_bytes = i64::try_from(snap.uploaded_bytes).unwrap_or(i64::MAX);

        let delta_bytes = {
            let mut active = self.active_tokens.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = active.active.get_mut(item_id) else {
                return;
            };
            if entry.run_id != run_id {
                return;
            }
            entry.speed_bps = snap.download_speed_bps;
            entry.upload_speed_bps = snap.upload_speed_bps;
            entry.active_peers = i32::try_from(snap.active_peers).unwrap_or(i32::MAX);
            entry.listen_port = i32::from(snap.listen_port);
            entry.active_workers = snap.active_peers;
            entry.eta_seconds =
                if snap.download_speed_bps > 1.0 && snap.total_bytes > snap.downloaded_bytes {
                    let rem = (snap.total_bytes - snap.downloaded_bytes) as f64;
                    (rem / snap.download_speed_bps).round() as i64
                } else {
                    -1
                };
            let piece_cap = snap.piece_states.len().min(512);
            if entry.torrent_pieces.len() != piece_cap
                || entry.torrent_pieces != snap.piece_states[..piece_cap]
            {
                entry.torrent_pieces.clear();
                entry
                    .torrent_pieces
                    .extend_from_slice(&snap.piece_states[..piece_cap]);
            }
            let delta = snap.downloaded_bytes.saturating_sub(entry.last_quota_bytes);
            if snap.downloaded_bytes > entry.last_quota_bytes {
                entry.last_quota_bytes = snap.downloaded_bytes;
            }
            delta
        };

        let mut quota_tripped = false;
        if delta_bytes > 0 {
            let quota_enabled = self
                .config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .quota_enabled;
            if quota_enabled {
                let mut cfg = self.config.write().unwrap_or_else(|e| e.into_inner());
                if cfg.quota_enabled {
                    let now_utc = Utc::now();
                    record_quota_bytes(&mut cfg, delta_bytes, now_utc);
                    if is_quota_exceeded(&cfg, now_utc) {
                        quota_tripped = true;
                    }
                }
            }
        }

        let pct = if snap.total_bytes > 0 {
            ((snap.downloaded_bytes as f64 * 100.0) / snap.total_bytes as f64).clamp(0.0, 100.0)
        } else {
            0.0
        };
        let status_label = match snap.status {
            TorrentSessionStatus::Queued => "Queued".to_string(),
            TorrentSessionStatus::ResolvingMetadata => "Resolving magnet...".to_string(),
            TorrentSessionStatus::Checking => "Checking pieces...".to_string(),
            TorrentSessionStatus::Downloading => {
                format!("Downloading ({pct:.1}%, {} peers)", snap.active_peers)
            }
            TorrentSessionStatus::Seeding => {
                format!(
                    "Seeding ({:.2}x, {} peers)",
                    snap.share_ratio, snap.active_peers
                )
            }
            TorrentSessionStatus::Completed => "Complete".to_string(),
            TorrentSessionStatus::Paused | TorrentSessionStatus::Stopped => {
                format!("Paused ({pct:.1}%)")
            }
            TorrentSessionStatus::Error => snap
                .error_message
                .clone()
                .unwrap_or_else(|| "Error".to_string()),
        };

        {
            let mut items = self.items.write().unwrap_or_else(|e| e.into_inner());
            if let Some(it) = items.get_mut(item_id) {
                it.file_name = work_item.file_name.clone();
                it.total_bytes = work_item.total_bytes;
                it.downloaded_bytes = work_item.downloaded_bytes;
                it.torrent_uploaded_bytes = work_item.torrent_uploaded_bytes;
                if quota_tripped {
                    it.set_status(DownloadStatus::Paused, "Paused (Quota limit reached)");
                } else if it.status() != DownloadStatus::Completed {
                    it.set_status(DownloadStatus::Downloading, &status_label);
                }
            }
        }

        self.snapshot_bus.advance_state_epoch();
        if quota_tripped {
            cancel.cancel();
            self.publish_snapshot_immediate();
        } else {
            self.publish_snapshot_coalesced();
        }
    }

    fn make_helper_progress_callback(
        self: &Arc<Self>,
        item_id: String,
        run_id: u64,
        progress_cb: ProgressCallback,
    ) -> Arc<dyn Fn(HelperDownloadUpdate) + Send + Sync> {
        let weak = Arc::downgrade(self);
        Arc::new(move |upd: HelperDownloadUpdate| {
            if upd.is_live
                && let Some(k) = weak.upgrade()
            {
                let active_ok = k
                    .active_tokens
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .active
                    .get(&item_id)
                    .is_some_and(|e| e.run_id == run_id);
                if active_ok {
                    let mut items = k.items.write().unwrap_or_else(|e| e.into_inner());
                    if let Some(it) = items.get_mut(&item_id) {
                        it.is_live_stream = true;
                    }
                }
            }
            let preserve_byte_totals = upd.downloaded_bytes.is_none() && upd.total_bytes.is_none();
            let dl = upd.downloaded_bytes.unwrap_or(0).max(0) as u64;
            let total = upd
                .total_bytes
                .and_then(|t| u64::try_from(t).ok())
                .filter(|&t| t > 0);
            let speed = upd.speed_bps.unwrap_or(0.0);
            let is_merging =
                upd.status_text.starts_with("Merging") || upd.status_text.starts_with("Finalizing");
            let status = if is_merging {
                DownloadStatus::Rebuilding
            } else {
                DownloadStatus::Downloading
            };
            let eta = if !preserve_byte_totals
                && speed > 1.0
                && let Some(t) = total
                && t > dl
            {
                Some(((t - dl) as f64 / speed).round() as i64)
            } else {
                None
            };
            progress_cb(TransferProgress {
                downloaded_bytes: dl,
                total_bytes: total,
                speed_bps: speed,
                eta_seconds: eta,
                active_workers: if status == DownloadStatus::Rebuilding {
                    0
                } else {
                    1
                },
                status,
                status_text: upd.status_text,
                preserve_byte_totals,
                ..Default::default()
            });
        })
    }

    fn sync_live_item_metadata(&self, item_id: &str, run_id: u64, work_item: &DownloadItem) {
        let is_current = {
            let active = self.active_tokens.lock().unwrap_or_else(|e| e.into_inner());
            active
                .active
                .get(item_id)
                .is_some_and(|e| e.run_id == run_id)
        };
        if !is_current {
            return;
        }
        {
            let mut items = self.items.write().unwrap_or_else(|e| e.into_inner());
            if let Some(it) = items.get_mut(item_id) {
                it.url = work_item.url.clone();
                it.file_name = work_item.file_name.clone();
                it.audio_companion_url = work_item.audio_companion_url.clone();
                it.is_torrent = work_item.is_torrent;
                it.max_connections = work_item.max_connections;
                it.resume_supported = work_item.resume_supported;
                if work_item.total_bytes > 0 {
                    it.total_bytes = work_item.total_bytes;
                }
            }
        }
        self.snapshot_bus.advance_state_epoch();
        self.publish_snapshot_coalesced();
    }

    async fn try_resolve_gdrive_confirm_page(&self, target_url: &str) -> Option<String> {
        let client = MhsHttpClient::new(self.policy.clone());
        GoogleDriveResolver::try_resolve_confirmation_page(&client, target_url).await
    }

    async fn try_refresh_googlevideo_url(
        &self,
        work_item: &DownloadItem,
        force_refresh: bool,
    ) -> Option<RefreshedYouTubeStream> {
        let vid = self
            .youtube_resolver
            .extract_video_id_from_item(work_item)
            .await?;
        let reply = self
            .youtube_resolver
            .resolve_streams(&vid, "", force_refresh)
            .await;
        if !reply.ok || reply.streams.is_empty() {
            return None;
        }

        let target_itag = Url::parse(work_item.url.trim()).ok().and_then(|u| {
            u.query_pairs()
                .find(|(k, _)| k.eq_ignore_ascii_case("itag"))
                .and_then(|(_, v)| v.parse::<i32>().ok())
        });
        let target_audio_itag = Url::parse(work_item.audio_companion_url.trim())
            .ok()
            .and_then(|u| {
                u.query_pairs()
                    .find(|(k, _)| k.eq_ignore_ascii_case("itag"))
                    .and_then(|(_, v)| v.parse::<i32>().ok())
            });
        let resolve_fresh_audio =
            |preferred_url: &str, preferred_bytes: i64| -> (Option<String>, i64) {
                if !preferred_url.trim().is_empty() {
                    return (Some(preferred_url.to_string()), preferred_bytes);
                }
                if let Some(a_itag) = target_audio_itag
                    && let Some(a_stream) = reply
                        .streams
                        .iter()
                        .find(|s| s.itag == a_itag && s.has_audio && !s.url.trim().is_empty())
                {
                    return (Some(a_stream.url.clone()), a_stream.size_bytes);
                }
                (None, -1)
            };

        if let Some(itag) = target_itag
            && let Some(matched) = reply.streams.iter().find(|s| s.itag == itag)
        {
            let (mut audio_url, mut audio_bytes) =
                resolve_fresh_audio(&matched.audio_companion_url, matched.audio_companion_bytes);
            if audio_url.is_none()
                && !work_item.audio_companion_url.trim().is_empty()
                && let Some(c) = select_best_stream_pair(&reply, &work_item.quality_label, false).1
                && !c.url.trim().is_empty()
            {
                audio_url = Some(c.url);
                audio_bytes = c.size_bytes;
            }
            return Some(RefreshedYouTubeStream {
                url: matched.url.clone(),
                size_bytes: matched.size_bytes,
                audio_url,
                audio_bytes,
                user_agent: matched.user_agent.clone(),
                title: reply.title.clone(),
            });
        }

        let audio_only = work_item
            .extra
            .get("ShihabAudioOnlyExtract")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
            || !work_item.audio_extract_format.trim().is_empty();
        let (primary_opt, companion_opt) =
            select_best_stream_pair(&reply, &work_item.quality_label, audio_only);
        let best = primary_opt?;
        let (audio_url, audio_bytes) = if let Some(c) = companion_opt
            && !c.url.trim().is_empty()
        {
            (Some(c.url), c.size_bytes)
        } else if !best.audio_companion_url.trim().is_empty() {
            (
                Some(best.audio_companion_url.clone()),
                best.audio_companion_bytes,
            )
        } else {
            (None, -1)
        };
        Some(RefreshedYouTubeStream {
            url: best.url,
            size_bytes: best.size_bytes,
            audio_url,
            audio_bytes,
            user_agent: best.user_agent,
            title: reply.title,
        })
    }

    fn make_progress_callback(
        self: &Arc<Self>,
        item_id: String,
        run_id: u64,
        cancel: CancellationToken,
    ) -> ProgressCallback {
        let weak = Arc::downgrade(self);
        Arc::new(move |prog: TransferProgress| {
            if cancel.is_cancelled() {
                return;
            }
            let Some(kernel) = weak.upgrade() else {
                return;
            };

            let delta_bytes = {
                let mut active = kernel
                    .active_tokens
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let Some(entry) = active.active.get_mut(&item_id) else {
                    return;
                };
                if entry.run_id != run_id {
                    return;
                }
                entry.speed_bps = prog.speed_bps;
                entry.eta_seconds = prog.eta_seconds.unwrap_or(-1);
                entry.active_workers = prog.active_workers;
                if prog.preserve_byte_totals {
                    0
                } else {
                    let delta = prog.downloaded_bytes.saturating_sub(entry.last_quota_bytes);
                    if prog.downloaded_bytes > entry.last_quota_bytes {
                        entry.last_quota_bytes = prog.downloaded_bytes;
                    }
                    delta
                }
            };

            let mut quota_tripped = false;
            if delta_bytes > 0 {
                let quota_enabled = kernel
                    .config
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .quota_enabled;
                if quota_enabled {
                    let mut cfg = kernel.config.write().unwrap_or_else(|e| e.into_inner());
                    if cfg.quota_enabled {
                        let now_utc = Utc::now();
                        record_quota_bytes(&mut cfg, delta_bytes, now_utc);
                        if is_quota_exceeded(&cfg, now_utc) {
                            quota_tripped = true;
                        }
                    }
                }
            }

            {
                let mut items = kernel.items.write().unwrap_or_else(|e| e.into_inner());
                if let Some(it) = items.get_mut(&item_id) {
                    if !prog.preserve_byte_totals {
                        it.downloaded_bytes =
                            i64::try_from(prog.downloaded_bytes).unwrap_or(i64::MAX);
                        if let Some(total) = prog.total_bytes
                            && total > 0
                        {
                            it.total_bytes = i64::try_from(total).unwrap_or(i64::MAX);
                        }
                    }
                    if let Some(resume) = prog.resume_supported {
                        it.resume_supported = resume;
                    }
                    if let Some(ref ip) = prog.server_ip
                        && !ip.is_empty()
                    {
                        it.server_ip = ip.clone();
                    }
                    if let Some(ref cc) = prog.server_country_code
                        && !cc.is_empty()
                    {
                        it.server_country_code = cc.clone();
                    }
                    if let Some(ref segs) = prog.segments {
                        it.segments = segs.clone();
                    }
                    if quota_tripped {
                        it.set_status(DownloadStatus::Paused, "Paused (Quota limit reached)");
                    } else if it.status() != DownloadStatus::Completed {
                        let label = if !prog.status_text.trim().is_empty() {
                            prog.status_text.clone()
                        } else if it.total_bytes > 0 {
                            format!("{:.1}%", it.percent())
                        } else {
                            "Downloading...".to_string()
                        };
                        it.set_status(prog.status, &label);
                    }
                }
            }

            kernel.snapshot_bus.advance_state_epoch();
            if quota_tripped {
                cancel.cancel();
                kernel.publish_snapshot_immediate();
            } else if prog.status == DownloadStatus::Rebuilding && prog.speed_bps == 0.0 {
                kernel.publish_snapshot_immediate();
            } else {
                kernel.publish_snapshot_coalesced();
            }
        })
    }

    fn collect_active_target_paths(&self, exclude_id: &str) -> Vec<PathBuf> {
        let active_ids: Vec<String> = {
            self.active_tokens
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .active
                .keys()
                .filter(|id| id.as_str() != exclude_id)
                .cloned()
                .collect()
        };
        if active_ids.is_empty() {
            return Vec::new();
        }
        let items = self.items.read().unwrap_or_else(|e| e.into_inner());
        active_ids
            .iter()
            .filter_map(|id| items.get(id))
            .filter(|it| !it.save_directory.trim().is_empty())
            .map(|it| Path::new(it.save_directory.trim()).join(sanitize_file_name(&it.file_name)))
            .collect()
    }

    fn pause_resolved_ids(&self, ids: &[String], mark_explicit: bool) -> usize {
        if ids.is_empty() {
            return 0;
        }
        let cfg = self.config_snapshot();

        let mut count = 0usize;
        {
            let mut items = self.items.write().unwrap_or_else(|e| e.into_inner());
            {
                let mut active = self.active_tokens.lock().unwrap_or_else(|e| e.into_inner());
                for id in ids {
                    if let Some(entry) = active.active.remove(id) {
                        entry.cancel.cancel();
                    }
                }
            }

            {
                let mut sched = self.scheduler.lock().unwrap_or_else(|e| e.into_inner());
                for id in ids {
                    if mark_explicit {
                        sched.mark_item_explicitly_paused(id, true, &cfg);
                    } else {
                        sched.mark_item_finished(id, &cfg);
                    }
                }
            }

            let mut seen: HashSet<&str> = HashSet::with_capacity(ids.len());
            for id in ids {
                if seen.insert(id.as_str())
                    && let Some(it) = items.get_mut(id)
                {
                    if it.status() != DownloadStatus::Completed {
                        let label = format!("Paused ({:.1}%)", it.percent());
                        it.set_status(DownloadStatus::Paused, &label);
                    }
                    count += 1;
                }
            }
        }

        if count > 0 {
            self.snapshot_bus.advance_state_epoch();
            let _ = self.flush_downloads_now();
            self.publish_snapshot_immediate();
        }
        count
    }

    fn resume_resolved_ids(&self, ids: &[String]) -> usize {
        if ids.is_empty() {
            return 0;
        }
        let cfg = self.config_snapshot();
        let mut to_start = Vec::new();

        {
            let mut items = self.items.write().unwrap_or_else(|e| e.into_inner());
            let mut sched = self.scheduler.lock().unwrap_or_else(|e| e.into_inner());
            let mut seen: HashSet<&str> = HashSet::with_capacity(ids.len());
            for id in ids {
                if seen.insert(id.as_str())
                    && let Some(it) = items.get_mut(id)
                    && it.status() != DownloadStatus::Completed
                {
                    sched.mark_item_explicitly_paused(&it.id, false, &cfg);
                    it.set_status(DownloadStatus::Queued, "Queued");
                    to_start.push(it.id.clone());
                }
            }
        }

        for id in &to_start {
            self.start_item_by_id(id);
        }
        self.snapshot_bus.advance_state_epoch();
        self.publish_snapshot_immediate();
        to_start.len()
    }

    fn remove_resolved_ids(&self, ids: &[String], delete_file: bool) -> MhsResult<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let cfg = self.config_snapshot();
        let id_set: HashSet<&str> = ids.iter().map(String::as_str).collect();

        let mut active_handles = Vec::new();
        let mut files_to_delete = Vec::new();
        let removed_count = {
            let mut items = self.items.write().unwrap_or_else(|e| e.into_inner());
            {
                let mut active = self.active_tokens.lock().unwrap_or_else(|e| e.into_inner());
                for id in ids {
                    active.latest_run_ids.remove(id);
                    if let Some(mut entry) = active.active.remove(id) {
                        entry.cancel.cancel();
                        if let Some(h) = entry.join_handle.take() {
                            active_handles.push(h);
                        }
                    }
                }
            }

            {
                let mut sched = self.scheduler.lock().unwrap_or_else(|e| e.into_inner());
                for id in ids {
                    sched.mark_item_finished(id, &cfg);
                }
            }

            let before = items.len();
            items.retain(|it| {
                if id_set.contains(it.id.as_str()) {
                    if delete_file {
                        collect_safe_item_delete_targets(it, &mut files_to_delete);
                    }
                    false
                } else {
                    true
                }
            });
            before.saturating_sub(items.len())
        };

        if delete_file && !files_to_delete.is_empty() {
            let mut retry_paths = Vec::new();
            for path in files_to_delete {
                if is_safe_regular_file_for_delete(&path) && std::fs::remove_file(&path).is_err() {
                    retry_paths.push(path);
                }
            }
            if !retry_paths.is_empty()
                && !active_handles.is_empty()
                && let Some(rt) = self.effective_runtime_handle()
            {
                rt.spawn(async move {
                    let _ = tokio::time::timeout(Duration::from_secs(2), async {
                        for h in active_handles {
                            let _ = h.await;
                        }
                    })
                    .await;
                    for path in retry_paths {
                        if is_safe_regular_file_for_delete(&path) {
                            let _ = std::fs::remove_file(&path);
                        }
                    }
                });
            }
        }

        if removed_count > 0 {
            self.snapshot_bus.advance_state_epoch();
            let _ = self.flush_downloads_now();
            self.publish_snapshot_immediate();
        }
        Ok(removed_count)
    }

    fn build_snapshot(&self) -> UiSnapshot {
        let cfg = self.config_snapshot();
        let (
            rows,
            active_count,
            queued_count,
            paused_count,
            completed_count,
            error_count,
            global_speed_bps,
            active_socket_count,
            queues,
            update_status,
        ) = {
            let items = self.items.read().unwrap_or_else(|e| e.into_inner());
            let active = self.active_tokens.lock().unwrap_or_else(|e| e.into_inner());
            let sched = self.scheduler.lock().unwrap_or_else(|e| e.into_inner());
            let update_status = self
                .update_status
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();

            #[derive(Default)]
            struct QueueTally {
                total: usize,
                active: usize,
                queued: usize,
                paused: usize,
                completed: usize,
                error: usize,
            }

            let mut rows = Vec::with_capacity(items.len());
            let mut active_count = 0usize;
            let mut queued_count = 0usize;
            let mut paused_count = 0usize;
            let mut completed_count = 0usize;
            let mut error_count = 0usize;
            let mut global_speed_bps = 0.0f64;
            let mut active_socket_count = 0usize;
            let mut queue_tallies: HashMap<String, QueueTally> =
                HashMap::with_capacity(cfg.queues.len());

            for it in items.iter() {
                let live = active.active.get(&it.id);
                let row = self.project_row(it, live);
                if row.is_active {
                    active_count += 1;
                    global_speed_bps += row.speed_bps;
                    active_socket_count = active_socket_count.saturating_add(row.active_workers);
                }
                match row.status {
                    DownloadStatus::Queued => queued_count += 1,
                    DownloadStatus::Paused => paused_count += 1,
                    DownloadStatus::Completed => completed_count += 1,
                    DownloadStatus::Error => error_count += 1,
                    _ => {}
                }
                if !row.queue_name.trim().is_empty() {
                    let qkey = resolve_canonical_queue_name(&row.queue_name).to_ascii_lowercase();
                    let tally = queue_tallies.entry(qkey).or_default();
                    tally.total += 1;
                    if row.is_active {
                        tally.active += 1;
                    }
                    match row.status {
                        DownloadStatus::Queued => tally.queued += 1,
                        DownloadStatus::Paused => tally.paused += 1,
                        DownloadStatus::Completed => tally.completed += 1,
                        DownloadStatus::Error => tally.error += 1,
                        _ => {}
                    }
                }
                rows.push(row);
            }

            let mut queues = Vec::with_capacity(cfg.queues.len());
            for q in &cfg.queues {
                let qkey = resolve_canonical_queue_name(&q.queue_name).to_ascii_lowercase();
                let tally = queue_tallies.get(&qkey);

                queues.push(QueueSummaryView {
                    queue_name: q.queue_name.clone(),
                    is_running: sched.is_queue_running(&q.queue_name),
                    max_concurrent_files: q.max_concurrent_files,
                    total_items: tally.map_or(0, |t| t.total),
                    active_items: tally.map_or(0, |t| t.active),
                    queued_items: tally.map_or(0, |t| t.queued),
                    paused_items: tally.map_or(0, |t| t.paused),
                    completed_items: tally.map_or(0, |t| t.completed),
                    error_items: tally.map_or(0, |t| t.error),
                    enable_scheduled_start: q.enable_scheduled_start,
                    start_time_hhmm: q.start_time_hhmm.clone(),
                    enable_scheduled_stop: q.enable_scheduled_stop,
                    stop_time_hhmm: q.stop_time_hhmm.clone(),
                    enable_periodic_sync: q.enable_periodic_sync,
                });
            }

            (
                rows,
                active_count,
                queued_count,
                paused_count,
                completed_count,
                error_count,
                global_speed_bps,
                active_socket_count,
                queues,
                update_status,
            )
        };

        let default_folder = cfg
            .categories
            .first()
            .map(|c| c.default_folder.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| default_downloads_root(self.store.base_dir()));
        let free_disk_bytes = self.free_disk_cache.get_free_bytes(&default_folder);

        UiSnapshot {
            generation: 0,
            total_count: rows.len(),
            items: rows,
            active_count,
            queued_count,
            paused_count,
            completed_count,
            error_count,
            global_speed_bps,
            active_socket_count,
            queues,
            speed_limit_enabled: cfg.global_speed_limiter_enabled,
            speed_limit_kbps: cfg.global_speed_limit_kb,
            speed_unit: cfg.default_speed_unit,
            free_disk_bytes,
            browser_integration_enabled: cfg.browser_integration_enabled,
            automation_api_enabled: cfg.automation_api_enabled,
            pending_relay_count: self.relay_hub.pending_unclaimed_count(),
            update_status,
            active_theme_name: cfg.theme_name,
            ui_scale_percent: cfg.ui_scale_percent,
            shutting_down: self.shutting_down.load(Ordering::Acquire),
        }
    }

    fn project_row(
        &self,
        it: &DownloadItem,
        live: Option<&ActiveTransferEntry>,
    ) -> DownloadRowView {
        let status = it.status();
        let eta_seconds = if status == DownloadStatus::Completed {
            0
        } else {
            live.map_or(-1, |l| l.eta_seconds)
        };
        let (torrent_files, torrent_peers, torrent_trackers) = {
            #[cfg(feature = "torrent")]
            {
                if it.is_torrent
                    && let Some(snap) = self.torrent_service.telemetry_by_item_id(&it.id)
                {
                    let files = snap
                        .files
                        .into_iter()
                        .map(|f| TorrentFileRowView {
                            index: f.index,
                            relative_path: f.relative_path,
                            size_bytes: f.size_bytes,
                            completed_bytes: f.completed_bytes,
                            selected: f.selected,
                        })
                        .collect();
                    let peers = snap
                        .peers
                        .into_iter()
                        .map(|p| TorrentPeerRowView {
                            endpoint: p.endpoint,
                            ip: p.ip,
                            country_code: p.country_code,
                            country_badge: p.country_badge,
                            client_name: p.client_name,
                            direction: p.direction,
                            flags: p.flags,
                            downloaded_bytes: p.downloaded_bytes,
                            uploaded_bytes: p.uploaded_bytes,
                            progress_percent: p.progress_percent,
                        })
                        .collect();
                    let trackers = snap
                        .trackers
                        .into_iter()
                        .map(|t| TorrentTrackerRowView {
                            url: t.url,
                            status: t.status,
                            peers_returned: t.peers_returned,
                            seeders: t.seeders,
                            leechers: t.leechers,
                            last_announce_utc: t.last_announce_utc,
                        })
                        .collect();
                    (files, peers, trackers)
                } else {
                    (Vec::new(), Vec::new(), Vec::new())
                }
            }
            #[cfg(not(feature = "torrent"))]
            {
                (Vec::new(), Vec::new(), Vec::new())
            }
        };
        DownloadRowView {
            id: it.id.clone(),
            url: it.url.clone(),
            file_name: it.file_name.clone(),
            save_directory: it.save_directory.clone(),
            category_name: it.category_name.clone(),
            queue_name: it.queue_name.clone(),
            status,
            status_text: it.status_text.clone(),
            total_bytes: it.total_bytes,
            downloaded_bytes: it.downloaded_bytes,
            percent: it.percent(),
            speed_bps: live.map_or(0.0, |l| l.speed_bps),
            eta_seconds,
            date_added: it.date_added.clone(),
            last_try_date: it.last_try_date.clone(),
            checksum_status: it.checksum_status.clone(),
            expected_checksum: it.expected_checksum.clone(),
            computed_checksum: it.computed_checksum.clone(),
            sha256_hex: it.sha256_hex.clone(),
            is_active: live.is_some(),
            is_private: it.is_private_incognito,
            is_hls: it.is_hls_stream,
            is_torrent: it.is_torrent,
            is_ytdlp: it.is_ytdlp_job,
            is_gallery: it.is_gallery_job,
            resume_supported: it.resume_supported,
            max_connections: it.max_connections,
            use_item_speed_limit: it.use_item_speed_limit,
            item_speed_limit_kb: it.item_speed_limit_kb,
            server_ip: it.server_ip.clone(),
            server_country_code: it.server_country_code.clone(),
            torrent_uploaded_bytes: it.torrent_uploaded_bytes,
            torrent_upload_speed_bps: live.map_or(0.0, |l| l.upload_speed_bps),
            torrent_active_peers: live.map_or(0, |l| l.active_peers),
            torrent_listen_port: live.map_or(0, |l| l.listen_port),
            active_workers: live.map_or(0, |l| l.active_workers),
            segments: it.segments.clone(),
            torrent_pieces: live.map_or_else(Vec::new, |l| l.torrent_pieces.clone()),
            referer: it.referer.clone(),
            description: it.description.clone(),
            auth_user: it.auth_user.clone(),
            auth_password: it.auth_password.expose().to_string(),
            archive_password: it.archive_password.expose().to_string(),
            etag: it.etag.clone(),
            etag_host: it.etag_host.clone(),
            auto_extract: it.auto_extract,
            bypass_debrid: it.bypass_debrid,
            show_complete_dialog: it.show_complete_dialog,
            open_when_complete: it.open_when_complete,
            exit_app_on_complete: it.exit_app_on_complete,
            deferred_rename_target: it.deferred_rename_target.clone(),
            speed_limit_kbps: if it.use_item_speed_limit {
                it.item_speed_limit_kb
            } else {
                0
            },
            torrent_files,
            torrent_peers,
            torrent_trackers,
        }
    }

    fn move_queue_item_order(&self, id: &str, delta: i32) -> bool {
        if delta == 0 {
            return false;
        }
        let moved = {
            let mut store = self.items.write().unwrap_or_else(|e| e.into_inner());
            let Some(&cur_idx) = store.index_by_id.get(id) else {
                return false;
            };
            let q_name = store.items[cur_idx].queue_name.clone();
            let same_queue_indices: Vec<usize> = store
                .items
                .iter()
                .enumerate()
                .filter(|(_, it)| it.queue_name.eq_ignore_ascii_case(&q_name))
                .map(|(idx, _)| idx)
                .collect();
            let Some(pos) = same_queue_indices.iter().position(|&idx| idx == cur_idx) else {
                return false;
            };
            let target_pos = if delta < 0 {
                pos.saturating_sub(delta.unsigned_abs() as usize)
            } else {
                (pos + delta as usize).min(same_queue_indices.len().saturating_sub(1))
            };
            if target_pos == pos {
                return false;
            }
            let target_idx = same_queue_indices[target_pos];
            store.items.swap(cur_idx, target_idx);
            store.rebuild_index();
            true
        };
        if moved {
            self.snapshot_bus.advance_state_epoch();
            self.schedule_downloads_save();
            self.publish_snapshot_immediate();
        }
        moved
    }

    fn spawn_periodic_sync_probe(&self, queue_name: String) {
        let (Some(rt), Some(kernel)) = (self.effective_runtime_handle(), self.upgrade_self())
        else {
            return;
        };
        rt.spawn(async move {
            let candidates: Vec<DownloadItem> = {
                let items = kernel.items.read().unwrap_or_else(|e| e.into_inner());
                items
                    .iter()
                    .filter(|it| {
                        it.queue_name.eq_ignore_ascii_case(&queue_name)
                            && it.status() == DownloadStatus::Completed
                            && !it.is_torrent
                            && !it.is_ytdlp_job
                            && !it.is_gallery_job
                            && (starts_with_ascii_ci(&it.url, "http://")
                                || starts_with_ascii_ci(&it.url, "https://"))
                    })
                    .cloned()
                    .collect()
            };
            if candidates.is_empty() {
                return;
            }
            let client = MhsHttpClient::new(kernel.download_policy.clone());
            for item in candidates {
                let Ok(meta) = client
                    .probe_url_with_spec(HttpRequestSpec::probe_get(&item.url))
                    .await
                else {
                    continue;
                };
                if !meta.success {
                    continue;
                }
                if is_remote_sync_update_available(
                    &meta.etag,
                    &meta.last_modified,
                    meta.content_length,
                    &item,
                ) {
                    let _ = kernel.dispatch(EngineCommand::RedownloadInPlace { id: item.id });
                }
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_create_torrent(
        &self,
        request_id: u64,
        source_path: String,
        output_path: String,
        trackers: Vec<String>,
        web_seeds: Vec<String>,
        is_private: bool,
        piece_length: Option<u64>,
        comment: Option<String>,
    ) {
        let (Some(rt), Some(kernel)) = (self.effective_runtime_handle(), self.upgrade_self())
        else {
            self.snapshot_bus.emit_event(UiEvent::TorrentCreated {
                request_id,
                output_path: None,
                info_hash_hex: None,
                error: Some("background runtime unavailable".to_string()),
            });
            return;
        };
        rt.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                create_torrent_with_options(
                    &source_path,
                    &output_path,
                    trackers,
                    web_seeds,
                    is_private,
                    piece_length,
                    comment,
                )
            })
            .await;
            let ev = match res {
                Ok(Ok((out, hash))) => UiEvent::TorrentCreated {
                    request_id,
                    output_path: Some(out),
                    info_hash_hex: Some(hash),
                    error: None,
                },
                Ok(Err(err)) => UiEvent::TorrentCreated {
                    request_id,
                    output_path: None,
                    info_hash_hex: None,
                    error: Some(err),
                },
                Err(e) => UiEvent::TorrentCreated {
                    request_id,
                    output_path: None,
                    info_hash_hex: None,
                    error: Some(format!("create torrent task panicked: {e}")),
                },
            };
            kernel.snapshot_bus.emit_event(ev);
            kernel.snapshot_bus.trigger_wakeup();
        });
    }

    fn spawn_site_crawl(
        &self,
        request_id: u64,
        start_url: String,
        max_depth: u8,
        same_domain_only: bool,
        preset_index: usize,
        custom_regex: Option<String>,
    ) {
        let (Some(rt), Some(kernel)) = (self.effective_runtime_handle(), self.upgrade_self())
        else {
            self.snapshot_bus.emit_event(UiEvent::SiteCrawlCompleted {
                request_id,
                start_url,
                pages_visited: 0,
                items: Vec::new(),
                cancelled: false,
                error: Some("background runtime unavailable".to_string()),
            });
            return;
        };
        let cancel_flag = Arc::new(AtomicBool::new(false));
        {
            let mut guard = self
                .crawl_cancel_tokens
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.insert(request_id, cancel_flag.clone());
        }
        rt.spawn(async move {
            let client = MhsHttpClient::new(kernel.policy.clone());
            let req = SiteGrabberRequest {
                start_url: start_url.clone(),
                max_depth: max_depth.clamp(1, 3),
                same_domain_only,
                preset: SiteGrabberPreset::from_index(preset_index),
                custom_regex,
                max_pages: 35,
            };
            let ev = match crawl_site(&client, &req, &cancel_flag).await {
                Ok(res) => UiEvent::SiteCrawlCompleted {
                    request_id,
                    start_url: res.start_url,
                    pages_visited: res.pages_visited,
                    items: res
                        .items
                        .into_iter()
                        .map(|it| GrabbedUrlView {
                            url: it.url,
                            title: it.title,
                            extension: it.extension,
                            content_length: it.content_length,
                        })
                        .collect(),
                    cancelled: res.cancelled,
                    error: None,
                },
                Err(err) => UiEvent::SiteCrawlCompleted {
                    request_id,
                    start_url,
                    pages_visited: 0,
                    items: Vec::new(),
                    cancelled: cancel_flag.load(Ordering::Acquire),
                    error: Some(err.to_string()),
                },
            };
            {
                let mut guard = kernel
                    .crawl_cancel_tokens
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                guard.remove(&request_id);
            }
            kernel.snapshot_bus.emit_event(ev);
            kernel.snapshot_bus.trigger_wakeup();
        });
    }

    fn spawn_fetch_rss_feed(&self, request_id: u64, feed_url: String) {
        let (Some(rt), Some(kernel)) = (self.effective_runtime_handle(), self.upgrade_self())
        else {
            self.snapshot_bus.emit_event(UiEvent::RssFeedFetched {
                request_id,
                feed_url,
                feed_title: String::new(),
                entries: Vec::new(),
                error: Some("background runtime unavailable".to_string()),
            });
            return;
        };
        rt.spawn(async move {
            let ev = match kernel.rss_manager.fetch_and_parse_feed(&feed_url).await {
                Ok(parsed) => UiEvent::RssFeedFetched {
                    request_id,
                    feed_url,
                    feed_title: parsed.feed_title,
                    entries: parsed
                        .items
                        .into_iter()
                        .map(|e| RssEntryView {
                            guid: e.guid_id,
                            title: e.title,
                            download_url: e.download_url,
                            size_bytes: e.size_bytes,
                            published_utc: e.published_date,
                        })
                        .collect(),
                    error: None,
                },
                Err(err) => UiEvent::RssFeedFetched {
                    request_id,
                    feed_url,
                    feed_title: String::new(),
                    entries: Vec::new(),
                    error: Some(err.to_string()),
                },
            };
            kernel.snapshot_bus.emit_event(ev);
            kernel.snapshot_bus.trigger_wakeup();
        });
    }

    fn spawn_probe_media(&self, request_id: u64, url: String, is_playlist: bool) {
        let (Some(rt), Some(kernel)) = (self.effective_runtime_handle(), self.upgrade_self())
        else {
            self.snapshot_bus.emit_event(UiEvent::MediaProbeCompleted {
                request_id,
                url,
                is_playlist,
                json_payload: None,
                error: Some("background runtime unavailable".to_string()),
            });
            return;
        };
        rt.spawn(async move {
            let cfg = kernel.config_snapshot();
            let store = kernel.store.clone();
            let url_clone = url.clone();
            let res = tokio::task::spawn_blocking(move || {
                probe_video_info_blocking(&store, &cfg, &url_clone, is_playlist)
            })
            .await;
            let ev = match res {
                Ok(Ok(json_payload)) => UiEvent::MediaProbeCompleted {
                    request_id,
                    url,
                    is_playlist,
                    json_payload: Some(json_payload.to_string()),
                    error: None,
                },
                Ok(Err(err)) => UiEvent::MediaProbeCompleted {
                    request_id,
                    url,
                    is_playlist,
                    json_payload: None,
                    error: Some(err),
                },
                Err(e) => UiEvent::MediaProbeCompleted {
                    request_id,
                    url,
                    is_playlist,
                    json_payload: None,
                    error: Some(format!("media probe panicked: {e}")),
                },
            };
            kernel.snapshot_bus.emit_event(ev);
            kernel.snapshot_bus.trigger_wakeup();
        });
    }

    fn spawn_install_media_helper(&self, request_id: u64, tool: String) {
        let (Some(rt), Some(kernel)) = (self.effective_runtime_handle(), self.upgrade_self())
        else {
            self.snapshot_bus
                .emit_event(UiEvent::MediaHelperInstallProgress {
                    request_id,
                    tool,
                    status: "Failed".to_string(),
                    done: true,
                    ok: false,
                    installed_path: None,
                    error: Some("background runtime unavailable".to_string()),
                });
            return;
        };
        rt.spawn(async move {
            let parsed_tool = match tool.trim().to_ascii_lowercase().as_str() {
                "yt-dlp" | "ytdlp" | "yt_dlp" => Some(HelperTool::YtDlp),
                "ffmpeg" => Some(HelperTool::Ffmpeg),
                "deno" => Some(HelperTool::Deno),
                "gallery-dl" | "gallerydl" | "gallery_dl" => Some(HelperTool::GalleryDl),
                _ => None,
            };
            let Some(helper_tool) = parsed_tool else {
                kernel
                    .snapshot_bus
                    .emit_event(UiEvent::MediaHelperInstallProgress {
                        request_id,
                        tool,
                        status: "Unsupported tool".to_string(),
                        done: true,
                        ok: false,
                        installed_path: None,
                        error: Some("Unsupported media helper tool name".to_string()),
                    });
                kernel.snapshot_bus.trigger_wakeup();
                return;
            };
            let k_cb = kernel.clone();
            let tool_cb = tool.clone();
            let on_status = move |msg: &str| {
                k_cb.snapshot_bus
                    .emit_event(UiEvent::MediaHelperInstallProgress {
                        request_id,
                        tool: tool_cb.clone(),
                        status: msg.to_string(),
                        done: false,
                        ok: true,
                        installed_path: None,
                        error: None,
                    });
                k_cb.snapshot_bus.trigger_wakeup();
            };
            let ev = match kernel
                .media_helpers
                .install_tool(helper_tool, Some(&on_status))
                .await
            {
                Ok(path) => UiEvent::MediaHelperInstallProgress {
                    request_id,
                    tool,
                    status: "Installed".to_string(),
                    done: true,
                    ok: true,
                    installed_path: Some(path.to_string_lossy().into_owned()),
                    error: None,
                },
                Err(err) => UiEvent::MediaHelperInstallProgress {
                    request_id,
                    tool,
                    status: "Failed".to_string(),
                    done: true,
                    ok: false,
                    installed_path: None,
                    error: Some(err.to_string()),
                },
            };
            kernel.snapshot_bus.emit_event(ev);
            kernel.snapshot_bus.trigger_wakeup();
        });
    }

    fn spawn_extract_archive(
        &self,
        request_id: u64,
        archive_path: String,
        dest_dir: String,
        subfolder_mode: String,
        password: Option<String>,
        delete_archive: bool,
    ) {
        let (Some(rt), Some(kernel)) = (self.effective_runtime_handle(), self.upgrade_self())
        else {
            self.snapshot_bus
                .emit_event(UiEvent::ArchiveExtractCompleted {
                    request_id,
                    archive_path,
                    output_root: None,
                    extracted_files: 0,
                    total_bytes: 0,
                    error: Some("background runtime unavailable".to_string()),
                });
            return;
        };
        rt.spawn(async move {
            let cfg = kernel.config_snapshot();
            let mode = if subfolder_mode.trim().eq_ignore_ascii_case("Always") {
                SubfolderMode::Always
            } else if subfolder_mode.trim().eq_ignore_ascii_case("Never") {
                SubfolderMode::Never
            } else {
                SubfolderMode::Smart
            };
            let mut passwords = Vec::new();
            if let Some(p) = password.filter(|s| !s.is_empty()) {
                passwords.push(Zeroizing::new(p));
            }
            for saved in &cfg.saved_archive_passwords {
                let plain = saved.expose();
                if !plain.is_empty() && !passwords.iter().any(|p| p.as_str() == plain) {
                    passwords.push(Zeroizing::new(plain.to_string()));
                }
            }
            let arch_clone = archive_path.clone();
            let req = ExtractRequest {
                archive_path: PathBuf::from(&archive_path),
                dest_dir: PathBuf::from(&dest_dir),
                subfolder_mode: mode,
                passwords,
                write_motw: cfg.write_zone_identifier,
                delete_archive_on_success: delete_archive,
                use_hatch_zip_in_place: cfg.use_hatch_zip_in_place,
                ..Default::default()
            };
            let ev = match tokio::task::spawn_blocking(move || SafeArchiveExtractor::extract(req))
                .await
            {
                Ok(Ok(res)) => UiEvent::ArchiveExtractCompleted {
                    request_id,
                    archive_path: arch_clone,
                    output_root: Some(res.output_root.to_string_lossy().into_owned()),
                    extracted_files: res.extracted_files,
                    total_bytes: res.total_bytes,
                    error: None,
                },
                Ok(Err(err)) => UiEvent::ArchiveExtractCompleted {
                    request_id,
                    archive_path: arch_clone,
                    output_root: None,
                    extracted_files: 0,
                    total_bytes: 0,
                    error: Some(err.to_string()),
                },
                Err(e) => UiEvent::ArchiveExtractCompleted {
                    request_id,
                    archive_path: arch_clone,
                    output_root: None,
                    extracted_files: 0,
                    total_bytes: 0,
                    error: Some(format!("archive extract panicked: {e}")),
                },
            };
            kernel.snapshot_bus.emit_event(ev);
            kernel.snapshot_bus.trigger_wakeup();
        });
    }

    fn register_native_host_for_current_user(
        &self,
        extension_id: Option<&str>,
    ) -> MhsResult<String> {
        let exe_path = std::env::current_exe()?;
        let data_dir = self.store.base_dir();
        let mut allowed_ids: Vec<String> = Vec::new();
        if let Some(raw) = extension_id.map(str::trim).filter(|s| !s.is_empty()) {
            let mut clean = raw;
            if clean.len() >= 19 && clean[..19].eq_ignore_ascii_case("chrome-extension://") {
                clean = &clean[19..];
            }
            let clean = clean.trim_end_matches('/').to_ascii_lowercase();
            if clean.len() != 32 || !clean.bytes().all(|b| (b'a'..=b'p').contains(&b)) {
                return Err(MhsError::Internal(
                    "Please enter a valid Chromium Extension ID (32 lowercase letters a-p)."
                        .to_string(),
                ));
            }
            allowed_ids.push(clean);
        }
        if let Some(exe_dir) = exe_path.parent() {
            let bundled_ext = exe_dir.join("extension");
            if bundled_ext.is_dir()
                && let Some(bundled_id) = compute_unpacked_ext_id(&bundled_ext)
                && !allowed_ids.contains(&bundled_id)
            {
                allowed_ids.push(bundled_id);
            }
        }
        let chromium_manifest_path = data_dir.join(format!("{NATIVE_MESSAGING_HOST_NAME}.json"));
        if let Ok(raw) = std::fs::read_to_string(&chromium_manifest_path)
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
            && let Some(arr) = val.get("allowed_origins").and_then(|v| v.as_array())
        {
            for item in arr {
                if let Some(s) = item.as_str() {
                    let clean = s
                        .trim()
                        .trim_start_matches("chrome-extension://")
                        .trim_end_matches('/')
                        .to_ascii_lowercase();
                    if clean.len() == 32
                        && clean.bytes().all(|b| (b'a'..=b'p').contains(&b))
                        && !allowed_ids.contains(&clean)
                    {
                        allowed_ids.push(clean);
                    }
                }
            }
        }
        if allowed_ids.is_empty() {
            return Err(MhsError::Internal(
                "Please enter a valid Chromium Extension ID (32 lowercase letters a-p)."
                    .to_string(),
            ));
        }
        std::fs::create_dir_all(data_dir)?;
        let exe_safe = exe_path
            .to_string_lossy()
            .replace('"', "")
            .replace('%', "%%");
        let launcher_path = data_dir.join("shihab_native_host_launcher.cmd");
        std::fs::write(
            &launcher_path,
            format!("@echo off\r\n\"{exe_safe}\" --shihab-native-messaging-host\r\n").as_bytes(),
        )?;
        let _ = apply_restricted_file_acl(&launcher_path);
        let origins: Vec<String> = allowed_ids
            .iter()
            .map(|id| format!("chrome-extension://{id}/"))
            .collect();
        let chromium_json = serde_json::to_string_pretty(&serde_json::json!({
            "name": NATIVE_MESSAGING_HOST_NAME,
            "description": "MHS Download Manager Native Messaging Host (mdm.exe)",
            "path": launcher_path.to_string_lossy(),
            "type": "stdio",
            "allowed_origins": origins,
        }))?;
        std::fs::write(&chromium_manifest_path, chromium_json.as_bytes())?;
        let _ = apply_restricted_file_acl(&chromium_manifest_path);

        let firefox_manifest_path =
            data_dir.join(format!("{NATIVE_MESSAGING_HOST_NAME}.firefox.json"));
        let firefox_json = serde_json::to_string_pretty(&serde_json::json!({
            "name": NATIVE_MESSAGING_HOST_NAME,
            "description": "MHS Download Manager Native Messaging Host (mdm.exe)",
            "path": launcher_path.to_string_lossy(),
            "type": "stdio",
            "allowed_extensions": [FIREFOX_EXTENSION_ID],
        }))?;
        std::fs::write(&firefox_manifest_path, firefox_json.as_bytes())?;
        let _ = apply_restricted_file_acl(&firefox_manifest_path);

        write_native_host_keys(&CHROMIUM_NATIVE_HOST_KEYS, &chromium_manifest_path, false)
            .map_err(|e| MhsError::Io(std::io::Error::other(e.to_string())))?;
        write_native_host_keys(&GECKO_NATIVE_HOST_KEYS, &firefox_manifest_path, false)
            .map_err(|e| MhsError::Io(std::io::Error::other(e.to_string())))?;

        Ok(format!(
            "Native Messaging Host registered in HKCU for {} Chromium ID(s) + Firefox ({}).",
            allowed_ids.len(),
            chromium_manifest_path.display()
        ))
    }

    fn spawn_verify_debrid_account(&self, request_id: u64, provider: String, api_token: String) {
        let (Some(rt), Some(kernel)) = (self.effective_runtime_handle(), self.upgrade_self())
        else {
            self.snapshot_bus.emit_event(UiEvent::DebridVerified {
                request_id,
                provider,
                ok: false,
                username: String::new(),
                account_status: String::new(),
                error: Some("background runtime unavailable".to_string()),
            });
            return;
        };
        rt.spawn(async move {
            let mut acct = DebridAccount {
                provider: provider.clone(),
                encrypted_api_token: SecretString::new_plain(api_token),
                enabled: true,
                ..Default::default()
            };
            let res = kernel.debrid_manager.verify_account(&mut acct).await;
            let ev = match res {
                Ok(chk) => UiEvent::DebridVerified {
                    request_id,
                    provider,
                    ok: chk.active,
                    username: acct.username,
                    account_status: chk.status_summary.clone(),
                    error: if chk.active {
                        None
                    } else {
                        Some(chk.status_summary)
                    },
                },
                Err(err) => UiEvent::DebridVerified {
                    request_id,
                    provider,
                    ok: false,
                    username: String::new(),
                    account_status: "Error".to_string(),
                    error: Some(err.to_string()),
                },
            };
            kernel.snapshot_bus.emit_event(ev);
            kernel.snapshot_bus.trigger_wakeup();
        });
    }

    fn spawn_network_diagnostics(&self, request_id: u64) {
        let (Some(rt), Some(kernel)) = (self.effective_runtime_handle(), self.upgrade_self())
        else {
            return;
        };
        rt.spawn(async move {
            let cfg = kernel.config_snapshot();
            let adapters: Vec<NetworkAdapterView> = enumerate_live_adapters()
                .into_iter()
                .map(|a| NetworkAdapterView {
                    display_label: a.display_label(),
                    name: a.name,
                    description: a.description,
                    is_up: a.is_up,
                    ipv4_addrs: a.ipv4_addrs.into_iter().map(|ip| ip.to_string()).collect(),
                    ipv6_addrs: a.ipv6_addrs.into_iter().map(|ip| ip.to_string()).collect(),
                })
                .collect();

            let dns_start = Instant::now();
            let dns_res = tokio::time::timeout(
                Duration::from_secs(5),
                kernel
                    .policy
                    .resolver()
                    .resolve_socket_addrs("github.com", 443),
            )
            .await;
            let dns_latency_ms = dns_start.elapsed().as_millis() as u64;
            let (dns_ok, dns_detail) = match dns_res {
                Ok(Ok(addrs)) if !addrs.is_empty() => (
                    true,
                    format!(
                        "Resolved github.com -> {} ({} ms)",
                        addrs[0].ip(),
                        dns_latency_ms
                    ),
                ),
                Ok(Ok(_)) => (false, "DNS returned 0 addresses".to_string()),
                Ok(Err(e)) => (false, format!("DNS error: {e}")),
                Err(_) => (false, "DNS probe timed out".to_string()),
            };

            let bridge_port = u16::try_from(cfg.local_bridge_port)
                .ok()
                .filter(|&p| p > 0)
                .unwrap_or(45779);
            let bridge_listening = tokio::time::timeout(
                Duration::from_millis(500),
                tokio::net::TcpStream::connect(("127.0.0.1", bridge_port)),
            )
            .await
            .is_ok_and(|r| r.is_ok());

            let report = NetworkDiagnosticsReport {
                dns_mode: cfg.dns_mode.clone(),
                dns_provider: cfg.dns_provider.clone(),
                dns_ok,
                dns_latency_ms,
                dns_detail,
                proxy_mode: cfg.proxy_mode.clone(),
                bound_adapter: if cfg.bound_network_adapter.trim().is_empty() {
                    "Any / System Default".to_string()
                } else {
                    cfg.bound_network_adapter.clone()
                },
                bridge_port,
                bridge_listening,
                remote_web_enabled: cfg.remote_web_enabled,
                remote_web_port: u16::try_from(cfg.remote_web_port).unwrap_or(8463),
                cnl2_enabled: cfg.enable_click_n_load,
                cnl2_port: u16::try_from(cfg.click_n_load_port).unwrap_or(9666),
                adapters,
            };
            kernel
                .snapshot_bus
                .emit_event(UiEvent::NetworkDiagnosticsCompleted { request_id, report });
            kernel.snapshot_bus.trigger_wakeup();
        });
    }

    fn spawn_speed_test(&self, request_id: u64) {
        let (Some(rt), Some(kernel)) = (self.effective_runtime_handle(), self.upgrade_self())
        else {
            return;
        };
        rt.spawn(async move {
            let client = MhsHttpClient::new(kernel.policy.clone());
            let test_url = "https://speed.cloudflare.com/__down?bytes=5000000";
            let start = Instant::now();
            let ev = match tokio::time::timeout(
                Duration::from_secs(15),
                client.send(HttpRequestSpec::probe_get(test_url)),
            )
            .await
            {
                Ok(Ok(mut resp)) if resp.status().is_success() => {
                    let latency_ms = start.elapsed().as_millis() as u64;
                    let dl_start = Instant::now();
                    let mut total_bytes: u64 = 0;
                    while let Ok(Some(chunk)) = resp.chunk().await {
                        total_bytes = total_bytes.saturating_add(chunk.len() as u64);
                        if total_bytes >= 10 * 1024 * 1024
                            || dl_start.elapsed() >= Duration::from_secs(10)
                        {
                            break;
                        }
                    }
                    let secs = dl_start.elapsed().as_secs_f64().max(0.001);
                    let mbps = (total_bytes as f64 * 8.0) / (secs * 1_000_000.0);
                    UiEvent::SpeedTestCompleted {
                        request_id,
                        ok: total_bytes > 0,
                        download_mbps: mbps,
                        latency_ms,
                        server_label: "Cloudflare Edge (speed.cloudflare.com)".to_string(),
                        error: if total_bytes == 0 {
                            Some("Received 0 bytes from speed test endpoint".to_string())
                        } else {
                            None
                        },
                    }
                }
                Ok(Ok(resp)) => UiEvent::SpeedTestCompleted {
                    request_id,
                    ok: false,
                    download_mbps: 0.0,
                    latency_ms: start.elapsed().as_millis() as u64,
                    server_label: "Cloudflare Edge".to_string(),
                    error: Some(format!("HTTP {}", resp.status().as_u16())),
                },
                Ok(Err(e)) => UiEvent::SpeedTestCompleted {
                    request_id,
                    ok: false,
                    download_mbps: 0.0,
                    latency_ms: start.elapsed().as_millis() as u64,
                    server_label: "Cloudflare Edge".to_string(),
                    error: Some(e.to_string()),
                },
                Err(_) => UiEvent::SpeedTestCompleted {
                    request_id,
                    ok: false,
                    download_mbps: 0.0,
                    latency_ms: 15_000,
                    server_label: "Cloudflare Edge".to_string(),
                    error: Some("Speed test timed out".to_string()),
                },
            };
            kernel.snapshot_bus.emit_event(ev);
            kernel.snapshot_bus.trigger_wakeup();
        });
    }

    fn spawn_probe_batch_sizes(&self, request_id: u64, urls: Vec<String>) {
        let (Some(rt), Some(kernel)) = (self.effective_runtime_handle(), self.upgrade_self())
        else {
            return;
        };
        rt.spawn(async move {
            let client = MhsHttpClient::new(kernel.download_policy.clone());
            let mut results = Vec::with_capacity(urls.len());
            for url in urls.into_iter().take(64) {
                let sz = match tokio::time::timeout(
                    Duration::from_secs(5),
                    client.probe_url_with_spec(HttpRequestSpec::probe_get(&url)),
                )
                .await
                {
                    Ok(Ok(meta)) if meta.success && meta.content_length > 0 => meta.content_length,
                    _ => -1,
                };
                results.push((url, sz));
            }
            kernel.snapshot_bus.emit_event(UiEvent::BatchSizesProbed {
                request_id,
                sizes: results,
            });
            kernel.snapshot_bus.trigger_wakeup();
        });
    }

    fn effective_runtime_handle(&self) -> Option<tokio::runtime::Handle> {
        tokio::runtime::Handle::try_current()
            .ok()
            .or_else(|| self.runtime_handle.clone())
    }

    fn upgrade_self(&self) -> Option<Arc<Self>> {
        self.self_weak.get().and_then(Weak::upgrade)
    }
}

impl Drop for AppKernel {
    fn drop(&mut self) {
        self.shutting_down.store(true, Ordering::Release);
        self.persist_debouncer.clear_pending();
        if let Ok(mut active) = self.active_tokens.lock() {
            for (_id, entry) in active.active.drain() {
                entry.cancel.cancel();
            }
            active.latest_run_ids.clear();
        }
    }
}

/// Validates a local `.torrent` file path (rooted non-UNC, no reparse point, `<= 32 MiB`, starts with bencode `'d'`).
pub fn try_validate_local_torrent_file_path(raw_path: &str) -> Option<String> {
    if raw_path.trim().is_empty()
        || has_control_or_newline(raw_path)
        || is_unc_or_device_path(raw_path)
    {
        return None;
    }
    let trimmed = raw_path.trim().trim_matches('"');
    if !trimmed.to_ascii_lowercase().ends_with(".torrent") || !is_rooted_drive_path(trimmed) {
        return None;
    }
    let full = get_long_path_no_verbatim(Path::new(trimmed)).ok()?;
    let full_str = full.to_str()?;
    if is_unc_or_device_path(full_str) || has_reparse_point_in_path(&full) {
        return None;
    }
    let meta = std::fs::symlink_metadata(&full).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let len = meta.len();
    if len <= 2 || len > MAX_LOCAL_TORRENT_BYTES {
        return None;
    }
    let mut file = File::open(&full).ok()?;
    let mut first = [0u8; 1];
    file.read_exact(&mut first).ok()?;
    if first[0] != b'd' {
        return None;
    }
    Some(full_str.to_string())
}

/// Normalizes and validates an untrusted `saveDir` against `C:\PROGRA~1`, `System32`, UNC/device paths,
/// reparse points, AppData\ShihabMehediIDM, and `mdm.exe` directory (`SEC-04`), returning `None` if unsafe.
pub fn normalize_safe_capture_save_directory(
    raw_dir: &str,
    store_base_dir: &Path,
) -> Option<String> {
    if raw_dir.trim().is_empty()
        || has_control_or_newline(raw_dir)
        || is_unc_or_device_path(raw_dir)
    {
        return None;
    }
    let trimmed = raw_dir.trim().trim_matches('"');
    if !is_rooted_drive_path(trimmed) {
        return None;
    }

    let full_path = get_long_path_no_verbatim(Path::new(trimmed)).ok()?;
    let full_raw = full_path.to_str()?;
    let full = strip_verbatim_prefix(full_raw)
        .trim_end_matches(['\\', '/'])
        .to_string();
    let full_bytes = full.as_bytes();
    if full.len() < 4 || full_bytes.get(1) != Some(&b':') {
        return None;
    }
    if is_unc_or_device_path(&full) || has_reparse_point_in_path(Path::new(&full)) {
        return None;
    }

    let mut blocked_roots: Vec<String> = Vec::new();
    for env_key in [
        "WINDIR",
        "SystemRoot",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "ProgramData",
        "ALLUSERSPROFILE",
    ] {
        if let Some(val) = std::env::var_os(env_key) {
            push_normalized_root(&mut blocked_roots, Path::new(&val));
        }
    }

    if let Some(win_dir) = std::env::var_os("WINDIR").or_else(|| std::env::var_os("SystemRoot")) {
        let win_p = PathBuf::from(&win_dir);
        push_normalized_root(&mut blocked_roots, &win_p.join("System32"));
        push_normalized_root(&mut blocked_roots, &win_p.join("SysWOW64"));
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        let startup = PathBuf::from(appdata)
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("Startup");
        push_normalized_root(&mut blocked_roots, &startup);
    }
    if let Some(prog_data) =
        std::env::var_os("ProgramData").or_else(|| std::env::var_os("ALLUSERSPROFILE"))
    {
        let common_startup = PathBuf::from(prog_data)
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("Startup");
        push_normalized_root(&mut blocked_roots, &common_startup);
    }
    if let Ok(local_app_data) = mhs_win32::acl::get_local_app_data_dir() {
        push_normalized_root(&mut blocked_roots, &local_app_data.join("ShihabMehediIDM"));
    }
    push_normalized_root(&mut blocked_roots, store_base_dir);

    let full_lower = full.to_ascii_lowercase();
    for blocked in &blocked_roots {
        let b_lower = blocked.to_ascii_lowercase();
        if full_lower == b_lower || full_lower.starts_with(&format!("{b_lower}\\")) {
            return None;
        }
    }

    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        let mut exe_roots = Vec::new();
        push_normalized_root(&mut exe_roots, exe_dir);
        for exe_root in exe_roots {
            if full_lower == exe_root.to_ascii_lowercase() {
                return None;
            }
        }
    }

    Some(full)
}

fn push_normalized_root(out: &mut Vec<String>, path: &Path) {
    if path.as_os_str().is_empty() {
        return;
    }
    let resolved = get_long_path_no_verbatim(path).unwrap_or_else(|_| path.to_path_buf());
    if let Some(s) = resolved.to_str() {
        let clean = strip_verbatim_prefix(s).trim_end_matches(['\\', '/']);
        if !clean.is_empty() {
            out.push(clean.to_string());
        }
    }
}

fn is_rooted_drive_path(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

fn has_control_or_newline(raw: &str) -> bool {
    raw.chars()
        .any(|ch| (ch as u32) < 0x20 || ch as u32 == 0x7F)
}

fn is_magnet_or_torrent_input(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("magnet:?") {
        return true;
    }
    if lower.ends_with(".torrent") {
        return true;
    }
    if let Ok(u) = Url::parse(trimmed) {
        return u.path().to_ascii_lowercase().ends_with(".torrent");
    }
    false
}

fn resolve_category_for_file(
    cfg: &AppConfig,
    file_name: &str,
    store_base_dir: &Path,
) -> CategoryRule {
    let ext = Path::new(file_name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    for cat in &cfg.categories {
        if cat.matches_extension(ext) {
            return cat.clone();
        }
    }
    for cat in &cfg.categories {
        if cat.name.eq_ignore_ascii_case("General") {
            return cat.clone();
        }
    }
    CategoryRule {
        name: "General".to_string(),
        extensions_space_separated: String::new(),
        default_folder: default_downloads_root(store_base_dir)
            .to_string_lossy()
            .into_owned(),
        remember_last_save_path: true,
        ..Default::default()
    }
}

fn default_downloads_root(fallback_base: &Path) -> PathBuf {
    if let Some(profile) = std::env::var_os("USERPROFILE")
        && !profile.is_empty()
    {
        return PathBuf::from(profile).join("Downloads");
    }
    fallback_base.join("Downloads")
}

fn ensure_unique_filename_in_dir(dir: &Path, raw_name: &str) -> String {
    let safe = sanitize_file_name(raw_name);
    let Ok(initial) = resolve_path_strictly_under_root(dir, &safe) else {
        return safe;
    };
    if !initial.exists() {
        return safe;
    }
    let (stem, ext) = match safe.rfind('.') {
        Some(dot) if dot > 0 => (&safe[..dot], &safe[dot..]),
        _ => (safe.as_str(), ""),
    };
    for idx in 1..10_000usize {
        let candidate_name = format!("{stem} ({idx}){ext}");
        if let Ok(candidate_path) = resolve_path_strictly_under_root(dir, &candidate_name)
            && !candidate_path.exists()
        {
            return candidate_name;
        }
    }
    safe
}

fn ensure_safe_directory_exists(dir: &Path) -> MhsResult<()> {
    if dir.as_os_str().is_empty() || dir.to_str().is_some_and(|s| s.trim().is_empty()) {
        return Err(MhsError::PathUnsafe("empty save_directory".into()));
    }
    if has_reparse_point_in_path(dir) {
        return Err(MhsError::PathUnsafe(format!(
            "unsafe NTFS reparse point in save_directory: {}",
            dir.display()
        )));
    }
    std::fs::create_dir_all(dir)?;
    if has_reparse_point_in_path(dir) {
        return Err(MhsError::PathUnsafe(format!(
            "unsafe NTFS reparse point in save_directory: {}",
            dir.display()
        )));
    }
    Ok(())
}

/// Safely removes the target file and any sibling `.part` file strictly contained inside
/// `it.save_directory`, skipping UNC/device paths and NTFS reparse points.
pub fn delete_item_files_safely(it: &DownloadItem) {
    let mut files_to_delete = Vec::new();
    collect_safe_item_delete_targets(it, &mut files_to_delete);
    for path in files_to_delete {
        if is_safe_regular_file_for_delete(&path) {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn collect_safe_item_delete_targets(it: &DownloadItem, out: &mut Vec<PathBuf>) {
    let Some(norm_dir) = normalize_delete_root_dir(&it.save_directory) else {
        return;
    };

    let safe_name = sanitize_file_name(&it.file_name);
    if let Ok(target) = resolve_path_strictly_under_root(&norm_dir, &safe_name)
        && let Some(norm_target) = normalize_and_verify_under_dir(&norm_dir, &target)
    {
        out.push(norm_target);
    }

    if let Some(safe_part) = resolve_part_file_strictly_under_dir(&norm_dir, &it.part_file_path) {
        out.push(safe_part);
    }
}

fn normalize_delete_root_dir(raw_dir: &str) -> Option<PathBuf> {
    let trimmed = raw_dir.trim().trim_matches('"');
    if trimmed.is_empty()
        || has_control_or_newline(trimmed)
        || is_unc_or_device_path(raw_dir)
        || is_unc_or_device_path(trimmed)
        || !is_rooted_drive_path(trimmed)
    {
        return None;
    }

    let long_path = get_long_path_no_verbatim(Path::new(trimmed)).ok()?;
    let long_str = strip_verbatim_prefix(long_path.to_str()?);
    if is_unc_or_device_path(long_str) {
        return None;
    }
    let trimmed_root = if long_str.len() > 3 {
        long_str.trim_end_matches(['\\', '/'])
    } else {
        long_str
    };
    let root_path = Path::new(trimmed_root);
    if has_reparse_point_in_path(root_path) {
        return None;
    }
    Some(root_path.to_path_buf())
}

fn resolve_part_file_strictly_under_dir(norm_dir: &Path, raw_part: &str) -> Option<PathBuf> {
    let trimmed = raw_part.trim();
    if trimmed.is_empty()
        || trimmed.contains('"')
        || has_control_or_newline(trimmed)
        || is_unc_or_device_path(trimmed)
    {
        return None;
    }

    if !is_rooted_drive_path(trimmed) {
        if trimmed.starts_with(['\\', '/']) || trimmed.contains(':') {
            return None;
        }
        let resolved = resolve_path_strictly_under_root(norm_dir, trimmed).ok()?;
        return normalize_and_verify_under_dir(norm_dir, &resolved);
    }

    if trimmed.get(2..).is_some_and(|tail| tail.contains(':')) {
        return None;
    }
    normalize_and_verify_under_dir(norm_dir, Path::new(trimmed))
}

fn normalize_and_verify_under_dir(norm_dir: &Path, candidate: &Path) -> Option<PathBuf> {
    let long_cand = get_long_path_no_verbatim(candidate).ok()?;
    let long_str = strip_verbatim_prefix(long_cand.to_str()?);
    if long_str.len() <= 3
        || is_unc_or_device_path(long_str)
        || long_str.get(2..).is_some_and(|tail| tail.contains(':'))
    {
        return None;
    }
    let norm_cand = PathBuf::from(long_str);
    if !strictly_contained_under_dir(norm_dir, &norm_cand) || has_reparse_point_in_path(&norm_cand)
    {
        return None;
    }
    Some(norm_cand)
}

fn strictly_contained_under_dir(dir: &Path, cand: &Path) -> bool {
    let Some(dir_comps) = normalized_components_lower(dir) else {
        return false;
    };
    let Some(cand_comps) = normalized_components_lower(cand) else {
        return false;
    };
    cand_comps.len() > dir_comps.len() && cand_comps[..dir_comps.len()] == dir_comps[..]
}

fn normalized_components_lower(path: &Path) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(pref) => {
                out.push(pref.as_os_str().to_string_lossy().to_ascii_lowercase());
            }
            Component::RootDir => {
                out.push("\\".to_string());
            }
            Component::Normal(seg) => {
                let lower = seg.to_string_lossy().to_ascii_lowercase();
                if lower.contains(':') || lower == "." || lower == ".." {
                    return None;
                }
                out.push(lower);
            }
            Component::CurDir | Component::ParentDir => return None,
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

fn is_safe_regular_file_for_delete(path: &Path) -> bool {
    !has_reparse_point_in_path(path)
        && std::fs::symlink_metadata(path)
            .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_file())
}

fn sync_partial_transfer_fields(
    dst: &mut DownloadItem,
    src: &DownloadItem,
    initial_file_name: &str,
) {
    if src.downloaded_bytes > dst.downloaded_bytes {
        dst.downloaded_bytes = src.downloaded_bytes;
    }
    if src.total_bytes > 0 {
        dst.total_bytes = src.total_bytes;
    }
    if src.torrent_uploaded_bytes > dst.torrent_uploaded_bytes {
        dst.torrent_uploaded_bytes = src.torrent_uploaded_bytes;
    }
    dst.resume_supported = src.resume_supported;
    dst.segments = src.segments.clone();
    dst.part_file_path = src.part_file_path.clone();
    dst.etag = src.etag.clone();
    dst.etag_host = src.etag_host.clone();
    dst.server_last_modified = src.server_last_modified.clone();
    dst.server_ip = src.server_ip.clone();
    dst.server_country_code = src.server_country_code.clone();
    if !src.file_name.is_empty()
        && (src.file_name != initial_file_name || dst.file_name == initial_file_name)
    {
        dst.file_name = src.file_name.clone();
    }
}

/// Merges ONLY transfer-owned outcome fields into the live `DownloadItem` on completion so
/// concurrent user edits (`queue_name`, `category_name`, `description`, speed limits, completion
/// flags, `expected_checksum`, `auto_extract`, `archive_password`, etc.) are never clobbered (H-5).
fn sync_completed_transfer_fields(
    dst: &mut DownloadItem,
    src: &DownloadItem,
    initial_file_name: &str,
    initial_deferred_rename: &str,
) {
    dst.url = src.url.clone();
    if !src.file_name.is_empty()
        && (src.file_name != initial_file_name || dst.file_name == initial_file_name)
    {
        dst.file_name = src.file_name.clone();
    }
    if dst.save_directory.trim().is_empty() && !src.save_directory.trim().is_empty() {
        dst.save_directory = src.save_directory.clone();
    }
    if dst.category_name.trim().is_empty() && !src.category_name.trim().is_empty() {
        dst.category_name = src.category_name.clone();
    }
    if src.total_bytes >= 0 {
        dst.total_bytes = src.total_bytes;
    }
    if src.downloaded_bytes >= 0 {
        dst.downloaded_bytes = src.downloaded_bytes;
    }
    if src.torrent_uploaded_bytes > dst.torrent_uploaded_bytes {
        dst.torrent_uploaded_bytes = src.torrent_uploaded_bytes;
    }
    dst.resume_supported = src.resume_supported;
    dst.sha256_hex = src.sha256_hex.clone();
    dst.computed_checksum = src.computed_checksum.clone();
    dst.checksum_status = src.checksum_status.clone();
    dst.server_last_modified = src.server_last_modified.clone();
    dst.etag = src.etag.clone();
    dst.etag_host = src.etag_host.clone();
    dst.server_ip = src.server_ip.clone();
    dst.server_country_code = src.server_country_code.clone();
    dst.is_hls_stream = src.is_hls_stream;
    dst.is_torrent = src.is_torrent;
    dst.is_live_stream = src.is_live_stream;
    dst.omit_cookies = src.omit_cookies;
    dst.origin_header = src.origin_header.clone();
    dst.audio_companion_url = src.audio_companion_url.clone();
    dst.audio_companion_bytes = src.audio_companion_bytes;
    dst.user_agent = src.user_agent.clone();
    dst.part_file_path = src.part_file_path.clone();
    dst.segments = src.segments.clone();
    if src.deferred_rename_target.is_empty()
        && dst.deferred_rename_target == initial_deferred_rename
    {
        dst.deferred_rename_target.clear();
    }
}

fn registrable_site_key(raw_host: &str) -> Option<String> {
    let host = raw_host.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || host.starts_with('[') || host.parse::<std::net::IpAddr>().is_ok() {
        return None;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 || labels.iter().any(|l| l.is_empty()) {
        return None;
    }

    // Refuse cross-subdomain cookie sharing across multi-tenant hosting suffixes.
    const MULTI_TENANT_SUFFIXES: &[&str] = &[
        "github.io",
        "githubusercontent.com",
        "gitlab.io",
        "pages.dev",
        "workers.dev",
        "netlify.app",
        "vercel.app",
        "herokuapp.com",
        "appspot.com",
        "azurewebsites.net",
        "cloudfront.net",
        "amazonaws.com",
        "storage.googleapis.com",
        "blob.core.windows.net",
        "firebaseapp.com",
        "web.app",
        "r2.dev",
        "fly.dev",
        "onrender.com",
        "surge.sh",
    ];
    if MULTI_TENANT_SUFFIXES
        .iter()
        .any(|&sfx| host == sfx || host.ends_with(&format!(".{sfx}")))
    {
        return None;
    }

    let last_two = format!("{}.{}", labels[labels.len() - 2], labels[labels.len() - 1]);
    const TWO_LABEL_PUBLIC_SUFFIXES: &[&str] = &[
        "co.uk", "org.uk", "ac.uk", "gov.uk", "com.au", "net.au", "org.au", "co.jp", "ne.jp",
        "or.jp", "com.br", "com.cn", "com.tw", "com.hk", "com.sg", "co.in", "co.nz", "co.za",
        "co.kr", "com.mx", "com.ar", "com.tr", "com.bd", "org.bd", "ac.bd", "edu.bd", "gov.bd",
    ];
    if TWO_LABEL_PUBLIC_SUFFIXES.contains(&last_two.as_str()) {
        if labels.len() < 3 {
            return None;
        }
        return Some(format!("{}.{last_two}", labels[labels.len() - 3]));
    }
    Some(last_two)
}

/// Returns `true` only when `link_url` is same-origin with `page_url` OR same-site HTTPS without
/// downgrading `https -> http` (HIGH-02 / AUD-P2-03).
fn should_attach_batch_cookies(page_url: Option<&Url>, link_url: &Url) -> bool {
    let Some(page) = page_url else {
        return false;
    };
    let link_scheme = link_url.scheme();
    if !(link_scheme.eq_ignore_ascii_case("http") || link_scheme.eq_ignore_ascii_case("https")) {
        return false;
    }
    if is_same_http_origin(page, link_url) {
        return true;
    }
    if !(page.scheme().eq_ignore_ascii_case("https") && link_scheme.eq_ignore_ascii_case("https")) {
        return false;
    }
    let Some(page_site) = registrable_site_key(page.host_str().unwrap_or("")) else {
        return false;
    };
    let Some(link_site) = registrable_site_key(link_url.host_str().unwrap_or("")) else {
        return false;
    };
    page_site == link_site
}

fn resolve_ytdlp_rate_limit_bps(item: &DownloadItem, cfg: &AppConfig) -> u64 {
    let item_bps = if item.use_item_speed_limit && item.item_speed_limit_kb > 0 {
        (item.item_speed_limit_kb as u64).saturating_mul(1024)
    } else {
        0
    };
    let global_bps = if cfg.global_speed_limiter_enabled && cfg.global_speed_limit_kb > 0 {
        (cfg.global_speed_limit_kb as u64).saturating_mul(1024)
    } else {
        0
    };
    match (item_bps, global_bps) {
        (0, 0) => 0,
        (a, 0) => a,
        (0, b) => b,
        (a, b) => a.min(b),
    }
}

fn is_placeholder_file_name(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("download.bin")
        || trimmed.eq_ignore_ascii_case("shihab_download.bin")
        || trimmed.eq_ignore_ascii_case("videoplayback")
        || trimmed.eq_ignore_ascii_case("uc")
}

fn is_google_drive_host(raw_url: &str) -> bool {
    let Ok(u) = Url::parse(raw_url.trim()) else {
        return false;
    };
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    host == "drive.google.com" || host == "drive.usercontent.google.com"
}

struct RefreshedYouTubeStream {
    url: String,
    size_bytes: i64,
    audio_url: Option<String>,
    audio_bytes: i64,
    user_agent: String,
    title: String,
}

fn apply_refreshed_youtube_stream(
    work_item: &mut DownloadItem,
    refreshed: RefreshedYouTubeStream,
    reset_transfer_state: bool,
) {
    if reset_transfer_state {
        let save_dir = PathBuf::from(work_item.save_directory.trim());
        if !save_dir.as_os_str().is_empty() {
            if !work_item.part_file_path.trim().is_empty()
                && let Ok(part_path) = mhs_core::path_safety::resolve_part_file_strictly_under_dir(
                    &save_dir,
                    work_item.part_file_path.trim(),
                    &work_item.file_name,
                )
                && is_safe_regular_file_for_delete(&part_path)
            {
                let _ = std::fs::remove_file(&part_path);
            }
            if !work_item.file_name.trim().is_empty() {
                if let Ok(shihab_part) = mhs_core::path_safety::resolve_part_file_strictly_under_dir(
                    &save_dir,
                    "",
                    &work_item.file_name,
                ) && is_safe_regular_file_for_delete(&shihab_part)
                {
                    let _ = std::fs::remove_file(&shihab_part);
                }
                let safe_name = sanitize_file_name(&work_item.file_name);
                if let Ok(mhs_part) = mhs_core::path_safety::resolve_part_file_strictly_under_dir(
                    &save_dir,
                    &format!("{safe_name}.mhs.part"),
                    &work_item.file_name,
                ) && is_safe_regular_file_for_delete(&mhs_part)
                {
                    let _ = std::fs::remove_file(&mhs_part);
                }
            }
        }
        work_item.segments.clear();
        work_item.downloaded_bytes = 0;
        work_item.part_file_path.clear();
        work_item.etag.clear();
        work_item.etag_host.clear();
        work_item.server_last_modified.clear();
    }

    work_item.url = refreshed.url;
    work_item.total_bytes = if refreshed.size_bytes > 0 {
        refreshed.size_bytes
    } else {
        -1
    };
    if let Some(audio) = refreshed.audio_url {
        work_item.audio_companion_url = audio;
        work_item.audio_companion_bytes = if refreshed.audio_bytes > 0 {
            refreshed.audio_bytes
        } else {
            -1
        };
    }
    if !refreshed.user_agent.trim().is_empty() {
        work_item.user_agent = refreshed.user_agent;
    }
    if is_direct_mobile_googlevideo_url(&work_item.url) {
        work_item.omit_cookies = true;
        work_item.origin_header.clear();
    } else {
        work_item.omit_cookies = false;
    }
    if (is_placeholder_file_name(&work_item.file_name)
        || work_item.file_name.trim().eq_ignore_ascii_case("watch"))
        && !refreshed.title.trim().is_empty()
    {
        let base_title = sanitize_file_name(refreshed.title.trim());
        if !base_title.is_empty() {
            let save_dir = Path::new(work_item.save_directory.trim());
            let desired = format!("{base_title}.mp4");
            work_item.file_name = if !save_dir.as_os_str().is_empty() {
                ensure_unique_filename_in_dir(save_dir, &desired)
            } else {
                desired
            };
        }
    }
}

/// Summary file entry produced by [`inspect_torrent_target_blocking`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentInspectFileSummary {
    pub index: usize,
    pub relative_path: String,
    pub size_bytes: i64,
}

/// Summary metadata produced by [`inspect_torrent_target_blocking`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentInspectSummary {
    pub name: String,
    pub info_hash_hex: String,
    pub total_bytes: i64,
    pub is_private: bool,
    pub tracker_count: usize,
    pub files: Vec<TorrentInspectFileSummary>,
}

fn run_blocking_on_current_thread_rt<F, T>(fut_factory: F) -> Result<T, String>
where
    F: FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>> + Send + 'static,
    T: Send + 'static,
{
    let exec = move || -> Result<T, String> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        Ok(rt.block_on(fut_factory()))
    };
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::spawn(exec)
            .join()
            .map_err(|_| "media worker thread panicked".to_string())?
    } else {
        exec()
    }
}

/// Resolves YouTube InnerTube streams pre-Tokio for the Native Messaging Host fallback path.
pub fn resolve_youtube_streams_blocking(
    cfg: &AppConfig,
    video_id: &str,
    visitor_data: &str,
) -> YouTubeStreamsReply {
    let cfg_owned = cfg.clone();
    let vid = video_id.to_string();
    let vis = visitor_data.to_string();
    let vid_fallback = video_id.to_string();
    match run_blocking_on_current_thread_rt(move || {
        Box::pin(async move {
            let nic = Arc::new(NicBindingManager::new(
                cfg_owned.bound_network_adapter.clone(),
            ));
            let policy =
                NetworkPolicyManager::with_components(cfg_owned, nic, LoopbackPolicy::Deny);
            let resolver = YouTubeInnerTubeResolver::new(policy);
            resolver.resolve_streams(&vid, &vis, false).await
        })
    }) {
        Ok(reply) => reply,
        Err(err) => YouTubeStreamsReply {
            ok: false,
            video_id: vid_fallback,
            error: err,
            ..Default::default()
        },
    }
}

/// Probes video/playlist metadata pre-Tokio via `MediaHelpersManager::query_video_or_playlist_info`.
pub fn probe_video_info_blocking(
    store: &StateStore,
    cfg: &AppConfig,
    target_url: &str,
    is_playlist: bool,
) -> Result<serde_json::Value, String> {
    let base_dir = store.base_dir().to_path_buf();
    let cfg_owned = cfg.clone();
    let url_owned = target_url.to_string();
    run_blocking_on_current_thread_rt(move || {
        Box::pin(async move {
            let nic = Arc::new(NicBindingManager::new(
                cfg_owned.bound_network_adapter.clone(),
            ));
            let policy =
                NetworkPolicyManager::with_components(cfg_owned.clone(), nic, LoopbackPolicy::Deny);
            let helpers = MediaHelpersManager::new(base_dir, policy);
            helpers
                .query_video_or_playlist_info(&url_owned, is_playlist, &cfg_owned)
                .await
                .map_err(|e| e.to_string())
        })
    })?
}

/// Installs/updates a managed media helper (`ytdlp`, `ffmpeg`, `deno`, `gallery-dl`) with fail-closed SHA-256 verification.
pub fn install_media_helper_blocking(
    store: &StateStore,
    cfg: &AppConfig,
    tool_name: &str,
) -> Result<String, String> {
    let tool = HelperTool::from_name(tool_name)
        .ok_or_else(|| format!("Unknown helper tool: {tool_name}"))?;
    let base_dir = store.base_dir().to_path_buf();
    let cfg_owned = cfg.clone();
    let installed_path = run_blocking_on_current_thread_rt(move || {
        Box::pin(async move {
            let nic = Arc::new(NicBindingManager::new(
                cfg_owned.bound_network_adapter.clone(),
            ));
            let policy =
                NetworkPolicyManager::with_components(cfg_owned, nic, LoopbackPolicy::Deny);
            let helpers = MediaHelpersManager::new(base_dir, policy);
            helpers
                .install_tool(tool, None)
                .await
                .map_err(|e| e.to_string())
        })
    })??;
    Ok(format!(
        "{} SHA-256 verified and installed at {}",
        tool.exe_name(),
        installed_path.display()
    ))
}

/// Checks GitHub Releases pre-Tokio using `AutoUpdater::check_for_updates`.
pub fn check_for_updates_blocking(
    cfg: &AppConfig,
    ignore_skipped: bool,
) -> Result<UpdateCheckResult, String> {
    let cfg_owned = cfg.clone();
    run_blocking_on_current_thread_rt(move || {
        Box::pin(async move {
            let nic = Arc::new(NicBindingManager::new(
                cfg_owned.bound_network_adapter.clone(),
            ));
            let policy =
                NetworkPolicyManager::with_components(cfg_owned.clone(), nic, LoopbackPolicy::Deny);
            let updater = AutoUpdater::new(policy);
            updater
                .check_for_updates(
                    &cfg_owned,
                    ReleaseCheckOptions {
                        ignore_skipped_version: ignore_skipped,
                        include_prereleases: None,
                    },
                )
                .await
                .map_err(|e| e.to_string())
        })
    })?
}

/// Builds command-line arguments for launching a verified update package (`InstalledSetup` passes
/// `--shihab-install-dir`, `--shihab-updated-from`, and `--shihab-wait-pid` alongside Inno flags;
/// `Portable` passes `--shihab-updated-from` for in-place relaunch cleanup).
pub fn build_verified_update_launch_args_for_dir(
    install_mode: mhs_media::InstallMode,
    install_dir: Option<&Path>,
    current_version: &str,
    current_pid: u32,
) -> String {
    build_verified_update_launch_args_with_stage(
        install_mode,
        install_dir,
        current_version,
        current_pid,
        None,
    )
}

/// Builds command-line arguments for launching a verified update package, optionally passing
/// `--shihab-cleanup-stage <stage_dir>` for `v2.2.0+` `InstalledSetup` installers.
pub fn build_verified_update_launch_args_with_stage(
    install_mode: mhs_media::InstallMode,
    install_dir: Option<&Path>,
    current_version: &str,
    current_pid: u32,
    cleanup_stage_dir: Option<&Path>,
) -> String {
    match install_mode {
        mhs_media::InstallMode::InstalledSetup => {
            let pid_str = current_pid.to_string();
            let dir_str = install_dir
                .and_then(|p| p.to_str())
                .map(strip_verbatim_prefix)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let stage_str = cleanup_stage_dir
                .and_then(|p| p.to_str())
                .map(strip_verbatim_prefix)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let mut args: Vec<&str> = vec![
                "/VERYSILENT",
                "/NORESTART",
                "/CLOSEAPPLICATIONS",
                "/RESTARTAPPLICATIONS",
                "/SUPPRESSMSGBOXES",
                "--shihab-updated-from",
                current_version,
                "--shihab-wait-pid",
                &pid_str,
            ];
            if let Some(ref dir) = dir_str {
                args.push("--shihab-install-dir");
                args.push(dir);
            }
            if let Some(ref stage) = stage_str {
                args.push("--shihab-cleanup-stage");
                args.push(stage);
            }
            mhs_win32::build_windows_command_line(&args)
        }
        mhs_media::InstallMode::Portable => {
            let trimmed = current_version.trim();
            if trimmed.is_empty() {
                String::new()
            } else {
                mhs_win32::build_windows_command_line(&["--shihab-updated-from", trimmed])
            }
        }
    }
}

fn target_supports_cleanup_stage_flag(target_version: &str) -> bool {
    compare_semver(target_version, "2.2.0") != std::cmp::Ordering::Less
}

fn find_catalog_entry<'a>(
    releases: &'a [ReleaseCatalogEntry],
    query: &str,
) -> Option<&'a ReleaseCatalogEntry> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(exact) = releases
        .iter()
        .find(|r| r.tag_name.eq_ignore_ascii_case(trimmed))
    {
        return Some(exact);
    }
    let norm = normalize_version_string(trimmed);
    if norm == "0.0.0" {
        return None;
    }
    releases
        .iter()
        .find(|r| normalize_version_string(&r.version) == norm)
}

fn verified_update_needs_elevation(install_mode: mhs_media::InstallMode) -> bool {
    if !matches!(install_mode, mhs_media::InstallMode::InstalledSetup) {
        return false;
    }
    let Some(exe_dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
    else {
        return false;
    };
    let norm_dir = get_long_path_no_verbatim(&exe_dir)
        .unwrap_or(exe_dir)
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_ascii_lowercase();
    for var in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
        if let Some(pf_raw) = std::env::var_os(var) {
            let pf = get_long_path_no_verbatim(Path::new(&pf_raw))
                .unwrap_or_else(|_| PathBuf::from(pf_raw))
                .to_string_lossy()
                .trim_end_matches(['\\', '/'])
                .to_ascii_lowercase();
            if !pf.is_empty()
                && (norm_dir == pf
                    || (norm_dir.starts_with(&pf)
                        && norm_dir.as_bytes().get(pf.len()) == Some(&b'\\')))
            {
                return true;
            }
        }
    }
    let probe = Path::new(&norm_dir).join(format!(".shihab_upd_probe_{}.tmp", std::process::id()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(f) => {
            drop(f);
            let _ = std::fs::remove_file(&probe);
            false
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => true,
        Err(_) => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_verified_package_handoff_raw<F>(
    pinned: PinnedVerifiedInstaller,
    install_mode: InstallMode,
    current_version: &str,
    target_version: &str,
    direction: VersionSwitchDirection,
    latest_known_version: Option<&str>,
    data_dir: &Path,
    on_history_saved: F,
) -> MhsResult<(PathBuf, VersionHistoryFile)>
where
    F: FnOnce(&VersionHistoryFile),
{
    let stage_dir_owned = pinned
        .stage_dir()
        .map(Path::to_path_buf)
        .or_else(|| pinned.path().parent().map(Path::to_path_buf));

    match install_mode {
        InstallMode::Portable => {
            let current_exe = std::env::current_exe().map_err(MhsError::Io)?;
            let stage_dir = stage_dir_owned
                .as_deref()
                .ok_or_else(|| MhsError::Internal("missing update staging directory".into()))?;
            let swapped_exe = apply_portable_in_place_swap(pinned, &current_exe, stage_dir)?;
            let history = record_version_switch(
                data_dir,
                current_version,
                target_version,
                direction,
                latest_known_version,
            )?;
            on_history_saved(&history);
            let launch_args = build_verified_update_launch_args_for_dir(
                InstallMode::Portable,
                current_exe.parent(),
                current_version,
                std::process::id(),
            );
            spawn_detached_shell_execute(&swapped_exe, &launch_args, false)
                .map_err(|e| MhsError::Io(std::io::Error::other(e.to_string())))?;
            Ok((swapped_exe, history))
        }
        InstallMode::InstalledSetup => {
            let exe_parent = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(Path::to_path_buf));
            let supports_cleanup_flag = target_supports_cleanup_stage_flag(target_version);
            let cleanup_arg = supports_cleanup_flag
                .then_some(stage_dir_owned.as_deref())
                .flatten();
            let launch_args = build_verified_update_launch_args_with_stage(
                InstallMode::InstalledSetup,
                exe_parent.as_deref(),
                current_version,
                std::process::id(),
                cleanup_arg,
            );
            let needs_runas = verified_update_needs_elevation(InstallMode::InstalledSetup);
            let staged_path = pinned.path().to_path_buf();
            pinned.launch_with(|exe| {
                spawn_detached_shell_execute(exe, &launch_args, needs_runas)
                    .map_err(|e| MhsError::Io(std::io::Error::other(e.to_string())))
            })?;
            drop(pinned);
            if !supports_cleanup_flag && let Some(ref stage_dir) = stage_dir_owned {
                let _ = schedule_delete_tree_on_reboot(stage_dir);
            }
            let history = record_version_switch(
                data_dir,
                current_version,
                target_version,
                direction,
                latest_known_version,
            )?;
            on_history_saved(&history);
            Ok((staged_path, history))
        }
    }
}

fn sync_store_skipped_version_after_switch(
    store: &StateStore,
    history: &VersionHistoryFile,
    direction: VersionSwitchDirection,
) {
    if let Ok(mut live_cfg) = store.load_config() {
        match direction {
            VersionSwitchDirection::Rollback => {
                if !history.rollback_baseline_version.trim().is_empty() {
                    live_cfg.skipped_update_version = history.rollback_baseline_version.clone();
                    let _ = store.save_config(&live_cfg);
                }
            }
            VersionSwitchDirection::Upgrade => {
                if !history.rolled_back_mode && !live_cfg.skipped_update_version.is_empty() {
                    live_cfg.skipped_update_version.clear();
                    let _ = store.save_config(&live_cfg);
                }
            }
            VersionSwitchDirection::Reinstall => {}
        }
    }
}

/// Lists available GitHub Releases pre-Tokio using `AutoUpdater::list_releases`.
pub fn list_releases_blocking(
    cfg: &AppConfig,
    include_prereleases: Option<bool>,
) -> Result<ReleaseCatalogResult, String> {
    let cfg_owned = cfg.clone();
    run_blocking_on_current_thread_rt(move || {
        Box::pin(async move {
            let nic = Arc::new(NicBindingManager::new(
                cfg_owned.bound_network_adapter.clone(),
            ));
            let policy =
                NetworkPolicyManager::with_components(cfg_owned.clone(), nic, LoopbackPolicy::Deny);
            let updater = AutoUpdater::new(policy);
            updater
                .list_releases(&cfg_owned, include_prereleases)
                .await
                .map_err(|e| e.to_string())
        })
    })?
}

/// Downloads, SEC-10 verifies, and switches to (or verifies only) any official GitHub Release tag pre-Tokio.
pub fn switch_to_version_blocking(
    store: &StateStore,
    cfg: &AppConfig,
    tag_name: &str,
    allow_reinstall: bool,
    verify_only: bool,
) -> Result<String, String> {
    let base_dir = store.base_dir().to_path_buf();
    let cfg_owned = cfg.clone();
    let tag_owned = tag_name.trim().to_string();
    if tag_owned.is_empty() {
        return Err("Target release tag cannot be empty.".to_string());
    }
    let outcome = run_blocking_on_current_thread_rt(move || {
        Box::pin(async move {
            let nic = Arc::new(NicBindingManager::new(
                cfg_owned.bound_network_adapter.clone(),
            ));
            let policy =
                NetworkPolicyManager::with_components(cfg_owned.clone(), nic, LoopbackPolicy::Deny);
            let updater = AutoUpdater::new(policy);
            let mut catalog = updater
                .list_releases(&cfg_owned, None)
                .await
                .map_err(|e| e.to_string())?;
            if !catalog.ok {
                return Err(catalog.error_message);
            }
            let mut selected = find_catalog_entry(&catalog.releases, &tag_owned).cloned();
            if selected.is_none() && !cfg_owned.update_include_prereleases {
                let pre_cat = updater
                    .list_releases(&cfg_owned, Some(true))
                    .await
                    .map_err(|e| e.to_string())?;
                if pre_cat.ok {
                    catalog = pre_cat;
                    selected = find_catalog_entry(&catalog.releases, &tag_owned).cloned();
                }
            }
            let Some(entry) = selected else {
                return Err(format!(
                    "Release '{tag_owned}' was not found in GitHub Releases."
                ));
            };
            let current_ver = normalize_version_string(&updater.current_version());
            let direction = entry
                .direction
                .unwrap_or_else(|| classify_version_switch(&entry.version, &current_ver));
            if direction == VersionSwitchDirection::Reinstall && !allow_reinstall {
                return Err(format!(
                    "Version v{} is already installed; enable reinstall to proceed.",
                    entry.version
                ));
            }
            let pinned = updater
                .download_catalog_entry_with_intent(
                    &entry,
                    &cfg_owned,
                    &base_dir,
                    UpdateIntent::ExplicitVersionSwitch {
                        target_tag: &entry.tag_name,
                    },
                    None,
                )
                .await
                .map_err(|e| e.to_string())?;
            if verify_only {
                return Ok((
                    format!(
                        "SHA-256 Verified : OK ({})\nTarget Version   : v{} ({direction:?})\nStaged Package   : {}",
                        pinned.expected_sha256(),
                        entry.version,
                        pinned.path().display()
                    ),
                    None,
                ));
            }
            let mut latest_known = current_ver.clone();
            for rel in &catalog.releases {
                if !rel.is_prerelease
                    && compare_semver(&rel.version, &latest_known) == std::cmp::Ordering::Greater
                {
                    latest_known = normalize_version_string(&rel.version);
                }
            }
            let (launched_path, history) = execute_verified_package_handoff_raw(
                pinned,
                entry.install_mode,
                &current_ver,
                &entry.version,
                direction,
                Some(&latest_known),
                &base_dir,
                |_| {},
            )
            .map_err(|e| e.to_string())?;
            Ok((
                format!(
                    "Version v{} ({direction:?}) verified and launched ({}).",
                    entry.version,
                    launched_path.display()
                ),
                Some((history, direction)),
            ))
        })
    })??;
    if let Some((ref history, direction)) = outcome.1 {
        sync_store_skipped_version_after_switch(store, history, direction);
    }
    Ok(outcome.0)
}

/// Purges leftover update staging directories and `*.old` binaries pre-Tokio, returning the cleanup
/// report and remaining staging footprint in bytes.
pub fn clean_update_staging_blocking(
    store: &StateStore,
) -> Result<(UpdateCleanupReport, u64), String> {
    let data_dir = store.base_dir();
    let exe_path = std::env::current_exe().unwrap_or_else(|_| data_dir.join("mdm.exe"));
    let report = tidy_old_update_artifacts(&exe_path, data_dir);
    let remaining = measure_update_staging_bytes(&exe_path, data_dir);
    Ok((report, remaining))
}

/// Checks for updates, downloads & pins the release package with SHA-256 verification (`SEC-10`),
/// and either stops cleanly when `verify_only == true` or applies the verified update
/// (Portable in-place swap or InstalledSetup handoff).
pub fn download_verify_and_apply_update_blocking(
    store: &StateStore,
    cfg: &AppConfig,
    verify_only: bool,
) -> Result<String, String> {
    let base_dir = store.base_dir().to_path_buf();
    let cfg_owned = cfg.clone();
    let outcome = run_blocking_on_current_thread_rt(move || {
        Box::pin(async move {
            let nic = Arc::new(NicBindingManager::new(
                cfg_owned.bound_network_adapter.clone(),
            ));
            let policy =
                NetworkPolicyManager::with_components(cfg_owned.clone(), nic, LoopbackPolicy::Deny);
            let updater = AutoUpdater::new(policy);
            let check = updater
                .check_for_updates(
                    &cfg_owned,
                    ReleaseCheckOptions {
                        ignore_skipped_version: true,
                        include_prereleases: None,
                    },
                )
                .await
                .map_err(|e| e.to_string())?;
            if !check.ok {
                return Err(check.error_message);
            }
            if !check.update_available {
                return Ok((
                    format!("Already running latest version v{}.", check.current_version),
                    None,
                ));
            }
            let pinned = updater
                .download_and_verify(&check, &cfg_owned, &base_dir)
                .await
                .map_err(|e| e.to_string())?;
            if verify_only {
                return Ok((
                    format!(
                        "SHA-256 Verified : OK ({})\nStaged Package   : {}",
                        pinned.expected_sha256(),
                        pinned.path().display()
                    ),
                    None,
                ));
            }
            let (launched_path, history) = execute_verified_package_handoff_raw(
                pinned,
                check.install_mode,
                &check.current_version,
                &check.latest_version,
                VersionSwitchDirection::Upgrade,
                Some(&check.latest_version),
                &base_dir,
                |_| {},
            )
            .map_err(|e| e.to_string())?;
            Ok((
                format!(
                    "Update v{} verified ({}) and launched.",
                    check.latest_version,
                    launched_path.display()
                ),
                Some(history),
            ))
        })
    })??;
    if let Some(ref history) = outcome.1 {
        sync_store_skipped_version_after_switch(store, history, VersionSwitchDirection::Upgrade);
    }
    Ok(outcome.0)
}

/// Validates raw `.torrent` bytes using canonical/lenient bencode & metadata rules.
pub fn validate_torrent_payload_bytes(raw: &[u8]) -> Result<(), String> {
    #[cfg(not(feature = "torrent"))]
    {
        let _ = raw;
        Err("BitTorrent support is disabled in this build".to_string())
    }
    #[cfg(feature = "torrent")]
    {
        mhs_torrent::inspect_torrent_bytes(raw, "remote")
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

/// Inspects a local `.torrent` file, `magnet:?` URI, or HTTP(S) `.torrent` URL pre-Tokio.
pub fn inspect_torrent_target_blocking(
    cfg: &AppConfig,
    target: &str,
) -> Result<TorrentInspectSummary, String> {
    #[cfg(not(feature = "torrent"))]
    {
        let _ = (cfg, target);
        Err("BitTorrent support is disabled in this build".to_string())
    }
    #[cfg(feature = "torrent")]
    {
        fn meta_to_summary(meta: TorrentMetadata) -> TorrentInspectSummary {
            TorrentInspectSummary {
                name: meta.name,
                info_hash_hex: meta.info_hash_hex,
                total_bytes: i64::try_from(meta.total_size_bytes).unwrap_or(i64::MAX),
                is_private: meta.is_private,
                tracker_count: meta.trackers.len(),
                files: meta
                    .files
                    .into_iter()
                    .map(|f| TorrentInspectFileSummary {
                        index: f.index,
                        relative_path: f.relative_path,
                        size_bytes: i64::try_from(f.size_bytes).unwrap_or(i64::MAX),
                    })
                    .collect(),
            }
        }

        let trimmed = target.trim().trim_matches('"');
        if trimmed.is_empty() {
            return Err("empty torrent target".to_string());
        }
        if trimmed
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("magnet:?"))
        {
            return parse_magnet_uri(trimmed)
                .map(meta_to_summary)
                .map_err(|e| e.to_string());
        }
        if !trimmed
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
            && !trimmed
                .get(..8)
                .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
        {
            return inspect_torrent_file(Path::new(trimmed))
                .map(meta_to_summary)
                .map_err(|e| e.to_string());
        }

        let cfg_owned = cfg.clone();
        let target_owned = trimmed.to_string();
        run_blocking_on_current_thread_rt(move || {
            Box::pin(async move {
                let svc = TorrentService::new(cfg_owned);
                svc.inspect_target(&target_owned)
                    .await
                    .map(meta_to_summary)
                    .map_err(|e| e.to_string())
            })
        })?
    }
}

/// Creates a canonical `.torrent` file with full tracker, webseed, privacy, piece-length, and comment options.
pub fn create_torrent_with_options(
    source_path: &str,
    output_path: &str,
    trackers: Vec<String>,
    web_seeds: Vec<String>,
    is_private: bool,
    piece_length: Option<u64>,
    comment: Option<String>,
) -> Result<(String, String), String> {
    #[cfg(not(feature = "torrent"))]
    {
        let _ = (
            source_path,
            output_path,
            trackers,
            web_seeds,
            is_private,
            piece_length,
            comment,
        );
        Err("BitTorrent support is disabled in this build".to_string())
    }
    #[cfg(feature = "torrent")]
    {
        let raw_src = source_path.trim().trim_matches('"');
        let raw_out = output_path.trim().trim_matches('"');
        if raw_src.is_empty() || raw_out.is_empty() {
            return Err("source and output paths are required".to_string());
        }
        if is_unc_or_device_path(raw_src) || is_unc_or_device_path(raw_out) {
            return Err("UNC or device paths are prohibited for torrent creation".to_string());
        }
        let abs_src = if Path::new(raw_src).is_absolute() {
            PathBuf::from(raw_src)
        } else {
            std::env::current_dir()
                .map_err(|e| e.to_string())?
                .join(raw_src)
        };
        let abs_out = if Path::new(raw_out).is_absolute() {
            PathBuf::from(raw_out)
        } else {
            std::env::current_dir()
                .map_err(|e| e.to_string())?
                .join(raw_out)
        };
        let req = CreateTorrentRequest {
            source_path: abs_src,
            output_path: abs_out,
            trackers,
            tracker_tiers: Vec::new(),
            web_seeds,
            is_private,
            piece_length: piece_length.and_then(|v| u32::try_from(v).ok()),
            comment: comment.or_else(|| Some("Created by MHS Download Manager".to_string())),
            created_by: None,
        };
        let res = create_torrent_file(&req).map_err(|e| e.to_string())?;
        Ok((
            res.output_path.to_string_lossy().into_owned(),
            res.info_hash_hex,
        ))
    }
}

/// Creates a canonical `.torrent` file from `source_path` at `output_path`.
pub fn create_torrent_blocking(
    source_path: &str,
    output_path: &str,
    _cfg: &AppConfig,
) -> Result<String, String> {
    create_torrent_with_options(
        source_path,
        output_path,
        Vec::new(),
        Vec::new(),
        false,
        None,
        None,
    )
    .map(|(path, _)| path)
}

fn detect_prior_crash_marker(base_dir: &Path) -> Option<(String, String)> {
    let crash_dir = base_dir.join("crashes");
    if has_reparse_point_in_path(&crash_dir) || !crash_dir.is_dir() {
        return None;
    }
    let dirty_marker = crash_dir.join("dirty_shutdown.marker");
    if dirty_marker.is_file() && !has_reparse_point_in_path(&dirty_marker) {
        let summary = std::fs::read_to_string(&dirty_marker)
            .unwrap_or_else(|_| "Previous session terminated unexpectedly.".to_string());
        let _ = std::fs::remove_file(&dirty_marker);
        return Some((
            dirty_marker.to_string_lossy().into_owned(),
            summary.trim().to_string(),
        ));
    }
    let stale_session = crash_dir.join("session.running");
    if stale_session.is_file() && !has_reparse_point_in_path(&stale_session) {
        let pid_text = std::fs::read_to_string(&stale_session).unwrap_or_default();
        let summary = format!(
            "Previous session (PID {}) did not exit cleanly.",
            pid_text.trim()
        );
        return Some((stale_session.to_string_lossy().into_owned(), summary));
    }
    None
}

fn apply_motw_dir_recursively(dir: &Path, host_url: &str, referer_url: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if has_reparse_point_in_path(&path) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            apply_motw_dir_recursively(&path, host_url, referer_url);
        } else if meta.is_file() {
            let _ = write_zone_identifier(&path, host_url, referer_url);
        }
    }
}

fn compute_unpacked_ext_id(ext_dir: &Path) -> Option<String> {
    let full = std::fs::canonicalize(ext_dir).ok()?;
    let full_str = full.to_string_lossy();
    let mut s = strip_verbatim_prefix(&full_str).replace('/', "\\");
    while s.ends_with('\\') && s.len() > 3 {
        s.pop();
    }
    if let Some(first) = s.chars().next()
        && first.is_ascii_alphabetic()
        && s.as_bytes().get(1) == Some(&b':')
    {
        let mut chars = s.chars();
        let drive = chars.next().unwrap().to_ascii_uppercase();
        s = format!("{drive}{}", chars.as_str());
    }
    let mut utf16_le = Vec::with_capacity(s.len() * 2);
    for unit in s.encode_utf16() {
        utf16_le.extend_from_slice(&unit.to_le_bytes());
    }
    let digest = Sha256::digest(&utf16_le);
    let mut out = String::with_capacity(32);
    for &byte in &digest[..16] {
        out.push((b'a' + (byte >> 4)) as char);
        out.push((b'a' + (byte & 0x0F)) as char);
    }
    Some(out)
}

fn status_canonical_label(st: DownloadStatus) -> &'static str {
    match st {
        DownloadStatus::Queued => "Queued",
        DownloadStatus::Connecting => "Connecting",
        DownloadStatus::Downloading => "Downloading",
        DownloadStatus::Paused => "Paused",
        DownloadStatus::Rebuilding => "Rebuilding",
        DownloadStatus::Completed => "Completed",
        DownloadStatus::Error => "Error",
        DownloadStatus::WaitingRefresh => "WaitingRefresh",
    }
}

struct AtomicFlagResetGuard<'a>(&'a AtomicBool);

impl Drop for AtomicFlagResetGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn starts_with_ascii_ci(haystack: &str, prefix: &str) -> bool {
    haystack
        .get(..prefix.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
}

fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}
