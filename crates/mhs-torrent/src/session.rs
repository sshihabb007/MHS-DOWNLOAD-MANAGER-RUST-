use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::windows::io::AsRawSocket as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use chrono::Utc;
use mhs_core::error::{MhsError, MhsResult};
use mhs_core::models::AppConfig;
use mhs_core::path_safety::{
    is_unc_or_device_path, resolve_path_strictly_under_root, sanitize_file_name,
    validate_relative_path_segments,
};
use mhs_core::rate_limit::GcraLimiter;
use mhs_core::ssrf::is_disallowed_internal_ip;
use mhs_net::{
    IpFamily, LoopbackPolicy, NetworkEvent, NetworkPolicyManager, NicBindingManager,
    ResolvedNicBinding, bind_socket_to_nic, bind_socket_to_nic_with_port, dial_tcp_bound,
    format_country_badge_text, is_any_adapter_spec, lookup_geoip_code,
};
use mhs_win32::{
    SparsePartFile, disable_handle_inheritance, has_reparse_point_in_path,
    safe_delete_dir_no_follow,
};
use rand::RngCore as _;
use reqwest::Method;
use sha1::{Digest as _, Sha1};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, broadcast, watch};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::bencode::{
    BencodeNode, compute_info_hash_v1, compute_info_hash_v2, decode_btih_hex_or_base32,
    encode_bencode, hex_lower, parse_bencode_lenient, parse_bencode_lenient_prefix,
    parse_bep53_select_only,
};
use crate::blocklist::PeerBlocklist;
use crate::creator::{CreateTorrentRequest, create_torrent_file as create_torrent_file_impl};
use crate::legacy_btstate::TorrentBtState;
use crate::telemetry::{
    TorrentFileTelemetry, TorrentPeerTelemetry, TorrentSessionStatus, TorrentTelemetrySnapshot,
    TorrentTrackerTelemetry, downsample_piece_buckets,
};
use crate::webseed::{MAX_PIECE_BYTES, fetch_webseed_piece};

const MAX_TORRENT_DOWNLOAD_BYTES: usize = 10 * 1024 * 1024;
const MAX_LOCAL_TORRENT_BYTES: u64 = 32 * 1024 * 1024;
const MAX_TRACKER_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MIN_TORRENT_PIECE_LENGTH: u64 = 16 * 1024;
const MAX_TORRENT_PIECE_LENGTH: u64 = 64 * 1024 * 1024;
const BLOCK_SIZE: usize = 16 * 1024;
const MAX_REQUEST_BLOCK_SIZE: usize = 128 * 1024;
const MAX_PIPELINE_BLOCKS: usize = 16;
const MAX_WIRE_MESSAGE_BYTES: usize = 2 * 1024 * 1024;
const MAX_TRACKED_PEERS: usize = 500;
const MAX_BANNED_PEERS: usize = 2048;
const MAX_PEER_CLIENT_NAME_BYTES: usize = 128;
const MAX_GLOBAL_PIECE_MEMORY_BYTES: usize = 64 * 1024 * 1024;
const MAX_DISK_CACHE_HANDLES: usize = 16;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const WIRE_IO_TIMEOUT: Duration = Duration::from_secs(25);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

const DEFAULT_PUBLIC_TRACKERS: &[&str] = &[
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://exodus.desync.com:6969/announce",
];

const DEFAULT_DHT_BOOTSTRAP_NODES: &[&str] = &[
    "router.bittorrent.com:6881",
    "router.utorrent.com:6881",
    "dht.transmissionbt.com:6881",
    "dht.libtorrent.org:25401",
];

/// Single file entry within a parsed `.torrent` metadata payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentFileEntry {
    pub index: usize,
    pub relative_path: String,
    pub size_bytes: u64,
    pub byte_offset_in_torrent: u64,
    pub is_padding_file: bool,
    pub selected: bool,
}

/// Parsed `.torrent` or `magnet:` metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentMetadata {
    pub name: String,
    pub info_hash_hex: String,
    pub info_hash_bytes: [u8; 20],
    pub info_hash_v2_bytes: Option<[u8; 32]>,
    pub raw_info_bytes: Vec<u8>,
    pub total_size_bytes: u64,
    pub piece_length: u64,
    pub piece_count: usize,
    pub pieces_sha1: Vec<u8>,
    pub is_multi_file: bool,
    pub is_private: bool,
    pub is_magnet_pending_metadata: bool,
    pub comment: String,
    pub trackers: Vec<String>,
    pub tracker_tiers: Vec<Vec<String>>,
    pub web_seeds: Vec<String>,
    pub direct_peer_hints: Vec<String>,
    pub select_only_indices: Vec<usize>,
    pub files: Vec<TorrentFileEntry>,
}

/// Enforced privacy and socket policy computed for a torrent swarm (`SEC-09`, BEP-27).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmPrivacyPolicy {
    pub is_private_torrent: bool,
    pub socks5_active: bool,
    pub zero_udp_leak_enforced: bool,
    pub dht_enabled: bool,
    pub pex_enabled: bool,
    pub lsd_enabled: bool,
    pub utp_enabled: bool,
    pub upnp_natpmp_enabled: bool,
    pub udp_trackers_enabled: bool,
    pub inbound_listener_enabled: bool,
}

impl SwarmPrivacyPolicy {
    /// Derives strict privacy flags from `cfg` and BEP-27 `is_private`.
    pub fn from_config_and_privacy(cfg: &AppConfig, is_private: bool) -> Self {
        let socks5_active = is_socks5_configured(cfg);
        let has_vpn_bind = !is_any_adapter_spec(&cfg.bound_network_adapter);
        Self {
            is_private_torrent: is_private,
            socks5_active,
            zero_udp_leak_enforced: socks5_active,
            dht_enabled: !is_private && !socks5_active && cfg.torrent_enable_dht,
            pex_enabled: !is_private && cfg.torrent_enable_pex,
            lsd_enabled: !is_private && !socks5_active && !has_vpn_bind && cfg.torrent_enable_lsd,
            utp_enabled: false,
            upnp_natpmp_enabled: false,
            udp_trackers_enabled: !socks5_active,
            inbound_listener_enabled: !socks5_active,
        }
    }

    /// Returns `true` when strict SOCKS5 zero-UDP-leak isolation is enforced.
    pub fn zero_udp_leak_enforced(&self) -> bool {
        self.zero_udp_leak_enforced
    }
}

/// Request parameters for adding a torrent or magnet session to [`TorrentService`].
#[derive(Debug, Clone)]
pub struct AddTorrentRequest {
    pub target: Option<String>,
    pub metadata: Option<TorrentMetadata>,
    pub save_directory: PathBuf,
    pub file_name_override: Option<String>,
    pub selected_files: Option<Vec<usize>>,
    pub sequential: bool,
    pub first_last_piece_priority: bool,
    pub keep_seeding: bool,
    pub create_subfolder: bool,
    pub target_share_ratio: f64,
    pub max_seed_minutes: u32,
    pub max_seed_duration: Option<Duration>,
    pub force_recheck: bool,
    pub item_id: Option<String>,
    pub direct_peers: Vec<SocketAddr>,
    pub speed_limit_kbps: u64,
}

impl Default for AddTorrentRequest {
    fn default() -> Self {
        Self {
            target: None,
            metadata: None,
            save_directory: PathBuf::new(),
            file_name_override: None,
            selected_files: None,
            sequential: false,
            first_last_piece_priority: false,
            keep_seeding: false,
            create_subfolder: true,
            target_share_ratio: 0.0,
            max_seed_minutes: 0,
            max_seed_duration: None,
            force_recheck: false,
            item_id: None,
            direct_peers: Vec::new(),
            speed_limit_kbps: 0,
        }
    }
}

/// Handle to a registered torrent session inside [`TorrentService`].
#[derive(Clone)]
pub struct TorrentHandle {
    pub info_hash_hex: String,
    pub item_id: String,
    entry: Arc<SessionEntry>,
}

impl TorrentHandle {
    /// Returns the currently bound inbound TCP listen port (`0` when listener is disabled/SOCKS5).
    pub fn listen_port(&self) -> u16 {
        self.entry
            .snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .listen_port
    }

    /// Returns the active [`SwarmPrivacyPolicy`] for this swarm.
    pub fn privacy_policy(&self) -> SwarmPrivacyPolicy {
        self.entry
            .privacy_policy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Returns the latest [`TorrentTelemetrySnapshot`] for this swarm.
    pub fn telemetry(&self) -> TorrentTelemetrySnapshot {
        self.entry
            .snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl std::fmt::Debug for TorrentHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TorrentHandle")
            .field("info_hash_hex", &self.info_hash_hex)
            .field("item_id", &self.item_id)
            .finish()
    }
}

struct SessionEntry {
    item_id: String,
    metadata: RwLock<TorrentMetadata>,
    request: RwLock<AddTorrentRequest>,
    privacy_policy: RwLock<SwarmPrivacyPolicy>,
    root_save_dir: RwLock<PathBuf>,
    snapshot: RwLock<TorrentTelemetrySnapshot>,
    item_limiter: Arc<GcraLimiter>,
    cancel: Mutex<CancellationToken>,
    task_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
    op_lock: tokio::sync::Mutex<()>,
    completion_notify: Notify,
}

struct TorrentServiceLifecycle {
    inner: Arc<TorrentServiceInner>,
}

impl Drop for TorrentServiceLifecycle {
    fn drop(&mut self) {
        self.inner.cancel_all_sessions();
    }
}

/// Asynchronous BitTorrent engine service enforcing VPN `IP_UNICAST_IF`, strict SOCKS5 zero-UDP-leak,
/// BEP-27 privacy isolation, peer blocklist, BEP-19 WebSeed, and `.mhs.btstate` resume.
#[derive(Clone)]
pub struct TorrentService {
    lifecycle: Arc<TorrentServiceLifecycle>,
}

struct TorrentServiceInner {
    config: RwLock<AppConfig>,
    config_tx: watch::Sender<u64>,
    policy: Arc<NetworkPolicyManager>,
    global_limiter: Arc<GcraLimiter>,
    blocklist: RwLock<Arc<PeerBlocklist>>,
    piece_mem_semaphore: Arc<Semaphore>,
    sessions: Mutex<HashMap<String, Arc<SessionEntry>>>,
    dht_bootstrap_override: RwLock<Vec<SocketAddr>>,
    udp_sockets_opened: AtomicU64,
    shutdown_token: CancellationToken,
}

impl TorrentServiceInner {
    fn blocklist_snapshot(&self) -> Arc<PeerBlocklist> {
        Arc::clone(&self.blocklist.read().unwrap_or_else(|e| e.into_inner()))
    }

    fn cancel_all_sessions(&self) {
        self.shutdown_token.cancel();
        let entries: Vec<Arc<SessionEntry>> = {
            let map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            map.values().cloned().collect()
        };
        for entry in entries {
            entry
                .cancel
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cancel();
        }
    }
}

impl TorrentService {
    fn inner(&self) -> &Arc<TorrentServiceInner> {
        &self.lifecycle.inner
    }

    /// Creates a production [`TorrentService`] enforcing [`LoopbackPolicy::Deny`].
    pub fn new(config: AppConfig) -> Self {
        let nic = Arc::new(NicBindingManager::new(config.bound_network_adapter.clone()));
        let policy =
            NetworkPolicyManager::with_components(config.clone(), nic, LoopbackPolicy::Deny);
        Self::with_policy(config, policy)
    }

    /// Creates a [`TorrentService`] backed by an explicit [`NetworkPolicyManager`].
    pub fn with_policy(config: AppConfig, policy: Arc<NetworkPolicyManager>) -> Self {
        let initial_bps = if config.global_speed_limiter_enabled && config.global_speed_limit_kb > 0
        {
            (config.global_speed_limit_kb as u64).saturating_mul(1024)
        } else {
            0
        };
        let limiter = Arc::new(GcraLimiter::new(initial_bps, 8_192));
        Self::with_policy_and_limiter(config, policy, limiter)
    }

    pub fn with_policy_and_limiter(
        config: AppConfig,
        policy: Arc<NetworkPolicyManager>,
        global_limiter: Arc<GcraLimiter>,
    ) -> Self {
        let (config_tx, _) = watch::channel(0u64);
        let inner = Arc::new(TorrentServiceInner {
            config: RwLock::new(config),
            config_tx,
            policy,
            global_limiter,
            blocklist: RwLock::new(Arc::new(PeerBlocklist::new())),
            piece_mem_semaphore: Arc::new(Semaphore::new(MAX_GLOBAL_PIECE_MEMORY_BYTES)),
            sessions: Mutex::new(HashMap::new()),
            dht_bootstrap_override: RwLock::new(Vec::new()),
            udp_sockets_opened: AtomicU64::new(0),
            shutdown_token: CancellationToken::new(),
        });
        Self {
            lifecycle: Arc::new(TorrentServiceLifecycle { inner }),
        }
    }

    pub fn set_global_speed_limit_kb(&self, enabled: bool, limit_kb: i32) {
        let bps = if enabled && limit_kb > 0 {
            (limit_kb as u64).saturating_mul(1024)
        } else {
            0
        };
        self.inner().global_limiter.set_rate(bps);
    }

    pub fn set_session_speed_limit_kbps(&self, item_id: &str, limit_kbps: u64) {
        let map = self
            .inner()
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for entry in map.values() {
            if entry.item_id == item_id {
                entry.item_limiter.set_rate(limit_kbps.saturating_mul(1024));
                break;
            }
        }
    }

    pub fn telemetry_by_item_id(&self, item_id: &str) -> Option<TorrentTelemetrySnapshot> {
        let map = self
            .inner()
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.values()
            .find(|e| e.item_id == item_id)
            .map(|e| e.snapshot.read().unwrap_or_else(|p| p.into_inner()).clone())
    }

    /// Creates a [`TorrentService`] with explicit [`NicBindingManager`] and [`LoopbackPolicy`].
    pub fn with_loopback_policy(
        config: AppConfig,
        nic_manager: Arc<NicBindingManager>,
        loopback_policy: LoopbackPolicy,
    ) -> Self {
        let policy =
            NetworkPolicyManager::with_components(config.clone(), nic_manager, loopback_policy);
        Self::with_policy(config, policy)
    }

    /// Updates the runtime [`AppConfig`], propagates changes to [`NetworkPolicyManager`],
    /// and signals active sessions to tear down affected listeners/streams and re-evaluate policy.
    pub fn update_config(&self, config: AppConfig) {
        self.set_global_speed_limit_kb(
            config.global_speed_limiter_enabled,
            config.global_speed_limit_kb,
        );
        *self
            .inner()
            .config
            .write()
            .unwrap_or_else(|e| e.into_inner()) = config.clone();
        self.inner().policy.update_config(config);
        self.inner()
            .config_tx
            .send_modify(|seq| *seq = seq.wrapping_add(1));
    }

    /// Replaces the active in-memory [`PeerBlocklist`].
    pub fn set_blocklist(&self, blocklist: PeerBlocklist) {
        *self
            .inner()
            .blocklist
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Arc::new(blocklist);
    }

    /// Sets explicit DHT bootstrap endpoints (used for isolated local BEP-5 DHT tests).
    pub fn set_dht_bootstrap_override(&self, nodes: Vec<SocketAddr>) {
        *self
            .inner()
            .dht_bootstrap_override
            .write()
            .unwrap_or_else(|e| e.into_inner()) = nodes;
    }

    /// Returns cumulative UDP sockets opened by this service (must remain `0` under SOCKS5).
    pub fn udp_sockets_opened_count(&self) -> u64 {
        self.inner().udp_sockets_opened.load(Ordering::Relaxed)
    }

    /// Cancels all active torrent sessions and waits for all listeners, peers, and disk handles to stop cleanly.
    pub async fn shutdown(&self) {
        let entries: Vec<Arc<SessionEntry>> = {
            let mut map = self
                .inner()
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            self.inner().shutdown_token.cancel();
            map.drain().map(|(_, e)| e).collect()
        };
        for entry in &entries {
            entry
                .cancel
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cancel();
        }
        for entry in entries {
            let _op_guard = entry.op_lock.lock().await;
            self.stop_entry_task(&entry).await;
            {
                let mut snap = entry.snapshot.write().unwrap_or_else(|e| e.into_inner());
                if !matches!(
                    snap.status,
                    TorrentSessionStatus::Completed | TorrentSessionStatus::Error
                ) {
                    snap.status = TorrentSessionStatus::Stopped;
                }
                snap.active_peers = 0;
                snap.download_speed_bps = 0.0;
                snap.upload_speed_bps = 0.0;
                snap.listen_port = 0;
            }
            entry.completion_notify.notify_waiters();
        }
    }

    /// Loads `config.torrent_blocklist_url` (local path or `http(s)://` URL via `MhsHttpClient`).
    pub async fn reload_blocklist_from_config(&self) -> MhsResult<()> {
        let cfg = self
            .inner()
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if is_socks5_configured(&cfg) {
            validate_socks5_endpoint(&cfg)?;
        }
        let src = cfg.torrent_blocklist_url;
        if src.trim().is_empty() {
            self.set_blocklist(PeerBlocklist::new());
            return Ok(());
        }
        let client = self.inner().policy.http_client()?;
        let bl = PeerBlocklist::load_from_source(&src, Some(&client)).await?;
        self.set_blocklist(bl);
        Ok(())
    }

    /// Computes effective [`SwarmPrivacyPolicy`] for `is_private` under current configuration.
    pub fn privacy_policy_for(&self, is_private: bool) -> SwarmPrivacyPolicy {
        let cfg = self
            .inner()
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner());
        SwarmPrivacyPolicy::from_config_and_privacy(&cfg, is_private)
    }

    /// Inspects a `magnet:?`, `http(s)://` `.torrent`, or local `.torrent` path.
    pub async fn inspect_target(&self, target: &str) -> MhsResult<TorrentMetadata> {
        let cfg = self
            .inner()
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if is_socks5_configured(&cfg) {
            validate_socks5_endpoint(&cfg)?;
        }

        let trimmed = target.trim().trim_matches('"');
        if trimmed.is_empty() {
            return Err(MhsError::InvalidUrl("empty torrent target".into()));
        }
        if trimmed
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("magnet:?"))
        {
            return parse_magnet_uri(trimmed);
        }
        if is_unc_or_device_path(trimmed) {
            return Err(MhsError::PathUnsafe(format!(
                "blocked UNC or device path for .torrent input: {trimmed}"
            )));
        }
        if let Ok(parsed_url) = Url::parse(trimmed) {
            let scheme = parsed_url.scheme();
            if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
                let client = self.inner().policy.http_client()?;
                let resp = client
                    .send(mhs_net::HttpRequestSpec::new(Method::GET, trimmed))
                    .await?;
                if !resp.status().is_success() {
                    return Err(MhsError::HttpStatus {
                        status: resp.status().as_u16(),
                        message: "failed to download .torrent metadata".into(),
                    });
                }
                if let Some(cl) = resp.content_length()
                    && cl > MAX_TORRENT_DOWNLOAD_BYTES as u64
                {
                    return Err(MhsError::ArchiveUnsafe(
                        "remote .torrent exceeds 10 MiB bound".into(),
                    ));
                }
                let mut raw = Vec::new();
                let mut resp = resp;
                while let Some(chunk) = resp
                    .chunk()
                    .await
                    .map_err(|e| MhsError::Io(io::Error::other(e.to_string())))?
                {
                    if raw.len().saturating_add(chunk.len()) > MAX_TORRENT_DOWNLOAD_BYTES {
                        return Err(MhsError::ArchiveUnsafe(
                            "remote .torrent exceeds 10 MiB bound".into(),
                        ));
                    }
                    raw.extend_from_slice(&chunk);
                }
                let fallback = Path::new(parsed_url.path())
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("torrent_download");
                return inspect_torrent_bytes(&raw, fallback);
            }
            if scheme.eq_ignore_ascii_case("file") {
                let local_path = parsed_url
                    .to_file_path()
                    .map_err(|()| MhsError::PathUnsafe("invalid file:// .torrent URI".into()))?;
                return inspect_torrent_file(&local_path);
            }
        }
        inspect_torrent_file(Path::new(trimmed))
    }

    /// Creates a `.torrent` file from a local file or directory.
    pub fn create_torrent_file(&self, req: &CreateTorrentRequest) -> MhsResult<PathBuf> {
        let res = create_torrent_file_impl(req)?;
        Ok(res.output_path)
    }

    /// Adds and starts a torrent or magnet download/seeding session.
    pub async fn add_torrent(&self, mut req: AddTorrentRequest) -> MhsResult<TorrentHandle> {
        if self.inner().shutdown_token.is_cancelled() {
            return Err(MhsError::Cancelled);
        }
        // Fail-closed VPN kill-switch validation before creating files or sockets.
        let binding = self.inner().policy.nic_manager().resolve_active_binding()?;

        let cfg = self
            .inner()
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        if is_socks5_configured(&cfg) {
            validate_socks5_endpoint(&cfg)?;
        }

        let meta = if let Some(m) = req.metadata.take() {
            m
        } else if let Some(ref target) = req.target {
            self.inspect_target(target).await?
        } else {
            return Err(MhsError::InvalidUrl(
                "AddTorrentRequest requires target or metadata".into(),
            ));
        };

        if !meta.is_magnet_pending_metadata {
            validate_metadata_paths(&meta)?;
        }

        let save_dir_str = req
            .save_directory
            .to_str()
            .ok_or_else(|| MhsError::PathUnsafe("non-UTF-8 save_directory".into()))?;
        if save_dir_str.trim().is_empty() || is_unc_or_device_path(save_dir_str) {
            return Err(MhsError::PathUnsafe(format!(
                "unsafe or empty save_directory: {}",
                req.save_directory.display()
            )));
        }
        if has_reparse_point_in_path(&req.save_directory) {
            return Err(MhsError::PathUnsafe(format!(
                "unsafe NTFS reparse point in save_directory: {}",
                req.save_directory.display()
            )));
        }
        std::fs::create_dir_all(&req.save_directory)?;
        if has_reparse_point_in_path(&req.save_directory) {
            return Err(MhsError::PathUnsafe(format!(
                "unsafe NTFS reparse point after creating save_directory: {}",
                req.save_directory.display()
            )));
        }

        let privacy = SwarmPrivacyPolicy::from_config_and_privacy(&cfg, meta.is_private);
        let item_id = req
            .item_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                format!(
                    "tor_{}",
                    &meta.info_hash_hex[..12.min(meta.info_hash_hex.len())]
                )
            });

        let root_save_dir = if !meta.is_magnet_pending_metadata {
            resolve_root_save_dir(&req, &meta)?
        } else {
            req.save_directory.clone()
        };

        // Bind inbound TCP listener synchronously BEFORE returning TorrentHandle so `listen_port()`
        // has zero startup race condition (and stays 0 when SOCKS5 zero-UDP-leak is active).
        let (listener_opt, listen_port) = if privacy.inbound_listener_enabled {
            let desired = u16::try_from(cfg.torrent_listen_port)
                .ok()
                .filter(|&p| p > 0)
                .unwrap_or(0);
            let listener = create_bound_tcp_listener(desired, binding.as_ref())?;
            let port = listener.local_addr()?.port();
            (Some(listener), port)
        } else {
            (None, 0u16)
        };

        let initial_snap = build_initial_snapshot(&item_id, &meta, &privacy, listen_port);
        let item_bps = req.speed_limit_kbps.saturating_mul(1024);
        let entry = Arc::new(SessionEntry {
            item_id: item_id.clone(),
            metadata: RwLock::new(meta.clone()),
            request: RwLock::new(req),
            privacy_policy: RwLock::new(privacy),
            root_save_dir: RwLock::new(root_save_dir),
            snapshot: RwLock::new(initial_snap),
            item_limiter: Arc::new(GcraLimiter::new(item_bps, 4_096)),
            cancel: Mutex::new(CancellationToken::new()),
            task_handle: Mutex::new(None),
            op_lock: tokio::sync::Mutex::new(()),
            completion_notify: Notify::new(),
        });

        {
            let mut map = self
                .inner()
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if self.inner().shutdown_token.is_cancelled() {
                drop(listener_opt);
                return Err(MhsError::Cancelled);
            }
            if map.contains_key(&meta.info_hash_hex) {
                drop(listener_opt);
                return Err(MhsError::Io(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("torrent {} is already registered", meta.info_hash_hex),
                )));
            }
            map.insert(meta.info_hash_hex.clone(), entry.clone());
            self.spawn_session_task(entry.clone(), listener_opt);
        }

        Ok(TorrentHandle {
            info_hash_hex: meta.info_hash_hex,
            item_id,
            entry,
        })
    }

    fn ensure_entry_active(&self, key: &str, entry: &Arc<SessionEntry>) -> MhsResult<()> {
        let map = self
            .inner()
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.inner().shutdown_token.is_cancelled() {
            return Err(MhsError::Cancelled);
        }
        if !map.get(key).is_some_and(|e| Arc::ptr_eq(e, entry)) {
            return Err(MhsError::NotFound(format!(
                "torrent session not found: {key}"
            )));
        }
        Ok(())
    }

    /// Pauses an active torrent session, flushing state to `.mhs.btstate` and closing handles.
    pub async fn pause(&self, info_hash_hex: &str) -> MhsResult<()> {
        if self.inner().shutdown_token.is_cancelled() {
            return Err(MhsError::Cancelled);
        }
        let key = info_hash_hex.trim().to_ascii_lowercase();
        let entry = self.get_entry(&key)?;
        let _op_guard = entry.op_lock.lock().await;
        self.ensure_entry_active(&key, &entry)?;
        self.stop_entry_task(&entry).await;
        if self.inner().shutdown_token.is_cancelled() {
            return Err(MhsError::Cancelled);
        }
        {
            let mut snap = entry.snapshot.write().unwrap_or_else(|e| e.into_inner());
            if snap.status != TorrentSessionStatus::Completed {
                snap.status = TorrentSessionStatus::Paused;
            }
            snap.active_peers = 0;
            snap.download_speed_bps = 0.0;
            snap.upload_speed_bps = 0.0;
            snap.listen_port = 0;
        }
        Ok(())
    }

    async fn resume_locked(&self, key: &str, entry: &Arc<SessionEntry>) -> MhsResult<()> {
        self.ensure_entry_active(key, entry)?;
        self.stop_entry_task(entry).await;
        self.ensure_entry_active(key, entry)?;

        let cfg = self
            .inner()
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if is_socks5_configured(&cfg) {
            validate_socks5_endpoint(&cfg)?;
        }
        let binding = self.inner().policy.nic_manager().resolve_active_binding()?;
        let is_private = entry
            .metadata
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_private;
        let privacy = SwarmPrivacyPolicy::from_config_and_privacy(&cfg, is_private);
        *entry
            .privacy_policy
            .write()
            .unwrap_or_else(|e| e.into_inner()) = privacy.clone();

        let (listener_opt, listen_port) = if privacy.inbound_listener_enabled {
            let desired = u16::try_from(cfg.torrent_listen_port)
                .ok()
                .filter(|&p| p > 0)
                .unwrap_or(0);
            let listener = create_bound_tcp_listener(desired, binding.as_ref())?;
            let port = listener.local_addr()?.port();
            (Some(listener), port)
        } else {
            (None, 0u16)
        };
        {
            let map = self
                .inner()
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if self.inner().shutdown_token.is_cancelled() {
                drop(listener_opt);
                return Err(MhsError::Cancelled);
            }
            if !map.get(key).is_some_and(|e| Arc::ptr_eq(e, entry)) {
                drop(listener_opt);
                return Err(MhsError::NotFound(format!(
                    "torrent session not found: {key}"
                )));
            }
            {
                let mut snap = entry.snapshot.write().unwrap_or_else(|e| e.into_inner());
                snap.listen_port = listen_port;
                snap.error_message = None;
                snap.status = TorrentSessionStatus::Queued;
            }
            self.spawn_session_task(entry.clone(), listener_opt);
        }
        Ok(())
    }

    /// Resumes a paused or stopped torrent session (skipping already-verified pieces via `.mhs.btstate`).
    pub async fn resume(&self, info_hash_hex: &str) -> MhsResult<()> {
        if self.inner().shutdown_token.is_cancelled() {
            return Err(MhsError::Cancelled);
        }
        let key = info_hash_hex.trim().to_ascii_lowercase();
        let entry = self.get_entry(&key)?;
        let _op_guard = entry.op_lock.lock().await;
        self.resume_locked(&key, &entry).await
    }

    /// Forces a full SHA-1 piece recheck against disk files and updates `.mhs.btstate` and telemetry.
    pub async fn force_recheck(&self, info_hash_hex: &str) -> MhsResult<()> {
        if self.inner().shutdown_token.is_cancelled() {
            return Err(MhsError::Cancelled);
        }
        let key = info_hash_hex.trim().to_ascii_lowercase();
        let entry = self.get_entry(&key)?;
        let _op_guard = entry.op_lock.lock().await;
        self.ensure_entry_active(&key, &entry)?;
        let was_active = {
            let status = entry
                .snapshot
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .status;
            matches!(
                status,
                TorrentSessionStatus::Queued
                    | TorrentSessionStatus::ResolvingMetadata
                    | TorrentSessionStatus::Checking
                    | TorrentSessionStatus::Downloading
                    | TorrentSessionStatus::Seeding
            )
        };
        self.stop_entry_task(&entry).await;
        self.ensure_entry_active(&key, &entry)?;

        let meta = entry
            .metadata
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let req = entry
            .request
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let root_save_dir = entry
            .root_save_dir
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        if !meta.is_magnet_pending_metadata && meta.piece_count > 0 {
            let allow_sparse = self
                .inner()
                .config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .enable_sparse_files;
            let mut meta_sel = meta.clone();
            apply_file_selection(&mut meta_sel, &req);
            let needed = compute_needed_pieces(&meta_sel);
            let storage = Arc::new(TorrentDiskStorage::new(
                meta_sel.clone(),
                root_save_dir.clone(),
                allow_sparse,
            ));
            let needed_chk = needed.clone();
            let done = tokio::task::spawn_blocking(move || {
                let mut d = vec![false; meta_sel.piece_count];
                for (p, is_needed) in needed_chk.iter().enumerate() {
                    if *is_needed && storage.verify_piece_on_disk(p).unwrap_or(false) {
                        d[p] = true;
                    }
                }
                storage.close_all();
                d
            })
            .await
            .map_err(|e| MhsError::Internal(format!("recheck task panicked: {e}")))?;

            self.ensure_entry_active(&key, &entry)?;

            if let Ok(state_path) =
                TorrentBtState::state_file_path(&root_save_dir, &meta.info_hash_hex)
            {
                let mut st = TorrentBtState::new(&meta.info_hash_hex, meta.piece_count);
                st.piece_bitfield = done.clone();
                st.selected_files = meta
                    .files
                    .iter()
                    .filter(|f| f.selected && !f.is_padding_file)
                    .map(|f| f.index)
                    .collect();
                let _ = st.save(&state_path);
            }

            let mut snap = entry.snapshot.write().unwrap_or_else(|e| e.into_inner());
            let completed_pieces = done
                .iter()
                .zip(needed.iter())
                .filter(|&(d, n)| *d && *n)
                .count();
            let needed_pieces = needed.iter().filter(|&&n| n).count();
            let (states, avail) = downsample_piece_buckets(
                &done,
                &vec![false; meta.piece_count],
                &vec![0; meta.piece_count],
            );
            snap.completed_pieces = completed_pieces;
            snap.needed_pieces = needed_pieces;
            snap.piece_states = states;
            snap.piece_availability = avail;
        }

        if was_active {
            self.resume_locked(&key, &entry).await?;
        }
        Ok(())
    }

    /// Stops and removes a torrent session, optionally deleting downloaded files and `.mhs.btstate`.
    pub async fn remove(&self, info_hash_hex: &str, delete_data: bool) -> MhsResult<()> {
        let key = info_hash_hex.trim().to_ascii_lowercase();
        let entry = self.get_entry(&key)?;
        let _op_guard = entry.op_lock.lock().await;
        {
            let mut map = self
                .inner()
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let is_same = map.get(&key).is_some_and(|e| Arc::ptr_eq(e, &entry));
            if !is_same {
                return Err(MhsError::NotFound(format!(
                    "torrent session not found: {info_hash_hex}"
                )));
            }
            map.remove(&key);
        }
        self.stop_entry_task(&entry).await;
        {
            let mut snap = entry.snapshot.write().unwrap_or_else(|e| e.into_inner());
            snap.status = TorrentSessionStatus::Stopped;
            snap.is_seeding = false;
            snap.active_peers = 0;
            snap.download_speed_bps = 0.0;
            snap.upload_speed_bps = 0.0;
            snap.listen_port = 0;
        }
        entry.completion_notify.notify_waiters();

        if delete_data {
            let meta = entry
                .metadata
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let req = entry
                .request
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let root_save_dir = entry
                .root_save_dir
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();

            let state_path = TorrentBtState::state_file_path(&root_save_dir, &meta.info_hash_hex)?;
            remove_file_if_present_no_follow(&state_path)?;

            if !meta.is_magnet_pending_metadata {
                if meta.is_multi_file && req.create_subfolder {
                    if has_reparse_point_in_path(&root_save_dir) {
                        return Err(MhsError::PathUnsafe(format!(
                            "unsafe NTFS reparse point in save folder during delete: {}",
                            root_save_dir.display()
                        )));
                    }
                    match std::fs::symlink_metadata(&root_save_dir) {
                        Ok(sym) => {
                            if sym.file_type().is_symlink() {
                                return Err(MhsError::PathUnsafe(format!(
                                    "refusing to delete symlink save folder: {}",
                                    root_save_dir.display()
                                )));
                            }
                            for fe in &meta.files {
                                if fe.is_padding_file {
                                    continue;
                                }
                                let fp = resolve_path_strictly_under_root(
                                    &root_save_dir,
                                    &fe.relative_path,
                                )?;
                                if has_reparse_point_in_path(&fp) {
                                    return Err(MhsError::PathUnsafe(format!(
                                        "unsafe NTFS reparse point in save subtree during delete: {}",
                                        fp.display()
                                    )));
                                }
                            }
                            safe_delete_dir_no_follow(&root_save_dir)
                                .map_err(|e| MhsError::Io(io::Error::other(e.to_string())))?;
                        }
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Err(e) => return Err(MhsError::Io(e)),
                    }
                } else {
                    for fe in &meta.files {
                        if fe.is_padding_file {
                            continue;
                        }
                        let fp =
                            resolve_path_strictly_under_root(&root_save_dir, &fe.relative_path)?;
                        remove_file_if_present_no_follow(&fp)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Returns the latest [`TorrentTelemetrySnapshot`] for `info_hash_hex`.
    pub fn live_telemetry(&self, info_hash_hex: &str) -> Option<TorrentTelemetrySnapshot> {
        let key = info_hash_hex.trim().to_ascii_lowercase();
        let entry = self
            .inner()
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned()?;
        let snap = entry
            .snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        Some(snap)
    }

    /// Awaits completion (or error/cancellation) of `info_hash_hex` up to `timeout`.
    pub async fn wait_for_completion(
        &self,
        info_hash_hex: &str,
        timeout: Duration,
    ) -> MhsResult<TorrentTelemetrySnapshot> {
        let entry = self.get_entry(info_hash_hex)?;
        let deadline = tokio::time::Instant::now() + timeout;

        loop {
            let notified = entry.completion_notify.notified();
            {
                let snap = entry.snapshot.read().unwrap_or_else(|e| e.into_inner());
                match snap.status {
                    TorrentSessionStatus::Completed => return Ok(snap.clone()),
                    TorrentSessionStatus::Error => {
                        return Err(decode_recorded_error(
                            snap.error_message.as_deref().unwrap_or("torrent failed"),
                        ));
                    }
                    TorrentSessionStatus::Stopped | TorrentSessionStatus::Paused => {
                        return Ok(snap.clone());
                    }
                    _ => {}
                }
            }

            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(MhsError::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("timed out waiting for torrent {info_hash_hex}"),
                )));
            }
            tokio::select! {
                biased;
                () = notified => {}
                () = tokio::time::sleep(deadline - now) => {
                    return Err(MhsError::Io(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("timed out waiting for torrent {info_hash_hex}"),
                    )));
                }
            }
        }
    }

    fn get_entry(&self, info_hash_hex: &str) -> MhsResult<Arc<SessionEntry>> {
        let key = info_hash_hex.trim().to_ascii_lowercase();
        self.inner()
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned()
            .ok_or_else(|| {
                MhsError::NotFound(format!("torrent session not found: {info_hash_hex}"))
            })
    }

    async fn stop_entry_task(&self, entry: &Arc<SessionEntry>) {
        {
            let guard = entry.cancel.lock().unwrap_or_else(|e| e.into_inner());
            guard.cancel();
        }
        let handle = entry
            .task_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(h) = handle {
            let _ = h.await;
        }
    }

    fn spawn_session_task(&self, entry: Arc<SessionEntry>, listener: Option<TcpListener>) {
        let cancel = self.inner().shutdown_token.child_token();
        *entry.cancel.lock().unwrap_or_else(|e| e.into_inner()) = cancel.clone();
        let weak_inner = Arc::downgrade(self.inner());
        let entry_task = entry.clone();
        let handle = tokio::spawn(async move {
            run_session_lifecycle(weak_inner, entry_task.clone(), listener, cancel).await;
            entry_task.completion_notify.notify_waiters();
        });
        *entry.task_handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
    }
}

fn remove_file_if_present_no_follow(path: &Path) -> MhsResult<()> {
    if has_reparse_point_in_path(path) {
        return Err(MhsError::PathUnsafe(format!(
            "unsafe NTFS reparse point detected during delete: {}",
            path.display()
        )));
    }
    match std::fs::symlink_metadata(path) {
        Ok(sym) => {
            if sym.file_type().is_symlink() {
                return Err(MhsError::PathUnsafe(format!(
                    "refusing to delete symlink path: {}",
                    path.display()
                )));
            }
            std::fs::remove_file(path)?;
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(MhsError::Io(e)),
    }
}

fn decode_recorded_error(msg: &str) -> MhsError {
    if msg.starts_with("[SSRF]") {
        MhsError::SsrfBlocked(msg.trim_start_matches("[SSRF]").trim().to_string())
    } else if msg.starts_with("[KILLSWITCH]") {
        MhsError::VpnKillSwitch(msg.trim_start_matches("[KILLSWITCH]").trim().to_string())
    } else if msg.starts_with("[PATH]") {
        MhsError::PathUnsafe(msg.trim_start_matches("[PATH]").trim().to_string())
    } else {
        MhsError::Io(io::Error::other(msg.to_string()))
    }
}

fn encode_error_for_snapshot(err: &MhsError) -> String {
    match err {
        MhsError::SsrfBlocked(m) => format!("[SSRF] {m}"),
        MhsError::VpnKillSwitch(m) => format!("[KILLSWITCH] {m}"),
        MhsError::PathUnsafe(m) | MhsError::ReservedDeviceName(m) => format!("[PATH] {m}"),
        other => other.to_string(),
    }
}

fn is_socks5_configured(cfg: &AppConfig) -> bool {
    cfg.proxy_mode.trim().eq_ignore_ascii_case("SOCKS5") || cfg.use_socks_proxy
}

fn validate_socks5_endpoint(cfg: &AppConfig) -> MhsResult<(String, u16)> {
    let raw_host = if !cfg.socks_host.trim().is_empty() {
        cfg.socks_host.trim()
    } else {
        cfg.proxy_address.trim()
    };
    let clean = raw_host.trim_matches(['[', ']']);
    if clean.is_empty() {
        return Err(MhsError::InvalidUrl(
            "SOCKS5 proxy enabled without a valid socks_host".into(),
        ));
    }
    let port = if cfg.socks_port > 0 && cfg.socks_port <= 65535 {
        cfg.socks_port as u16
    } else if cfg.proxy_port > 0 && cfg.proxy_port <= 65535 {
        cfg.proxy_port as u16
    } else {
        1080
    };
    Ok((clean.to_string(), port))
}

// ---------------------------------------------------------------------------
// Magnet & .torrent Parsing + Strict Path Validation
// ---------------------------------------------------------------------------

fn normalize_magnet_param_key(raw_key: &str) -> String {
    let k = raw_key.trim().to_ascii_lowercase();
    if let Some((prefix, suffix)) = k.rsplit_once('.')
        && !prefix.is_empty()
        && !suffix.is_empty()
        && suffix.bytes().all(|b| b.is_ascii_digit())
    {
        return prefix.to_string();
    }
    k
}

fn safe_percent_decode(raw: &str, plus_as_space: bool) -> String {
    let s = if plus_as_space {
        raw.replace('+', " ")
    } else {
        raw.to_string()
    };
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex_str, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parses a `magnet:?` URI including `xt=urn:btih:`, `dn=`, `tr=`, `ws=`/`as=`, `x.pe=`, `xl=`, and BEP-53 `so=`.
pub fn parse_magnet_uri(magnet_uri: &str) -> MhsResult<TorrentMetadata> {
    let trimmed = magnet_uri.trim();
    let Some(query) = trimmed
        .strip_prefix("magnet:?")
        .or_else(|| trimmed.strip_prefix("MAGNET:?"))
        .or_else(|| {
            trimmed
                .split_once("?")
                .and_then(|(p, q)| p.eq_ignore_ascii_case("magnet:").then_some(q))
        })
    else {
        return Err(MhsError::InvalidUrl("invalid magnet URI prefix".into()));
    };

    let mut name = String::new();
    let mut info_hash_bytes: Option<[u8; 20]> = None;
    let mut saw_v2_btmh = false;
    let mut saw_invalid_btih = false;
    let mut trackers = Vec::new();
    let mut tracker_tiers = Vec::new();
    let mut web_seeds = Vec::new();
    let mut direct_peer_hints = Vec::new();
    let mut select_only_indices = Vec::new();
    let mut total_size_bytes = 0u64;

    for part in query.split('&').filter(|p| !p.is_empty()) {
        let Some((raw_k, raw_v)) = part.split_once('=') else {
            continue;
        };
        let k = normalize_magnet_param_key(raw_k);
        let val = safe_percent_decode(raw_v, k == "dn");
        match k.as_str() {
            "dn" if !val.trim().is_empty() => {
                name = sanitize_file_name(&val);
            }
            "xt" => {
                if let Some(rest) = val
                    .get(..9)
                    .filter(|p| p.eq_ignore_ascii_case("urn:btih:"))
                    .map(|_| &val[9..])
                {
                    match decode_btih_hex_or_base32(rest) {
                        Ok(ih) => info_hash_bytes = Some(ih),
                        Err(_) => saw_invalid_btih = true,
                    }
                } else if val
                    .get(..9)
                    .is_some_and(|p| p.eq_ignore_ascii_case("urn:btmh:"))
                {
                    saw_v2_btmh = true;
                }
            }
            "tr" if !val.trim().is_empty() => {
                let tr = val.trim().to_string();
                if !trackers.contains(&tr) {
                    trackers.push(tr.clone());
                    tracker_tiers.push(vec![tr]);
                }
            }
            "ws" | "as" if !val.trim().is_empty() => {
                let ws = val.trim().to_string();
                if !web_seeds.contains(&ws) {
                    web_seeds.push(ws);
                }
            }
            "x.pe" if !val.trim().is_empty() => {
                let pe = val.trim().to_string();
                if !direct_peer_hints.contains(&pe) {
                    direct_peer_hints.push(pe);
                }
            }
            "so" if !val.trim().is_empty() => {
                for idx in parse_bep53_select_only(&val) {
                    if !select_only_indices.contains(&idx) {
                        select_only_indices.push(idx);
                    }
                }
            }
            "xl" => {
                if let Ok(sz) = val.trim().parse::<u64>() {
                    total_size_bytes = sz;
                }
            }
            _ => {}
        }
    }

    let ih = match info_hash_bytes {
        Some(b) => b,
        None if saw_v2_btmh => {
            return Err(MhsError::InvalidUrl(
                "BitTorrent v2-only magnets (urn:btmh) are not yet supported; provide a v1 or hybrid magnet URI".into(),
            ));
        }
        None if saw_invalid_btih => {
            return Err(MhsError::InvalidUrl(
                "malformed BitTorrent info-hash (btih must be 40-char hex or 32-char Base32)"
                    .into(),
            ));
        }
        None => {
            return Err(MhsError::InvalidUrl(
                "magnet URI is missing a valid xt=urn:btih info-hash".into(),
            ));
        }
    };

    let info_hash_hex = hex_lower(&ih);
    if name.is_empty() {
        name = format!("magnet_{}", &info_hash_hex[..12]);
    }

    Ok(TorrentMetadata {
        name,
        info_hash_hex,
        info_hash_bytes: ih,
        info_hash_v2_bytes: None,
        raw_info_bytes: Vec::new(),
        total_size_bytes,
        piece_length: 0,
        piece_count: 0,
        pieces_sha1: Vec::new(),
        is_multi_file: false,
        is_private: false,
        is_magnet_pending_metadata: true,
        comment: String::new(),
        trackers,
        tracker_tiers,
        web_seeds,
        direct_peer_hints,
        select_only_indices,
        files: Vec::new(),
    })
}

/// Inspects a local `.torrent` file path after validating against UNC/device paths and reparse points.
pub fn inspect_torrent_file(path: &Path) -> MhsResult<TorrentMetadata> {
    let raw_str = path
        .to_str()
        .ok_or_else(|| MhsError::PathUnsafe("non-UTF-8 .torrent path".into()))?;
    if raw_str.trim().is_empty()
        || is_unc_or_device_path(raw_str)
        || has_reparse_point_in_path(path)
    {
        return Err(MhsError::PathUnsafe(format!(
            "blocked invalid, UNC, or reparse-point .torrent path: {}",
            path.display()
        )));
    }
    let meta = std::fs::metadata(path)?;
    if meta.len() == 0 || meta.len() > MAX_LOCAL_TORRENT_BYTES {
        return Err(MhsError::ArchiveUnsafe(
            ".torrent file is empty or exceeds 32 MiB limit".into(),
        ));
    }
    let raw = std::fs::read(path)?;
    let fallback = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("torrent_download");
    inspect_torrent_bytes(&raw, fallback)
}

/// Parses raw `.torrent` file bytes into validated [`TorrentMetadata`].
pub fn inspect_torrent_bytes(raw: &[u8], fallback_name: &str) -> MhsResult<TorrentMetadata> {
    if raw.is_empty() {
        return Err(MhsError::ArchiveUnsafe("empty .torrent payload".into()));
    }
    let root = parse_bencode_lenient(raw)?;
    if root.as_dict().is_none() {
        return Err(MhsError::ArchiveUnsafe(
            "root of .torrent must be a dictionary".into(),
        ));
    }

    let mut trackers = Vec::new();
    let mut tracker_tiers = Vec::new();
    if let Some(tiers) = root
        .dict_get_str("announce-list")
        .and_then(BencodeNode::as_list)
    {
        for tier_node in tiers {
            let Some(urls) = tier_node.as_list() else {
                continue;
            };
            let mut tier_urls = Vec::new();
            for u_node in urls {
                if let Some(tr) = u_node.as_str_lossy() {
                    let tr = tr.trim().to_string();
                    if !tr.is_empty() {
                        if !tier_urls.contains(&tr) {
                            tier_urls.push(tr.clone());
                        }
                        if !trackers.contains(&tr) {
                            trackers.push(tr);
                        }
                    }
                }
            }
            if !tier_urls.is_empty() {
                tracker_tiers.push(tier_urls);
            }
        }
    }
    if let Some(ann) = root
        .dict_get_str("announce")
        .and_then(BencodeNode::as_str_lossy)
    {
        let tr = ann.trim().to_string();
        if !tr.is_empty() {
            if !trackers.contains(&tr) {
                trackers.insert(0, tr.clone());
            }
            if tracker_tiers.is_empty() {
                tracker_tiers.push(vec![tr]);
            }
        }
    }

    let mut web_seeds = Vec::new();
    if let Some(ws_node) = root.dict_get_str("url-list") {
        if let Some(single) = ws_node.as_str_lossy() {
            let s = single.trim().to_string();
            if !s.is_empty() {
                web_seeds.push(s);
            }
        } else if let Some(list) = ws_node.as_list() {
            for item in list {
                if let Some(s) = item.as_str_lossy() {
                    let s = s.trim().to_string();
                    if !s.is_empty() && !web_seeds.contains(&s) {
                        web_seeds.push(s);
                    }
                }
            }
        }
    }

    let comment = root
        .dict_get_str("comment")
        .and_then(BencodeNode::as_str_lossy)
        .unwrap_or_default();

    let info_node = root
        .dict_get_str("info")
        .filter(|n| n.as_dict().is_some())
        .ok_or_else(|| MhsError::ArchiveUnsafe("missing required 'info' dictionary".into()))?;

    let raw_info = raw
        .get(info_node.raw_range.clone())
        .ok_or_else(|| MhsError::ArchiveUnsafe("invalid 'info' byte bounds".into()))?
        .to_vec();

    let mut meta = TorrentMetadata {
        name: if fallback_name.trim().is_empty() {
            "torrent_download".to_string()
        } else {
            sanitize_file_name(fallback_name)
        },
        info_hash_hex: String::new(),
        info_hash_bytes: [0u8; 20],
        info_hash_v2_bytes: None,
        raw_info_bytes: Vec::new(),
        total_size_bytes: 0,
        piece_length: 0,
        piece_count: 0,
        pieces_sha1: Vec::new(),
        is_multi_file: false,
        is_private: false,
        is_magnet_pending_metadata: false,
        comment,
        trackers,
        tracker_tiers,
        web_seeds,
        direct_peer_hints: Vec::new(),
        select_only_indices: Vec::new(),
        files: Vec::new(),
    };

    populate_metadata_from_info(&mut meta, info_node, raw_info)?;
    Ok(meta)
}

fn populate_metadata_from_info(
    meta: &mut TorrentMetadata,
    info_node: &BencodeNode,
    raw_info_bytes: Vec<u8>,
) -> MhsResult<()> {
    let v1 = compute_info_hash_v1(&raw_info_bytes);
    let v2 = compute_info_hash_v2(&raw_info_bytes);
    meta.info_hash_bytes = v1;
    meta.info_hash_hex = hex_lower(&v1);
    meta.info_hash_v2_bytes = Some(v2);
    meta.raw_info_bytes = raw_info_bytes;

    let has_meta_v2 = info_node
        .dict_get_str("meta version")
        .and_then(BencodeNode::as_int)
        == Some(2);

    if let Some(priv_val) = info_node
        .dict_get_str("private")
        .and_then(BencodeNode::as_int)
    {
        meta.is_private = priv_val != 0;
    }

    let raw_name = info_node
        .dict_get_str("name.utf-8")
        .and_then(BencodeNode::as_str_lossy)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            info_node
                .dict_get_str("name")
                .and_then(BencodeNode::as_str_lossy)
                .filter(|s| !s.trim().is_empty())
        })
        .ok_or_else(|| MhsError::PathUnsafe("torrent info dictionary missing 'name'".into()))?;
    meta.name = validate_single_segment_name(&raw_name)?;

    let piece_len_i64 = info_node
        .dict_get_str("piece length")
        .and_then(BencodeNode::as_int)
        .ok_or_else(|| MhsError::ArchiveUnsafe("missing valid 'piece length'".into()))?;
    let piece_length = u64::try_from(piece_len_i64)
        .ok()
        .filter(|&l| (MIN_TORRENT_PIECE_LENGTH..=MAX_TORRENT_PIECE_LENGTH).contains(&l))
        .ok_or_else(|| {
            MhsError::ArchiveUnsafe(format!(
                "unsupported torrent piece length {piece_len_i64} (must be 16 KiB..64 MiB)"
            ))
        })?;
    meta.piece_length = piece_length;

    let pieces_bytes = info_node
        .dict_get_str("pieces")
        .and_then(BencodeNode::as_bytes)
        .ok_or_else(|| {
            if has_meta_v2 {
                MhsError::ArchiveUnsafe(
                    "BitTorrent v2-only torrents without v1 'pieces' are unsupported".into(),
                )
            } else {
                MhsError::ArchiveUnsafe("torrent metadata is missing 'pieces'".into())
            }
        })?;
    if pieces_bytes.is_empty() || (pieces_bytes.len() % 20) != 0 {
        return Err(MhsError::ArchiveUnsafe(
            "corrupt 'pieces' buffer (must be non-zero multiple of 20)".into(),
        ));
    }
    meta.pieces_sha1 = pieces_bytes.to_vec();
    meta.piece_count = pieces_bytes.len() / 20;

    meta.files.clear();
    if let Some(files_list) = info_node
        .dict_get_str("files")
        .and_then(BencodeNode::as_list)
    {
        meta.is_multi_file = true;
        let mut running_offset = 0u64;
        let mut seen_paths = HashSet::<String>::new();
        let mut seen_dir_prefixes = HashSet::<String>::new();

        for (i, f_node) in files_list.iter().enumerate() {
            if f_node.as_dict().is_none() {
                return Err(MhsError::ArchiveUnsafe(
                    "malformed file entry in multi-file torrent".into(),
                ));
            }
            let len_i64 = f_node
                .dict_get_str("length")
                .and_then(BencodeNode::as_int)
                .filter(|&l| l >= 0)
                .ok_or_else(|| {
                    MhsError::ArchiveUnsafe("missing or negative file length in torrent".into())
                })?;
            let f_len = len_i64 as u64;

            let attr_str = f_node
                .dict_get_str("attr")
                .and_then(BencodeNode::as_str_lossy)
                .unwrap_or_default();
            let mut is_pad = attr_str.contains('p');

            let path_list = f_node
                .dict_get_str("path.utf-8")
                .or_else(|| f_node.dict_get_str("path"))
                .and_then(BencodeNode::as_list)
                .filter(|l| !l.is_empty())
                .ok_or_else(|| {
                    MhsError::PathUnsafe("torrent file entry missing valid path list".into())
                })?;

            let mut raw_segs = Vec::with_capacity(path_list.len());
            for (seg_idx, seg_node) in path_list.iter().enumerate() {
                let seg = seg_node.as_str_lossy().ok_or_else(|| {
                    MhsError::PathUnsafe("non-string path component in torrent".into())
                })?;
                if seg_idx == 0 && seg == ".pad" {
                    is_pad = true;
                }
                raw_segs.push(seg);
            }

            let rel_path = if !is_pad {
                // Reject path separators inside individual segments too so `["a/../../evil"]` fails closed.
                for seg in &raw_segs {
                    if seg.contains('/') || seg.contains('\\') {
                        return Err(MhsError::PathUnsafe(format!(
                            "path separator inside torrent segment: {seg:?}"
                        )));
                    }
                }
                let joined = raw_segs.join("/");
                let validated_segs = validate_relative_path_segments(&joined)?;
                let normalized = validated_segs.join("/");
                let lower = normalized.to_ascii_lowercase();
                if !seen_paths.insert(lower.clone()) {
                    return Err(MhsError::PathUnsafe(format!(
                        "duplicate or case-colliding file path in torrent: {normalized}"
                    )));
                }
                if seen_dir_prefixes.contains(&lower) {
                    return Err(MhsError::PathUnsafe(format!(
                        "file-vs-directory collision in torrent: {normalized}"
                    )));
                }
                let mut acc = String::new();
                for (d, seg) in validated_segs[..validated_segs.len().saturating_sub(1)]
                    .iter()
                    .enumerate()
                {
                    if d > 0 {
                        acc.push('/');
                    }
                    acc.push_str(&seg.to_ascii_lowercase());
                    if seen_paths.contains(&acc) {
                        return Err(MhsError::PathUnsafe(format!(
                            "directory-vs-file collision in torrent: {normalized}"
                        )));
                    }
                    seen_dir_prefixes.insert(acc.clone());
                }
                normalized
            } else {
                format!(".pad_{i}")
            };

            let next_offset = running_offset
                .checked_add(f_len)
                .ok_or_else(|| MhsError::ArchiveUnsafe("torrent total size exceeds u64".into()))?;
            meta.files.push(TorrentFileEntry {
                index: i,
                relative_path: rel_path,
                size_bytes: f_len,
                byte_offset_in_torrent: running_offset,
                is_padding_file: is_pad,
                selected: !is_pad,
            });
            running_offset = next_offset;
        }
        meta.total_size_bytes = running_offset;
    } else {
        meta.is_multi_file = false;
        let len_i64 = info_node
            .dict_get_str("length")
            .and_then(BencodeNode::as_int)
            .filter(|&l| l >= 0)
            .ok_or_else(|| {
                MhsError::ArchiveUnsafe("single-file torrent missing valid 'length'".into())
            })?;
        let single_len = len_i64 as u64;
        meta.total_size_bytes = single_len;
        meta.files.push(TorrentFileEntry {
            index: 0,
            relative_path: meta.name.clone(),
            size_bytes: single_len,
            byte_offset_in_torrent: 0,
            is_padding_file: false,
            selected: true,
        });
    }

    let expected_pieces = if meta.total_size_bytes > 0 {
        meta.total_size_bytes.div_ceil(meta.piece_length)
    } else {
        0
    };
    if expected_pieces == 0 || expected_pieces != meta.piece_count as u64 {
        return Err(MhsError::ArchiveUnsafe(format!(
            "torrent piece count mismatch (expected {expected_pieces} for {} bytes, got {})",
            meta.total_size_bytes, meta.piece_count
        )));
    }
    meta.is_magnet_pending_metadata = false;
    Ok(())
}

fn validate_single_segment_name(raw: &str) -> MhsResult<String> {
    if raw.contains('/') || raw.contains('\\') {
        return Err(MhsError::PathUnsafe(format!(
            "path separator rejected in torrent name: {raw:?}"
        )));
    }
    let segs = validate_relative_path_segments(raw)?;
    if segs.len() != 1 {
        return Err(MhsError::PathUnsafe(format!(
            "invalid multi-segment torrent name: {raw:?}"
        )));
    }
    Ok(segs.into_iter().next().expect("single segment"))
}

fn validate_metadata_paths(meta: &TorrentMetadata) -> MhsResult<()> {
    validate_single_segment_name(&meta.name)?;
    for fe in &meta.files {
        if !fe.is_padding_file {
            validate_relative_path_segments(&fe.relative_path)?;
        }
        let end = fe
            .byte_offset_in_torrent
            .checked_add(fe.size_bytes)
            .ok_or_else(|| MhsError::ArchiveUnsafe("torrent file byte offset overflow".into()))?;
        if end > meta.total_size_bytes {
            return Err(MhsError::ArchiveUnsafe(
                "torrent file byte span exceeds total_size_bytes".into(),
            ));
        }
    }
    if !meta.is_magnet_pending_metadata {
        if meta.piece_length == 0 || meta.piece_length > MAX_PIECE_BYTES {
            return Err(MhsError::ArchiveUnsafe(format!(
                "unsupported torrent piece length {} (must be 1..={MAX_PIECE_BYTES})",
                meta.piece_length
            )));
        }
        if meta.piece_count == 0
            || meta.pieces_sha1.len() != meta.piece_count.saturating_mul(20)
            || meta.total_size_bytes == 0
            || meta.total_size_bytes.div_ceil(meta.piece_length) != meta.piece_count as u64
        {
            return Err(MhsError::ArchiveUnsafe(
                "invalid torrent pieces_sha1 buffer or piece_count bounds".into(),
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// File Selection & Save Path Helpers
// ---------------------------------------------------------------------------

fn apply_file_selection(meta: &mut TorrentMetadata, req: &AddTorrentRequest) {
    let selected_set: Option<HashSet<usize>> = if let Some(ref sel) = req.selected_files {
        (!sel.is_empty()).then(|| sel.iter().copied().collect())
    } else if !meta.select_only_indices.is_empty() {
        Some(meta.select_only_indices.iter().copied().collect())
    } else {
        None
    };

    let mut selected_real = 0usize;
    for fe in &mut meta.files {
        if fe.is_padding_file {
            fe.selected = false;
        } else if let Some(ref set) = selected_set {
            fe.selected = set.contains(&fe.index);
        } else {
            fe.selected = true;
        }
        if fe.selected {
            selected_real += 1;
        }
    }
    if selected_real == 0 {
        for fe in &mut meta.files {
            if !fe.is_padding_file {
                fe.selected = true;
            }
        }
    }
}

fn compute_needed_pieces(meta: &TorrentMetadata) -> Vec<bool> {
    let mut needed = vec![false; meta.piece_count];
    if meta.piece_length == 0 {
        return needed;
    }
    for fe in &meta.files {
        if !fe.selected || fe.size_bytes == 0 {
            continue;
        }
        let first_p = (fe.byte_offset_in_torrent / meta.piece_length) as usize;
        let last_p = ((fe.byte_offset_in_torrent + fe.size_bytes - 1) / meta.piece_length) as usize;
        let end_inclusive = last_p.min(meta.piece_count.saturating_sub(1));
        if meta.piece_count > 0 && first_p <= end_inclusive {
            needed[first_p..=end_inclusive].fill(true);
        }
    }
    needed
}

fn resolve_root_save_dir(req: &AddTorrentRequest, meta: &TorrentMetadata) -> MhsResult<PathBuf> {
    if meta.is_multi_file && req.create_subfolder {
        let safe_folder = validate_single_segment_name(&meta.name)?;
        resolve_path_strictly_under_root(&req.save_directory, &safe_folder)
    } else {
        Ok(req.save_directory.clone())
    }
}

fn prepare_selected_files_on_disk(
    meta: &mut TorrentMetadata,
    req: &AddTorrentRequest,
    root_save_dir: &Path,
) -> MhsResult<()> {
    if !meta.is_multi_file
        && let Some(ref override_name) = req.file_name_override
        && !override_name.trim().is_empty()
    {
        let safe_override = validate_single_segment_name(override_name.trim())?;
        if let Some(first) = meta.files.first_mut() {
            first.relative_path = safe_override;
        }
    }

    if has_reparse_point_in_path(root_save_dir) {
        return Err(MhsError::PathUnsafe(format!(
            "unsafe NTFS reparse point in root save directory: {}",
            root_save_dir.display()
        )));
    }
    std::fs::create_dir_all(root_save_dir)?;
    if has_reparse_point_in_path(root_save_dir) {
        return Err(MhsError::PathUnsafe(format!(
            "unsafe NTFS reparse point after creating save directory: {}",
            root_save_dir.display()
        )));
    }

    for fe in &meta.files {
        if !fe.selected || fe.is_padding_file {
            continue;
        }
        let target = resolve_path_strictly_under_root(root_save_dir, &fe.relative_path)?;
        if has_reparse_point_in_path(&target) {
            return Err(MhsError::PathUnsafe(format!(
                "unsafe NTFS reparse point in destination path: {}",
                target.display()
            )));
        }
        if fe.size_bytes == 0 {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            if !target.exists() {
                let _ = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target)?;
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Positioned Sparse Disk Storage (LRU Cache over mhs_win32::SparsePartFile)
// ---------------------------------------------------------------------------

struct DiskCacheInner {
    handles: HashMap<usize, Arc<SparsePartFile>>,
    lru: VecDeque<usize>,
    closed: bool,
}

struct TorrentDiskStorage {
    meta: TorrentMetadata,
    root_save_dir: PathBuf,
    allow_sparse: bool,
    cache: Mutex<DiskCacheInner>,
    write_lock: Mutex<()>,
}

impl TorrentDiskStorage {
    fn new(meta: TorrentMetadata, root_save_dir: PathBuf, allow_sparse: bool) -> Self {
        Self {
            meta,
            root_save_dir,
            allow_sparse,
            cache: Mutex::new(DiskCacheInner {
                handles: HashMap::new(),
                lru: VecDeque::new(),
                closed: false,
            }),
            write_lock: Mutex::new(()),
        }
    }

    fn piece_size(&self, piece_index: usize) -> usize {
        let start = (piece_index as u64).saturating_mul(self.meta.piece_length);
        let rem = self.meta.total_size_bytes.saturating_sub(start);
        self.meta.piece_length.min(rem) as usize
    }

    fn get_or_open(
        &self,
        file_idx: usize,
        for_write: bool,
    ) -> MhsResult<Option<Arc<SparsePartFile>>> {
        let fe = self
            .meta
            .files
            .get(file_idx)
            .ok_or_else(|| MhsError::Internal("file index out of bounds".into()))?;
        let full_path = resolve_path_strictly_under_root(&self.root_save_dir, &fe.relative_path)?;
        if has_reparse_point_in_path(&full_path) {
            return Err(MhsError::PathUnsafe(format!(
                "blocked reparse point in torrent file: {}",
                full_path.display()
            )));
        }

        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return Err(MhsError::Cancelled);
        }
        if let Some(existing) = guard.handles.get(&file_idx).cloned() {
            guard.lru.retain(|&idx| idx != file_idx);
            guard.lru.push_front(file_idx);
            return Ok(Some(existing));
        }
        if !for_write && !full_path.exists() {
            return Ok(None);
        }

        while guard.handles.len() >= MAX_DISK_CACHE_HANDLES {
            if let Some(evict_idx) = guard.lru.pop_back()
                && let Some(evicted) = guard.handles.remove(&evict_idx)
            {
                let _ = evicted.flush_all();
            } else {
                break;
            }
        }

        let sp = SparsePartFile::open_or_create(
            &full_path,
            for_write.then_some(fe.size_bytes),
            self.allow_sparse,
        )
        .map_err(|e| MhsError::Io(io::Error::other(e.to_string())))?;
        let arc = Arc::new(sp);
        guard.handles.insert(file_idx, arc.clone());
        guard.lru.push_front(file_idx);
        Ok(Some(arc))
    }

    fn read_slice(
        &self,
        piece_index: usize,
        slice_offset: usize,
        slice_len: usize,
    ) -> MhsResult<Option<Vec<u8>>> {
        if piece_index >= self.meta.piece_count {
            return Ok(None);
        }
        let p_size = self.piece_size(piece_index);
        if slice_len == 0 || slice_offset.saturating_add(slice_len) > p_size {
            return Ok(None);
        }

        let req_start = (piece_index as u64)
            .saturating_mul(self.meta.piece_length)
            .saturating_add(slice_offset as u64);
        let req_end = req_start.saturating_add(slice_len as u64);
        let mut out = vec![0u8; slice_len];

        let _disk_guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        for fe in &self.meta.files {
            if fe.byte_offset_in_torrent >= req_end {
                break;
            }
            if fe.size_bytes == 0 {
                continue;
            }
            let f_start = fe.byte_offset_in_torrent;
            let f_end = f_start.saturating_add(fe.size_bytes);
            let ov_start = req_start.max(f_start);
            let ov_end = req_end.min(f_end);
            if ov_end <= ov_start {
                continue;
            }
            let need = (ov_end - ov_start) as usize;
            let dst_off = (ov_start - req_start) as usize;
            if fe.is_padding_file {
                out[dst_off..dst_off + need].fill(0);
                continue;
            }
            if !fe.selected {
                return Ok(None);
            }
            let Some(file) = self.get_or_open(fe.index, false)? else {
                return Ok(None);
            };
            let file_off = ov_start - f_start;
            let file_len = file
                .len()
                .map_err(|e| MhsError::Io(io::Error::other(e.to_string())))?;
            if file_len < file_off.saturating_add(need as u64) {
                return Ok(None);
            }
            let read_n = file
                .read_exact_at(file_off, &mut out[dst_off..dst_off + need])
                .map_err(|e| MhsError::Io(io::Error::other(e.to_string())))?;
            if read_n != need {
                return Ok(None);
            }
        }
        Ok(Some(out))
    }

    fn verify_piece_on_disk(&self, piece_index: usize) -> MhsResult<bool> {
        let p_size = self.piece_size(piece_index);
        if p_size == 0 {
            return Ok(false);
        }
        let Some(buf) = self.read_slice(piece_index, 0, p_size)? else {
            return Ok(false);
        };
        Ok(verify_piece_sha1(&self.meta, piece_index, &buf))
    }

    fn write_piece(&self, piece_index: usize, data: &[u8]) -> MhsResult<()> {
        let piece_start = (piece_index as u64).saturating_mul(self.meta.piece_length);
        let piece_end = piece_start.saturating_add(data.len() as u64);

        let _disk_guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        for fe in &self.meta.files {
            if fe.byte_offset_in_torrent >= piece_end {
                break;
            }
            if !fe.selected || fe.is_padding_file || fe.size_bytes == 0 {
                continue;
            }
            let f_start = fe.byte_offset_in_torrent;
            let f_end = f_start.saturating_add(fe.size_bytes);
            let ov_start = piece_start.max(f_start);
            let ov_end = piece_end.min(f_end);
            if ov_end <= ov_start {
                continue;
            }
            let file = self.get_or_open(fe.index, true)?.ok_or_else(|| {
                MhsError::Io(io::Error::other("unable to open destination torrent file"))
            })?;
            let src_off = (ov_start - piece_start) as usize;
            let span = (ov_end - ov_start) as usize;
            let file_off = ov_start - f_start;
            file.write_all_at(file_off, &data[src_off..src_off + span])
                .map_err(|e| MhsError::Io(io::Error::other(e.to_string())))?;
        }
        Ok(())
    }

    fn flush_all(&self) {
        let handles: Vec<Arc<SparsePartFile>> = {
            let guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            guard.handles.values().cloned().collect()
        };
        for f in handles {
            let _ = f.flush_all();
        }
    }

    fn close_all(&self) {
        let _write_guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        for (_, f) in guard.handles.drain() {
            let _ = f.flush_all();
        }
        guard.lru.clear();
    }
}

fn verify_piece_sha1(meta: &TorrentMetadata, piece_index: usize, data: &[u8]) -> bool {
    let off = piece_index * 20;
    let Some(expected) = meta.pieces_sha1.get(off..off + 20) else {
        return false;
    };
    let actual: [u8; 20] = Sha1::digest(data).into();
    actual.as_slice() == expected
}

// ---------------------------------------------------------------------------
// Piece State Tracker (Rarest-First + Sequential + First/Last + Endgame)
// ---------------------------------------------------------------------------

struct PieceTrackerInner {
    needed: Vec<bool>,
    done: Vec<bool>,
    in_flight: Vec<bool>,
    availability: Vec<u32>,
    total_needed: usize,
    completed_needed: usize,
    completed_selected_bytes: u64,
    first_needed: Option<usize>,
    last_needed: Option<usize>,
    sequential_cursor: usize,
}

struct PieceTracker {
    meta: TorrentMetadata,
    inner: Mutex<PieceTrackerInner>,
    have_tx: broadcast::Sender<usize>,
    cancel_tx: broadcast::Sender<usize>,
}

impl PieceTracker {
    fn new(meta: TorrentMetadata, needed: Vec<bool>, initial_done: Vec<bool>) -> Self {
        let piece_count = meta.piece_count;
        let mut first_needed = None;
        let mut last_needed = None;
        let mut total_needed = 0usize;
        let mut completed_needed = 0usize;
        for p in 0..piece_count {
            if needed[p] {
                total_needed += 1;
                if first_needed.is_none() {
                    first_needed = Some(p);
                }
                last_needed = Some(p);
                if initial_done[p] {
                    completed_needed += 1;
                }
            }
        }
        let completed_selected_bytes = compute_completed_selected_bytes(&meta, &initial_done);
        let (have_tx, _) = broadcast::channel(512);
        let (cancel_tx, _) = broadcast::channel(256);

        Self {
            meta,
            inner: Mutex::new(PieceTrackerInner {
                needed,
                done: initial_done,
                in_flight: vec![false; piece_count],
                availability: vec![0; piece_count],
                total_needed,
                completed_needed,
                completed_selected_bytes,
                first_needed,
                last_needed,
                sequential_cursor: first_needed.unwrap_or(piece_count),
            }),
            have_tx,
            cancel_tx,
        }
    }

    fn has_unfinished(&self) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.completed_needed < guard.total_needed
    }

    fn is_done(&self, piece_idx: usize) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.done.get(piece_idx).copied().unwrap_or(false)
    }

    fn done_snapshot(&self) -> Vec<bool> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .done
            .clone()
    }

    fn has_any_needed_for_peer(&self, peer_has: &[bool]) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for p in 0..guard.needed.len() {
            if guard.needed[p] && !guard.done[p] && peer_has.get(p).copied().unwrap_or(false) {
                return true;
            }
        }
        false
    }

    fn add_peer_availability(&self, peer_has: &[bool]) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for (p, &has) in peer_has.iter().enumerate() {
            if has && p < guard.availability.len() {
                guard.availability[p] = guard.availability[p].saturating_add(1);
            }
        }
    }

    fn remove_peer_availability(&self, peer_has: &[bool]) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for (p, &has) in peer_has.iter().enumerate() {
            if has && p < guard.availability.len() {
                guard.availability[p] = guard.availability[p].saturating_sub(1);
            }
        }
    }

    fn increment_availability(&self, piece_idx: usize) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.availability.get_mut(piece_idx) {
            *slot = slot.saturating_add(1);
        }
    }

    /// Claims the next piece according to sequential / first+last / rarest-first / endgame policy.
    /// Returns `(piece_index, is_endgame)`.
    fn claim_piece(
        &self,
        peer_has: Option<&[bool]>,
        sequential: bool,
        first_last_priority: bool,
        seed_hint: usize,
    ) -> Option<(usize, bool)> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.completed_needed >= guard.total_needed {
            return None;
        }
        let count = guard.needed.len();
        let peer_ok = |p: usize| peer_has.is_none_or(|ph| ph.get(p).copied().unwrap_or(false));

        if sequential || first_last_priority {
            if let Some(first) = guard.first_needed
                && !guard.done[first]
                && !guard.in_flight[first]
                && peer_ok(first)
            {
                guard.in_flight[first] = true;
                return Some((first, false));
            }
            if let Some(last) = guard.last_needed
                && !guard.done[last]
                && !guard.in_flight[last]
                && peer_ok(last)
            {
                guard.in_flight[last] = true;
                return Some((last, false));
            }
        }

        if sequential {
            while guard.sequential_cursor < count
                && (!guard.needed[guard.sequential_cursor] || guard.done[guard.sequential_cursor])
            {
                guard.sequential_cursor += 1;
            }
            for p in guard.sequential_cursor..count {
                if guard.needed[p] && !guard.done[p] && !guard.in_flight[p] && peer_ok(p) {
                    guard.in_flight[p] = true;
                    return Some((p, false));
                }
            }
        } else {
            // Rarest-first among unclaimed needed pieces available from this peer.
            let mut best: Option<(u32, usize)> = None;
            let start = seed_hint % count.max(1);
            for offset in 0..count {
                let p = (start + offset) % count;
                if guard.needed[p] && !guard.done[p] && !guard.in_flight[p] && peer_ok(p) {
                    let avail = guard.availability[p];
                    if best.is_none_or(|(best_avail, _)| avail < best_avail) {
                        best = Some((avail, p));
                        if avail <= 1 {
                            break;
                        }
                    }
                }
            }
            if let Some((_, p)) = best {
                guard.in_flight[p] = true;
                return Some((p, false));
            }
        }

        // Endgame mode: allow racing remaining in-flight pieces across idle peers.
        for p in 0..count {
            if guard.needed[p] && !guard.done[p] && guard.in_flight[p] && peer_ok(p) {
                return Some((p, true));
            }
        }
        None
    }

    fn release_in_flight(&self, piece_idx: usize) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if piece_idx < guard.in_flight.len() && !guard.done[piece_idx] {
            guard.in_flight[piece_idx] = false;
        }
    }

    fn mark_piece_done(&self, piece_idx: usize) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if piece_idx >= guard.done.len() {
            return false;
        }
        let was_in_flight = guard.in_flight[piece_idx];
        let newly_done = !guard.done[piece_idx];
        guard.done[piece_idx] = true;
        guard.in_flight[piece_idx] = false;
        if newly_done && guard.needed[piece_idx] {
            guard.completed_needed += 1;
            let add_bytes = compute_selected_bytes_for_piece(&self.meta, piece_idx);
            guard.completed_selected_bytes =
                guard.completed_selected_bytes.saturating_add(add_bytes);
        }
        drop(guard);
        if newly_done {
            let _ = self.have_tx.send(piece_idx);
            if was_in_flight {
                let _ = self.cancel_tx.send(piece_idx);
            }
        }
        newly_done
    }

    fn snapshot_counts(&self) -> (usize, usize, u64, Vec<u8>, Vec<u32>, Vec<bool>) {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (states, avail) =
            downsample_piece_buckets(&guard.done, &guard.in_flight, &guard.availability);
        (
            guard.completed_needed,
            guard.total_needed,
            guard.completed_selected_bytes,
            states,
            avail,
            guard.done.clone(),
        )
    }
}

fn compute_selected_bytes_for_piece(meta: &TorrentMetadata, piece_index: usize) -> u64 {
    if piece_index >= meta.piece_count {
        return 0;
    }
    let p_start = (piece_index as u64).saturating_mul(meta.piece_length);
    let p_len = meta
        .piece_length
        .min(meta.total_size_bytes.saturating_sub(p_start));
    if p_len == 0 {
        return 0;
    }
    let p_end = p_start + p_len;
    let mut sum = 0u64;
    for fe in &meta.files {
        if fe.byte_offset_in_torrent >= p_end {
            break;
        }
        if !fe.selected || fe.is_padding_file || fe.size_bytes == 0 {
            continue;
        }
        let f_start = fe.byte_offset_in_torrent;
        let f_end = f_start + fe.size_bytes;
        let ov_start = p_start.max(f_start);
        let ov_end = p_end.min(f_end);
        if ov_end > ov_start {
            sum = sum.saturating_add(ov_end - ov_start);
        }
    }
    sum
}

fn compute_completed_selected_bytes(meta: &TorrentMetadata, done: &[bool]) -> u64 {
    let mut sum = 0u64;
    for (p, &is_done) in done.iter().enumerate() {
        if is_done {
            sum = sum.saturating_add(compute_selected_bytes_for_piece(meta, p));
        }
    }
    sum
}

fn compute_file_completed_bytes(
    meta: &TorrentMetadata,
    fe: &TorrentFileEntry,
    done: &[bool],
) -> u64 {
    if fe.size_bytes == 0 || meta.piece_length == 0 {
        return 0;
    }
    let first_p = (fe.byte_offset_in_torrent / meta.piece_length) as usize;
    let last_p = ((fe.byte_offset_in_torrent + fe.size_bytes - 1) / meta.piece_length) as usize;
    let f_start = fe.byte_offset_in_torrent;
    let f_end = f_start + fe.size_bytes;
    let last_inclusive = last_p.min(done.len().saturating_sub(1));
    let mut sum = 0u64;
    for (p, &is_done) in done
        .iter()
        .enumerate()
        .take(last_inclusive + 1)
        .skip(first_p)
    {
        if !is_done {
            continue;
        }
        let p_start = (p as u64).saturating_mul(meta.piece_length);
        let p_end = p_start
            + meta
                .piece_length
                .min(meta.total_size_bytes.saturating_sub(p_start));
        let ov_start = f_start.max(p_start);
        let ov_end = f_end.min(p_end);
        if ov_end > ov_start {
            sum = sum.saturating_add(ov_end - ov_start);
        }
    }
    sum.min(fe.size_bytes)
}

// ---------------------------------------------------------------------------
// Socket Dialing, VPN NIC Binding & Strict SOCKS5 TCP CONNECT
// ---------------------------------------------------------------------------

fn is_peer_ip_allowed(
    ip: IpAddr,
    loopback_policy: LoopbackPolicy,
    blocklist: &PeerBlocklist,
) -> bool {
    if blocklist.is_blocked(ip) {
        return false;
    }
    if loopback_policy == LoopbackPolicy::AllowLoopbackLiteral
        && ip.is_loopback()
        && !matches!(ip, IpAddr::V6(v6) if v6.to_ipv4_mapped().is_some())
    {
        return true;
    }
    !is_disallowed_internal_ip(ip)
}

fn create_bound_tcp_listener(
    desired_port: u16,
    binding: Option<&ResolvedNicBinding>,
) -> MhsResult<TcpListener> {
    let (bind_ip, family) = if let Some(b) = binding {
        if b.supports_family(IpFamily::V4) {
            (b.local_ip_for(IpFamily::V4)?, IpFamily::V4)
        } else {
            (b.local_ip_for(IpFamily::V6)?, IpFamily::V6)
        }
    } else {
        (IpAddr::V4(Ipv4Addr::UNSPECIFIED), IpFamily::V4)
    };

    let domain = match family {
        IpFamily::V4 => Domain::IPV4,
        IpFamily::V6 => Domain::IPV6,
    };

    let bind_attempt = |port: u16| -> MhsResult<TcpListener> {
        let sock = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
        sock.set_no_inherit(true)?;
        let _ = disable_handle_inheritance(sock.as_raw_socket() as isize);
        sock.set_nonblocking(true)?;
        let _ = sock.set_reuse_address(true);

        if let Some(b) = binding {
            bind_socket_to_nic_with_port(&sock, b, family, port)?;
        } else {
            sock.bind(&SocketAddr::new(bind_ip, port).into())?;
        }

        sock.listen(64)?;
        let std_listener: std::net::TcpListener = sock.into();
        Ok(TcpListener::from_std(std_listener)?)
    };

    match bind_attempt(desired_port) {
        Ok(l) => Ok(l),
        Err(MhsError::Io(ref io_err))
            if desired_port != 0 && io_err.kind() == io::ErrorKind::AddrInUse =>
        {
            bind_attempt(0)
        }
        Err(e) => Err(e),
    }
}

fn create_bound_udp_socket(
    family: IpFamily,
    binding: Option<&ResolvedNicBinding>,
    privacy: &SwarmPrivacyPolicy,
    udp_counter: &AtomicU64,
) -> MhsResult<UdpSocket> {
    if privacy.zero_udp_leak_enforced {
        return Err(MhsError::VpnKillSwitch(
            "SOCKS5 zero-UDP-leak policy forbids opening any UDP socket".into(),
        ));
    }
    let domain = match family {
        IpFamily::V4 => Domain::IPV4,
        IpFamily::V6 => Domain::IPV6,
    };
    let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_no_inherit(true)?;
    let _ = disable_handle_inheritance(sock.as_raw_socket() as isize);
    sock.set_nonblocking(true)?;

    if let Some(b) = binding {
        bind_socket_to_nic(&sock, b, family)?;
    } else {
        let any_addr = match family {
            IpFamily::V4 => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
            IpFamily::V6 => SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), 0),
        };
        sock.bind(&any_addr.into())?;
    }

    udp_counter.fetch_add(1, Ordering::Relaxed);
    let std_udp: std::net::UdpSocket = sock.into();
    Ok(UdpSocket::from_std(std_udp)?)
}

#[derive(Debug, Clone)]
pub enum Socks5Target {
    Addr(SocketAddr),
    Domain(String, u16),
}

/// Connects to `target` over an existing SOCKS5 TCP stream (`ATYP=0x01`/`0x04`/`0x03`).
pub async fn socks5_connect(
    stream: &mut TcpStream,
    target: Socks5Target,
    user: &str,
    pass: &str,
) -> MhsResult<()> {
    let has_auth = !user.is_empty() || !pass.is_empty();
    let greeting: &[u8] = if has_auth {
        &[0x05, 0x02, 0x00, 0x02]
    } else {
        &[0x05, 0x01, 0x00]
    };
    stream.write_all(greeting).await?;

    let mut method_resp = [0u8; 2];
    stream.read_exact(&mut method_resp).await?;
    if method_resp[0] != 0x05 || method_resp[1] == 0xFF {
        return Err(MhsError::Io(io::Error::other(
            "SOCKS5 proxy rejected authentication method",
        )));
    }
    if method_resp[1] == 0x02 {
        let ub = user.as_bytes();
        let pb = pass.as_bytes();
        if ub.len() > 255 || pb.len() > 255 {
            return Err(MhsError::AuthRequired(
                "SOCKS5 credentials exceed 255 bytes".into(),
            ));
        }
        let mut auth = Vec::with_capacity(3 + ub.len() + pb.len());
        auth.push(0x01);
        auth.push(ub.len() as u8);
        auth.extend_from_slice(ub);
        auth.push(pb.len() as u8);
        auth.extend_from_slice(pb);
        stream.write_all(&auth).await?;

        let mut auth_resp = [0u8; 2];
        stream.read_exact(&mut auth_resp).await?;
        if auth_resp[1] != 0x00 {
            return Err(MhsError::AuthRequired(
                "SOCKS5 username/password authentication failed".into(),
            ));
        }
    }

    let mut req = Vec::with_capacity(32);
    req.extend_from_slice(&[0x05, 0x01, 0x00]);
    match target {
        Socks5Target::Addr(SocketAddr::V4(v4)) => {
            req.push(0x01);
            req.extend_from_slice(&v4.ip().octets());
            req.extend_from_slice(&v4.port().to_be_bytes());
        }
        Socks5Target::Addr(SocketAddr::V6(v6)) => {
            req.push(0x04);
            req.extend_from_slice(&v6.ip().octets());
            req.extend_from_slice(&v6.port().to_be_bytes());
        }
        Socks5Target::Domain(host, port) => {
            let hb = host.as_bytes();
            if hb.is_empty() || hb.len() > 255 {
                return Err(MhsError::InvalidUrl(
                    "SOCKS5 domain exceeds 255-byte limit".into(),
                ));
            }
            req.push(0x03);
            req.push(hb.len() as u8);
            req.extend_from_slice(hb);
            req.extend_from_slice(&port.to_be_bytes());
        }
    }
    stream.write_all(&req).await?;

    let mut hdr = [0u8; 4];
    stream.read_exact(&mut hdr).await?;
    if hdr[0] != 0x05 || hdr[1] != 0x00 {
        return Err(MhsError::Io(io::Error::other(format!(
            "SOCKS5 CONNECT failed with code {}",
            hdr[1]
        ))));
    }
    let skip_len = match hdr[3] {
        0x01 => 6,
        0x04 => 18,
        0x03 => {
            let mut dlen = [0u8; 1];
            stream.read_exact(&mut dlen).await?;
            usize::from(dlen[0]) + 2
        }
        _ => 0,
    };
    if skip_len > 0 {
        let mut discard = vec![0u8; skip_len];
        stream.read_exact(&mut discard).await?;
    }
    Ok(())
}

async fn dial_peer_tcp(
    peer: SocketAddr,
    cfg: &AppConfig,
    policy: &NetworkPolicyManager,
    privacy: &SwarmPrivacyPolicy,
    blocklist: &PeerBlocklist,
) -> MhsResult<TcpStream> {
    if peer.port() == 0 {
        return Err(MhsError::InvalidUrl("peer port 0".into()));
    }
    if !is_peer_ip_allowed(peer.ip(), policy.resolver().loopback_policy(), blocklist) {
        return Err(MhsError::SsrfBlocked(format!(
            "peer address {} blocked by SSRF or blocklist",
            peer.ip()
        )));
    }

    let binding = policy.nic_manager().resolve_active_binding()?;

    if privacy.socks5_active {
        let (proxy_host, proxy_port) = validate_socks5_endpoint(cfg)?;
        let proxy_addrs: Vec<SocketAddr> = if let Ok(ip) = proxy_host.parse::<IpAddr>() {
            vec![SocketAddr::new(ip, proxy_port)]
        } else {
            policy
                .resolver()
                .resolve_socket_addrs(&proxy_host, proxy_port)
                .await?
        };
        if let Some(ref b) = binding {
            let compat: Vec<SocketAddr> = proxy_addrs
                .iter()
                .copied()
                .filter(|sa| b.supports_family(IpFamily::from_socket_addr(*sa)))
                .collect();
            if compat.is_empty() {
                return Err(MhsError::VpnKillSwitch(format!(
                    "VPN kill-switch blocked SOCKS5 proxy {proxy_host}: bound adapter '{}' lacks compatible IP family",
                    b.adapter_name
                )));
            }
        }
        let is_loopback_proxy = proxy_addrs.iter().all(|sa| sa.ip().is_loopback());
        let mut stream = if is_loopback_proxy {
            dial_tcp_bound(&proxy_addrs, None, CONNECT_TIMEOUT).await?
        } else {
            dial_tcp_bound(&proxy_addrs, binding.as_ref(), CONNECT_TIMEOUT).await?
        };
        tokio::time::timeout(
            CONNECT_TIMEOUT,
            socks5_connect(
                &mut stream,
                Socks5Target::Addr(peer),
                cfg.proxy_user.trim(),
                cfg.proxy_password.expose(),
            ),
        )
        .await
        .map_err(|_| {
            MhsError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "SOCKS5 peer CONNECT timed out",
            ))
        })??;
        return Ok(stream);
    }

    dial_tcp_bound(&[peer], binding.as_ref(), CONNECT_TIMEOUT).await
}

// ---------------------------------------------------------------------------
// Tracker Announce (BEP-23 Compact HTTP + BEP-15 UDP) + BEP-5 DHT + BEP-14 LSD
// ---------------------------------------------------------------------------

struct AnnounceResult {
    peers: Vec<SocketAddr>,
    telemetry: TorrentTrackerTelemetry,
}

fn build_effective_tracker_list(
    meta: &TorrentMetadata,
    has_direct_or_webseed: bool,
    loopback_policy: LoopbackPolicy,
) -> Vec<String> {
    let mut out = Vec::new();
    for tier in &meta.tracker_tiers {
        for tr in tier {
            let clean = tr.trim();
            if !clean.is_empty() && !out.iter().any(|x| x == clean) {
                out.push(clean.to_string());
            }
        }
    }
    for tr in &meta.trackers {
        let clean = tr.trim();
        if !clean.is_empty() && !out.iter().any(|x| x == clean) {
            out.push(clean.to_string());
        }
    }
    // BEP-27 strict compliance: NEVER add public trackers to private torrents!
    if !meta.is_private
        && !has_direct_or_webseed
        && loopback_policy == LoopbackPolicy::Deny
        && out.is_empty()
    {
        for &tr in DEFAULT_PUBLIC_TRACKERS {
            out.push(tr.to_string());
        }
    }
    out
}

fn percent_encode_raw_20(bytes: &[u8; 20]) -> String {
    let mut s = String::with_capacity(60);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(s, "%{b:02X}");
    }
    s
}

struct TrackerAnnounceParams<'a> {
    info_hash: &'a [u8; 20],
    peer_id: &'a [u8; 20],
    listen_port: u16,
    uploaded: u64,
    downloaded: u64,
    left: u64,
    event: &'a str,
}

fn parse_compact_ipv4_peers(
    raw: &[u8],
    loopback_policy: LoopbackPolicy,
    blocklist: &PeerBlocklist,
    dest: &mut Vec<SocketAddr>,
) {
    for &chunk in raw.as_chunks::<6>().0 {
        let ip = IpAddr::V4(Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]));
        let port = u16::from_be_bytes([chunk[4], chunk[5]]);
        if port > 0 && is_peer_ip_allowed(ip, loopback_policy, blocklist) {
            dest.push(SocketAddr::new(ip, port));
        }
    }
}

fn parse_compact_ipv6_peers(
    raw: &[u8],
    loopback_policy: LoopbackPolicy,
    blocklist: &PeerBlocklist,
    dest: &mut Vec<SocketAddr>,
) {
    for &chunk in raw.as_chunks::<18>().0 {
        let mut ip_bytes = [0u8; 16];
        ip_bytes.copy_from_slice(&chunk[..16]);
        let ip = IpAddr::V6(std::net::Ipv6Addr::from(ip_bytes));
        let port = u16::from_be_bytes([chunk[16], chunk[17]]);
        if port > 0 && is_peer_ip_allowed(ip, loopback_policy, blocklist) {
            dest.push(SocketAddr::new(ip, port));
        }
    }
}

async fn announce_http_tracker(
    tracker_url: &str,
    params: &TrackerAnnounceParams<'_>,
    policy: &Arc<NetworkPolicyManager>,
    blocklist: &PeerBlocklist,
) -> AnnounceResult {
    let now_str = Utc::now().to_rfc3339();
    let mut telem = TorrentTrackerTelemetry {
        url: tracker_url.to_string(),
        status: "Pending".to_string(),
        peers_returned: 0,
        seeders: -1,
        leechers: -1,
        last_announce_utc: now_str,
    };

    let sep = if tracker_url.contains('?') { "&" } else { "?" };
    let ev_part = if params.event.is_empty() {
        String::new()
    } else {
        format!("&event={}", params.event)
    };
    let full_url = format!(
        "{tracker_url}{sep}info_hash={}&peer_id={}&port={}&uploaded={}&downloaded={}&left={}&compact=1&numwant=80{ev_part}",
        percent_encode_raw_20(params.info_hash),
        percent_encode_raw_20(params.peer_id),
        params.listen_port,
        params.uploaded,
        params.downloaded,
        params.left,
    );

    let client = match policy.http_client() {
        Ok(c) => c,
        Err(e) => {
            telem.status = format!("Error: {e}");
            return AnnounceResult {
                peers: Vec::new(),
                telemetry: telem,
            };
        }
    };

    let resp = match client
        .send(mhs_net::HttpRequestSpec::new(Method::GET, full_url))
        .await
    {
        Ok(r) => r,
        Err(e) => {
            telem.status = format!("Error: {e}");
            return AnnounceResult {
                peers: Vec::new(),
                telemetry: telem,
            };
        }
    };
    if !resp.status().is_success() {
        telem.status = format!("HTTP {}", resp.status().as_u16());
        return AnnounceResult {
            peers: Vec::new(),
            telemetry: telem,
        };
    }

    let mut raw = Vec::new();
    let mut resp = resp;
    while let Ok(Some(chunk)) = resp.chunk().await {
        if raw.len().saturating_add(chunk.len()) > MAX_TRACKER_RESPONSE_BYTES {
            telem.status = "Tracker response exceeded 4 MiB bound".to_string();
            return AnnounceResult {
                peers: Vec::new(),
                telemetry: telem,
            };
        }
        raw.extend_from_slice(&chunk);
    }

    let Ok(root) = parse_bencode_lenient(&raw) else {
        telem.status = "Invalid bencode".to_string();
        return AnnounceResult {
            peers: Vec::new(),
            telemetry: telem,
        };
    };
    if let Some(fail) = root
        .dict_get_str("failure reason")
        .and_then(BencodeNode::as_str_lossy)
        .filter(|s| !s.trim().is_empty())
    {
        telem.status = format!("Tracker error: {fail}");
        return AnnounceResult {
            peers: Vec::new(),
            telemetry: telem,
        };
    }

    telem.seeders = root
        .dict_get_str("complete")
        .and_then(BencodeNode::as_int)
        .unwrap_or(-1);
    telem.leechers = root
        .dict_get_str("incomplete")
        .and_then(BencodeNode::as_int)
        .unwrap_or(-1);

    let loopback_policy = policy.resolver().loopback_policy();
    let mut peers = Vec::new();
    if let Some(peers_node) = root.dict_get_str("peers") {
        if let Some(compact) = peers_node.as_bytes() {
            parse_compact_ipv4_peers(compact, loopback_policy, blocklist, &mut peers);
        } else if let Some(list) = peers_node.as_list() {
            for item in list {
                if let (Some(ip_str), Some(port_i)) = (
                    item.dict_get_str("ip").and_then(BencodeNode::as_str_lossy),
                    item.dict_get_str("port").and_then(BencodeNode::as_int),
                ) && let Ok(ip) = ip_str.trim().parse::<IpAddr>()
                    && let Ok(port) = u16::try_from(port_i)
                    && port > 0
                    && is_peer_ip_allowed(ip, loopback_policy, blocklist)
                {
                    peers.push(SocketAddr::new(ip, port));
                }
            }
        }
    }
    if let Some(compact6) = root.dict_get_str("peers6").and_then(BencodeNode::as_bytes) {
        parse_compact_ipv6_peers(compact6, loopback_policy, blocklist, &mut peers);
    }

    telem.peers_returned = peers.len();
    telem.status = "OK".to_string();
    AnnounceResult {
        peers,
        telemetry: telem,
    }
}

async fn announce_udp_tracker(
    udp_url: &str,
    params: &TrackerAnnounceParams<'_>,
    policy: &NetworkPolicyManager,
    privacy: &SwarmPrivacyPolicy,
    blocklist: &PeerBlocklist,
    udp_counter: &AtomicU64,
) -> AnnounceResult {
    let now_str = Utc::now().to_rfc3339();
    let mut telem = TorrentTrackerTelemetry {
        url: udp_url.to_string(),
        status: "Skipped".to_string(),
        peers_returned: 0,
        seeders: -1,
        leechers: -1,
        last_announce_utc: now_str,
    };

    if privacy.zero_udp_leak_enforced || !privacy.udp_trackers_enabled {
        telem.status = "Skipped (SOCKS5 zero-UDP-leak)".to_string();
        return AnnounceResult {
            peers: Vec::new(),
            telemetry: telem,
        };
    }

    let binding = match policy.nic_manager().resolve_active_binding() {
        Ok(b) => b,
        Err(e) => {
            telem.status = format!("Blocked: {e}");
            return AnnounceResult {
                peers: Vec::new(),
                telemetry: telem,
            };
        }
    };

    let Ok(parsed) = Url::parse(udp_url) else {
        telem.status = "Invalid UDP URL".to_string();
        return AnnounceResult {
            peers: Vec::new(),
            telemetry: telem,
        };
    };
    let host = parsed.host_str().unwrap_or("");
    let port = parsed.port().unwrap_or(80);
    let addrs = match policy.resolver().resolve_socket_addrs(host, port).await {
        Ok(a) => a,
        Err(e) => {
            telem.status = format!("Blocked/DNS error: {e}");
            return AnnounceResult {
                peers: Vec::new(),
                telemetry: telem,
            };
        }
    };
    let Some(remote) = addrs.into_iter().next() else {
        telem.status = "No UDP tracker address".to_string();
        return AnnounceResult {
            peers: Vec::new(),
            telemetry: telem,
        };
    };

    let family = IpFamily::from_socket_addr(remote);
    let sock = match create_bound_udp_socket(family, binding.as_ref(), privacy, udp_counter) {
        Ok(s) => s,
        Err(e) => {
            telem.status = format!("Socket error: {e}");
            return AnnounceResult {
                peers: Vec::new(),
                telemetry: telem,
            };
        }
    };

    let tx1 = rand::thread_rng().next_u32();
    let tx2 = rand::thread_rng().next_u32();
    let key_val = rand::thread_rng().next_u32();
    let ev_code: u32 = match params.event {
        "completed" => 1,
        "started" => 2,
        "stopped" => 3,
        _ => 0,
    };

    let mut conn_req = [0u8; 16];
    conn_req[0..8].copy_from_slice(&0x0000_0417_2710_1980u64.to_be_bytes());
    conn_req[8..12].copy_from_slice(&0u32.to_be_bytes());
    conn_req[12..16].copy_from_slice(&tx1.to_be_bytes());

    if let Err(e) = sock.send_to(&conn_req, remote).await {
        telem.status = format!("Send failed: {e}");
        return AnnounceResult {
            peers: Vec::new(),
            telemetry: telem,
        };
    }

    let mut buf = [0u8; 4096];
    let Ok(Ok((n, from))) =
        tokio::time::timeout(Duration::from_millis(3000), sock.recv_from(&mut buf)).await
    else {
        telem.status = "Timed out waiting for UDP connect".to_string();
        return AnnounceResult {
            peers: Vec::new(),
            telemetry: telem,
        };
    };
    if from != remote || n < 16 {
        telem.status = "Bad UDP connect reply".to_string();
        return AnnounceResult {
            peers: Vec::new(),
            telemetry: telem,
        };
    }
    let c_action = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let c_tx = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    if c_action != 0 || c_tx != tx1 {
        telem.status = "UDP connect tx mismatch".to_string();
        return AnnounceResult {
            peers: Vec::new(),
            telemetry: telem,
        };
    }
    let conn_id = u64::from_be_bytes(buf[8..16].try_into().unwrap());

    let mut ann_req = [0u8; 98];
    ann_req[0..8].copy_from_slice(&conn_id.to_be_bytes());
    ann_req[8..12].copy_from_slice(&1u32.to_be_bytes());
    ann_req[12..16].copy_from_slice(&tx2.to_be_bytes());
    ann_req[16..36].copy_from_slice(params.info_hash);
    ann_req[36..56].copy_from_slice(params.peer_id);
    ann_req[56..64].copy_from_slice(&params.downloaded.to_be_bytes());
    ann_req[64..72].copy_from_slice(&params.left.to_be_bytes());
    ann_req[72..80].copy_from_slice(&params.uploaded.to_be_bytes());
    ann_req[80..84].copy_from_slice(&ev_code.to_be_bytes());
    ann_req[84..88].copy_from_slice(&0u32.to_be_bytes());
    ann_req[88..92].copy_from_slice(&key_val.to_be_bytes());
    ann_req[92..96].copy_from_slice(&80u32.to_be_bytes());
    ann_req[96..98].copy_from_slice(&params.listen_port.to_be_bytes());

    if let Err(e) = sock.send_to(&ann_req, remote).await {
        telem.status = format!("UDP announce send failed: {e}");
        return AnnounceResult {
            peers: Vec::new(),
            telemetry: telem,
        };
    }

    let Ok(Ok((n2, from2))) =
        tokio::time::timeout(Duration::from_millis(3000), sock.recv_from(&mut buf)).await
    else {
        telem.status = "Timed out waiting for UDP announce".to_string();
        return AnnounceResult {
            peers: Vec::new(),
            telemetry: telem,
        };
    };
    if from2 != remote || n2 < 20 {
        telem.status = "Bad UDP announce reply".to_string();
        return AnnounceResult {
            peers: Vec::new(),
            telemetry: telem,
        };
    }
    let a_action = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let a_tx = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    if a_action != 1 || a_tx != tx2 {
        telem.status = "UDP announce tx mismatch".to_string();
        return AnnounceResult {
            peers: Vec::new(),
            telemetry: telem,
        };
    }

    telem.leechers = i64::from(u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]));
    telem.seeders = i64::from(u32::from_be_bytes([buf[16], buf[17], buf[18], buf[19]]));

    let loopback_policy = policy.resolver().loopback_policy();
    let mut peers = Vec::new();
    match remote {
        SocketAddr::V4(_) => {
            parse_compact_ipv4_peers(&buf[20..n2], loopback_policy, blocklist, &mut peers)
        }
        SocketAddr::V6(_) => {
            parse_compact_ipv6_peers(&buf[20..n2], loopback_policy, blocklist, &mut peers)
        }
    }

    telem.peers_returned = peers.len();
    telem.status = "OK".to_string();
    AnnounceResult {
        peers,
        telemetry: telem,
    }
}

async fn announce_all_trackers(
    meta: &TorrentMetadata,
    has_direct_or_webseed: bool,
    params: &TrackerAnnounceParams<'_>,
    inner: &Arc<TorrentServiceInner>,
    privacy: &SwarmPrivacyPolicy,
) -> (Vec<SocketAddr>, Vec<TorrentTrackerTelemetry>) {
    let loopback_policy = inner.policy.resolver().loopback_policy();
    let trackers = build_effective_tracker_list(meta, has_direct_or_webseed, loopback_policy);
    if trackers.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let blocklist = inner.blocklist_snapshot();

    let mut handles = Vec::new();
    for tr in trackers.into_iter().take(16) {
        let info_hash = *params.info_hash;
        let pid = *params.peer_id;
        let listen_port = params.listen_port;
        let uploaded = params.uploaded;
        let downloaded = params.downloaded;
        let left = params.left;
        let event_s = params.event.to_string();
        let inner_c = inner.clone();
        let priv_c = privacy.clone();
        let bl = Arc::clone(&blocklist);

        if tr
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
            || tr
                .get(..8)
                .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
        {
            handles.push(tokio::spawn(async move {
                let owned_params = TrackerAnnounceParams {
                    info_hash: &info_hash,
                    peer_id: &pid,
                    listen_port,
                    uploaded,
                    downloaded,
                    left,
                    event: &event_s,
                };
                announce_http_tracker(&tr, &owned_params, &inner_c.policy, &bl).await
            }));
        } else if tr
            .get(..6)
            .is_some_and(|p| p.eq_ignore_ascii_case("udp://"))
        {
            handles.push(tokio::spawn(async move {
                let owned_params = TrackerAnnounceParams {
                    info_hash: &info_hash,
                    peer_id: &pid,
                    listen_port,
                    uploaded,
                    downloaded,
                    left,
                    event: &event_s,
                };
                announce_udp_tracker(
                    &tr,
                    &owned_params,
                    &inner_c.policy,
                    &priv_c,
                    &bl,
                    &inner_c.udp_sockets_opened,
                )
                .await
            }));
        }
    }

    let mut peers = Vec::new();
    let mut seen = HashSet::new();
    let mut telems = Vec::new();
    for h in handles {
        if let Ok(res) = h.await {
            for ep in res.peers {
                if seen.insert(ep) {
                    peers.push(ep);
                }
            }
            telems.push(res.telemetry);
        }
    }
    (peers, telems)
}

async fn query_dht_peers(
    info_hash: &[u8; 20],
    listen_port: u16,
    allow_announce: bool,
    inner: &TorrentServiceInner,
    privacy: &SwarmPrivacyPolicy,
    cancel: &CancellationToken,
) -> Vec<SocketAddr> {
    if !privacy.dht_enabled || privacy.zero_udp_leak_enforced {
        return Vec::new();
    }
    let Ok(binding) = inner.policy.nic_manager().resolve_active_binding() else {
        return Vec::new();
    };
    let loopback_policy = inner.policy.resolver().loopback_policy();
    let blocklist = inner.blocklist_snapshot();

    let mut frontier: Vec<SocketAddr> = inner
        .dht_bootstrap_override
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if frontier.is_empty() {
        if loopback_policy == LoopbackPolicy::AllowLoopbackLiteral {
            return Vec::new();
        }
        for &node in DEFAULT_DHT_BOOTSTRAP_NODES {
            if let Some((h, p_str)) = node.rsplit_once(':')
                && let Ok(p) = p_str.parse::<u16>()
                && let Ok(addrs) = inner.policy.resolver().resolve_socket_addrs(h, p).await
            {
                for sa in addrs {
                    if sa.is_ipv4() {
                        frontier.push(sa);
                    }
                }
            }
        }
    }
    if frontier.is_empty() {
        return Vec::new();
    }

    let Ok(sock) = create_bound_udp_socket(
        IpFamily::V4,
        binding.as_ref(),
        privacy,
        &inner.udp_sockets_opened,
    ) else {
        return Vec::new();
    };

    let mut self_node_id = [0u8; 20];
    rand::thread_rng().fill_bytes(&mut self_node_id);

    let mut found = Vec::new();
    let mut seen_peers = HashSet::new();
    let mut queried = HashSet::new();
    let mut pending_tx: HashMap<SocketAddr, [u8; 2]> = HashMap::new();
    let mut tokens: HashMap<SocketAddr, Vec<u8>> = HashMap::new();

    for round in 0..2u8 {
        if cancel.is_cancelled() || frontier.is_empty() {
            break;
        }
        let mut next_frontier = Vec::new();
        let mut sent = 0usize;
        for (idx, ep) in frontier.iter().copied().take(16).enumerate() {
            if !is_peer_ip_allowed(ep.ip(), loopback_policy, &blocklist) || !queried.insert(ep) {
                continue;
            }
            let tx = [b'd', (round * 16 + idx as u8) & 0x7F];
            let pkt = build_dht_get_peers(&tx, &self_node_id, info_hash);
            if sock.send_to(&pkt, ep).await.is_ok() {
                pending_tx.insert(ep, tx);
                sent += 1;
            }
        }
        if sent == 0 {
            break;
        }

        let deadline = tokio::time::Instant::now() + Duration::from_millis(900);
        let mut buf = [0u8; 2048];
        while tokio::time::Instant::now() < deadline && !cancel.is_cancelled() {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                res = tokio::time::timeout(rem, sock.recv_from(&mut buf)) => {
                    let Ok(Ok((n, from_ep))) = res else { break; };
                    let Ok(root) = parse_bencode_lenient(&buf[..n]) else { continue; };
                    if root.dict_get_str("y").and_then(BencodeNode::as_bytes) != Some(b"r") {
                        continue;
                    }
                    let Some(expected_tx) = pending_tx.get(&from_ep).copied() else {
                        continue;
                    };
                    if root.dict_get_str("t").and_then(BencodeNode::as_bytes) != Some(&expected_tx) {
                        continue;
                    }
                    pending_tx.remove(&from_ep);
                    let Some(r) = root.dict_get_str("r") else { continue; };
                    if let Some(tok) = r.dict_get_str("token").and_then(BencodeNode::as_bytes)
                        && !tok.is_empty()
                    {
                        tokens.insert(from_ep, tok.to_vec());
                    }
                    if let Some(vals) = r.dict_get_str("values").and_then(BencodeNode::as_list) {
                        let mut batch = Vec::new();
                        for item in vals {
                            if let Some(pb) = item.as_bytes()
                                && pb.len() == 6
                            {
                                parse_compact_ipv4_peers(pb, loopback_policy, &blocklist, &mut batch);
                            }
                        }
                        batch.retain(|p| seen_peers.insert(*p));
                        found.extend(batch);
                    }
                    if let Some(nb) = r.dict_get_str("nodes").and_then(BencodeNode::as_bytes) {
                        for &chunk in nb.as_chunks::<26>().0.iter().take(32) {
                            let ip = IpAddr::V4(Ipv4Addr::new(chunk[20], chunk[21], chunk[22], chunk[23]));
                            let port = u16::from_be_bytes([chunk[24], chunk[25]]);
                            if port > 0 && is_peer_ip_allowed(ip, loopback_policy, &blocklist) {
                                let ep = SocketAddr::new(ip, port);
                                if !queried.contains(&ep) {
                                    next_frontier.push(ep);
                                }
                            }
                        }
                    }
                }
            }
        }
        frontier = next_frontier;
    }

    if allow_announce && listen_port > 0 && !cancel.is_cancelled() {
        for (idx, (ep, tok)) in tokens.into_iter().take(8).enumerate() {
            let tx = [b'a', idx as u8];
            let pkt = build_dht_announce_peer(&tx, &self_node_id, info_hash, listen_port, &tok);
            let _ = sock.send_to(&pkt, ep).await;
        }
    }

    // Deduplicate preserving discovery order.
    let mut dedup = Vec::new();
    let mut unique = HashSet::new();
    for p in found {
        if unique.insert(p) {
            dedup.push(p);
        }
    }
    dedup
}

fn build_dht_get_peers(tx: &[u8], node_id: &[u8; 20], info_hash: &[u8; 20]) -> Vec<u8> {
    let mut args = BTreeMap::new();
    args.insert(b"id".to_vec(), BencodeNode::bytes(node_id.to_vec()));
    args.insert(
        b"info_hash".to_vec(),
        BencodeNode::bytes(info_hash.to_vec()),
    );
    let mut root = BTreeMap::new();
    root.insert(b"a".to_vec(), BencodeNode::dict(args));
    root.insert(b"q".to_vec(), BencodeNode::str("get_peers"));
    root.insert(b"t".to_vec(), BencodeNode::bytes(tx.to_vec()));
    root.insert(b"y".to_vec(), BencodeNode::str("q"));
    encode_bencode(&BencodeNode::dict(root))
}

fn build_dht_announce_peer(
    tx: &[u8],
    node_id: &[u8; 20],
    info_hash: &[u8; 20],
    port: u16,
    token: &[u8],
) -> Vec<u8> {
    let mut args = BTreeMap::new();
    args.insert(b"id".to_vec(), BencodeNode::bytes(node_id.to_vec()));
    args.insert(b"implied_port".to_vec(), BencodeNode::int(0));
    args.insert(
        b"info_hash".to_vec(),
        BencodeNode::bytes(info_hash.to_vec()),
    );
    args.insert(b"port".to_vec(), BencodeNode::int(i64::from(port)));
    args.insert(b"token".to_vec(), BencodeNode::bytes(token.to_vec()));
    let mut root = BTreeMap::new();
    root.insert(b"a".to_vec(), BencodeNode::dict(args));
    root.insert(b"q".to_vec(), BencodeNode::str("announce_peer"));
    root.insert(b"t".to_vec(), BencodeNode::bytes(tx.to_vec()));
    root.insert(b"y".to_vec(), BencodeNode::str("q"));
    encode_bencode(&BencodeNode::dict(root))
}

async fn announce_lsd_once(
    info_hash_hex: &str,
    listen_port: u16,
    inner: &TorrentServiceInner,
    privacy: &SwarmPrivacyPolicy,
) {
    if !privacy.lsd_enabled || privacy.zero_udp_leak_enforced || listen_port == 0 {
        return;
    }
    let Ok(sock) = create_bound_udp_socket(IpFamily::V4, None, privacy, &inner.udp_sockets_opened)
    else {
        return;
    };
    let cookie = rand::thread_rng().next_u32();
    let msg = format!(
        "BT-SEARCH * HTTP/1.1\r\nHost: 239.192.152.143:6771\r\nPort: {listen_port}\r\nInfohash: {}\r\ncookie: mhs-{cookie:08x}\r\n\r\n",
        info_hash_hex.to_ascii_lowercase()
    );
    let _ = sock
        .send_to(
            msg.as_bytes(),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(239, 192, 152, 143)), 6771),
        )
        .await;
}

// ---------------------------------------------------------------------------
// Wire Protocol Helpers (BEP-3 / BEP-6 / BEP-9 / BEP-10 / BEP-11)
// ---------------------------------------------------------------------------

fn build_peer_handshake(
    info_hash: &[u8; 20],
    peer_id: &[u8; 20],
    bep10_ext: bool,
    bep6_fast: bool,
    bep5_dht: bool,
) -> [u8; 68] {
    let mut hs = [0u8; 68];
    hs[0] = 19;
    hs[1..20].copy_from_slice(b"BitTorrent protocol");
    if bep10_ext {
        hs[25] |= 0x10;
    }
    if bep6_fast {
        hs[27] |= 0x04;
    }
    if bep5_dht {
        hs[27] |= 0x01;
    }
    hs[28..48].copy_from_slice(info_hash);
    hs[48..68].copy_from_slice(peer_id);
    hs
}

fn validate_peer_handshake(peer_hs: &[u8; 68], expected_info_hash: &[u8; 20]) -> bool {
    peer_hs[0] == 19
        && &peer_hs[1..20] == b"BitTorrent protocol"
        && &peer_hs[28..48] == expected_info_hash
}

fn sanitize_peer_client_name(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.trim().chars() {
        if ch.is_control() {
            continue;
        }
        if out.len() + ch.len_utf8() > MAX_PEER_CLIENT_NAME_BYTES {
            break;
        }
        out.push(ch);
    }
    out.trim().to_string()
}

fn piece_memory_permits(byte_len: usize) -> u32 {
    byte_len.clamp(1, MAX_GLOBAL_PIECE_MEMORY_BYTES) as u32
}

fn decode_peer_client_name(peer_hs: &[u8; 68]) -> String {
    if peer_hs[48] == b'-' && peer_hs[55] == b'-' {
        let code = String::from_utf8_lossy(&peer_hs[49..51]);
        let ver = String::from_utf8_lossy(&peer_hs[51..55]);
        let raw = match code.as_ref() {
            "qB" => format!("qBittorrent {ver}"),
            "TR" => format!("Transmission {ver}"),
            "UT" => format!("uTorrent {ver}"),
            "DE" => format!("Deluge {ver}"),
            "LT" | "lt" => format!("libtorrent {ver}"),
            "MH" => format!("MHS Download Manager {ver}"),
            _ => format!("{code} {ver}"),
        };
        let clean = sanitize_peer_client_name(&raw);
        if !clean.is_empty() {
            return clean;
        }
    }
    "BitTorrent Peer".to_string()
}

fn build_extended_handshake_packet(
    listen_port: u16,
    metadata_size: usize,
    advertise_pex: bool,
) -> Vec<u8> {
    let mut m_dict = BTreeMap::new();
    if advertise_pex {
        m_dict.insert(b"ut_pex".to_vec(), BencodeNode::int(1));
    }
    m_dict.insert(b"ut_metadata".to_vec(), BencodeNode::int(2));

    let mut root = BTreeMap::new();
    root.insert(b"m".to_vec(), BencodeNode::dict(m_dict));
    if metadata_size > 0 {
        root.insert(
            b"metadata_size".to_vec(),
            BencodeNode::int(metadata_size as i64),
        );
    }
    if listen_port > 0 {
        root.insert(b"p".to_vec(), BencodeNode::int(i64::from(listen_port)));
    }
    root.insert(b"reqq".to_vec(), BencodeNode::int(250));
    root.insert(
        b"v".to_vec(),
        BencodeNode::str(concat!("MHS Download Manager ", env!("CARGO_PKG_VERSION"))),
    );

    let encoded = encode_bencode(&BencodeNode::dict(root));
    frame_wire_message(20, Some(0), &encoded)
}

fn frame_wire_message(msg_id: u8, ext_id: Option<u8>, payload: &[u8]) -> Vec<u8> {
    let extra = usize::from(ext_id.is_some());
    let len = (1 + extra + payload.len()) as u32;
    let mut pkt = Vec::with_capacity(4 + len as usize);
    pkt.extend_from_slice(&len.to_be_bytes());
    pkt.push(msg_id);
    if let Some(eid) = ext_id {
        pkt.push(eid);
    }
    pkt.extend_from_slice(payload);
    pkt
}

fn build_bitfield_packet(piece_count: usize, done: &[bool]) -> Option<Vec<u8>> {
    if piece_count == 0 {
        return None;
    }
    let bf_len = piece_count.div_ceil(8);
    let mut bf = vec![0u8; bf_len];
    let mut any = false;
    for (p, &is_done) in done.iter().take(piece_count).enumerate() {
        if is_done {
            bf[p >> 3] |= 1 << (7 - (p & 7));
            any = true;
        }
    }
    any.then(|| frame_wire_message(5, None, &bf))
}

fn build_ut_metadata_request_packet(peer_ut_id: u8, piece_idx: usize) -> Vec<u8> {
    let mut d = BTreeMap::new();
    d.insert(b"msg_type".to_vec(), BencodeNode::int(0));
    d.insert(b"piece".to_vec(), BencodeNode::int(piece_idx as i64));
    let body = encode_bencode(&BencodeNode::dict(d));
    frame_wire_message(20, Some(peer_ut_id), &body)
}

fn build_ut_metadata_response_packet(
    peer_ut_id: u8,
    piece_idx: i64,
    raw_info_bytes: &[u8],
) -> Vec<u8> {
    let offset_u64 = u64::try_from(piece_idx)
        .ok()
        .and_then(|p| p.checked_mul(BLOCK_SIZE as u64));
    if let Some(off_u64) = offset_u64
        && (off_u64 as usize) < raw_info_bytes.len()
    {
        let offset = off_u64 as usize;
        let end = (offset + BLOCK_SIZE).min(raw_info_bytes.len());
        let mut hdr = BTreeMap::new();
        hdr.insert(b"msg_type".to_vec(), BencodeNode::int(1));
        hdr.insert(b"piece".to_vec(), BencodeNode::int(piece_idx));
        hdr.insert(
            b"total_size".to_vec(),
            BencodeNode::int(raw_info_bytes.len() as i64),
        );
        let hdr_bytes = encode_bencode(&BencodeNode::dict(hdr));
        let mut body = Vec::with_capacity(hdr_bytes.len() + (end - offset));
        body.extend_from_slice(&hdr_bytes);
        body.extend_from_slice(&raw_info_bytes[offset..end]);
        return frame_wire_message(20, Some(peer_ut_id), &body);
    }

    let mut rej = BTreeMap::new();
    rej.insert(b"msg_type".to_vec(), BencodeNode::int(2));
    rej.insert(b"piece".to_vec(), BencodeNode::int(piece_idx));
    let rej_bytes = encode_bencode(&BencodeNode::dict(rej));
    frame_wire_message(20, Some(peer_ut_id), &rej_bytes)
}

enum WireFrame {
    KeepAlive,
    Message { id: u8, payload: Vec<u8> },
}

fn parse_next_wire_frame(buf: &[u8]) -> MhsResult<Option<(usize, WireFrame)>> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let msg_len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if msg_len > MAX_WIRE_MESSAGE_BYTES {
        return Err(MhsError::ArchiveUnsafe("oversized wire message".into()));
    }
    let total = 4 + msg_len;
    if buf.len() < total {
        return Ok(None);
    }
    if msg_len == 0 {
        return Ok(Some((total, WireFrame::KeepAlive)));
    }
    let id = buf[4];
    let payload = buf[5..total].to_vec();
    Ok(Some((total, WireFrame::Message { id, payload })))
}

async fn write_wire_all<W: AsyncWrite + Unpin>(
    stream: &mut W,
    data: &[u8],
    cancel: &CancellationToken,
) -> MhsResult<()> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(MhsError::Cancelled),
        res = tokio::time::timeout(WIRE_IO_TIMEOUT, stream.write_all(data)) => match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(MhsError::Io(e)),
            Err(_) => Err(MhsError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "wire write timeout",
            ))),
        },
    }
}

async fn write_all_at(
    stream: &mut TcpStream,
    data: &[u8],
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
) -> Option<()> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => None,
        res = tokio::time::timeout_at(deadline, stream.write_all(data)) => res.ok()?.ok(),
    }
}

async fn read_exact_at(
    stream: &mut TcpStream,
    buf: &mut [u8],
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
) -> Option<()> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => None,
        res = tokio::time::timeout_at(deadline, stream.read_exact(buf)) => {
            res.ok()?.ok()?;
            Some(())
        }
    }
}

async fn fetch_magnet_metadata_from_peer(
    peer: SocketAddr,
    info_hash: &[u8; 20],
    ctx: &MagnetResolveCtx<'_>,
    blocklist: &PeerBlocklist,
) -> MhsResult<Option<Vec<u8>>> {
    if ctx.cancel.is_cancelled() {
        return Err(MhsError::Cancelled);
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
    let mut stream = tokio::select! {
        biased;
        () = ctx.cancel.cancelled() => return Err(MhsError::Cancelled),
        res = tokio::time::timeout_at(deadline, dial_peer_tcp(peer, ctx.cfg, &ctx.inner.policy, ctx.privacy, blocklist)) => {
            match res {
                Ok(Ok(s)) => s,
                Ok(Err(e @ (MhsError::VpnKillSwitch(_) | MhsError::InvalidUrl(_) | MhsError::Cancelled))) => {
                    return Err(e);
                }
                Ok(Err(_)) | Err(_) => return Ok(None),
            }
        }
    };

    let hs_deadline = deadline.min(tokio::time::Instant::now() + HANDSHAKE_TIMEOUT);
    let hs = build_peer_handshake(info_hash, ctx.peer_id, true, false, false);
    if write_all_at(&mut stream, &hs, hs_deadline, ctx.cancel)
        .await
        .is_none()
    {
        return Ok(None);
    }
    let mut peer_hs = [0u8; 68];
    if read_exact_at(&mut stream, &mut peer_hs, hs_deadline, ctx.cancel)
        .await
        .is_none()
    {
        return Ok(None);
    }
    if !validate_peer_handshake(&peer_hs, info_hash) || (peer_hs[25] & 0x10) == 0 {
        return Ok(None);
    }

    let ext_hs = build_extended_handshake_packet(0, 0, false);
    if write_all_at(&mut stream, &ext_hs, deadline, ctx.cancel)
        .await
        .is_none()
    {
        return Ok(None);
    }

    let mut peer_ut_meta_id: u8 = 0;
    let mut metadata_size: usize = 0;
    let mut assembled: Vec<u8> = Vec::new();
    let mut received: Vec<bool> = Vec::new();
    let mut received_count = 0usize;
    let mut total_meta_pieces = 0usize;
    let mut next_to_req = 0usize;
    let mut rx_buf: Vec<u8> = Vec::with_capacity(32 * 1024);

    while tokio::time::Instant::now() < deadline && !ctx.cancel.is_cancelled() {
        let mut rx_pos = 0usize;
        while let Ok(Some((consumed, frame))) = parse_next_wire_frame(&rx_buf[rx_pos..]) {
            rx_pos += consumed;
            let WireFrame::Message {
                id: msg_id,
                payload,
            } = frame
            else {
                continue;
            };
            if msg_id != 20 || payload.is_empty() {
                continue;
            }
            let ext_id = payload[0];
            let rest = &payload[1..];
            if ext_id == 0 {
                let Ok((dict, _)) = parse_bencode_lenient_prefix(rest) else {
                    return Ok(None);
                };
                if let Some(m) = dict.dict_get_str("m")
                    && let Some(ut) = m.dict_get_str("ut_metadata").and_then(BencodeNode::as_int)
                    && let Ok(ut_u8) = u8::try_from(ut)
                {
                    peer_ut_meta_id = ut_u8;
                } else {
                    return Ok(None);
                }
                if let Some(sz) = dict
                    .dict_get_str("metadata_size")
                    .and_then(BencodeNode::as_int)
                    && let Ok(sz_usize) = usize::try_from(sz)
                {
                    metadata_size = sz_usize;
                } else {
                    return Ok(None);
                }
                if peer_ut_meta_id == 0 || metadata_size == 0 || metadata_size > 4 * 1024 * 1024 {
                    return Ok(None);
                }
                received_count = 0;
                next_to_req = 0;
                assembled = vec![0u8; metadata_size];
                total_meta_pieces = metadata_size.div_ceil(BLOCK_SIZE);
                received = vec![false; total_meta_pieces];
                while next_to_req < total_meta_pieces.min(4) {
                    let req = build_ut_metadata_request_packet(peer_ut_meta_id, next_to_req);
                    if write_all_at(&mut stream, &req, deadline, ctx.cancel)
                        .await
                        .is_none()
                    {
                        return Ok(None);
                    }
                    next_to_req += 1;
                }
            } else if ext_id == 2 && !assembled.is_empty() {
                let Ok((hdr, consumed)) = parse_bencode_lenient_prefix(rest) else {
                    return Ok(None);
                };
                let Some(msg_type) = hdr.dict_get_str("msg_type").and_then(BencodeNode::as_int)
                else {
                    return Ok(None);
                };
                if msg_type == 2 {
                    return Ok(None);
                }
                if msg_type == 1
                    && let Some(piece_i64) = hdr.dict_get_str("piece").and_then(BencodeNode::as_int)
                    && let Ok(p) = usize::try_from(piece_i64)
                    && p < total_meta_pieces
                {
                    let expected_chunk = if p + 1 == total_meta_pieces {
                        metadata_size - p * BLOCK_SIZE
                    } else {
                        BLOCK_SIZE
                    };
                    let data = &rest[consumed..];
                    if data.len() == expected_chunk && !received[p] {
                        assembled[p * BLOCK_SIZE..p * BLOCK_SIZE + expected_chunk]
                            .copy_from_slice(data);
                        received[p] = true;
                        received_count += 1;
                        if received_count == total_meta_pieces {
                            let hash = compute_info_hash_v1(&assembled);
                            if &hash == info_hash {
                                return Ok(Some(assembled));
                            }
                            return Ok(None);
                        }
                        if next_to_req < total_meta_pieces {
                            let req =
                                build_ut_metadata_request_packet(peer_ut_meta_id, next_to_req);
                            if write_all_at(&mut stream, &req, deadline, ctx.cancel)
                                .await
                                .is_none()
                            {
                                return Ok(None);
                            }
                            next_to_req += 1;
                        }
                    }
                }
            }
        }
        if rx_pos > 0 {
            rx_buf.drain(..rx_pos);
        }
        if parse_next_wire_frame(&rx_buf).is_err() {
            return Ok(None);
        }

        let avail = (MAX_WIRE_MESSAGE_BYTES + 4).saturating_sub(rx_buf.len());
        if avail == 0 {
            return Ok(None);
        }
        let mut limited = (&mut stream).take(avail as u64);
        let read_res = tokio::select! {
            biased;
            () = ctx.cancel.cancelled() => return Err(MhsError::Cancelled),
            res = tokio::time::timeout_at(deadline, limited.read_buf(&mut rx_buf)) => res,
        };
        match read_res {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return Ok(None),
            Ok(Ok(_)) => {}
        }
    }
    if ctx.cancel.is_cancelled() {
        Err(MhsError::Cancelled)
    } else {
        Ok(None)
    }
}

// ---------------------------------------------------------------------------
// Session Lifecycle Execution
// ---------------------------------------------------------------------------

struct SwarmTelemetryState {
    peers: HashMap<String, TorrentPeerTelemetry>,
    trackers: Vec<TorrentTrackerTelemetry>,
    dht_peers_found: usize,
    pex_peers_found: usize,
    lsd_peers_found: usize,
    total_known_peers: usize,
    active_peers: usize,
    downloaded_bytes: u64,
    uploaded_bytes: u64,
    download_speed_bps: f64,
    upload_speed_bps: f64,
    down_window_bytes: u64,
    up_window_bytes: u64,
    down_window_start: Instant,
    up_window_start: Instant,
    is_seeding: bool,
    status: TorrentSessionStatus,
    listen_port: u16,
    error_message: Option<String>,
}

struct PeerPoolState {
    queue: VecDeque<SocketAddr>,
    known: HashSet<SocketAddr>,
    banned: HashSet<SocketAddr>,
}

struct SessionRuntime {
    entry: Arc<SessionEntry>,
    inner: Arc<TorrentServiceInner>,
    cfg: RwLock<AppConfig>,
    meta: TorrentMetadata,
    req: AddTorrentRequest,
    privacy: RwLock<SwarmPrivacyPolicy>,
    peer_id: [u8; 20],
    tracker: Arc<PieceTracker>,
    storage: Arc<TorrentDiskStorage>,
    state_file_path: Option<PathBuf>,
    telemetry: Mutex<SwarmTelemetryState>,
    peer_pool: Mutex<PeerPoolState>,
    peer_notify: Notify,
    state_flush_lock: Mutex<()>,
    last_state_flush: Mutex<Instant>,
}

impl SessionRuntime {
    fn cfg_snapshot(&self) -> AppConfig {
        self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn privacy_snapshot(&self) -> SwarmPrivacyPolicy {
        self.privacy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    fn push_peer(&self, addr: SocketAddr, source: &str) {
        if addr.port() == 0 {
            return;
        }
        let listen_port = self
            .telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .listen_port;
        if listen_port > 0 && addr.port() == listen_port && addr.ip().is_loopback() {
            return;
        }
        let bl = self.inner.blocklist_snapshot();
        if !is_peer_ip_allowed(
            addr.ip(),
            self.inner.policy.resolver().loopback_policy(),
            &bl,
        ) {
            return;
        }
        let added = {
            let mut pool = self.peer_pool.lock().unwrap_or_else(|e| e.into_inner());
            if pool.banned.contains(&addr)
                || pool.known.contains(&addr)
                || pool.known.len() >= MAX_TRACKED_PEERS
            {
                false
            } else {
                pool.known.insert(addr);
                pool.queue.push_back(addr);
                true
            }
        };
        if added {
            let mut t = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            t.total_known_peers += 1;
            match source {
                "dht" => t.dht_peers_found += 1,
                "pex" => t.pex_peers_found += 1,
                "lsd" => t.lsd_peers_found += 1,
                _ => {}
            }
            drop(t);
            self.peer_notify.notify_waiters();
        }
    }

    fn ban_peer(&self, addr: SocketAddr) {
        let mut pool = self.peer_pool.lock().unwrap_or_else(|e| e.into_inner());
        if pool.banned.len() >= MAX_BANNED_PEERS
            && !pool.banned.contains(&addr)
            && let Some(evict) = pool.banned.iter().next().copied()
        {
            pool.banned.remove(&evict);
        }
        pool.banned.insert(addr);
    }

    fn upsert_peer_telemetry(&self, pt: TorrentPeerTelemetry) {
        let mut t = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        if t.peers.len() >= MAX_TRACKED_PEERS
            && !t.peers.contains_key(&pt.endpoint)
            && let Some(first_k) = t.peers.keys().next().cloned()
        {
            t.peers.remove(&first_k);
        }
        t.peers.insert(pt.endpoint.clone(), pt);
        drop(t);
        self.publish_snapshot();
    }

    fn record_downloaded_bytes(&self, n: u64) {
        let mut t = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        t.downloaded_bytes = t.downloaded_bytes.saturating_add(n);
        t.down_window_bytes = t.down_window_bytes.saturating_add(n);
        let elapsed = t.down_window_start.elapsed();
        if elapsed >= Duration::from_millis(250) {
            t.download_speed_bps = t.down_window_bytes as f64 / elapsed.as_secs_f64();
            t.down_window_bytes = 0;
            t.down_window_start = Instant::now();
        }
    }

    fn record_uploaded_bytes(&self, n: u64) {
        let mut t = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        t.uploaded_bytes = t.uploaded_bytes.saturating_add(n);
        t.up_window_bytes = t.up_window_bytes.saturating_add(n);
        let elapsed = t.up_window_start.elapsed();
        if elapsed >= Duration::from_millis(250) {
            t.upload_speed_bps = t.up_window_bytes as f64 / elapsed.as_secs_f64();
            t.up_window_bytes = 0;
            t.up_window_start = Instant::now();
        }
    }

    async fn throttle_bytes(&self, bytes: u64, cancel: &CancellationToken) -> MhsResult<()> {
        if bytes == 0 {
            return Ok(());
        }
        for limiter in [&self.inner.global_limiter, &self.entry.item_limiter] {
            if limiter.rate_bps() == 0 {
                continue;
            }
            let mut delay = limiter.acquire_delay(bytes);
            while !delay.is_zero() {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Err(MhsError::Cancelled),
                    () = tokio::time::sleep(delay) => {}
                }
                delay = limiter.pending_delay();
            }
        }
        Ok(())
    }

    async fn flush_btstate(self: &Arc<Self>, force: bool, seeding_elapsed_secs: u64) {
        let Some(path) = self.state_file_path.clone() else {
            return;
        };
        if !force {
            let last = *self
                .last_state_flush
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if last.elapsed() < Duration::from_secs(2) {
                return;
            }
        }
        let rt = Arc::clone(self);
        let _ = tokio::task::spawn_blocking(move || {
            let _guard = rt
                .state_flush_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !force {
                let last = *rt
                    .last_state_flush
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if last.elapsed() < Duration::from_secs(2) {
                    return;
                }
            }
            *rt.last_state_flush
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Instant::now();

            let done = rt.tracker.done_snapshot();
            let (uploaded_bytes, downloaded_bytes) = {
                let t = rt.telemetry.lock().unwrap_or_else(|e| e.into_inner());
                (t.uploaded_bytes, t.downloaded_bytes)
            };
            let mut st = TorrentBtState::new(&rt.meta.info_hash_hex, rt.meta.piece_count);
            st.piece_bitfield = done;
            st.selected_files = rt
                .meta
                .files
                .iter()
                .filter(|f| f.selected && !f.is_padding_file)
                .map(|f| f.index)
                .collect();
            st.uploaded_bytes = uploaded_bytes;
            st.downloaded_bytes = downloaded_bytes;
            st.seeding_elapsed_secs = seeding_elapsed_secs;
            let _ = st.save(&path);
        })
        .await;
    }

    fn publish_snapshot(&self) {
        let (
            completed_pieces,
            needed_pieces,
            completed_sel_bytes,
            piece_states,
            piece_availability,
            done,
        ) = self.tracker.snapshot_counts();
        let t = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());

        let total_selected: u64 = self
            .meta
            .files
            .iter()
            .filter(|f| f.selected && !f.is_padding_file)
            .map(|f| f.size_bytes)
            .sum();
        let total_bytes = if total_selected > 0 {
            total_selected
        } else {
            self.meta.total_size_bytes
        };
        let downloaded_bytes = completed_sel_bytes.min(total_bytes);
        let share_ratio = if total_bytes > 0 {
            t.uploaded_bytes as f64 / total_bytes as f64
        } else {
            0.0
        };

        let mut seeders = -1i64;
        let mut leechers = -1i64;
        for tr in &t.trackers {
            if tr.seeders > seeders {
                seeders = tr.seeders;
            }
            if tr.leechers > leechers {
                leechers = tr.leechers;
            }
        }

        let files = self
            .meta
            .files
            .iter()
            .filter(|f| !f.is_padding_file)
            .map(|f| TorrentFileTelemetry {
                index: f.index,
                relative_path: f.relative_path.clone(),
                size_bytes: f.size_bytes,
                completed_bytes: compute_file_completed_bytes(&self.meta, f, &done),
                selected: f.selected,
            })
            .collect();

        let privacy = self.privacy_snapshot();
        let snap = TorrentTelemetrySnapshot {
            item_id: self.entry.item_id.clone(),
            info_hash_hex: self.meta.info_hash_hex.clone(),
            name: self.meta.name.clone(),
            status: t.status,
            is_private: self.meta.is_private,
            is_seeding: t.is_seeding,
            dht_enabled: privacy.dht_enabled,
            pex_enabled: privacy.pex_enabled,
            lsd_enabled: privacy.lsd_enabled,
            zero_udp_leak_enforced: privacy.zero_udp_leak_enforced,
            listen_port: t.listen_port,
            piece_count: self.meta.piece_count,
            completed_pieces,
            needed_pieces,
            total_bytes,
            downloaded_bytes,
            uploaded_bytes: t.uploaded_bytes,
            download_speed_bps: t.download_speed_bps,
            upload_speed_bps: t.upload_speed_bps,
            share_ratio,
            seeders,
            leechers,
            active_peers: t.active_peers,
            total_known_peers: t.total_known_peers,
            dht_peers_found: t.dht_peers_found,
            pex_peers_found: t.pex_peers_found,
            lsd_peers_found: t.lsd_peers_found,
            piece_states,
            piece_availability,
            peers: t.peers.values().cloned().collect(),
            trackers: t.trackers.clone(),
            files,
            error_message: t.error_message.clone(),
        };
        drop(t);
        *self
            .entry
            .snapshot
            .write()
            .unwrap_or_else(|e| e.into_inner()) = snap;
    }
}

fn generate_peer_id() -> [u8; 20] {
    let mut pid = [0u8; 20];
    pid[..8].copy_from_slice(b"-MH2000-");
    let mut rng_bytes = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut rng_bytes);
    for (i, b) in rng_bytes.iter().enumerate() {
        pid[8 + i] = b'0' + (b % 10);
    }
    pid
}

fn build_initial_snapshot(
    item_id: &str,
    meta: &TorrentMetadata,
    privacy: &SwarmPrivacyPolicy,
    listen_port: u16,
) -> TorrentTelemetrySnapshot {
    TorrentTelemetrySnapshot {
        item_id: item_id.to_string(),
        info_hash_hex: meta.info_hash_hex.clone(),
        name: meta.name.clone(),
        status: TorrentSessionStatus::Queued,
        is_private: meta.is_private,
        is_seeding: false,
        dht_enabled: privacy.dht_enabled,
        pex_enabled: privacy.pex_enabled,
        lsd_enabled: privacy.lsd_enabled,
        zero_udp_leak_enforced: privacy.zero_udp_leak_enforced,
        listen_port,
        piece_count: meta.piece_count,
        completed_pieces: 0,
        needed_pieces: 0,
        total_bytes: meta.total_size_bytes,
        downloaded_bytes: 0,
        uploaded_bytes: 0,
        download_speed_bps: 0.0,
        upload_speed_bps: 0.0,
        share_ratio: 0.0,
        seeders: -1,
        leechers: -1,
        active_peers: 0,
        total_known_peers: 0,
        dht_peers_found: 0,
        pex_peers_found: 0,
        lsd_peers_found: 0,
        piece_states: vec![0; meta.piece_count.min(512)],
        piece_availability: vec![0; meta.piece_count.min(512)],
        peers: Vec::new(),
        trackers: Vec::new(),
        files: meta
            .files
            .iter()
            .filter(|f| !f.is_padding_file)
            .map(|f| TorrentFileTelemetry {
                index: f.index,
                relative_path: f.relative_path.clone(),
                size_bytes: f.size_bytes,
                completed_bytes: 0,
                selected: f.selected,
            })
            .collect(),
        error_message: None,
    }
}

fn should_react_to_nic_event(
    event: &Result<NetworkEvent, broadcast::error::RecvError>,
    cfg: &AppConfig,
) -> bool {
    match event {
        Ok(NetworkEvent::VpnKillSwitchTripped { .. }) => true,
        Ok(NetworkEvent::AdapterChanged { .. }) | Err(broadcast::error::RecvError::Lagged(_)) => {
            !is_any_adapter_spec(&cfg.bound_network_adapter)
        }
        Ok(NetworkEvent::NetworkRestored { .. }) | Err(broadcast::error::RecvError::Closed) => {
            false
        }
    }
}

fn record_session_terminal_error(entry: &SessionEntry, err: &MhsError) {
    let mut snap = entry.snapshot.write().unwrap_or_else(|e| e.into_inner());
    snap.status = TorrentSessionStatus::Error;
    snap.active_peers = 0;
    snap.download_speed_bps = 0.0;
    snap.upload_speed_bps = 0.0;
    snap.listen_port = 0;
    snap.error_message = Some(encode_error_for_snapshot(err));
}

async fn run_session_lifecycle(
    weak_inner: Weak<TorrentServiceInner>,
    entry: Arc<SessionEntry>,
    mut initial_listener: Option<TcpListener>,
    cancel: CancellationToken,
) {
    let Some(inner) = weak_inner.upgrade() else {
        return;
    };
    let peer_id = generate_peer_id();
    let mut nic_rx = inner.policy.nic_manager().subscribe();
    let mut config_rx = inner.config_tx.subscribe();
    config_rx.borrow_and_update();

    let mut cfg = inner
        .config
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if is_socks5_configured(&cfg)
        && let Err(e) = validate_socks5_endpoint(&cfg)
    {
        record_session_terminal_error(&entry, &e);
        return;
    }
    if let Err(e) = inner.policy.nic_manager().resolve_active_binding() {
        record_session_terminal_error(&entry, &e);
        return;
    }

    let req = entry
        .request
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let mut meta = entry
        .metadata
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let mut privacy = SwarmPrivacyPolicy::from_config_and_privacy(&cfg, meta.is_private);
    *entry
        .privacy_policy
        .write()
        .unwrap_or_else(|e| e.into_inner()) = privacy.clone();
    let initial_listen_port = entry
        .snapshot
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .listen_port;

    // 1. Resolve magnet metadata via x.pe + direct_peers + trackers + DHT + BEP-9 ut_metadata.
    if meta.is_magnet_pending_metadata || meta.piece_count == 0 {
        {
            let mut snap = entry.snapshot.write().unwrap_or_else(|e| e.into_inner());
            snap.status = TorrentSessionStatus::ResolvingMetadata;
        }
        'resolve: loop {
            config_rx.borrow_and_update();
            cfg = inner
                .config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if is_socks5_configured(&cfg)
                && let Err(e) = validate_socks5_endpoint(&cfg)
            {
                drop(initial_listener.take());
                record_session_terminal_error(&entry, &e);
                return;
            }
            if let Err(e) = inner.policy.nic_manager().resolve_active_binding() {
                drop(initial_listener.take());
                record_session_terminal_error(&entry, &e);
                return;
            }
            privacy = SwarmPrivacyPolicy::from_config_and_privacy(&cfg, meta.is_private);
            *entry
                .privacy_policy
                .write()
                .unwrap_or_else(|e| e.into_inner()) = privacy.clone();
            if !privacy.inbound_listener_enabled {
                drop(initial_listener.take());
            }
            let port_for_resolve = if initial_listener.is_some() {
                initial_listen_port
            } else {
                0
            };

            let resolve_cancel = cancel.child_token();
            let mut resolve_meta = meta.clone();
            let mut resolve_fut = std::pin::pin!(async {
                let ctx = MagnetResolveCtx {
                    req: &req,
                    cfg: &cfg,
                    inner: &inner,
                    privacy: &privacy,
                    peer_id: &peer_id,
                    listen_port: port_for_resolve,
                    cancel: &resolve_cancel,
                };
                let res = resolve_magnet_metadata(&mut resolve_meta, &ctx).await;
                res.map(|()| resolve_meta)
            });

            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    resolve_cancel.cancel();
                    let _ = resolve_fut.await;
                    let mut snap = entry.snapshot.write().unwrap_or_else(|e| e.into_inner());
                    snap.status = TorrentSessionStatus::Paused;
                    snap.listen_port = 0;
                    return;
                }
                ev = nic_rx.recv() => {
                    if should_react_to_nic_event(&ev, &cfg) {
                        resolve_cancel.cancel();
                        let _ = resolve_fut.await;
                        if let Err(e) = inner.policy.nic_manager().resolve_active_binding() {
                            drop(initial_listener.take());
                            record_session_terminal_error(&entry, &e);
                            return;
                        }
                        continue 'resolve;
                    }
                }
                res_cfg = config_rx.changed() => {
                    if res_cfg.is_ok() {
                        resolve_cancel.cancel();
                        let _ = resolve_fut.await;
                        continue 'resolve;
                    }
                }
                res = &mut resolve_fut => {
                    match res {
                        Ok(resolved_meta) => {
                            meta = resolved_meta;
                            break 'resolve;
                        }
                        Err(e) => {
                            drop(initial_listener.take());
                            if cancel.is_cancelled() {
                                let mut snap = entry.snapshot.write().unwrap_or_else(|e| e.into_inner());
                                snap.status = TorrentSessionStatus::Paused;
                                snap.listen_port = 0;
                            } else {
                                record_session_terminal_error(&entry, &e);
                            }
                            return;
                        }
                    }
                }
            }
        }

        // Recompute privacy policy now that BEP-27 `is_private` is known from metadata!
        privacy = SwarmPrivacyPolicy::from_config_and_privacy(&cfg, meta.is_private);
        *entry
            .privacy_policy
            .write()
            .unwrap_or_else(|e| e.into_inner()) = privacy.clone();
        *entry.metadata.write().unwrap_or_else(|e| e.into_inner()) = meta.clone();
    }

    if cancel.is_cancelled() {
        return;
    }

    // 2. Apply file selection (including BEP-53 `so=`), prepare save directory & empty files.
    apply_file_selection(&mut meta, &req);
    let root_save_dir = match resolve_root_save_dir(&req, &meta) {
        Ok(d) => d,
        Err(e) => {
            record_session_terminal_error(&entry, &e);
            return;
        }
    };
    *entry
        .root_save_dir
        .write()
        .unwrap_or_else(|e| e.into_inner()) = root_save_dir.clone();

    if let Err(e) = prepare_selected_files_on_disk(&mut meta, &req, &root_save_dir) {
        record_session_terminal_error(&entry, &e);
        return;
    }
    *entry.metadata.write().unwrap_or_else(|e| e.into_inner()) = meta.clone();

    // 3. Load .mhs.btstate and SHA-1 verify candidate/existing pieces on disk.
    let needed = compute_needed_pieces(&meta);
    let state_path = TorrentBtState::state_file_path(&root_save_dir, &meta.info_hash_hex).ok();
    let allow_sparse = cfg.enable_sparse_files;
    let storage = Arc::new(TorrentDiskStorage::new(
        meta.clone(),
        root_save_dir.clone(),
        allow_sparse,
    ));

    let any_existing_file = meta.files.iter().any(|fe| {
        fe.selected
            && !fe.is_padding_file
            && fe.size_bytes > 0
            && resolve_path_strictly_under_root(&root_save_dir, &fe.relative_path)
                .is_ok_and(|p| p.exists())
    });

    let mut restored_uploaded = 0u64;
    let mut initial_done = vec![false; meta.piece_count];
    if req.force_recheck || state_path.as_ref().is_some_and(|p| p.exists()) || any_existing_file {
        {
            let mut snap = entry.snapshot.write().unwrap_or_else(|e| e.into_inner());
            snap.status = TorrentSessionStatus::Checking;
        }
        let mut candidates = needed.clone();
        if !req.force_recheck
            && let Some(ref sp) = state_path
            && sp.exists()
            && let Ok(loaded) = TorrentBtState::load(sp, meta.piece_count)
        {
            restored_uploaded = loaded.uploaded_bytes;
            for p in 0..meta.piece_count {
                candidates[p] = loaded.piece_bitfield.get(p).copied().unwrap_or(false) && needed[p];
            }
        }

        let storage_chk = storage.clone();
        let cancel_chk = cancel.clone();
        let verified = tokio::task::spawn_blocking(move || {
            let mut d = vec![false; candidates.len()];
            for (p, &check) in candidates.iter().enumerate() {
                if cancel_chk.is_cancelled() {
                    break;
                }
                if check && storage_chk.verify_piece_on_disk(p).unwrap_or(false) {
                    d[p] = true;
                }
            }
            d
        })
        .await
        .unwrap_or_else(|_| vec![false; meta.piece_count]);
        initial_done = verified;
    }

    if cancel.is_cancelled() {
        storage.close_all();
        return;
    }

    let tracker = Arc::new(PieceTracker::new(meta.clone(), needed, initial_done));
    let mut initial_pool = PeerPoolState {
        queue: VecDeque::new(),
        known: HashSet::new(),
        banned: HashSet::new(),
    };
    for sa in &req.direct_peers {
        if initial_pool.known.insert(*sa) {
            initial_pool.queue.push_back(*sa);
        }
    }
    for hint in &meta.direct_peer_hints {
        if let Ok(sa) = hint.trim().parse::<SocketAddr>()
            && initial_pool.known.insert(sa)
        {
            initial_pool.queue.push_back(sa);
        }
    }

    let runtime = Arc::new(SessionRuntime {
        entry: entry.clone(),
        inner: inner.clone(),
        cfg: RwLock::new(cfg.clone()),
        meta: meta.clone(),
        req: req.clone(),
        privacy: RwLock::new(privacy.clone()),
        peer_id,
        tracker: tracker.clone(),
        storage: storage.clone(),
        state_file_path: state_path.clone(),
        telemetry: Mutex::new(SwarmTelemetryState {
            peers: HashMap::new(),
            trackers: Vec::new(),
            dht_peers_found: 0,
            pex_peers_found: 0,
            lsd_peers_found: 0,
            total_known_peers: initial_pool.known.len(),
            active_peers: 0,
            downloaded_bytes: 0,
            uploaded_bytes: restored_uploaded,
            download_speed_bps: 0.0,
            upload_speed_bps: 0.0,
            down_window_bytes: 0,
            up_window_bytes: 0,
            down_window_start: Instant::now(),
            up_window_start: Instant::now(),
            is_seeding: !tracker.has_unfinished(),
            status: if tracker.has_unfinished() {
                TorrentSessionStatus::Downloading
            } else if req.keep_seeding {
                TorrentSessionStatus::Seeding
            } else {
                TorrentSessionStatus::Completed
            },
            listen_port: initial_listen_port,
            error_message: None,
        }),
        peer_pool: Mutex::new(initial_pool),
        peer_notify: Notify::new(),
        state_flush_lock: Mutex::new(()),
        last_state_flush: Mutex::new(Instant::now() - Duration::from_secs(10)),
    });

    let has_direct_or_webseed = !req.direct_peers.is_empty()
        || !meta.direct_peer_hints.is_empty()
        || !meta.web_seeds.is_empty();
    let mut completed_announced = false;
    let mut seed_start: Option<Instant> = None;

    'reconfigure: loop {
        config_rx.borrow_and_update();
        cfg = inner
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if is_socks5_configured(&cfg)
            && let Err(e) = validate_socks5_endpoint(&cfg)
        {
            drop(initial_listener.take());
            if tracker.has_unfinished() {
                runtime.flush_btstate(true, 0).await;
            }
            storage.close_all();
            {
                let mut t = runtime.telemetry.lock().unwrap_or_else(|e| e.into_inner());
                t.status = TorrentSessionStatus::Error;
                t.error_message = Some(encode_error_for_snapshot(&e));
                t.active_peers = 0;
                t.listen_port = 0;
            }
            runtime.publish_snapshot();
            return;
        }
        let binding = match inner.policy.nic_manager().resolve_active_binding() {
            Ok(b) => b,
            Err(e) => {
                drop(initial_listener.take());
                if tracker.has_unfinished() {
                    runtime.flush_btstate(true, 0).await;
                }
                storage.close_all();
                {
                    let mut t = runtime.telemetry.lock().unwrap_or_else(|e| e.into_inner());
                    t.status = TorrentSessionStatus::Error;
                    t.error_message = Some(encode_error_for_snapshot(&e));
                    t.active_peers = 0;
                    t.listen_port = 0;
                }
                runtime.publish_snapshot();
                return;
            }
        };

        privacy = SwarmPrivacyPolicy::from_config_and_privacy(&cfg, meta.is_private);
        *entry
            .privacy_policy
            .write()
            .unwrap_or_else(|e| e.into_inner()) = privacy.clone();
        *runtime.cfg.write().unwrap_or_else(|e| e.into_inner()) = cfg.clone();
        *runtime.privacy.write().unwrap_or_else(|e| e.into_inner()) = privacy.clone();

        let (listener, listen_port) = if privacy.inbound_listener_enabled {
            if let Some(lst) = initial_listener.take() {
                let port = lst.local_addr().map(|a| a.port()).unwrap_or(0);
                (Some(lst), port)
            } else {
                let desired = u16::try_from(cfg.torrent_listen_port)
                    .ok()
                    .filter(|&p| p > 0)
                    .unwrap_or(0);
                match create_bound_tcp_listener(desired, binding.as_ref()) {
                    Ok(lst) => {
                        let port = lst.local_addr().map(|a| a.port()).unwrap_or(0);
                        (Some(lst), port)
                    }
                    Err(e) => {
                        if tracker.has_unfinished() {
                            runtime.flush_btstate(true, 0).await;
                        }
                        storage.close_all();
                        {
                            let mut t = runtime.telemetry.lock().unwrap_or_else(|e| e.into_inner());
                            t.status = TorrentSessionStatus::Error;
                            t.error_message = Some(encode_error_for_snapshot(&e));
                            t.active_peers = 0;
                            t.listen_port = 0;
                        }
                        runtime.publish_snapshot();
                        return;
                    }
                }
            }
        } else {
            drop(initial_listener.take());
            (None, 0u16)
        };

        {
            let mut t = runtime.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            t.listen_port = listen_port;
        }
        runtime.publish_snapshot();

        let phase_cancel = cancel.child_token();

        // 4. Start inbound accept loop (when enabled by privacy policy).
        let accept_handle = listener.map(|lst| {
            let rt_c = runtime.clone();
            let cancel_c = phase_cancel.clone();
            tokio::spawn(async move {
                run_inbound_accept_loop(lst, rt_c, cancel_c).await;
            })
        });

        // 5. Tracker announce + LSD (if enabled).
        if (tracker.has_unfinished() || req.keep_seeding) && !phase_cancel.is_cancelled() {
            let left_bytes = meta
                .total_size_bytes
                .saturating_sub(runtime.tracker.snapshot_counts().2);
            let started_params = TrackerAnnounceParams {
                info_hash: &meta.info_hash_bytes,
                peer_id: &peer_id,
                listen_port,
                uploaded: restored_uploaded,
                downloaded: runtime.tracker.snapshot_counts().2,
                left: left_bytes,
                event: "started",
            };
            let (tr_peers, tr_telems) = announce_all_trackers(
                &meta,
                has_direct_or_webseed,
                &started_params,
                &inner,
                &privacy,
            )
            .await;
            {
                let mut t = runtime.telemetry.lock().unwrap_or_else(|e| e.into_inner());
                t.trackers = tr_telems;
            }
            for ep in tr_peers {
                runtime.push_peer(ep, "tracker");
            }
            announce_lsd_once(&meta.info_hash_hex, listen_port, &inner, &privacy).await;
            runtime.publish_snapshot();
        }

        // 6. Download Phase (WebSeeds + TCP Peer Workers + DHT Discovery + Live Kill-Switch/Config Monitor).
        let mut download_error: Option<MhsError> = None;
        let mut need_reconfigure = false;
        if tracker.has_unfinished() && !cancel.is_cancelled() {
            let dl_cancel = phase_cancel.child_token();
            let dht_done = Arc::new(AtomicBool::new(!privacy.dht_enabled));
            let webseed_error = Arc::new(Mutex::new(None::<MhsError>));

            let dht_handle = if privacy.dht_enabled {
                let rt_d = runtime.clone();
                let dl_c = dl_cancel.clone();
                let dht_done_c = dht_done.clone();
                let priv_d = privacy.clone();
                Some(tokio::spawn(async move {
                    let allow_announce =
                        !rt_d.meta.is_private && !rt_d.meta.is_magnet_pending_metadata;
                    let peers = query_dht_peers(
                        &rt_d.meta.info_hash_bytes,
                        listen_port,
                        allow_announce,
                        &rt_d.inner,
                        &priv_d,
                        &dl_c,
                    )
                    .await;
                    for ep in peers {
                        rt_d.push_peer(ep, "dht");
                    }
                    dht_done_c.store(true, Ordering::SeqCst);
                    rt_d.peer_notify.notify_waiters();
                }))
            } else {
                None
            };

            let mut worker_handles = Vec::new();
            let active_webseeds = Arc::new(AtomicUsize::new(meta.web_seeds.len()));

            for ws_url in meta.web_seeds.clone() {
                let rt_w = runtime.clone();
                let dl_c = dl_cancel.clone();
                let ws_err = webseed_error.clone();
                let active_ws = active_webseeds.clone();
                worker_handles.push(tokio::spawn(async move {
                    let res = run_webseed_worker(rt_w.clone(), ws_url, dl_c.clone()).await;
                    if let Err(e) = res {
                        let mut g = ws_err.lock().unwrap_or_else(|e| e.into_inner());
                        if g.is_none() {
                            *g = Some(e);
                        }
                    }
                    active_ws.fetch_sub(1, Ordering::SeqCst);
                    if !rt_w.tracker.has_unfinished() {
                        dl_c.cancel();
                    }
                    rt_w.peer_notify.notify_waiters();
                }));
            }

            let max_peer_workers = if cfg.default_max_connections > 0 {
                (cfg.default_max_connections as usize).clamp(4, 20)
            } else {
                8
            };
            let has_trackers_or_dht = !meta.trackers.is_empty() || privacy.dht_enabled;
            for slot in 0..max_peer_workers {
                let rt_p = runtime.clone();
                let dl_c = dl_cancel.clone();
                let dht_d = dht_done.clone();
                let active_ws = active_webseeds.clone();
                worker_handles.push(tokio::spawn(async move {
                    run_outbound_peer_worker(
                        rt_p,
                        slot,
                        dht_d,
                        active_ws,
                        has_trackers_or_dht,
                        dl_c,
                    )
                    .await;
                }));
            }

            let mut workers_done = std::pin::pin!(async {
                for h in worker_handles {
                    let _ = h.await;
                }
            });

            loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        phase_cancel.cancel();
                        workers_done.await;
                        break;
                    }
                    ev = nic_rx.recv() => {
                        if should_react_to_nic_event(&ev, &cfg) {
                            phase_cancel.cancel();
                            workers_done.await;
                            need_reconfigure = true;
                            break;
                        }
                    }
                    res_cfg = config_rx.changed() => {
                        if res_cfg.is_ok() {
                            phase_cancel.cancel();
                            workers_done.await;
                            need_reconfigure = true;
                            break;
                        }
                    }
                    () = &mut workers_done => {
                        break;
                    }
                }
            }

            dl_cancel.cancel();
            if let Some(dh) = dht_handle {
                let _ = dh.await;
            }

            if need_reconfigure {
                phase_cancel.cancel();
                if let Some(ah) = accept_handle {
                    let _ = ah.await;
                }
                continue 'reconfigure;
            }

            if tracker.has_unfinished() && !cancel.is_cancelled() {
                if let Some(err) = webseed_error
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                {
                    download_error = Some(err);
                } else {
                    download_error = Some(MhsError::Io(io::Error::other(
                        "incomplete torrent transfer: all reachable peers/WebSeeds exhausted (progress saved for resume)",
                    )));
                }
            }
        }

        if cancel.is_cancelled() {
            phase_cancel.cancel();
            if let Some(ah) = accept_handle {
                let _ = ah.await;
            }
            if tracker.has_unfinished() {
                runtime.flush_btstate(true, 0).await;
            }
            storage.close_all();
            {
                let mut t = runtime.telemetry.lock().unwrap_or_else(|e| e.into_inner());
                t.status = TorrentSessionStatus::Paused;
                t.active_peers = 0;
                t.listen_port = 0;
            }
            runtime.publish_snapshot();
            return;
        }

        if let Some(err) = download_error {
            phase_cancel.cancel();
            if let Some(ah) = accept_handle {
                let _ = ah.await;
            }
            runtime.flush_btstate(true, 0).await;
            storage.close_all();
            {
                let mut t = runtime.telemetry.lock().unwrap_or_else(|e| e.into_inner());
                t.status = TorrentSessionStatus::Error;
                t.error_message = Some(encode_error_for_snapshot(&err));
                t.active_peers = 0;
                t.listen_port = 0;
            }
            runtime.publish_snapshot();
            return;
        }

        // 7. All needed pieces verified! Flush disk, delete .mhs.btstate, announce completed once.
        if !completed_announced {
            completed_announced = true;
            storage.flush_all();
            if let Some(ref sp) = state_path
                && !has_reparse_point_in_path(sp)
                && std::fs::symlink_metadata(sp).is_ok()
            {
                let _ = std::fs::remove_file(sp);
            }

            let (up_now, down_now) = {
                let t = runtime.telemetry.lock().unwrap_or_else(|e| e.into_inner());
                (t.uploaded_bytes, t.downloaded_bytes)
            };
            let completed_params = TrackerAnnounceParams {
                info_hash: &meta.info_hash_bytes,
                peer_id: &peer_id,
                listen_port,
                uploaded: up_now,
                downloaded: down_now,
                left: 0,
                event: "completed",
            };
            let (_, tr_telems) = announce_all_trackers(
                &meta,
                has_direct_or_webseed,
                &completed_params,
                &inner,
                &privacy,
            )
            .await;
            {
                let mut t = runtime.telemetry.lock().unwrap_or_else(|e| e.into_inner());
                if !tr_telems.is_empty() {
                    t.trackers = tr_telems;
                }
            }
        }
        {
            let mut t = runtime.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            t.download_speed_bps = 0.0;
            t.status = if req.keep_seeding && listen_port > 0 {
                t.is_seeding = true;
                TorrentSessionStatus::Seeding
            } else {
                t.is_seeding = false;
                TorrentSessionStatus::Completed
            };
        }
        runtime.publish_snapshot();

        // 8. Optional seeding phase bounded by ratio / duration / cancel / live NIC or config change.
        if req.keep_seeding && listen_port > 0 && !cancel.is_cancelled() {
            let seeding_started = *seed_start.get_or_insert_with(Instant::now);
            let target_ratio = if req.target_share_ratio > 0.0 {
                req.target_share_ratio
            } else {
                cfg.torrent_default_share_ratio
            };
            let max_duration = req.max_seed_duration.or_else(|| {
                let mins = if req.max_seed_minutes > 0 {
                    req.max_seed_minutes
                } else {
                    u32::try_from(cfg.torrent_default_seed_minutes).unwrap_or(0)
                };
                (mins > 0).then(|| Duration::from_secs(u64::from(mins) * 60))
            });

            while !cancel.is_cancelled() {
                let ratio = {
                    let t = runtime.telemetry.lock().unwrap_or_else(|e| e.into_inner());
                    if meta.total_size_bytes > 0 {
                        t.uploaded_bytes as f64 / meta.total_size_bytes as f64
                    } else {
                        0.0
                    }
                };
                if target_ratio > 0.0 && ratio >= target_ratio {
                    break;
                }
                if let Some(limit) = max_duration
                    && seeding_started.elapsed() >= limit
                {
                    break;
                }
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    ev = nic_rx.recv() => {
                        if should_react_to_nic_event(&ev, &cfg) {
                            need_reconfigure = true;
                            break;
                        }
                    }
                    res_cfg = config_rx.changed() => {
                        if res_cfg.is_ok() {
                            need_reconfigure = true;
                            break;
                        }
                    }
                    () = tokio::time::sleep(Duration::from_millis(100)) => {}
                }
            }
        }

        if need_reconfigure && !cancel.is_cancelled() {
            phase_cancel.cancel();
            if let Some(ah) = accept_handle {
                let _ = ah.await;
            }
            continue 'reconfigure;
        }

        // 9. Clean teardown: stop listener + inbound JoinSet, close handles, announce stopped.
        phase_cancel.cancel();
        cancel.cancel();
        if let Some(ah) = accept_handle {
            let _ = ah.await;
        }
        let (up_final, down_final) = {
            let t = runtime.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            (t.uploaded_bytes, t.downloaded_bytes)
        };
        let stopped_params = TrackerAnnounceParams {
            info_hash: &meta.info_hash_bytes,
            peer_id: &peer_id,
            listen_port,
            uploaded: up_final,
            downloaded: down_final,
            left: 0,
            event: "stopped",
        };
        let _ = announce_all_trackers(
            &meta,
            has_direct_or_webseed,
            &stopped_params,
            &inner,
            &privacy,
        )
        .await;

        storage.close_all();
        {
            let mut t = runtime.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            t.is_seeding = false;
            t.active_peers = 0;
            t.upload_speed_bps = 0.0;
            t.listen_port = 0;
            t.status = TorrentSessionStatus::Completed;
        }
        runtime.publish_snapshot();
        break 'reconfigure;
    }
}

struct MagnetResolveCtx<'a> {
    req: &'a AddTorrentRequest,
    cfg: &'a AppConfig,
    inner: &'a Arc<TorrentServiceInner>,
    privacy: &'a SwarmPrivacyPolicy,
    peer_id: &'a [u8; 20],
    listen_port: u16,
    cancel: &'a CancellationToken,
}

async fn resolve_magnet_metadata(
    meta: &mut TorrentMetadata,
    ctx: &MagnetResolveCtx<'_>,
) -> MhsResult<()> {
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    for sa in &ctx.req.direct_peers {
        if seen.insert(*sa) {
            candidates.push(*sa);
        }
    }
    for hint in &meta.direct_peer_hints {
        if let Ok(sa) = hint.trim().parse::<SocketAddr>()
            && seen.insert(sa)
        {
            candidates.push(sa);
        }
    }

    let has_direct_or_webseed = !ctx.req.direct_peers.is_empty()
        || !meta.direct_peer_hints.is_empty()
        || !meta.web_seeds.is_empty();
    let resolve_params = TrackerAnnounceParams {
        info_hash: &meta.info_hash_bytes,
        peer_id: ctx.peer_id,
        listen_port: ctx.listen_port,
        uploaded: 0,
        downloaded: 0,
        left: 0,
        event: "started",
    };
    let (tr_peers, _) = tokio::select! {
        biased;
        () = ctx.cancel.cancelled() => return Err(MhsError::Cancelled),
        res = announce_all_trackers(
            meta,
            has_direct_or_webseed,
            &resolve_params,
            ctx.inner,
            ctx.privacy,
        ) => res,
    };
    for ep in tr_peers {
        if seen.insert(ep) {
            candidates.push(ep);
        }
    }

    let blocklist = ctx.inner.blocklist_snapshot();
    let mut won_info: Option<Vec<u8>> = None;

    // Phase 1: Try explicit `direct_peers`, `x.pe` hints, and `tr=` tracker peers BEFORE touching
    // public DHT so private torrents resolved via magnet trackers/peers never leak their infohash.
    for ep in candidates {
        if ctx.cancel.is_cancelled() {
            return Err(MhsError::Cancelled);
        }
        match fetch_magnet_metadata_from_peer(ep, &meta.info_hash_bytes, ctx, &blocklist).await {
            Ok(Some(raw_info)) => {
                won_info = Some(raw_info);
                break;
            }
            Ok(None) => {}
            Err(e) => return Err(e),
        }
    }

    // Phase 2: Fall back to read-only DHT `get_peers` (suppressing `announce_peer` until metadata
    // is received and confirms `private != 1`) only if trackers and direct/x.pe peers did not yield
    // metadata.
    if won_info.is_none() && ctx.privacy.dht_enabled {
        let dht_peers = query_dht_peers(
            &meta.info_hash_bytes,
            ctx.listen_port,
            false,
            ctx.inner,
            ctx.privacy,
            ctx.cancel,
        )
        .await;
        for ep in dht_peers {
            if !seen.insert(ep) {
                continue;
            }
            if ctx.cancel.is_cancelled() {
                return Err(MhsError::Cancelled);
            }
            match fetch_magnet_metadata_from_peer(ep, &meta.info_hash_bytes, ctx, &blocklist).await
            {
                Ok(Some(raw_info)) => {
                    won_info = Some(raw_info);
                    break;
                }
                Ok(None) => {}
                Err(e) => return Err(e),
            }
        }
    }

    let Some(raw_info) = won_info else {
        return Err(MhsError::NotFound(
            "unable to resolve magnet metadata from peers, trackers, or DHT".into(),
        ));
    };
    let info_node = parse_bencode_lenient(&raw_info)?;
    populate_metadata_from_info(meta, &info_node, raw_info)?;
    validate_metadata_paths(meta)?;
    Ok(())
}

async fn run_webseed_worker(
    rt: Arc<SessionRuntime>,
    ws_url: String,
    cancel: CancellationToken,
) -> MhsResult<()> {
    let client = rt.inner.policy.http_client()?;
    let mut consecutive_failures = 0usize;
    let sequential = rt.req.sequential || rt.cfg_snapshot().torrent_sequential_default;

    let max_piece_bytes = rt.meta.piece_length.min(rt.meta.total_size_bytes.max(1)) as usize;

    while !cancel.is_cancelled() {
        if !rt.tracker.has_unfinished() {
            break;
        }
        let mem_permit = tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            res = rt
                .inner
                .piece_mem_semaphore
                .clone()
                .acquire_many_owned(piece_memory_permits(max_piece_bytes)) => {
                match res {
                    Ok(p) => p,
                    Err(_) => break,
                }
            }
        };
        let Some((p_idx, _)) =
            rt.tracker
                .claim_piece(None, sequential, rt.req.first_last_piece_priority, 0)
        else {
            drop(mem_permit);
            break;
        };

        let fetch_res = fetch_webseed_piece(&client, &ws_url, &rt.meta, p_idx, &cancel).await;
        match fetch_res {
            Ok(data) => {
                consecutive_failures = 0;
                let byte_len = data.len() as u64;
                let storage = rt.storage.clone();
                let write_res =
                    tokio::task::spawn_blocking(move || storage.write_piece(p_idx, &data)).await;
                drop(mem_permit);
                match write_res {
                    Ok(Ok(())) => {
                        rt.tracker.mark_piece_done(p_idx);
                        rt.record_downloaded_bytes(byte_len);
                        rt.throttle_bytes(byte_len, &cancel).await?;
                        rt.flush_btstate(false, 0).await;
                        rt.publish_snapshot();
                    }
                    Ok(Err(e)) => {
                        rt.tracker.release_in_flight(p_idx);
                        return Err(e);
                    }
                    Err(e) => {
                        rt.tracker.release_in_flight(p_idx);
                        return Err(MhsError::Internal(format!("disk write panicked: {e}")));
                    }
                }
            }
            Err(
                e @ (MhsError::SsrfBlocked(_) | MhsError::VpnKillSwitch(_) | MhsError::Cancelled),
            ) => {
                drop(mem_permit);
                rt.tracker.release_in_flight(p_idx);
                return Err(e);
            }
            Err(e) => {
                drop(mem_permit);
                rt.tracker.release_in_flight(p_idx);
                consecutive_failures += 1;
                if consecutive_failures >= 3 {
                    return Err(e);
                }
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Err(MhsError::Cancelled),
                    () = tokio::time::sleep(Duration::from_millis(250 * consecutive_failures as u64)) => {}
                }
            }
        }
    }
    Ok(())
}

async fn run_outbound_peer_worker(
    rt: Arc<SessionRuntime>,
    slot: usize,
    dht_done: Arc<AtomicBool>,
    active_webseeds: Arc<AtomicUsize>,
    has_trackers_or_dht: bool,
    cancel: CancellationToken,
) {
    let mut idle_since: Option<Instant> = None;
    loop {
        if cancel.is_cancelled() || !rt.tracker.has_unfinished() {
            break;
        }
        let next_peer = {
            let mut pool = rt.peer_pool.lock().unwrap_or_else(|e| e.into_inner());
            pool.queue.pop_front()
        };
        let Some(peer_ep) = next_peer else {
            let active_peers = rt
                .telemetry
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .active_peers;
            let no_sources_left = dht_done.load(Ordering::SeqCst)
                && active_peers == 0
                && active_webseeds.load(Ordering::SeqCst) == 0;
            let privacy = rt.privacy_snapshot();
            if no_sources_left {
                if rt.req.keep_seeding && privacy.inbound_listener_enabled {
                    // Seeding-capable session stays alive waiting for incoming connections.
                } else {
                    let wait_window = if has_trackers_or_dht {
                        Duration::from_millis(1200)
                    } else {
                        Duration::from_millis(150)
                    };
                    let started = *idle_since.get_or_insert_with(Instant::now);
                    if started.elapsed() >= wait_window {
                        break;
                    }
                }
            } else {
                idle_since = None;
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                () = rt.peer_notify.notified() => {}
                () = tokio::time::sleep(Duration::from_millis(75)) => {}
            }
            continue;
        };
        idle_since = None;

        let bl = rt.inner.blocklist_snapshot();
        let cfg = rt.cfg_snapshot();
        let privacy = rt.privacy_snapshot();
        let Ok(stream) = dial_peer_tcp(peer_ep, &cfg, &rt.inner.policy, &privacy, &bl).await else {
            continue;
        };
        handle_peer_stream(stream, peer_ep, true, slot, rt.clone(), cancel.clone()).await;
    }
}

async fn run_inbound_accept_loop(
    listener: TcpListener,
    rt: Arc<SessionRuntime>,
    cancel: CancellationToken,
) {
    let sem = Arc::new(Semaphore::new(24));
    let inbound_cancel = cancel.child_token();
    let mut inbound_tasks: JoinSet<()> = JoinSet::new();
    let mut nic_rx = rt.inner.policy.nic_manager().subscribe();
    let mut config_rx = rt.inner.config_tx.subscribe();
    config_rx.borrow_and_update();

    loop {
        let cfg_now = rt.cfg_snapshot();
        tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            ev = nic_rx.recv() => {
                if should_react_to_nic_event(&ev, &cfg_now) {
                    break;
                }
            }
            res_cfg = config_rx.changed() => {
                if res_cfg.is_ok() {
                    break;
                }
            }
            Some(_) = inbound_tasks.join_next(), if !inbound_tasks.is_empty() => {}
            accepted = listener.accept() => {
                let Ok((stream, remote_addr)) = accepted else {
                    break;
                };
                let bl = rt.inner.blocklist_snapshot();
                if !is_peer_ip_allowed(remote_addr.ip(), rt.inner.policy.resolver().loopback_policy(), &bl) {
                    drop(stream);
                    continue;
                }
                let Ok(permit) = sem.clone().try_acquire_owned() else {
                    drop(stream);
                    continue;
                };
                let rt_c = rt.clone();
                let cancel_c = inbound_cancel.clone();
                inbound_tasks.spawn(async move {
                    let _permit = permit;
                    handle_peer_stream(stream, remote_addr, false, 0, rt_c, cancel_c).await;
                });
            }
        }
    }

    drop(listener);
    inbound_cancel.cancel();
    while inbound_tasks.join_next().await.is_some() {}
}

async fn handle_peer_stream(
    mut stream: TcpStream,
    peer_ep: SocketAddr,
    is_outbound: bool,
    worker_slot: usize,
    rt: Arc<SessionRuntime>,
    cancel: CancellationToken,
) {
    let _ = stream.set_nodelay(true);
    let privacy = rt.privacy_snapshot();
    let our_hs = build_peer_handshake(
        &rt.meta.info_hash_bytes,
        &rt.peer_id,
        true,
        true,
        privacy.dht_enabled,
    );
    let mut peer_hs = [0u8; 68];
    let hs_deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;

    if is_outbound {
        if write_all_at(&mut stream, &our_hs, hs_deadline, &cancel)
            .await
            .is_none()
        {
            return;
        }
        if read_exact_at(&mut stream, &mut peer_hs, hs_deadline, &cancel)
            .await
            .is_none()
        {
            return;
        }
    } else {
        if read_exact_at(&mut stream, &mut peer_hs, hs_deadline, &cancel)
            .await
            .is_none()
        {
            return;
        }
        if !validate_peer_handshake(&peer_hs, &rt.meta.info_hash_bytes) {
            return;
        }
        if write_all_at(&mut stream, &our_hs, hs_deadline, &cancel)
            .await
            .is_none()
        {
            return;
        }
    }

    if !validate_peer_handshake(&peer_hs, &rt.meta.info_hash_bytes) {
        return;
    }

    let peer_supports_ext = (peer_hs[25] & 0x10) != 0;
    let peer_client = decode_peer_client_name(&peer_hs);
    let ip_str = peer_ep.ip().to_string();
    let cc = lookup_geoip_code(peer_ep.ip()).to_string();
    let badge = format_country_badge_text(&cc, Some(&ip_str));
    let ep_str = peer_ep.to_string();

    {
        let mut t = rt.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        t.active_peers += 1;
    }

    let mut peer_has = vec![false; rt.meta.piece_count];
    let mut peer_has_added_avail = false;

    let res = run_peer_wire_loop(
        &mut stream,
        peer_ep,
        &ep_str,
        &ip_str,
        &cc,
        &badge,
        &peer_client,
        peer_supports_ext,
        is_outbound,
        worker_slot,
        &mut peer_has,
        &mut peer_has_added_avail,
        &rt,
        &cancel,
    )
    .await;

    if res.is_err() && !cancel.is_cancelled() {
        // Ignore transient disconnect
    }
    if peer_has_added_avail {
        rt.tracker.remove_peer_availability(&peer_has);
    }
    {
        let mut t = rt.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        t.active_peers = t.active_peers.saturating_sub(1);
        if rt.tracker.has_unfinished() || t.is_seeding {
            t.peers.remove(&ep_str);
        }
    }
    {
        let mut pool = rt.peer_pool.lock().unwrap_or_else(|e| e.into_inner());
        if !pool.banned.contains(&peer_ep) && pool.known.len() >= MAX_TRACKED_PEERS {
            pool.known.remove(&peer_ep);
        }
    }
    rt.publish_snapshot();
}

#[allow(clippy::too_many_arguments)]
async fn run_peer_wire_loop(
    stream: &mut TcpStream,
    peer_ep: SocketAddr,
    ep_str: &str,
    ip_str: &str,
    cc: &str,
    badge: &str,
    peer_client_initial: &str,
    peer_supports_ext: bool,
    is_outbound: bool,
    worker_slot: usize,
    peer_has: &mut [bool],
    peer_has_added_avail: &mut bool,
    rt: &Arc<SessionRuntime>,
    cancel: &CancellationToken,
) -> MhsResult<()> {
    let listen_port = rt
        .telemetry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .listen_port;
    let privacy = rt.privacy_snapshot();
    let sequential = rt.req.sequential || rt.cfg_snapshot().torrent_sequential_default;
    let first_last = rt.req.first_last_piece_priority;

    let (mut rx, mut tx) = stream.split();
    if peer_supports_ext {
        let ext_hs = build_extended_handshake_packet(
            listen_port,
            rt.meta.raw_info_bytes.len(),
            privacy.pex_enabled,
        );
        write_wire_all(&mut tx, &ext_hs, cancel).await?;
    }

    let done_snap = rt.tracker.done_snapshot();
    if let Some(bf) = build_bitfield_packet(rt.meta.piece_count, &done_snap) {
        write_wire_all(&mut tx, &bf, cancel).await?;
    }

    // Unchoke eagerly so inbound & tit-for-tat requests flow immediately.
    write_wire_all(&mut tx, &frame_wire_message(1, None, &[]), cancel).await?;

    let mut peer_client = peer_client_initial.to_string();
    let mut peer_ut_metadata_id: u8 = 0;
    let mut peer_choking = true;
    let mut we_are_interested = false;
    let mut peer_down_bytes = 0u64;
    let mut peer_up_bytes = 0u64;
    let mut peer_info_received = false;
    let mut peer_have_count: usize = 0;
    let total_pieces = peer_has.len();
    let mut last_up_emit: Option<Instant> = None;

    let max_piece_bytes = rt.meta.piece_length.min(rt.meta.total_size_bytes.max(1)) as usize;
    let mut claimed_piece: Option<usize> = None;
    let mut claimed_endgame = false;
    let mut piece_size = 0usize;
    let mut block_count = 0usize;
    let mut piece_buf: Vec<u8> = Vec::new();
    let mut piece_mem_permit: Option<(OwnedSemaphorePermit, usize)> = None;
    let mut block_requested: Vec<bool> = Vec::new();
    let mut block_received: Vec<bool> = Vec::new();
    let mut blocks_done = 0usize;
    let mut outstanding_blocks = 0usize;

    if is_outbound && rt.tracker.has_unfinished() {
        we_are_interested = true;
        write_wire_all(&mut tx, &frame_wire_message(2, None, &[]), cancel).await?;
    }

    let mut have_rx = rt.tracker.have_tx.subscribe();
    let mut cancel_rx = rt.tracker.cancel_tx.subscribe();
    let mut keepalive_tick = tokio::time::interval(Duration::from_secs(60));
    keepalive_tick.tick().await;

    let mut rx_buf: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut last_rx = tokio::time::Instant::now();

    let emit_peer = |client: &str, down: u64, up: u64, choking: bool, have_cnt: usize| {
        let pct = if total_pieces == 0 {
            0.0
        } else {
            have_cnt as f64 * 100.0 / total_pieces as f64
        };
        rt.upsert_peer_telemetry(TorrentPeerTelemetry {
            endpoint: ep_str.to_string(),
            ip: ip_str.to_string(),
            country_code: cc.to_string(),
            country_badge: badge.to_string(),
            client_name: client.to_string(),
            direction: if is_outbound { "Out" } else { "In" }.to_string(),
            flags: format!(
                "{}{}",
                if choking { "c" } else { "D" },
                if peer_supports_ext { "E" } else { "" }
            ),
            downloaded_bytes: down,
            uploaded_bytes: up,
            progress_percent: pct,
        });
    };
    emit_peer(&peer_client, 0, 0, peer_choking, peer_have_count);

    let result = 'wire: loop {
        // Parse all complete length-prefixed wire frames currently buffered in `rx_buf`
        // before awaiting more bytes inside `tokio::select!` (100% cancel-safe).
        let mut rx_pos = 0usize;
        let mut parse_err: Option<MhsError> = None;
        let mut graceful_exit = false;
        while !cancel.is_cancelled() {
            match parse_next_wire_frame(&rx_buf[rx_pos..]) {
                Ok(Some((consumed, frame))) => {
                    rx_pos += consumed;
                    let WireFrame::Message {
                        id: msg_id,
                        payload,
                    } = frame
                    else {
                        continue;
                    };
                    match msg_id {
                        0 => {
                            peer_choking = true;
                            if let Some(p_idx) = claimed_piece.take() {
                                rt.tracker.release_in_flight(p_idx);
                            }
                            drop(std::mem::take(&mut piece_buf));
                            drop(piece_mem_permit.take());
                            emit_peer(
                                &peer_client,
                                peer_down_bytes,
                                peer_up_bytes,
                                peer_choking,
                                peer_have_count,
                            );
                        }
                        1 => {
                            peer_choking = false;
                            emit_peer(
                                &peer_client,
                                peer_down_bytes,
                                peer_up_bytes,
                                peer_choking,
                                peer_have_count,
                            );
                        }
                        2 => {
                            if let Err(e) =
                                write_wire_all(&mut tx, &frame_wire_message(1, None, &[]), cancel)
                                    .await
                            {
                                parse_err = Some(e);
                                break;
                            }
                        }
                        4 if payload.len() >= 4 => {
                            let p = u32::from_be_bytes(payload[0..4].try_into().unwrap()) as usize;
                            if p < peer_has.len() {
                                if !peer_has[p] {
                                    peer_has[p] = true;
                                    peer_have_count += 1;
                                    rt.tracker.increment_availability(p);
                                }
                                peer_info_received = true;
                                if !we_are_interested
                                    && rt.tracker.has_any_needed_for_peer(peer_has)
                                {
                                    we_are_interested = true;
                                    if let Err(e) = write_wire_all(
                                        &mut tx,
                                        &frame_wire_message(2, None, &[]),
                                        cancel,
                                    )
                                    .await
                                    {
                                        parse_err = Some(e);
                                        break;
                                    }
                                }
                            }
                        }
                        5 => {
                            if *peer_has_added_avail {
                                rt.tracker.remove_peer_availability(peer_has);
                                peer_has.fill(false);
                            }
                            peer_have_count = 0;
                            for (p, slot) in peer_has.iter_mut().enumerate() {
                                let byte_idx = p >> 3;
                                if byte_idx < payload.len()
                                    && ((payload[byte_idx] >> (7 - (p & 7))) & 1) != 0
                                {
                                    *slot = true;
                                    peer_have_count += 1;
                                }
                            }
                            rt.tracker.add_peer_availability(peer_has);
                            *peer_has_added_avail = true;
                            peer_info_received = true;
                            let want = rt.tracker.has_any_needed_for_peer(peer_has);
                            if want != we_are_interested {
                                we_are_interested = want;
                                let id = if want { 2 } else { 3 };
                                if let Err(e) = write_wire_all(
                                    &mut tx,
                                    &frame_wire_message(id, None, &[]),
                                    cancel,
                                )
                                .await
                                {
                                    parse_err = Some(e);
                                    break;
                                }
                            }
                            emit_peer(
                                &peer_client,
                                peer_down_bytes,
                                peer_up_bytes,
                                peer_choking,
                                peer_have_count,
                            );
                        }
                        6 if payload.len() >= 12 => {
                            let req_p =
                                u32::from_be_bytes(payload[0..4].try_into().unwrap()) as usize;
                            let req_begin =
                                u32::from_be_bytes(payload[4..8].try_into().unwrap()) as usize;
                            let req_len =
                                u32::from_be_bytes(payload[8..12].try_into().unwrap()) as usize;
                            if req_p < rt.meta.piece_count
                                && req_len > 0
                                && req_len <= MAX_REQUEST_BLOCK_SIZE
                                && rt.tracker.is_done(req_p)
                            {
                                let storage = rt.storage.clone();
                                let slice_opt = tokio::task::spawn_blocking(move || {
                                    storage.read_slice(req_p, req_begin, req_len)
                                })
                                .await
                                .ok()
                                .and_then(|r| r.ok())
                                .flatten();
                                if let Some(slice) = slice_opt {
                                    let msg_len = (9 + slice.len()) as u32;
                                    let mut frame = Vec::with_capacity(13 + slice.len());
                                    frame.extend_from_slice(&msg_len.to_be_bytes());
                                    frame.push(7);
                                    frame.extend_from_slice(&(req_p as u32).to_be_bytes());
                                    frame.extend_from_slice(&(req_begin as u32).to_be_bytes());
                                    frame.extend_from_slice(&slice);
                                    if let Err(e) = write_wire_all(&mut tx, &frame, cancel).await {
                                        parse_err = Some(e);
                                        break;
                                    }
                                    if let Err(e) =
                                        rt.throttle_bytes(slice.len() as u64, cancel).await
                                    {
                                        parse_err = Some(e);
                                        break;
                                    }
                                    peer_up_bytes =
                                        peer_up_bytes.saturating_add(slice.len() as u64);
                                    rt.record_uploaded_bytes(slice.len() as u64);
                                    let now = Instant::now();
                                    if last_up_emit.is_none_or(|prev| {
                                        now.saturating_duration_since(prev)
                                            >= Duration::from_millis(250)
                                    }) {
                                        last_up_emit = Some(now);
                                        emit_peer(
                                            &peer_client,
                                            peer_down_bytes,
                                            peer_up_bytes,
                                            peer_choking,
                                            peer_have_count,
                                        );
                                    }
                                }
                            }
                        }
                        7 if payload.len() > 8 => {
                            let p_idx =
                                u32::from_be_bytes(payload[0..4].try_into().unwrap()) as usize;
                            let begin =
                                u32::from_be_bytes(payload[4..8].try_into().unwrap()) as usize;
                            let blk_data = &payload[8..];
                            outstanding_blocks = outstanding_blocks.saturating_sub(1);

                            if claimed_piece == Some(p_idx)
                                && begin.is_multiple_of(BLOCK_SIZE)
                                && begin.saturating_add(blk_data.len()) <= piece_size
                            {
                                let b_idx = begin / BLOCK_SIZE;
                                let expected_len = BLOCK_SIZE.min(piece_size - begin);
                                if b_idx < block_count
                                    && blk_data.len() == expected_len
                                    && !block_received[b_idx]
                                {
                                    piece_buf[begin..begin + expected_len]
                                        .copy_from_slice(blk_data);
                                    block_received[b_idx] = true;
                                    blocks_done += 1;
                                    peer_down_bytes =
                                        peer_down_bytes.saturating_add(expected_len as u64);
                                    rt.record_downloaded_bytes(expected_len as u64);
                                    if let Err(e) =
                                        rt.throttle_bytes(expected_len as u64, cancel).await
                                    {
                                        parse_err = Some(e);
                                        break;
                                    }

                                    if blocks_done >= block_count {
                                        claimed_piece = None;
                                        let completed = std::mem::take(&mut piece_buf);
                                        let rt_bg = Arc::clone(rt);
                                        match tokio::task::spawn_blocking(move || {
                                            if !verify_piece_sha1(&rt_bg.meta, p_idx, &completed) {
                                                return Ok::<(bool, Vec<u8>), MhsError>((
                                                    false, completed,
                                                ));
                                            }
                                            rt_bg.storage.write_piece(p_idx, &completed)?;
                                            Ok((true, completed))
                                        })
                                        .await
                                        {
                                            Ok(Ok((true, returned_buf))) => {
                                                piece_buf = returned_buf;
                                                rt.tracker.mark_piece_done(p_idx);
                                                rt.flush_btstate(false, 0).await;
                                                rt.publish_snapshot();
                                                emit_peer(
                                                    &peer_client,
                                                    peer_down_bytes,
                                                    peer_up_bytes,
                                                    peer_choking,
                                                    peer_have_count,
                                                );
                                            }
                                            Ok(Ok((false, _))) => {
                                                drop(std::mem::take(&mut piece_buf));
                                                drop(piece_mem_permit.take());
                                                rt.tracker.release_in_flight(p_idx);
                                                rt.ban_peer(peer_ep);
                                                graceful_exit = true;
                                                break;
                                            }
                                            Ok(Err(e)) => {
                                                drop(std::mem::take(&mut piece_buf));
                                                drop(piece_mem_permit.take());
                                                rt.tracker.release_in_flight(p_idx);
                                                parse_err = Some(e);
                                                break;
                                            }
                                            Err(e) => {
                                                drop(std::mem::take(&mut piece_buf));
                                                drop(piece_mem_permit.take());
                                                rt.tracker.release_in_flight(p_idx);
                                                parse_err = Some(MhsError::Internal(format!(
                                                    "disk write panicked: {e}"
                                                )));
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        14 => {
                            if *peer_has_added_avail {
                                rt.tracker.remove_peer_availability(peer_has);
                            }
                            peer_has.fill(true);
                            peer_have_count = peer_has.len();
                            rt.tracker.add_peer_availability(peer_has);
                            *peer_has_added_avail = true;
                            peer_info_received = true;
                            let want = rt.tracker.has_any_needed_for_peer(peer_has);
                            if want != we_are_interested {
                                we_are_interested = want;
                                let id = if want { 2 } else { 3 };
                                if let Err(e) = write_wire_all(
                                    &mut tx,
                                    &frame_wire_message(id, None, &[]),
                                    cancel,
                                )
                                .await
                                {
                                    parse_err = Some(e);
                                    break;
                                }
                            }
                            emit_peer(
                                &peer_client,
                                peer_down_bytes,
                                peer_up_bytes,
                                peer_choking,
                                peer_have_count,
                            );
                        }
                        15 => {
                            peer_info_received = true;
                            if we_are_interested {
                                we_are_interested = false;
                                if let Err(e) = write_wire_all(
                                    &mut tx,
                                    &frame_wire_message(3, None, &[]),
                                    cancel,
                                )
                                .await
                                {
                                    parse_err = Some(e);
                                    break;
                                }
                            }
                        }
                        16 if payload.len() >= 12 => {
                            let rej_p =
                                u32::from_be_bytes(payload[0..4].try_into().unwrap()) as usize;
                            let rej_begin =
                                u32::from_be_bytes(payload[4..8].try_into().unwrap()) as usize;
                            outstanding_blocks = outstanding_blocks.saturating_sub(1);
                            if claimed_piece == Some(rej_p) && rej_begin.is_multiple_of(BLOCK_SIZE)
                            {
                                let b_idx = rej_begin / BLOCK_SIZE;
                                if b_idx < block_requested.len() {
                                    block_requested[b_idx] = false;
                                }
                            }
                        }
                        20 if !payload.is_empty() => {
                            let ext_id = payload[0];
                            let rest = &payload[1..];
                            if ext_id == 0 {
                                if let Ok((d, _)) = parse_bencode_lenient_prefix(rest) {
                                    if let Some(v) = d
                                        .dict_get_str("v")
                                        .and_then(BencodeNode::as_str_lossy)
                                        .map(|s| sanitize_peer_client_name(&s))
                                        .filter(|s| !s.is_empty())
                                    {
                                        peer_client = v;
                                    }
                                    if let Some(m) = d.dict_get_str("m")
                                        && let Some(ut) = m
                                            .dict_get_str("ut_metadata")
                                            .and_then(BencodeNode::as_int)
                                        && let Ok(ut_u8) = u8::try_from(ut)
                                    {
                                        peer_ut_metadata_id = ut_u8;
                                    }
                                }
                            } else if ext_id == 1 && rt.privacy_snapshot().pex_enabled {
                                // BEP-11 ut_pex strictly disabled on BEP-27 private torrents!
                                if let Ok((pex, _)) = parse_bencode_lenient_prefix(rest) {
                                    let bl = rt.inner.blocklist_snapshot();
                                    let loopback_policy =
                                        rt.inner.policy.resolver().loopback_policy();
                                    let mut pex_peers = Vec::new();
                                    if let Some(add4) =
                                        pex.dict_get_str("added").and_then(BencodeNode::as_bytes)
                                    {
                                        parse_compact_ipv4_peers(
                                            add4,
                                            loopback_policy,
                                            &bl,
                                            &mut pex_peers,
                                        );
                                    }
                                    if let Some(add6) =
                                        pex.dict_get_str("added6").and_then(BencodeNode::as_bytes)
                                    {
                                        parse_compact_ipv6_peers(
                                            add6,
                                            loopback_policy,
                                            &bl,
                                            &mut pex_peers,
                                        );
                                    }
                                    for ep in pex_peers {
                                        rt.push_peer(ep, "pex");
                                    }
                                }
                            } else if ext_id == 2
                                && peer_ut_metadata_id > 0
                                && !rt.meta.raw_info_bytes.is_empty()
                                && let Ok((req_d, _)) = parse_bencode_lenient_prefix(rest)
                                && req_d.dict_get_str("msg_type").and_then(BencodeNode::as_int)
                                    == Some(0)
                                && let Some(p_i64) =
                                    req_d.dict_get_str("piece").and_then(BencodeNode::as_int)
                            {
                                let pkt = build_ut_metadata_response_packet(
                                    peer_ut_metadata_id,
                                    p_i64,
                                    &rt.meta.raw_info_bytes,
                                );
                                if let Err(e) = write_wire_all(&mut tx, &pkt, cancel).await {
                                    parse_err = Some(e);
                                    break;
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    parse_err = Some(e);
                    break;
                }
            }
        }
        if rx_pos > 0 {
            rx_buf.drain(..rx_pos);
            if rx_buf.is_empty() && rx_buf.capacity() > 256 * 1024 {
                rx_buf.shrink_to(64 * 1024);
            }
        }
        if let Some(e) = parse_err {
            break 'wire Err(e);
        }
        if graceful_exit || cancel.is_cancelled() || (is_outbound && !rt.tracker.has_unfinished()) {
            break 'wire Ok(());
        }

        // Claim and pipeline block requests when unchoked and peer has advertised pieces.
        if !peer_choking && peer_info_received && rt.tracker.has_unfinished() {
            if claimed_piece.is_none() {
                if rt.tracker.has_any_needed_for_peer(peer_has) {
                    let need_permit = piece_mem_permit
                        .as_ref()
                        .is_none_or(|(_, covered)| *covered < max_piece_bytes);
                    if need_permit {
                        drop(std::mem::take(&mut piece_buf));
                        drop(piece_mem_permit.take());
                        let permits = piece_memory_permits(max_piece_bytes);
                        let permit = tokio::select! {
                            biased;
                            () = cancel.cancelled() => break 'wire Ok(()),
                            res = rt.inner.piece_mem_semaphore.clone().acquire_many_owned(permits) => {
                                match res {
                                    Ok(p) => p,
                                    Err(_) => break 'wire Ok(()),
                                }
                            }
                        };
                        piece_mem_permit = Some((permit, max_piece_bytes));
                    }

                    if let Some((p_idx, is_endgame)) = rt.tracker.claim_piece(
                        Some(peer_has),
                        sequential,
                        first_last,
                        usize::from(peer_ep.port()).wrapping_add(worker_slot),
                    ) {
                        let p_sz = rt.storage.piece_size(p_idx);
                        if p_sz > 0 {
                            claimed_piece = Some(p_idx);
                            claimed_endgame = is_endgame;
                            piece_size = p_sz;
                            block_count = p_sz.div_ceil(BLOCK_SIZE);
                            piece_buf.resize(p_sz, 0);
                            block_requested.clear();
                            block_requested.resize(block_count, false);
                            block_received.clear();
                            block_received.resize(block_count, false);
                            blocks_done = 0;
                            outstanding_blocks = 0;
                        } else {
                            rt.tracker.release_in_flight(p_idx);
                            drop(std::mem::take(&mut piece_buf));
                            drop(piece_mem_permit.take());
                        }
                    } else {
                        drop(std::mem::take(&mut piece_buf));
                        drop(piece_mem_permit.take());
                        let want = rt.tracker.has_any_needed_for_peer(peer_has);
                        if want != we_are_interested {
                            we_are_interested = want;
                            let id = if want { 2 } else { 3 };
                            write_wire_all(&mut tx, &frame_wire_message(id, None, &[]), cancel)
                                .await?;
                        }
                    }
                } else {
                    drop(std::mem::take(&mut piece_buf));
                    drop(piece_mem_permit.take());
                    if we_are_interested {
                        we_are_interested = false;
                        write_wire_all(&mut tx, &frame_wire_message(3, None, &[]), cancel).await?;
                    }
                }
            }

            if let Some(p_idx) = claimed_piece {
                let mut req_batch = [0u8; MAX_PIPELINE_BLOCKS * 17];
                let mut batch_len = 0usize;
                for b_idx in 0..block_count {
                    if outstanding_blocks >= MAX_PIPELINE_BLOCKS || batch_len + 17 > req_batch.len()
                    {
                        break;
                    }
                    if block_received[b_idx] || block_requested[b_idx] {
                        continue;
                    }
                    let blk_off = b_idx * BLOCK_SIZE;
                    let blk_len = BLOCK_SIZE.min(piece_size - blk_off);
                    let slot = &mut req_batch[batch_len..batch_len + 17];
                    slot[0..4].copy_from_slice(&13u32.to_be_bytes());
                    slot[4] = 6;
                    slot[5..9].copy_from_slice(&(p_idx as u32).to_be_bytes());
                    slot[9..13].copy_from_slice(&(blk_off as u32).to_be_bytes());
                    slot[13..17].copy_from_slice(&(blk_len as u32).to_be_bytes());
                    batch_len += 17;
                    block_requested[b_idx] = true;
                    outstanding_blocks += 1;
                }
                if batch_len > 0 {
                    write_wire_all(&mut tx, &req_batch[..batch_len], cancel).await?;
                }
            }
        } else if claimed_piece.is_none() && piece_mem_permit.is_some() {
            drop(std::mem::take(&mut piece_buf));
            drop(piece_mem_permit.take());
        }

        let avail = (MAX_WIRE_MESSAGE_BYTES + 4).saturating_sub(rx_buf.len());
        if avail == 0 {
            break 'wire Err(MhsError::ArchiveUnsafe(
                "wire receive buffer reached max bound without complete frame".into(),
            ));
        }

        let mut limited = (&mut rx).take(avail as u64);
        tokio::select! {
            biased;
            () = cancel.cancelled() => break 'wire Ok(()),
            () = tokio::time::sleep_until(last_rx + WIRE_IO_TIMEOUT) => {
                break 'wire Err(MhsError::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "wire read timeout",
                )));
            }
            _ = keepalive_tick.tick() => {
                write_wire_all(&mut tx, &[0u8; 4], cancel).await?;
            }
            Ok(have_p) = have_rx.recv() => {
                let mut payload = [0u8; 4];
                payload.copy_from_slice(&(have_p as u32).to_be_bytes());
                write_wire_all(&mut tx, &frame_wire_message(4, None, &payload), cancel).await?;
            }
            Ok(finished_p) = cancel_rx.recv() => {
                if claimed_piece == Some(finished_p) {
                    if claimed_endgame {
                        for b_idx in 0..block_count {
                            if block_requested[b_idx] && !block_received[b_idx] {
                                let blk_off = b_idx * BLOCK_SIZE;
                                let blk_len = BLOCK_SIZE.min(piece_size - blk_off);
                                let mut c_payload = [0u8; 12];
                                c_payload[0..4].copy_from_slice(&(finished_p as u32).to_be_bytes());
                                c_payload[4..8].copy_from_slice(&(blk_off as u32).to_be_bytes());
                                c_payload[8..12].copy_from_slice(&(blk_len as u32).to_be_bytes());
                                let _ = write_wire_all(
                                    &mut tx,
                                    &frame_wire_message(8, None, &c_payload),
                                    cancel,
                                )
                                .await;
                            }
                        }
                    }
                    claimed_piece = None;
                    drop(std::mem::take(&mut piece_buf));
                    drop(piece_mem_permit.take());
                }
            }
            read_res = limited.read_buf(&mut rx_buf) => {
                match read_res {
                    Ok(0) => break 'wire Ok(()),
                    Ok(_) => {
                        last_rx = tokio::time::Instant::now();
                    }
                    Err(e) => break 'wire Err(MhsError::Io(e)),
                }
            }
        }
    };

    if let Some(p_idx) = claimed_piece {
        rt.tracker.release_in_flight(p_idx);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_peer_client_name_strips_controls_and_truncates_to_128_bytes() {
        let dirty = "  qBittorrent\r\n\x00\x07\x1b[31m/5.0\u{0085}  ";
        let clean = sanitize_peer_client_name(dirty);
        assert_eq!(clean, "qBittorrent[31m/5.0");
        assert!(clean.len() <= MAX_PEER_CLIENT_NAME_BYTES);

        let long_ascii = "A".repeat(512);
        assert_eq!(
            sanitize_peer_client_name(&long_ascii).len(),
            MAX_PEER_CLIENT_NAME_BYTES
        );

        // 3-byte UTF-8 chars: 43 * 3 = 129 bytes -> must truncate cleanly at 42 * 3 = 126 bytes
        let long_utf8 = "\u{2603}".repeat(60);
        let trunc = sanitize_peer_client_name(&long_utf8);
        assert_eq!(trunc.len(), 126);
        assert!(trunc.len() <= MAX_PEER_CLIENT_NAME_BYTES);
    }

    #[test]
    fn piece_memory_permits_clamps_to_global_64_mib_budget() {
        assert_eq!(piece_memory_permits(0), 1);
        assert_eq!(piece_memory_permits(262_144), 262_144);
        assert_eq!(
            piece_memory_permits(MAX_GLOBAL_PIECE_MEMORY_BYTES),
            MAX_GLOBAL_PIECE_MEMORY_BYTES as u32
        );
        assert_eq!(
            piece_memory_permits(MAX_GLOBAL_PIECE_MEMORY_BYTES * 4),
            MAX_GLOBAL_PIECE_MEMORY_BYTES as u32
        );
    }
}
