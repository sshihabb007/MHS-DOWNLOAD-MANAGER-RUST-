use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use mhs_core::models::{AppConfig, DownloadStatus, SegmentChunk};
use mhs_engine::QueueCompletionActions;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch};

use crate::kernel::{AddDownloadRequest, BatchCaptureRequest};

/// Minimum interval between coalesced progress UI snapshot publications (`1/60 s ~= 16.667 ms`, `>= 16 ms`).
pub const MIN_SNAPSHOT_INTERVAL: Duration = Duration::from_micros(16_667);
/// Free disk space cache TTL in milliseconds (`5s`), matching `BridgeHttpServer.DriveFreeSpaceCacheTtlMs`.
pub const FREE_DISK_CACHE_TTL_MS: u64 = 5_000;

/// Per-file view inside a BitTorrent row projection.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TorrentFileRowView {
    pub index: usize,
    pub relative_path: String,
    pub size_bytes: u64,
    pub completed_bytes: u64,
    pub selected: bool,
}

/// Per-peer view inside a BitTorrent row projection.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct TorrentPeerRowView {
    pub endpoint: String,
    pub ip: String,
    pub country_code: String,
    pub country_badge: String,
    pub client_name: String,
    pub direction: String,
    pub flags: String,
    pub downloaded_bytes: u64,
    pub uploaded_bytes: u64,
    pub progress_percent: f64,
}

/// Per-tracker view inside a BitTorrent row projection.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TorrentTrackerRowView {
    pub url: String,
    pub status: String,
    pub peers_returned: usize,
    pub seeders: i64,
    pub leechers: i64,
    pub last_announce_utc: String,
}

/// Discovered URL entry returned by [`UiEvent::SiteCrawlCompleted`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GrabbedUrlView {
    pub url: String,
    pub title: String,
    pub extension: String,
    pub content_length: Option<u64>,
}

/// Parsed RSS/Atom feed item returned by [`UiEvent::RssFeedFetched`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RssEntryView {
    pub guid: String,
    pub title: String,
    pub download_url: String,
    pub size_bytes: i64,
    pub published_utc: String,
}

/// Network adapter summary returned inside [`NetworkDiagnosticsReport`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NetworkAdapterView {
    pub name: String,
    pub description: String,
    pub is_up: bool,
    pub ipv4_addrs: Vec<String>,
    pub ipv6_addrs: Vec<String>,
    pub display_label: String,
}

/// Result summary returned by [`UiEvent::NetworkDiagnosticsCompleted`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NetworkDiagnosticsReport {
    pub dns_mode: String,
    pub dns_provider: String,
    pub dns_ok: bool,
    pub dns_latency_ms: u64,
    pub dns_detail: String,
    pub proxy_mode: String,
    pub bound_adapter: String,
    pub bridge_port: u16,
    pub bridge_listening: bool,
    pub remote_web_enabled: bool,
    pub remote_web_port: u16,
    pub cnl2_enabled: bool,
    pub cnl2_port: u16,
    pub adapters: Vec<NetworkAdapterView>,
}

/// Immutable UI row projection of a [`mhs_core::models::DownloadItem`] for 60 Hz rendering and queries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DownloadRowView {
    pub id: String,
    pub url: String,
    pub file_name: String,
    pub save_directory: String,
    pub category_name: String,
    pub queue_name: String,
    pub status: DownloadStatus,
    pub status_text: String,
    pub total_bytes: i64,
    pub downloaded_bytes: i64,
    pub percent: f64,
    pub speed_bps: f64,
    pub eta_seconds: i64,
    pub date_added: String,
    pub last_try_date: String,
    pub checksum_status: String,
    pub expected_checksum: String,
    pub computed_checksum: String,
    pub sha256_hex: String,
    pub is_active: bool,
    pub is_private: bool,
    pub is_hls: bool,
    pub is_torrent: bool,
    pub is_ytdlp: bool,
    pub is_gallery: bool,
    pub resume_supported: bool,
    pub max_connections: i32,
    pub use_item_speed_limit: bool,
    pub item_speed_limit_kb: i32,
    pub server_ip: String,
    pub server_country_code: String,
    pub torrent_uploaded_bytes: i64,
    pub torrent_upload_speed_bps: f64,
    pub torrent_active_peers: i32,
    pub torrent_listen_port: i32,
    pub active_workers: usize,
    pub segments: Vec<SegmentChunk>,
    #[serde(default)]
    pub torrent_pieces: Vec<u8>,
    #[serde(default)]
    pub referer: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub auth_user: String,
    #[serde(default)]
    pub auth_password: String,
    #[serde(default)]
    pub archive_password: String,
    #[serde(default)]
    pub etag: String,
    #[serde(default)]
    pub etag_host: String,
    #[serde(default)]
    pub auto_extract: bool,
    #[serde(default)]
    pub bypass_debrid: bool,
    #[serde(default)]
    pub show_complete_dialog: bool,
    #[serde(default)]
    pub open_when_complete: bool,
    #[serde(default)]
    pub exit_app_on_complete: bool,
    #[serde(default)]
    pub deferred_rename_target: String,
    #[serde(default)]
    pub speed_limit_kbps: i32,
    #[serde(default)]
    pub torrent_files: Vec<TorrentFileRowView>,
    #[serde(default)]
    pub torrent_peers: Vec<TorrentPeerRowView>,
    #[serde(default)]
    pub torrent_trackers: Vec<TorrentTrackerRowView>,
}

/// Live summary of a configured download queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueSummaryView {
    pub queue_name: String,
    pub is_running: bool,
    pub max_concurrent_files: i32,
    pub total_items: usize,
    pub active_items: usize,
    pub queued_items: usize,
    pub paused_items: usize,
    pub completed_items: usize,
    pub error_items: usize,
    pub enable_scheduled_start: bool,
    pub start_time_hhmm: String,
    pub enable_scheduled_stop: bool,
    pub stop_time_hhmm: String,
    pub enable_periodic_sync: bool,
}

/// Installation/download progress state for [`UpdateStatusView`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum UpdateInstallState {
    #[default]
    Idle,
    Downloading {
        bytes_received: u64,
        total_bytes: u64,
    },
    VerifyingSha256,
    Swapping,
    ReadyToRestart,
    Failed(String),
}

/// Auto-update status summary reflected in [`UiSnapshot`] and `BridgeStatusReply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateStatusView {
    pub update_available: bool,
    pub current_version: String,
    pub latest_version: Option<String>,
    pub latest_html_url: Option<String>,
    pub checking: bool,
    pub last_error: Option<String>,
    #[serde(default)]
    pub latest_result: Option<mhs_media::UpdateCheckResult>,
    #[serde(default)]
    pub install_state: UpdateInstallState,
    #[serde(default)]
    pub available_releases: Vec<mhs_media::ReleaseCatalogEntry>,
    #[serde(default)]
    pub fetching_releases: bool,
    #[serde(default)]
    pub target_version: Option<String>,
    #[serde(default)]
    pub target_direction: Option<mhs_media::VersionSwitchDirection>,
    #[serde(default)]
    pub staging_bytes: u64,
    #[serde(default)]
    pub previous_version: Option<String>,
    #[serde(default)]
    pub install_mode: mhs_media::InstallMode,
    #[serde(default)]
    pub rolled_back_mode: bool,
    #[serde(default)]
    pub rollback_baseline_version: Option<String>,
}

impl Default for UpdateStatusView {
    fn default() -> Self {
        Self {
            update_available: false,
            current_version: env!("CARGO_PKG_VERSION").to_string(),
            latest_version: None,
            latest_html_url: None,
            checking: false,
            last_error: None,
            latest_result: None,
            install_state: UpdateInstallState::Idle,
            available_releases: Vec::new(),
            fetching_releases: false,
            target_version: None,
            target_direction: None,
            staging_bytes: 0,
            previous_version: None,
            install_mode: mhs_media::InstallMode::Portable,
            rolled_back_mode: false,
            rollback_baseline_version: None,
        }
    }
}

/// Immutable application-wide snapshot published lock-free via [`arc_swap::ArcSwap`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiSnapshot {
    pub generation: u64,
    pub items: Vec<DownloadRowView>,
    pub total_count: usize,
    pub active_count: usize,
    pub queued_count: usize,
    pub paused_count: usize,
    pub completed_count: usize,
    pub error_count: usize,
    pub global_speed_bps: f64,
    pub active_socket_count: usize,
    pub queues: Vec<QueueSummaryView>,
    pub speed_limit_enabled: bool,
    pub speed_limit_kbps: i32,
    pub speed_unit: String,
    pub free_disk_bytes: i64,
    pub browser_integration_enabled: bool,
    pub automation_api_enabled: bool,
    pub pending_relay_count: usize,
    pub update_status: UpdateStatusView,
    pub active_theme_name: String,
    pub ui_scale_percent: i32,
    pub shutting_down: bool,
}

impl Default for UiSnapshot {
    fn default() -> Self {
        Self {
            generation: 0,
            items: Vec::new(),
            total_count: 0,
            active_count: 0,
            queued_count: 0,
            paused_count: 0,
            completed_count: 0,
            error_count: 0,
            global_speed_bps: 0.0,
            active_socket_count: 0,
            queues: Vec::new(),
            speed_limit_enabled: false,
            speed_limit_kbps: 1024,
            speed_unit: "MBps".to_string(),
            free_disk_bytes: -1,
            browser_integration_enabled: true,
            automation_api_enabled: true,
            pending_relay_count: 0,
            update_status: UpdateStatusView::default(),
            active_theme_name: "Obsidian Dark".to_string(),
            ui_scale_percent: 100,
            shutting_down: false,
        }
    }
}

/// Typed command bus messages dispatched through [`crate::kernel::AppKernel::dispatch`].
#[derive(Debug, Clone)]
pub enum EngineCommand {
    AddDownload(Box<AddDownloadRequest>),
    AddBatch(Box<BatchCaptureRequest>),
    ProbeCaptureUrl {
        request_id: u64,
        url: String,
        referer: String,
        cookies: String,
        user_agent: String,
        origin: String,
        omit_cookies: bool,
    },
    RequestShowProgressPopup {
        id: String,
    },
    Pause {
        target: String,
    },
    Resume {
        target: String,
    },
    Remove {
        id: String,
        delete_file: bool,
    },
    StartQueue {
        queue_name: String,
    },
    StopQueue {
        queue_name: String,
    },
    SetGlobalSpeedLimit {
        enabled: bool,
        limit_kbps: i32,
    },
    UpdateConfig(Box<AppConfig>),
    ToggleIntegration,
    TriggerUpdateCheck,
    CheckForUpdates {
        force: bool,
    },
    ApplyVerifiedUpdate,
    FetchReleaseCatalog {
        include_prereleases: Option<bool>,
    },
    SwitchToVersion {
        tag_name: String,
        allow_reinstall: bool,
    },
    CleanUpdateStaging,
    ShowMainWindow,
    OpenUpdater,
    Shutdown,
    UpdateDownloadProperties {
        id: String,
        url: Option<String>,
        file_name: Option<String>,
        save_directory: Option<String>,
        category_name: Option<String>,
        queue_name: Option<String>,
        referer: Option<String>,
        description: Option<String>,
        auth_user: Option<String>,
        auth_password: Option<String>,
        archive_password: Option<String>,
        expected_checksum: Option<String>,
        deferred_rename_target: Option<String>,
        max_connections: Option<i32>,
        auto_extract: Option<bool>,
        bypass_debrid: Option<bool>,
        open_when_complete: Option<bool>,
        exit_app_on_complete: Option<bool>,
    },
    RefreshDownloadAddress {
        id: String,
        new_url: String,
        new_referer: Option<String>,
        new_cookies: Option<String>,
        resume_now: bool,
    },
    SetItemSpeedLimit {
        id: String,
        enabled: bool,
        limit_kbps: i32,
    },
    UpdateItemCompletionOptions {
        id: String,
        open_when_complete: Option<bool>,
        show_complete_dialog: Option<bool>,
        exit_app_on_complete: Option<bool>,
        auto_extract: Option<bool>,
    },
    StopLiveRecording {
        target: String,
    },
    MoveQueueItemOrder {
        id: String,
        delta: i32,
    },
    AssignQueue {
        id: String,
        queue_name: String,
    },
    RedownloadInPlace {
        id: String,
    },
    ForceRecheckTorrent {
        id: String,
    },
    CreateTorrent {
        request_id: u64,
        source_path: String,
        output_path: String,
        trackers: Vec<String>,
        web_seeds: Vec<String>,
        is_private: bool,
        piece_length: Option<u64>,
        comment: Option<String>,
    },
    CrawlSite {
        request_id: u64,
        start_url: String,
        max_depth: u8,
        same_domain_only: bool,
        preset_index: usize,
        custom_regex: Option<String>,
    },
    CancelSiteCrawl {
        request_id: u64,
    },
    FetchRssFeed {
        request_id: u64,
        feed_url: String,
    },
    ProbeMedia {
        request_id: u64,
        url: String,
        is_playlist: bool,
    },
    InstallMediaHelper {
        request_id: u64,
        tool: String,
    },
    ExtractArchive {
        request_id: u64,
        archive_path: String,
        dest_dir: String,
        subfolder_mode: String,
        password: Option<String>,
        delete_archive: bool,
    },
    CancelUpdate,
    RegisterNativeHost {
        request_id: u64,
        extension_id: Option<String>,
    },
    RestartBridge,
    VerifyDebridAccount {
        request_id: u64,
        provider: String,
        api_token: String,
    },
    ForgetAllSignIns,
    ResetSkippedVersion,
    RunNetworkDiagnostics {
        request_id: u64,
    },
    RunSpeedTest {
        request_id: u64,
    },
    ProbeBatchSizes {
        request_id: u64,
        urls: Vec<String>,
    },
    PreviewSound {
        wav_path: Option<String>,
        is_error: bool,
    },
    ExecuteQueueCompletionActions(QueueCompletionActions),
}

impl EngineCommand {
    /// Convenience constructor for [`EngineCommand::AddDownload`].
    pub fn add_download(req: AddDownloadRequest) -> Self {
        Self::AddDownload(Box::new(req))
    }

    /// Convenience constructor for [`EngineCommand::AddBatch`].
    pub fn add_batch(req: BatchCaptureRequest) -> Self {
        Self::AddBatch(Box::new(req))
    }

    /// Convenience constructor for [`EngineCommand::UpdateConfig`].
    pub fn update_config(cfg: AppConfig) -> Self {
        Self::UpdateConfig(Box::new(cfg))
    }
}

/// Typed result payload returned by [`crate::kernel::AppKernel::dispatch`].
#[derive(Debug, Clone)]
pub enum CommandOutcome {
    None,
    Added(Box<DownloadRowView>),
    AddedBatch(Vec<DownloadRowView>),
    AffectedCount(usize),
    StartedItems(Vec<String>),
    PausedItems(Vec<String>),
    IntegrationEnabled(bool),
}

/// Broadcast lifecycle and UI wakeup events emitted by [`crate::kernel::AppKernel`].
#[derive(Debug, Clone)]
pub enum UiEvent {
    SnapshotUpdated {
        generation: u64,
    },
    CaptureDialogRequested(Box<AddDownloadRequest>),
    BatchCaptureDialogRequested(Box<BatchCaptureRequest>),
    ProgressPopupRequested {
        id: String,
    },
    ProbeUrlResult {
        request_id: u64,
        total_bytes: i64,
        resume_supported: bool,
        suggested_file_name: Option<String>,
        error: Option<String>,
    },
    ShowMainWindowRequested,
    OpenUpdaterRequested,
    UpdateCheckRequested,
    DownloadCompleted {
        id: String,
        file_name: String,
        save_directory: String,
        open_when_complete: bool,
        show_complete_dialog: bool,
        exit_app_on_complete: bool,
    },
    DownloadFailed {
        id: String,
        file_name: String,
        error: String,
    },
    QueueCompleted(QueueCompletionActions),
    QueueCompletionCountdown {
        actions: QueueCompletionActions,
        countdown_secs: u32,
    },
    QueueCompletionConfirmed(QueueCompletionActions),
    IntegrationToggled {
        enabled: bool,
    },
    PriorCrashDetected {
        dirty_marker_path: String,
        summary: String,
    },
    BridgeRestartRequested,
    BridgeRestarted {
        success: bool,
        port: u16,
        message: String,
    },
    ConfigServicesSyncRequested,
    DebridVerified {
        request_id: u64,
        provider: String,
        ok: bool,
        username: String,
        account_status: String,
        error: Option<String>,
    },
    SiteCrawlCompleted {
        request_id: u64,
        start_url: String,
        pages_visited: usize,
        items: Vec<GrabbedUrlView>,
        cancelled: bool,
        error: Option<String>,
    },
    RssFeedFetched {
        request_id: u64,
        feed_url: String,
        feed_title: String,
        entries: Vec<RssEntryView>,
        error: Option<String>,
    },
    MediaProbeCompleted {
        request_id: u64,
        url: String,
        is_playlist: bool,
        json_payload: Option<String>,
        error: Option<String>,
    },
    MediaHelperInstallProgress {
        request_id: u64,
        tool: String,
        status: String,
        done: bool,
        ok: bool,
        installed_path: Option<String>,
        error: Option<String>,
    },
    ArchiveExtractCompleted {
        request_id: u64,
        archive_path: String,
        output_root: Option<String>,
        extracted_files: usize,
        total_bytes: u64,
        error: Option<String>,
    },
    TorrentCreated {
        request_id: u64,
        output_path: Option<String>,
        info_hash_hex: Option<String>,
        error: Option<String>,
    },
    NativeHostRegistered {
        request_id: u64,
        ok: bool,
        message: String,
    },
    NetworkDiagnosticsCompleted {
        request_id: u64,
        report: NetworkDiagnosticsReport,
    },
    SpeedTestCompleted {
        request_id: u64,
        ok: bool,
        download_mbps: f64,
        latency_ms: u64,
        server_label: String,
        error: Option<String>,
    },
    BatchSizesProbed {
        request_id: u64,
        sizes: Vec<(String, i64)>,
    },
    UpdateAvailableNotified {
        latest_version: String,
        html_url: String,
        release_notes: String,
    },
    UpdateDownloadProgress {
        bytes_received: u64,
        total_bytes: u64,
        stage: String,
    },
    ShutdownRequested,
}

/// Optional synchronous UI wakeup hook (e.g. Win32 `PostMessageW(hwnd, WM_APP_SNAPSHOT, ...)`).
pub type SnapshotWakeupHook = Arc<dyn Fn(u64) + Send + Sync>;

struct CoalesceState {
    last_publish_at: Option<Instant>,
    trailing_dirty: bool,
    dirty_epoch: u64,
    trailing_task_active: bool,
}

struct CommitState {
    committed_epoch: u64,
}

/// Lock-free `ArcSwap<UiSnapshot>` publisher with max-60 Hz coalescing for high-frequency
/// progress updates, monotonic state-epoch protection, and serialized build+commit transitions.
pub struct SnapshotBus {
    snapshots: ArcSwap<UiSnapshot>,
    generation: AtomicU64,
    state_epoch: AtomicU64,
    build_commit_lock: Mutex<()>,
    commit_state: Mutex<CommitState>,
    watch_tx: watch::Sender<u64>,
    events_tx: broadcast::Sender<UiEvent>,
    coalesce: Mutex<CoalesceState>,
    wakeup_hook: Mutex<Option<SnapshotWakeupHook>>,
}

impl SnapshotBus {
    pub fn new(initial: UiSnapshot) -> Self {
        let initial_gen = initial.generation;
        let (watch_tx, _) = watch::channel(initial_gen);
        let (events_tx, _) = broadcast::channel(256);
        Self {
            snapshots: ArcSwap::from_pointee(initial),
            generation: AtomicU64::new(initial_gen),
            state_epoch: AtomicU64::new(0),
            build_commit_lock: Mutex::new(()),
            commit_state: Mutex::new(CommitState { committed_epoch: 0 }),
            watch_tx,
            events_tx,
            coalesce: Mutex::new(CoalesceState {
                last_publish_at: None,
                trailing_dirty: false,
                dirty_epoch: 0,
                trailing_task_active: false,
            }),
            wakeup_hook: Mutex::new(None),
        }
    }

    pub fn load(&self) -> Arc<UiSnapshot> {
        self.snapshots.load_full()
    }

    pub fn subscribe_watch(&self) -> watch::Receiver<u64> {
        self.watch_tx.subscribe()
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<UiEvent> {
        self.events_tx.subscribe()
    }

    pub fn emit_event(&self, event: UiEvent) {
        let _ = self.events_tx.send(event);
    }

    /// Invokes any registered UI wakeup hook without waiting for a snapshot mutation.
    pub fn trigger_wakeup(&self) {
        let cur_gen = self.generation.load(Ordering::Acquire);
        self.invoke_wakeup_hook(cur_gen);
    }

    pub fn set_wakeup_hook(&self, hook: Option<SnapshotWakeupHook>) {
        *self.wakeup_hook.lock().unwrap_or_else(|e| e.into_inner()) = hook;
    }

    /// Advances and returns the monotonic state epoch whenever kernel state mutates.
    pub fn advance_state_epoch(&self) -> u64 {
        self.state_epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Returns the latest monotonic state epoch.
    pub fn current_state_epoch(&self) -> u64 {
        self.state_epoch.load(Ordering::Acquire)
    }

    /// Returns the highest state epoch committed to `ArcSwap`.
    pub fn committed_state_epoch(&self) -> u64 {
        self.commit_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .committed_epoch
    }

    /// Commits a pre-built snapshot only if `epoch >= committed_epoch`, rejecting stale out-of-order builds.
    pub fn publish_at_epoch(&self, mut snap: UiSnapshot, epoch: u64) -> Option<u64> {
        let _build_guard = self
            .build_commit_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let committed = self.try_commit_at_epoch_locked(&mut snap, epoch, false);
        drop(_build_guard);
        if let Some(new_gen) = committed {
            self.invoke_wakeup_hook(new_gen);
        }
        committed
    }

    /// Serializes `build` + `commit` under the snapshot bus lock and publishes unconditionally for the current epoch.
    pub fn publish_immediate_with<F>(&self, build: F) -> u64
    where
        F: FnOnce() -> UiSnapshot,
    {
        let _build_guard = self
            .build_commit_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let epoch = self.current_state_epoch();
        let mut snap = build();
        let committed = self
            .try_commit_at_epoch_locked(&mut snap, epoch, true)
            .unwrap_or_else(|| self.load().generation);
        drop(_build_guard);
        self.invoke_wakeup_hook(committed);
        committed
    }

    pub fn publish_coalesced<F>(
        self: &Arc<Self>,
        rebuild: F,
        runtime: Option<&tokio::runtime::Handle>,
    ) where
        F: Fn() -> UiSnapshot + Send + Sync + 'static,
    {
        let rebuild: Arc<dyn Fn() -> UiSnapshot + Send + Sync> = Arc::new(rebuild);
        let dirty_epoch = self.current_state_epoch();
        let delay_needed = {
            let mut st = self.coalesce.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            match st.last_publish_at {
                Some(last) if now.saturating_duration_since(last) < MIN_SNAPSHOT_INTERVAL => {
                    let elapsed = now.saturating_duration_since(last);
                    let remaining = MIN_SNAPSHOT_INTERVAL.saturating_sub(elapsed);
                    st.trailing_dirty = true;
                    st.dirty_epoch = st.dirty_epoch.max(dirty_epoch);
                    if st.trailing_task_active {
                        None
                    } else if runtime.is_some() {
                        st.trailing_task_active = true;
                        Some(remaining)
                    } else {
                        st.last_publish_at = Some(now);
                        st.trailing_dirty = false;
                        Some(Duration::ZERO)
                    }
                }
                _ => {
                    st.last_publish_at = Some(now);
                    st.trailing_dirty = false;
                    Some(Duration::ZERO)
                }
            }
        };

        let Some(delay) = delay_needed else {
            return;
        };

        if delay.is_zero() {
            let rebuild_ref = Arc::clone(&rebuild);
            self.publish_immediate_with(move || rebuild_ref());
            return;
        }

        if let Some(rt) = runtime {
            let bus = Arc::clone(self);
            rt.spawn(async move {
                let mut wait = delay;
                loop {
                    tokio::time::sleep(wait).await;
                    let next = {
                        let mut st = bus.coalesce.lock().unwrap_or_else(|e| e.into_inner());
                        if !st.trailing_dirty {
                            st.trailing_task_active = false;
                            None
                        } else if let Some(last) = st.last_publish_at {
                            let elapsed = Instant::now().saturating_duration_since(last);
                            if elapsed < MIN_SNAPSHOT_INTERVAL {
                                Some(MIN_SNAPSHOT_INTERVAL.saturating_sub(elapsed))
                            } else {
                                st.trailing_dirty = false;
                                st.trailing_task_active = false;
                                st.last_publish_at = Some(Instant::now());
                                Some(Duration::ZERO)
                            }
                        } else {
                            st.trailing_dirty = false;
                            st.trailing_task_active = false;
                            st.last_publish_at = Some(Instant::now());
                            Some(Duration::ZERO)
                        }
                    };
                    match next {
                        None => break,
                        Some(d) if d.is_zero() => {
                            let rebuild_ref = Arc::clone(&rebuild);
                            bus.publish_immediate_with(move || rebuild_ref());
                            break;
                        }
                        Some(d) => {
                            wait = d;
                        }
                    }
                }
            });
        }
    }

    fn try_commit_at_epoch_locked(
        &self,
        snap: &mut UiSnapshot,
        epoch: u64,
        clamp_to_committed: bool,
    ) -> Option<u64> {
        let mut commit_st = self.commit_state.lock().unwrap_or_else(|e| e.into_inner());
        let effective_epoch = if clamp_to_committed {
            epoch.max(commit_st.committed_epoch)
        } else {
            if epoch < commit_st.committed_epoch {
                return None;
            }
            epoch
        };

        commit_st.committed_epoch = effective_epoch;
        let new_gen = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        snap.generation = new_gen;
        self.snapshots.store(Arc::new(snap.clone()));
        let _ = self.watch_tx.send(new_gen);
        drop(commit_st);

        let mut coal = self.coalesce.lock().unwrap_or_else(|e| e.into_inner());
        coal.last_publish_at = Some(Instant::now());
        if coal.dirty_epoch <= effective_epoch {
            coal.trailing_dirty = false;
        }
        Some(new_gen)
    }

    fn invoke_wakeup_hook(&self, generation: u64) {
        let hook = self
            .wakeup_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(cb) = hook {
            cb(generation);
        }
    }
}
