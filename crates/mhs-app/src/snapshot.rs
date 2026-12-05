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
    ShowMainWindow,
    OpenUpdater,
    Shutdown,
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
        exit_app_on_complete: bool,
    },
    DownloadFailed {
        id: String,
        file_name: String,
        error: String,
    },
    QueueCompleted(QueueCompletionActions),
    IntegrationToggled {
        enabled: bool,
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
        let _ = self.events_tx.send(UiEvent::SnapshotUpdated {
            generation: new_gen,
        });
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
