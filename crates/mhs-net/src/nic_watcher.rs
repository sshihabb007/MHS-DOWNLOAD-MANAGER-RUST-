use std::ffi::{CStr, c_void};
use std::future::Future;
use std::mem::size_of;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::windows::io::AsRawSocket;
use std::pin::Pin;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use mhs_core::error::{MhsError, MhsResult};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::{TcpSocket, TcpStream};
use tokio::sync::{Notify, broadcast};
use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, HANDLE, NO_ERROR};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    CancelMibChangeNotify2, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
    GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, IF_TYPE_SOFTWARE_LOOPBACK,
    IP_ADAPTER_ADDRESSES_LH, MIB_IPINTERFACE_ROW, MIB_NOTIFICATION_TYPE, NotifyIpInterfaceChange,
};
use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows_sys::Win32::Networking::WinSock::{
    AF_INET, AF_INET6, AF_UNSPEC, IP_UNICAST_IF, IPPROTO_IP, IPPROTO_IPV6, IPV6_UNICAST_IF,
    SOCKADDR_IN, SOCKADDR_IN6, setsockopt,
};

const NETWORK_RESTORE_DEBOUNCE: Duration = Duration::from_millis(1500);
const NO_WATCHER_CACHE_TTL: Duration = Duration::from_millis(500);
const MAX_ADAPTER_BUF_BYTES: usize = 16 * 1024 * 1024;

/// Target IP address family for VPN NIC binding and socket creation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IpFamily {
    V4,
    V6,
}

impl IpFamily {
    /// Returns the [`IpFamily`] for an [`IpAddr`].
    pub fn from_addr(addr: IpAddr) -> Self {
        match addr {
            IpAddr::V4(_) => Self::V4,
            IpAddr::V6(_) => Self::V6,
        }
    }

    /// Returns the [`IpFamily`] for a [`SocketAddr`].
    pub fn from_socket_addr(addr: SocketAddr) -> Self {
        Self::from_addr(addr.ip())
    }
}

/// Snapshot of a Windows network interface discovered via `GetAdaptersAddresses`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkAdapterInfo {
    pub adapter_id: String,
    pub name: String,
    pub description: String,
    pub if_index_v4: u32,
    pub if_index_v6: u32,
    pub is_up: bool,
    pub is_loopback: bool,
    pub ipv4_addrs: Vec<Ipv4Addr>,
    pub ipv6_addrs: Vec<Ipv6Addr>,
}

impl NetworkAdapterInfo {
    /// Case-insensitive match against `name`, `adapter_id`, or `description`.
    pub fn matches_target(&self, wanted: &str) -> bool {
        let w = wanted.trim();
        !w.is_empty()
            && (self.name.eq_ignore_ascii_case(w)
                || self.adapter_id.eq_ignore_ascii_case(w)
                || self.description.eq_ignore_ascii_case(w))
    }

    /// Formats the adapter entry matching `ShihabNetworkAdapterChoice.ToString()`.
    pub fn display_label(&self) -> String {
        if self.adapter_id.is_empty() {
            return "Any / System Default".to_string();
        }
        let ip_text = self
            .ipv4_addrs
            .first()
            .map(ToString::to_string)
            .or_else(|| self.ipv6_addrs.first().map(ToString::to_string))
            .unwrap_or_else(|| "Disconnected".to_string());
        let status = if self.is_up && (!self.ipv4_addrs.is_empty() || !self.ipv6_addrs.is_empty()) {
            "UP"
        } else {
            "DOWN"
        };
        format!("{} ({}) [{}]", self.name, ip_text, status)
    }
}

/// Resolved local addresses and interface indices for an active bound VPN/network adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedNicBinding {
    pub adapter_name: String,
    pub adapter_id: String,
    pub ipv4: Option<Ipv4Addr>,
    pub ipv6: Option<Ipv6Addr>,
    pub if_index_v4: u32,
    pub if_index_v6: u32,
}

impl ResolvedNicBinding {
    /// Returns whether this binding has both a local IP and valid interface index for `family`.
    pub fn supports_family(&self, family: IpFamily) -> bool {
        match family {
            IpFamily::V4 => self.ipv4.is_some() && self.if_index_v4 > 0,
            IpFamily::V6 => self.ipv6.is_some() && self.if_index_v6 > 0,
        }
    }

    /// Returns the local IP address for `family` or fails closed with [`MhsError::VpnKillSwitch`].
    pub fn local_ip_for(&self, family: IpFamily) -> MhsResult<IpAddr> {
        match family {
            IpFamily::V4 => self
                .ipv4
                .filter(|_| self.if_index_v4 > 0)
                .map(IpAddr::V4)
                .ok_or_else(|| {
                    MhsError::VpnKillSwitch(format!(
                        "bound network adapter '{}' has no active IPv4 address or interface index",
                        self.adapter_name
                    ))
                }),
            IpFamily::V6 => self
                .ipv6
                .filter(|_| self.if_index_v6 > 0)
                .map(IpAddr::V6)
                .ok_or_else(|| {
                    MhsError::VpnKillSwitch(format!(
                        "bound network adapter '{}' has no active IPv6 address or interface index",
                        self.adapter_name
                    ))
                }),
        }
    }

    /// Returns the Win32 interface index for `family` or fails closed with [`MhsError::VpnKillSwitch`].
    pub fn if_index_for(&self, family: IpFamily) -> MhsResult<u32> {
        match family {
            IpFamily::V4 if self.ipv4.is_some() && self.if_index_v4 > 0 => Ok(self.if_index_v4),
            IpFamily::V6 if self.ipv6.is_some() && self.if_index_v6 > 0 => Ok(self.if_index_v6),
            IpFamily::V4 => Err(MhsError::VpnKillSwitch(format!(
                "bound network adapter '{}' lacks an active IPv4 interface",
                self.adapter_name
            ))),
            IpFamily::V6 => Err(MhsError::VpnKillSwitch(format!(
                "bound network adapter '{}' lacks an active IPv6 interface",
                self.adapter_name
            ))),
        }
    }

    /// Returns the preferred primary local IP (`IPv4` first, then `IPv6`).
    pub fn primary_ip(&self) -> Option<IpAddr> {
        self.ipv4.map(IpAddr::V4).or(self.ipv6.map(IpAddr::V6))
    }
}

/// Broadcast events emitted on network/adapter transitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkEvent {
    AdapterChanged { epoch: u64 },
    VpnKillSwitchTripped { adapter: String, reason: String },
    NetworkRestored { epoch: u64 },
}

/// Abstraction over OS network adapter enumeration for production Win32 and deterministic tests.
pub trait AdapterSource: Send + Sync {
    fn list_adapters(&self) -> MhsResult<Vec<NetworkAdapterInfo>>;
}

/// Production Win32 adapter source powered by `iphlpapi!GetAdaptersAddresses`.
#[derive(Debug, Default, Clone, Copy)]
pub struct Win32AdapterSource;

impl Win32AdapterSource {
    /// Creates a new Win32 adapter source.
    pub fn new() -> Self {
        Self
    }
}

impl AdapterSource for Win32AdapterSource {
    fn list_adapters(&self) -> MhsResult<Vec<NetworkAdapterInfo>> {
        enumerate_win32_adapters()
    }
}

/// Returns `true` when `raw` represents `"Any"` / `"Any / System Default"` / empty binding.
pub fn is_any_adapter_spec(raw: &str) -> bool {
    let w = raw.trim();
    w.is_empty()
        || w.eq_ignore_ascii_case("Any")
        || w.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("Any "))
}

static BOUND_SOCKET_BIND_COUNT: AtomicU64 = AtomicU64::new(0);

/// Returns the cumulative count of sockets bound via [`bind_socket_to_nic`].
pub fn bound_socket_bind_count() -> u64 {
    BOUND_SOCKET_BIND_COUNT.load(Ordering::Relaxed)
}

/// Binds a `socket2::Socket` strictly to `binding` at `port` (`0` for ephemeral) using BOTH Windows
/// `IP_UNICAST_IF`/`IPV6_UNICAST_IF` and `socket.bind((local_ip, port))`, incrementing
/// [`bound_socket_bind_count`]. Returns `MhsError::Io` when an explicit `port > 0` collides
/// (`AddrInUse`), and fails closed with [`MhsError::VpnKillSwitch`] on adapter/family/socket failures.
pub fn bind_socket_to_nic_with_port(
    socket: &Socket,
    binding: &ResolvedNicBinding,
    target_family: IpFamily,
    port: u16,
) -> MhsResult<()> {
    let local_ip = binding.local_ip_for(target_family)?;
    let if_index = binding.if_index_for(target_family)?;
    let raw_sock = socket.as_raw_socket() as usize;

    match target_family {
        IpFamily::V4 => {
            // Win32 `IP_UNICAST_IF` takes the 32-bit interface index in network byte order (`to_be()`).
            let idx_be = if_index.to_be();
            // SAFETY: `raw_sock` is a live AF_INET socket and `idx_be` is a valid 4-byte `u32`.
            let rc = unsafe {
                setsockopt(
                    raw_sock,
                    IPPROTO_IP,
                    IP_UNICAST_IF,
                    (&idx_be as *const u32).cast::<u8>(),
                    size_of::<u32>() as i32,
                )
            };
            if rc != 0 {
                return Err(MhsError::VpnKillSwitch(format!(
                    "setsockopt(IP_UNICAST_IF) failed for adapter '{}': {}",
                    binding.adapter_name,
                    std::io::Error::last_os_error()
                )));
            }
        }
        IpFamily::V6 => {
            // MSDN `IPV6_UNICAST_IF` takes the 32-bit interface index in host byte order on Windows.
            let idx_host = if_index;
            // SAFETY: `raw_sock` is a live AF_INET6 socket and `idx_host` is a valid 4-byte `u32`.
            let rc = unsafe {
                setsockopt(
                    raw_sock,
                    IPPROTO_IPV6,
                    IPV6_UNICAST_IF,
                    (&idx_host as *const u32).cast::<u8>(),
                    size_of::<u32>() as i32,
                )
            };
            if rc != 0 {
                return Err(MhsError::VpnKillSwitch(format!(
                    "setsockopt(IPV6_UNICAST_IF) failed for adapter '{}': {}",
                    binding.adapter_name,
                    std::io::Error::last_os_error()
                )));
            }
        }
    }

    socket
        .bind(&SocketAddr::new(local_ip, port).into())
        .map_err(|e| {
            if port > 0 && e.kind() == std::io::ErrorKind::AddrInUse {
                MhsError::Io(e)
            } else {
                MhsError::VpnKillSwitch(format!(
                    "socket bind to '{}' ({local_ip}:{port}) failed: {e}",
                    binding.adapter_name
                ))
            }
        })?;
    BOUND_SOCKET_BIND_COUNT.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

/// Binds a `socket2::Socket` strictly to `binding` using BOTH Windows `IP_UNICAST_IF`/`IPV6_UNICAST_IF`
/// and `socket.bind(local_ip)`, failing closed with [`MhsError::VpnKillSwitch`] on family mismatch.
pub fn bind_socket_to_nic(
    socket: &Socket,
    binding: &ResolvedNicBinding,
    target_family: IpFamily,
) -> MhsResult<()> {
    bind_socket_to_nic_with_port(socket, binding, target_family, 0)
}

/// Convenience helper binding an IPv4 `socket2::Socket` via [`bind_socket_to_nic`].
pub fn bind_socket_to_ipv4(socket: &Socket, binding: &ResolvedNicBinding) -> MhsResult<()> {
    bind_socket_to_nic(socket, binding, IpFamily::V4)
}

/// Opens a non-inheritable (`WSA_FLAG_NO_HANDLE_INHERIT`) async TCP connection across `addrs`,
/// enforcing `binding` (`IP_UNICAST_IF`/`IPV6_UNICAST_IF` + `bind`) when present.
pub async fn dial_tcp_bound(
    addrs: &[SocketAddr],
    binding: Option<&ResolvedNicBinding>,
    connect_timeout: Duration,
) -> MhsResult<TcpStream> {
    if addrs.is_empty() {
        return Err(MhsError::Io(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            "no target socket addresses available",
        )));
    }

    let mut any_family_compatible = false;
    let mut last_err: Option<MhsError> = None;

    for &addr in addrs {
        let family = IpFamily::from_socket_addr(addr);
        if let Some(b) = binding
            && !b.supports_family(family)
        {
            continue;
        }
        any_family_compatible = true;

        let sock = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
        sock.set_no_inherit(true)?;
        let _ = mhs_win32::disable_handle_inheritance(sock.as_raw_socket() as isize);
        sock.set_nonblocking(true)?;
        let _ = sock.set_nodelay(true);

        if let Some(b) = binding {
            bind_socket_to_nic(&sock, b, family)?;
        }

        let std_stream: std::net::TcpStream = sock.into();
        let tokio_sock = TcpSocket::from_std_stream(std_stream);
        match tokio::time::timeout(connect_timeout, tokio_sock.connect(addr)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(e)) => last_err = Some(MhsError::Io(e)),
            Err(_) => {
                last_err = Some(MhsError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("connect timed out to {addr}"),
                )))
            }
        }
    }

    if let Some(b) = binding
        && !any_family_compatible
    {
        return Err(MhsError::VpnKillSwitch(format!(
            "VPN kill-switch blocked connection: bound adapter '{}' has no address matching target IP family",
            b.adapter_name
        )));
    }

    Err(last_err.unwrap_or_else(|| {
        MhsError::Io(std::io::Error::new(
            std::io::ErrorKind::NotConnected,
            "all connection attempts failed",
        ))
    }))
}

/// Resolves `wanted_adapter` from a pre-fetched adapter slice, failing closed on missing/down/addressless NICs.
pub fn resolve_binding_from_adapters(
    adapters: &[NetworkAdapterInfo],
    wanted_adapter: &str,
) -> MhsResult<Option<ResolvedNicBinding>> {
    if is_any_adapter_spec(wanted_adapter) {
        return Ok(None);
    }

    let wanted = wanted_adapter.trim();
    let Some(nic) = adapters.iter().find(|a| a.matches_target(wanted)) else {
        return Err(MhsError::VpnKillSwitch(format!(
            "VPN/Adapter Kill-Switch triggered: Bound network adapter '{wanted}' was not found."
        )));
    };

    if !nic.is_up {
        return Err(MhsError::VpnKillSwitch(format!(
            "VPN/Adapter Kill-Switch triggered: Bound network adapter '{}' is currently DOWN.",
            nic.name
        )));
    }

    let ipv4 = nic.ipv4_addrs.first().copied();
    let ipv6 = nic.ipv6_addrs.first().copied();
    if ipv4.is_none() && ipv6.is_none() {
        return Err(MhsError::VpnKillSwitch(format!(
            "VPN/Adapter Kill-Switch triggered: Bound network adapter '{}' has no active IP address.",
            nic.name
        )));
    }

    Ok(Some(ResolvedNicBinding {
        adapter_name: nic.name.clone(),
        adapter_id: nic.adapter_id.clone(),
        ipv4,
        ipv6,
        if_index_v4: nic.if_index_v4,
        if_index_v6: nic.if_index_v6,
    }))
}

struct IpChangeWatcherHandle {
    handle: HANDLE,
    ctx_ptr: *const c_void,
}

// SAFETY: `NotifyIpInterfaceChange` returns a process-wide MIB notification handle valid to cancel
// via `CancelMibChangeNotify2` from any thread; `ctx_ptr` owns a `Weak<NicManagerInner>` freed after cancel.
unsafe impl Send for IpChangeWatcherHandle {}
// SAFETY: `IpChangeWatcherHandle` is only accessed through `Mutex` and consumed on `Drop`.
unsafe impl Sync for IpChangeWatcherHandle {}

impl Drop for IpChangeWatcherHandle {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: `CancelMibChangeNotify2` blocks until all in-flight Win32 callbacks finish.
            unsafe {
                let _ = CancelMibChangeNotify2(self.handle);
            }
            self.handle = ptr::null_mut();
        }
        if !self.ctx_ptr.is_null() {
            // SAFETY: Reclaims the single `Weak` leaked in `start_os_watcher` strictly after cancel completes.
            unsafe {
                drop(Weak::from_raw(self.ctx_ptr.cast::<NicManagerInner>()));
            }
            self.ctx_ptr = ptr::null();
        }
    }
}

struct IpChangeWatcherOwner {
    handle: Mutex<Option<IpChangeWatcherHandle>>,
    has_os_watcher: Arc<AtomicBool>,
}

impl Drop for IpChangeWatcherOwner {
    fn drop(&mut self) {
        self.has_os_watcher.store(false, Ordering::Release);
        let mut guard = self.handle.lock().unwrap_or_else(|e| e.into_inner());
        drop(guard.take());
    }
}

type CachedBindingSlot = Option<(u64, String, Instant, Option<ResolvedNicBinding>)>;

struct NicManagerInner {
    epoch: AtomicU64,
    bound_adapter: RwLock<String>,
    cached_binding: RwLock<CachedBindingSlot>,
    events_tx: broadcast::Sender<NetworkEvent>,
    source: Arc<dyn AdapterSource>,
    restore_notify: Arc<Notify>,
    restore_seq: AtomicU64,
    restore_debounce: Duration,
    has_os_watcher: Arc<AtomicBool>,
    debounce_started: AtomicBool,
}

impl NicManagerInner {
    fn resolve_active_binding(&self) -> MhsResult<Option<ResolvedNicBinding>> {
        let wanted = self
            .bound_adapter
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if is_any_adapter_spec(&wanted) {
            return Ok(None);
        }

        let epoch = self.epoch.load(Ordering::Acquire);
        let has_os_watcher = self.has_os_watcher.load(Ordering::Acquire);
        {
            let guard = self
                .cached_binding
                .read()
                .unwrap_or_else(|e| e.into_inner());
            if let Some((cached_epoch, cached_name, cached_at, cached_binding)) = guard.as_ref()
                && *cached_epoch == epoch
                && cached_name.eq_ignore_ascii_case(wanted.trim())
                && (has_os_watcher || cached_at.elapsed() < NO_WATCHER_CACHE_TTL)
            {
                return Ok(cached_binding.clone());
            }
        }

        let adapters = self.source.list_adapters()?;
        let res = resolve_binding_from_adapters(&adapters, &wanted);

        // Cache only resolved bindings; never cache kill-switch errors so recovery is immediate.
        if let Ok(ref binding_opt) = res
            && self.epoch.load(Ordering::Acquire) == epoch
        {
            let mut guard = self
                .cached_binding
                .write()
                .unwrap_or_else(|e| e.into_inner());
            *guard = Some((
                epoch,
                wanted.trim().to_string(),
                Instant::now(),
                binding_opt.clone(),
            ));
        } else if res.is_err() {
            let mut guard = self
                .cached_binding
                .write()
                .unwrap_or_else(|e| e.into_inner());
            *guard = None;
        }
        res
    }

    fn handle_adapter_change(&self) {
        let epoch = self.epoch.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        {
            let mut guard = self
                .cached_binding
                .write()
                .unwrap_or_else(|e| e.into_inner());
            *guard = None;
        }
        let _ = self.events_tx.send(NetworkEvent::AdapterChanged { epoch });

        let wanted = self
            .bound_adapter
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if !is_any_adapter_spec(&wanted)
            && let Err(e) = self.resolve_active_binding()
        {
            let _ = self.events_tx.send(NetworkEvent::VpnKillSwitchTripped {
                adapter: wanted,
                reason: e.to_string(),
            });
        }

        self.restore_seq.fetch_add(1, Ordering::AcqRel);
        self.restore_notify.notify_one();
    }
}

/// Manages Windows network interface discovery, VPN NIC binding cache, and `NotifyIpInterfaceChange` events.
#[derive(Clone)]
pub struct NicBindingManager {
    inner: Arc<NicManagerInner>,
    watcher_owner: Arc<IpChangeWatcherOwner>,
}

impl NicBindingManager {
    /// Creates a new [`NicBindingManager`] backed by Win32 `GetAdaptersAddresses`.
    pub fn new(bound_adapter: impl Into<String>) -> Self {
        Self::with_source(bound_adapter, Arc::new(Win32AdapterSource::new()))
    }

    /// Creates a [`NicBindingManager`] with a custom [`AdapterSource`] (for deterministic testing).
    pub fn with_source(bound_adapter: impl Into<String>, source: Arc<dyn AdapterSource>) -> Self {
        Self::with_source_and_debounce(bound_adapter, source, NETWORK_RESTORE_DEBOUNCE)
    }

    /// Creates a [`NicBindingManager`] with a custom [`AdapterSource`] and debounce window.
    pub fn with_source_and_debounce(
        bound_adapter: impl Into<String>,
        source: Arc<dyn AdapterSource>,
        restore_debounce: Duration,
    ) -> Self {
        let (events_tx, _) = broadcast::channel(64);
        let has_os_watcher = Arc::new(AtomicBool::new(false));
        Self {
            inner: Arc::new(NicManagerInner {
                epoch: AtomicU64::new(1),
                bound_adapter: RwLock::new(bound_adapter.into()),
                cached_binding: RwLock::new(None),
                events_tx,
                source,
                restore_notify: Arc::new(Notify::new()),
                restore_seq: AtomicU64::new(0),
                restore_debounce,
                has_os_watcher: has_os_watcher.clone(),
                debounce_started: AtomicBool::new(false),
            }),
            watcher_owner: Arc::new(IpChangeWatcherOwner {
                handle: Mutex::new(None),
                has_os_watcher,
            }),
        }
    }

    /// Registers Win32 `NotifyIpInterfaceChange` and starts the 1500ms debounced restore notifier.
    pub fn start_os_watcher(&self) -> MhsResult<()> {
        self.ensure_debounce_task_started();

        let mut watcher_guard = self
            .watcher_owner
            .handle
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if watcher_guard.is_some() {
            return Ok(());
        }

        let weak_ctx: *const c_void = Weak::into_raw(Arc::downgrade(&self.inner)).cast();
        let mut handle: HANDLE = ptr::null_mut();
        // SAFETY: `ip_interface_change_callback` uses `weak_ctx` safely until `CancelMibChangeNotify2` completes in `Drop`.
        let status = unsafe {
            NotifyIpInterfaceChange(
                AF_UNSPEC,
                Some(ip_interface_change_callback),
                weak_ctx,
                0,
                &mut handle,
            )
        };
        if status != NO_ERROR || handle.is_null() {
            // SAFETY: Registration failed, so the leaked `Weak` must be reclaimed immediately.
            unsafe {
                drop(Weak::from_raw(weak_ctx.cast::<NicManagerInner>()));
            }
            return Err(MhsError::Internal(format!(
                "NotifyIpInterfaceChange failed with Win32 error {status}"
            )));
        }

        *watcher_guard = Some(IpChangeWatcherHandle {
            handle,
            ctx_ptr: weak_ctx,
        });
        self.inner.has_os_watcher.store(true, Ordering::Release);
        Ok(())
    }

    fn ensure_debounce_task_started(&self) {
        if self
            .inner
            .debounce_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            self.inner.debounce_started.store(false, Ordering::Release);
            return;
        };
        let weak = Arc::downgrade(&self.inner);
        rt.spawn(async move {
            loop {
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                let notify = inner.restore_notify.clone();
                let debounce = inner.restore_debounce;
                drop(inner);

                notify.notified().await;
                loop {
                    let Some(inner) = weak.upgrade() else {
                        return;
                    };
                    let seq_before = inner.restore_seq.load(Ordering::Acquire);
                    let notify_inner = inner.restore_notify.clone();
                    drop(inner);

                    tokio::select! {
                        () = tokio::time::sleep(debounce) => {
                            let Some(inner) = weak.upgrade() else {
                                return;
                            };
                            if inner.restore_seq.load(Ordering::Acquire) == seq_before {
                                let wanted = inner
                                    .bound_adapter
                                    .read()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .clone();
                                if is_any_adapter_spec(&wanted) {
                                    if let Ok(adapters) = inner.source.list_adapters()
                                        && adapters.iter().any(|a| a.is_up && !a.is_loopback && (!a.ipv4_addrs.is_empty() || !a.ipv6_addrs.is_empty()))
                                    {
                                        let epoch = inner.epoch.load(Ordering::Acquire);
                                        let _ = inner.events_tx.send(NetworkEvent::NetworkRestored { epoch });
                                    }
                                } else if let Ok(Some(_)) = inner.resolve_active_binding() {
                                    let epoch = inner.epoch.load(Ordering::Acquire);
                                    let _ = inner.events_tx.send(NetworkEvent::NetworkRestored { epoch });
                                }
                                break;
                            }
                        }
                        () = notify_inner.notified() => {
                            continue;
                        }
                    }
                }
            }
        });
    }

    /// Updates the configured bound network adapter name/ID/description and invalidates caches.
    pub fn set_bound_adapter(&self, adapter: impl Into<String>) {
        {
            let mut guard = self
                .inner
                .bound_adapter
                .write()
                .unwrap_or_else(|e| e.into_inner());
            *guard = adapter.into();
        }
        self.notify_adapter_changed();
    }

    /// Returns the currently configured bound adapter string.
    pub fn bound_adapter_name(&self) -> String {
        self.inner
            .bound_adapter
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Returns the monotonic adapter-change epoch counter.
    pub fn epoch(&self) -> u64 {
        self.inner.epoch.load(Ordering::Acquire)
    }

    /// Enumerates non-loopback network adapters from the underlying source.
    pub fn list_adapters(&self) -> MhsResult<Vec<NetworkAdapterInfo>> {
        self.inner.source.list_adapters()
    }

    /// Resolves the active bound adapter (`Ok(None)` when unbound/Any; `Err(VpnKillSwitch)` if down/missing).
    pub fn resolve_active_binding(&self) -> MhsResult<Option<ResolvedNicBinding>> {
        self.inner.resolve_active_binding()
    }

    /// Subscribes to [`NetworkEvent`] notifications (`AdapterChanged`, `VpnKillSwitchTripped`, `NetworkRestored`).
    pub fn subscribe(&self) -> broadcast::Receiver<NetworkEvent> {
        self.ensure_debounce_task_started();
        self.inner.events_tx.subscribe()
    }

    /// Triggers adapter cache eviction, epoch increment, and kill-switch/restore event evaluation.
    pub fn notify_adapter_changed(&self) {
        self.ensure_debounce_task_started();
        self.inner.handle_adapter_change();
    }

    /// Future helper that triggers a debounced restore check manually when running without OS watcher.
    pub fn flush_and_bump_epoch(&self) -> Pin<Box<dyn Future<Output = u64> + Send + '_>> {
        Box::pin(async move {
            self.notify_adapter_changed();
            self.epoch()
        })
    }
}

unsafe extern "system" fn ip_interface_change_callback(
    caller_context: *const c_void,
    _row: *const MIB_IPINTERFACE_ROW,
    _notification_type: MIB_NOTIFICATION_TYPE,
) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if caller_context.is_null() {
            return;
        }
        // SAFETY: `caller_context` holds a `Weak::into_raw` kept alive until `CancelMibChangeNotify2` completes.
        // Wrap in `ManuallyDrop` so we do NOT consume the `Weak` pointer's refcount on callback exit.
        let weak = unsafe {
            std::mem::ManuallyDrop::new(Weak::from_raw(caller_context.cast::<NicManagerInner>()))
        };
        if let Some(inner) = weak.upgrade() {
            inner.handle_adapter_change();
        }
    }));
}

fn wide_ptr_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    // SAFETY: Win32 `PWSTR` fields in `IP_ADAPTER_ADDRESSES_LH` are NUL-terminated UTF-16.
    unsafe {
        while len < 4096 && *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }
}

fn is_ipv6_unicast_link_local(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xFFC0) == 0xFE80
}

fn enumerate_win32_adapters() -> MhsResult<Vec<NetworkAdapterInfo>> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut buf_bytes: u32 = 32 * 1024;
    let mut aligned_buf: Vec<u64>;

    loop {
        let words = (buf_bytes as usize).div_ceil(size_of::<u64>()).max(1);
        aligned_buf = vec![0u64; words];
        let mut size = (aligned_buf.len() * size_of::<u64>()) as u32;
        // SAFETY: `aligned_buf` is 8-byte aligned and sized to `size` bytes.
        let rc = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC as u32,
                flags,
                ptr::null(),
                aligned_buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>(),
                &mut size,
            )
        };
        if rc == NO_ERROR {
            break;
        }
        if rc == ERROR_BUFFER_OVERFLOW
            && (size as usize) <= MAX_ADAPTER_BUF_BYTES
            && size > buf_bytes
        {
            buf_bytes = size;
            continue;
        }
        return Err(MhsError::Io(std::io::Error::from_raw_os_error(rc as i32)));
    }

    let mut out = Vec::new();
    let mut cur = aligned_buf.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();

    while !cur.is_null() {
        // SAFETY: `cur` points within `aligned_buf` populated by `GetAdaptersAddresses`.
        let adapter = unsafe { &*cur };
        if adapter.IfType != IF_TYPE_SOFTWARE_LOOPBACK {
            let adapter_id = if adapter.AdapterName.is_null() {
                String::new()
            } else {
                // SAFETY: `AdapterName` is a NUL-terminated ANSI GUID string.
                unsafe { CStr::from_ptr(adapter.AdapterName.cast()) }
                    .to_string_lossy()
                    .into_owned()
            };
            let name = wide_ptr_to_string(adapter.FriendlyName);
            let description = wide_ptr_to_string(adapter.Description);
            // SAFETY: Accessing POD union `Anonymous1.Anonymous.IfIndex` in `IP_ADAPTER_ADDRESSES_LH`.
            let if_index_v4 = unsafe { adapter.Anonymous1.Anonymous.IfIndex };
            let if_index_v6 = adapter.Ipv6IfIndex;
            let is_up = adapter.OperStatus == IfOperStatusUp;

            let mut ipv4_addrs = Vec::new();
            let mut ipv6_addrs = Vec::new();

            let mut ua = adapter.FirstUnicastAddress;
            while !ua.is_null() {
                // SAFETY: `ua` walks the unicast linked list inside `aligned_buf`.
                let unicast = unsafe { &*ua };
                let sa = unicast.Address.lpSockaddr;
                if !sa.is_null()
                    && let Ok(sa_len) = usize::try_from(unicast.Address.iSockaddrLength)
                    && sa_len >= size_of::<u16>()
                {
                    // SAFETY: `sa` points to a valid `SOCKADDR` of `sa_len` bytes.
                    let family = unsafe { (*sa).sa_family };
                    if family == AF_INET && sa_len >= size_of::<SOCKADDR_IN>() {
                        // SAFETY: Bounds verified (`sa_len >= size_of::<SOCKADDR_IN>()`).
                        let sin = unsafe { ptr::read_unaligned(sa.cast::<SOCKADDR_IN>()) };
                        // SAFETY: Reading `S_addr` from `IN_ADDR` POD union.
                        let raw_ip = unsafe { sin.sin_addr.S_un.S_addr };
                        let v4 = Ipv4Addr::from(u32::from_be(raw_ip));
                        if !v4.is_loopback() && !v4.is_unspecified() {
                            ipv4_addrs.push(v4);
                        }
                    } else if family == AF_INET6 && sa_len >= size_of::<SOCKADDR_IN6>() {
                        // SAFETY: Bounds verified (`sa_len >= size_of::<SOCKADDR_IN6>()`).
                        let sin6 = unsafe { ptr::read_unaligned(sa.cast::<SOCKADDR_IN6>()) };
                        // SAFETY: Reading `Byte` from `IN6_ADDR` POD union.
                        let bytes = unsafe { sin6.sin6_addr.u.Byte };
                        let v6 = Ipv6Addr::from(bytes);
                        // Exclude link-local fe80::/10 so IPv4-only VPN NICs fail closed on IPv6 targets (Trap 6).
                        if !v6.is_loopback()
                            && !v6.is_unspecified()
                            && !v6.is_multicast()
                            && !is_ipv6_unicast_link_local(v6)
                        {
                            ipv6_addrs.push(v6);
                        }
                    }
                }
                ua = unicast.Next;
            }

            out.push(NetworkAdapterInfo {
                adapter_id,
                name,
                description,
                if_index_v4,
                if_index_v6,
                is_up,
                is_loopback: false,
                ipv4_addrs,
                ipv6_addrs,
            });
        }
        cur = adapter.Next;
    }

    Ok(out)
}

pub fn enumerate_live_adapters() -> Vec<NetworkAdapterInfo> {
    Win32AdapterSource.list_adapters().unwrap_or_default()
}

pub fn enumerate_live_adapter_names() -> Vec<String> {
    let mut names = vec!["Any / System Default".to_string()];
    for nic in enumerate_live_adapters() {
        if !nic.name.trim().is_empty() && !names.iter().any(|n| n.eq_ignore_ascii_case(&nic.name)) {
            names.push(nic.name);
        }
    }
    names
}
