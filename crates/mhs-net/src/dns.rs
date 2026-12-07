use std::collections::HashMap;
use std::future::Future;
use std::io::{self, ErrorKind};
use std::net::{IpAddr, SocketAddr};
use std::os::windows::io::AsRawSocket;
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use hickory_resolver::Resolver;
use hickory_resolver::config::{
    LookupIpStrategy, NameServerConfig, NameServerConfigGroup, ResolveHosts, ResolverConfig,
    ResolverOpts,
};
use hickory_resolver::name_server::GenericConnector;
use hickory_resolver::proto::op::{Message, MessageType, OpCode, Query};
use hickory_resolver::proto::rr::{Name, RData, RecordType};
use hickory_resolver::proto::runtime::iocompat::AsyncIoTokioAsStd;
use hickory_resolver::proto::runtime::{RuntimeProvider, TokioHandle, TokioTime};
use hickory_resolver::proto::xfer::Protocol as DnsProtocol;
use hickory_resolver::system_conf::read_system_conf;
use mhs_core::error::{MhsError, MhsResult};
use mhs_core::models::AppConfig;
use mhs_core::ssrf::{
    is_always_blocked_ssrf_hostname, is_always_blocked_ssrf_ip, is_disallowed_hostname,
    is_disallowed_internal_ip, validate_external_uri,
};
use reqwest::dns::{Addrs, Name as ReqwestDnsName, Resolve, Resolving};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::{TcpSocket, UdpSocket};
use url::Url;

use crate::geoip::lookup_geoip_code;
use crate::nic_watcher::{
    IpFamily, NicBindingManager, ResolvedNicBinding, bind_socket_to_nic, dial_tcp_bound,
};
use crate::relay::{
    ERR_TAG_KILL_SWITCH, ERR_TAG_SSRF, HEADER_MHS_ERROR, LoopbackRelay, UpstreamConnection,
    UpstreamDialer,
};

/// Maximum cached entries per DNS cache table (`512`, matching C# `MaxDohCacheEntries`).
pub const MAX_DNS_CACHE_ENTRIES: usize = 512;
/// Plain UDP/TCP DNS cache TTL (`60 seconds`).
pub const PLAIN_DNS_CACHE_TTL: Duration = Duration::from_secs(60);
/// Encrypted DoH and System DNS cache TTL (`5 minutes`).
pub const DOH_CACHE_TTL: Duration = Duration::from_secs(300);
/// Maximum DoH HTTP response body bytes (`512 KiB`).
pub const MAX_DOH_RESPONSE_BYTES: usize = 512 * 1024;
const DOH_TIMEOUT: Duration = Duration::from_millis(4500);
const PLAIN_DNS_TIMEOUT: Duration = Duration::from_millis(3500);

/// Active DNS resolution mode configured via `AppConfig::dns_mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DnsMode {
    System,
    Plain,
    Encrypted,
}

impl DnsMode {
    /// Parses `cfg.dns_mode` matching `v1.2.4` (`System`, `Plain`/`PlainDNS`, `Encrypted*`).
    pub fn from_config(cfg: &AppConfig) -> Self {
        let mode = cfg.dns_mode.trim();
        if mode
            .get(..9)
            .is_some_and(|p| p.eq_ignore_ascii_case("Encrypted"))
        {
            Self::Encrypted
        } else if (mode.eq_ignore_ascii_case("Plain") || mode.eq_ignore_ascii_case("PlainDNS"))
            && !cfg.plain_dns_server.trim().is_empty()
        {
            Self::Plain
        } else {
            Self::System
        }
    }
}

/// Supported DoH upstream providers matching `v1.2.4`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DohProvider {
    Cloudflare,
    Google,
    Quad9,
    AdGuard,
    NextDns,
    Custom,
}

impl DohProvider {
    /// Parses `cfg.dns_provider` (defaults to `Cloudflare`).
    pub fn from_str_name(raw: &str) -> Self {
        let s = raw.trim();
        if s.eq_ignore_ascii_case("Google") {
            Self::Google
        } else if s.eq_ignore_ascii_case("Quad9") {
            Self::Quad9
        } else if s.eq_ignore_ascii_case("AdGuard") {
            Self::AdGuard
        } else if s.eq_ignore_ascii_case("NextDNS") {
            Self::NextDns
        } else if s.eq_ignore_ascii_case("Custom") {
            Self::Custom
        } else {
            Self::Cloudflare
        }
    }
}

/// Controls whether literal loopback targets (`127.0.0.1`, `::1`, `localhost`) are permitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopbackPolicy {
    /// Production outbound default: blocks ALL internal/loopback/private/metadata targets.
    Deny,
    /// Local-bridge / test mode: permits ONLY explicit `localhost` / `*.localhost` / `127.0.0.1` / `::1`
    /// while STILL blocking RFC1918/CGNAT/link-local/metadata IPs AND external-domain DNS rebinding to loopback.
    AllowLoopbackLiteral,
}

/// Controls whether routable private LAN / ISP / BDIX targets are permitted by the SSRF resolver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivateNetworkPolicy {
    /// Strict public-only SSRF enforcement (default for background/untrusted/cloud subsystems).
    Deny,
    /// Permits routable RFC 1918, CGNAT (excluding 100.100.100.200), IPv6 ULA (excluding fd00:ec2::/32),
    /// and `*.local` targets when `AppConfig::allow_private_network_downloads` is `true`.
    /// Always blocks loopback, link-local/IMDS, unspecified, multicast, and public->private redirects.
    AllowRoutableLan,
}

/// Hickory `RuntimeProvider` binding all DNS TCP and UDP sockets to the configured VPN NIC when set.
#[derive(Clone)]
pub struct NicBoundRuntimeProvider {
    handle: TokioHandle,
    binding: Option<ResolvedNicBinding>,
}

impl NicBoundRuntimeProvider {
    /// Creates a new [`NicBoundRuntimeProvider`] with optional VPN NIC binding.
    pub fn new(binding: Option<ResolvedNicBinding>) -> Self {
        Self {
            handle: TokioHandle::default(),
            binding,
        }
    }
}

impl RuntimeProvider for NicBoundRuntimeProvider {
    type Handle = TokioHandle;
    type Timer = TokioTime;
    type Udp = UdpSocket;
    type Tcp = AsyncIoTokioAsStd<tokio::net::TcpStream>;

    fn create_handle(&self) -> Self::Handle {
        self.handle.clone()
    }

    fn connect_tcp(
        &self,
        server_addr: SocketAddr,
        bind_addr: Option<SocketAddr>,
        wait_for: Option<Duration>,
    ) -> Pin<Box<dyn Send + Future<Output = io::Result<Self::Tcp>>>> {
        let binding = self.binding.clone();
        Box::pin(async move {
            let sock = Socket::new(
                Domain::for_address(server_addr),
                Type::STREAM,
                Some(Protocol::TCP),
            )?;
            sock.set_no_inherit(true)?;
            sock.set_nonblocking(true)?;
            sock.set_nodelay(true)?;

            if let Some(ref b) = binding {
                bind_socket_to_nic(&sock, b, IpFamily::from_socket_addr(server_addr))
                    .map_err(|e| io::Error::new(ErrorKind::PermissionDenied, e.to_string()))?;
            } else if let Some(b_addr) = bind_addr {
                sock.bind(&b_addr.into())?;
            }

            let tokio_sock = TcpSocket::from_std_stream(sock.into());
            let dur = wait_for.unwrap_or(PLAIN_DNS_TIMEOUT);
            match tokio::time::timeout(dur, tokio_sock.connect(server_addr)).await {
                Ok(Ok(stream)) => Ok(AsyncIoTokioAsStd(stream)),
                Ok(Err(e)) => Err(e),
                Err(_) => Err(io::Error::new(
                    ErrorKind::TimedOut,
                    format!("DNS TCP connect timed out to {server_addr}"),
                )),
            }
        })
    }

    fn bind_udp(
        &self,
        local_addr: SocketAddr,
        server_addr: SocketAddr,
    ) -> Pin<Box<dyn Send + Future<Output = io::Result<Self::Udp>>>> {
        let binding = self.binding.clone();
        Box::pin(async move {
            let sock = Socket::new(
                Domain::for_address(server_addr),
                Type::DGRAM,
                Some(Protocol::UDP),
            )?;
            sock.set_no_inherit(true)?;
            let _ = mhs_win32::disable_handle_inheritance(sock.as_raw_socket() as isize);
            sock.set_nonblocking(true)?;

            if let Some(ref b) = binding {
                bind_socket_to_nic(&sock, b, IpFamily::from_socket_addr(server_addr))
                    .map_err(|e| io::Error::new(ErrorKind::PermissionDenied, e.to_string()))?;
            } else {
                sock.bind(&local_addr.into())?;
            }

            let std_udp: std::net::UdpSocket = sock.into();
            UdpSocket::from_std(std_udp)
        })
    }
}

/// Async DNS lookup backend abstraction for production (`HickoryDnsBackend`) and deterministic tests.
pub trait DnsLookupBackend: Send + Sync {
    fn lookup_ips<'a>(
        &'a self,
        host: &'a str,
        cfg: &'a AppConfig,
        binding: Option<&'a ResolvedNicBinding>,
    ) -> Pin<Box<dyn Future<Output = MhsResult<Vec<IpAddr>>> + Send + 'a>>;

    /// Invalidates any backend-held resolver or HTTP client caches (called on DNS/NIC flush).
    fn invalidate_caches(&self) {}
}

type NicBoundResolver = Resolver<GenericConnector<NicBoundRuntimeProvider>>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct DohClientCacheKey {
    ep_host: String,
    ep_port: u16,
    pinned_addrs: Vec<SocketAddr>,
    binding: Option<ResolvedNicBinding>,
}

struct CachedDohClient {
    key: DohClientCacheKey,
    client: reqwest::Client,
    relay: Option<Arc<LoopbackRelay>>,
}

#[derive(Default)]
struct DnsBackendCache {
    system_resolver: Option<(Option<ResolvedNicBinding>, Arc<NicBoundResolver>)>,
    plain_resolver: Option<(
        SocketAddr,
        Option<ResolvedNicBinding>,
        Arc<NicBoundResolver>,
    )>,
    doh_client: Option<CachedDohClient>,
}

/// Production DNS backend powered by `hickory-resolver` (System & PlainDNS) and `reqwest` DoH (RFC 8484 + JSON).
#[derive(Clone)]
pub struct HickoryDnsBackend {
    allow_local_test_doh: bool,
    cache: Arc<Mutex<DnsBackendCache>>,
}

impl std::fmt::Debug for HickoryDnsBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HickoryDnsBackend")
            .field("allow_local_test_doh", &self.allow_local_test_doh)
            .finish_non_exhaustive()
    }
}

impl Default for HickoryDnsBackend {
    fn default() -> Self {
        Self::new()
    }
}

struct DohPinDialer {
    allowed_host: String,
    allowed_port: u16,
    pinned_addrs: Vec<SocketAddr>,
    binding: ResolvedNicBinding,
    allow_local_test_doh: bool,
}

impl UpstreamDialer for DohPinDialer {
    fn dial<'a>(
        &'a self,
        target_host: &'a str,
        target_port: u16,
        _full_url: &'a str,
        _is_connect_tunnel: bool,
    ) -> Pin<Box<dyn Future<Output = MhsResult<UpstreamConnection>> + Send + 'a>> {
        let host_clean = target_host
            .trim()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        Box::pin(async move {
            if !host_clean.eq_ignore_ascii_case(&self.allowed_host)
                || target_port != self.allowed_port
            {
                return Err(MhsError::SsrfBlocked(format!(
                    "DoH relay refused unexpected target {host_clean}:{target_port}"
                )));
            }

            let mut compatible_remote = Vec::new();
            let mut compatible_loopback = Vec::new();
            for &sa in &self.pinned_addrs {
                let fam = IpFamily::from_socket_addr(sa);
                if !self.binding.supports_family(fam) {
                    continue;
                }
                if sa.ip().is_loopback() && self.allow_local_test_doh {
                    compatible_loopback.push(sa);
                } else {
                    compatible_remote.push(sa);
                }
            }

            let stream = if !compatible_remote.is_empty() {
                dial_tcp_bound(&compatible_remote, Some(&self.binding), DOH_TIMEOUT).await?
            } else if !compatible_loopback.is_empty() {
                // Local test DoH server ONLY after verifying bound adapter family compatibility.
                dial_tcp_bound(&compatible_loopback, None, DOH_TIMEOUT).await?
            } else {
                return Err(MhsError::VpnKillSwitch(format!(
                    "bound adapter '{}' lacks active IP family for DoH endpoint {}:{}",
                    self.binding.adapter_name, self.allowed_host, self.allowed_port
                )));
            };

            Ok(UpstreamConnection {
                stream,
                is_upstream_http_proxy: false,
                upstream_proxy_auth: None,
                tunnel_leftover: Vec::new(),
            })
        })
    }
}

impl HickoryDnsBackend {
    /// Creates a production DNS backend requiring HTTPS non-internal Custom DoH endpoints.
    pub fn new() -> Self {
        Self {
            allow_local_test_doh: false,
            cache: Arc::new(Mutex::new(DnsBackendCache::default())),
        }
    }

    /// Creates a DNS backend permitting local `http://127.0.0.1` custom DoH endpoints for tests.
    pub fn new_for_tests() -> Self {
        Self {
            allow_local_test_doh: true,
            cache: Arc::new(Mutex::new(DnsBackendCache::default())),
        }
    }

    fn clear_cached_clients(&self) {
        let old = {
            let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        drop(old);
    }

    fn get_or_build_system_resolver(
        &self,
        binding: Option<&ResolvedNicBinding>,
    ) -> Option<Arc<NicBoundResolver>> {
        {
            let guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((cached_binding, resolver)) = guard.system_resolver.as_ref()
                && cached_binding.as_ref() == binding
            {
                return Some(Arc::clone(resolver));
            }
        }
        let (cfg, mut opts) = read_system_conf().ok()?;
        opts.timeout = PLAIN_DNS_TIMEOUT;
        opts.ip_strategy = ip_strategy_for_binding(binding);
        let resolver = Arc::new(
            Resolver::builder_with_config(
                cfg,
                GenericConnector::new(NicBoundRuntimeProvider::new(binding.cloned())),
            )
            .with_options(opts)
            .build(),
        );
        let old = {
            let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .system_resolver
                .replace((binding.cloned(), Arc::clone(&resolver)))
        };
        drop(old);
        Some(resolver)
    }

    fn get_or_build_plain_resolver(
        &self,
        server_addr: SocketAddr,
        binding: Option<&ResolvedNicBinding>,
    ) -> Arc<NicBoundResolver> {
        {
            let guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((cached_addr, cached_binding, resolver)) = guard.plain_resolver.as_ref()
                && *cached_addr == server_addr
                && cached_binding.as_ref() == binding
            {
                return Arc::clone(resolver);
            }
        }
        let mut ns_group = NameServerConfigGroup::with_capacity(2);
        let mut udp_ns = NameServerConfig::new(server_addr, DnsProtocol::Udp);
        udp_ns.trust_negative_responses = true;
        let mut tcp_ns = NameServerConfig::new(server_addr, DnsProtocol::Tcp);
        tcp_ns.trust_negative_responses = true;
        ns_group.push(udp_ns);
        ns_group.push(tcp_ns);

        let rc = ResolverConfig::from_parts(None, Vec::new(), ns_group);
        let mut opts = ResolverOpts::default();
        opts.timeout = PLAIN_DNS_TIMEOUT;
        opts.attempts = 1;
        opts.use_hosts_file = ResolveHosts::Never;
        opts.ip_strategy = ip_strategy_for_binding(binding);

        let resolver = Arc::new(
            Resolver::builder_with_config(
                rc,
                GenericConnector::new(NicBoundRuntimeProvider::new(binding.cloned())),
            )
            .with_options(opts)
            .build(),
        );
        let old = {
            let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .plain_resolver
                .replace((server_addr, binding.cloned(), Arc::clone(&resolver)))
        };
        drop(old);
        resolver
    }

    async fn get_or_build_doh_client(
        &self,
        ep_host: &str,
        ep_port: u16,
        pinned_addrs: &[SocketAddr],
        binding: Option<&ResolvedNicBinding>,
    ) -> MhsResult<(reqwest::Client, Option<Arc<LoopbackRelay>>)> {
        let key = DohClientCacheKey {
            ep_host: ep_host.to_string(),
            ep_port,
            pinned_addrs: pinned_addrs.to_vec(),
            binding: binding.cloned(),
        };
        {
            let guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = guard.doh_client.as_ref()
                && cached.key == key
            {
                return Ok((cached.client.clone(), cached.relay.clone()));
            }
        }

        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(DOH_TIMEOUT)
            .connect_timeout(DOH_TIMEOUT)
            .user_agent("MHS-DoH-Resolver/2.0")
            .no_hickory_dns();

        // When bound to a VPN NIC, route HTTPS DoH over our authenticated loopback relay using
        // `dial_tcp_bound` (`IP_UNICAST_IF`/`IPV6_UNICAST_IF` + `bind`), avoiding `reqwest::local_address`
        // `[::]:0` weak-host fallbacks. When unbound, dial direct with zero loopback hop overhead.
        let relay_guard = if let Some(b) = binding {
            let dialer = Arc::new(DohPinDialer {
                allowed_host: ep_host.to_string(),
                allowed_port: ep_port,
                pinned_addrs: pinned_addrs.to_vec(),
                binding: b.clone(),
                allow_local_test_doh: self.allow_local_test_doh,
            });
            let relay = Arc::new(LoopbackRelay::start(dialer, 32).await?);
            let proxy = reqwest::Proxy::all(relay.proxy_url().as_str())
                .map_err(|e| MhsError::Internal(format!("DoH relay proxy error: {e}")))?;
            builder = builder.proxy(proxy);
            Some(relay)
        } else {
            builder = builder.no_proxy();
            if ep_host.parse::<IpAddr>().is_err() {
                let resolve_addrs: Vec<SocketAddr> = pinned_addrs
                    .iter()
                    .map(|sa| SocketAddr::new(sa.ip(), 0))
                    .collect();
                builder = builder.resolve_to_addrs(ep_host, &resolve_addrs);
            }
            None
        };

        let client = builder
            .build()
            .map_err(|e| MhsError::Internal(format!("DoH client build error: {e}")))?;

        let old = {
            let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            guard.doh_client.replace(CachedDohClient {
                key,
                client: client.clone(),
                relay: relay_guard.clone(),
            })
        };
        drop(old);
        Ok((client, relay_guard))
    }

    async fn resolve_system(
        &self,
        host: &str,
        binding: Option<&ResolvedNicBinding>,
    ) -> MhsResult<Vec<IpAddr>> {
        if let Some(resolver) = self.get_or_build_system_resolver(binding)
            && let Ok(lookup) = resolver.lookup_ip(host).await
        {
            let ips: Vec<IpAddr> = lookup.iter().collect();
            if !ips.is_empty() {
                return Ok(ips);
            }
        }

        // Only fall back to OS getaddrinfo when no VPN NIC binding is active (getaddrinfo cannot bind a NIC).
        if binding.is_none() {
            let addrs = tokio::net::lookup_host((host, 0)).await?;
            let ips: Vec<IpAddr> = addrs.map(|sa| sa.ip()).collect();
            if !ips.is_empty() {
                return Ok(ips);
            }
        }

        Err(MhsError::NotFound(format!(
            "system DNS lookup returned no addresses for {host}"
        )))
    }

    async fn resolve_plain(
        &self,
        host: &str,
        server_spec: &str,
        binding: Option<&ResolvedNicBinding>,
    ) -> MhsResult<Vec<IpAddr>> {
        let server_addr = parse_plain_dns_server(server_spec)?;
        if let Some(b) = binding
            && !b.supports_family(IpFamily::from_socket_addr(server_addr))
        {
            return Err(MhsError::VpnKillSwitch(format!(
                "bound adapter '{}' lacks address family for PlainDNS server {server_addr}",
                b.adapter_name
            )));
        }

        let resolver = self.get_or_build_plain_resolver(server_addr, binding);

        let lookup = resolver
            .lookup_ip(host)
            .await
            .map_err(|e| MhsError::Io(io::Error::other(format!("PlainDNS failed: {e}"))))?;
        let ips: Vec<IpAddr> = lookup.iter().collect();
        if ips.is_empty() {
            return Err(MhsError::NotFound(format!(
                "PlainDNS returned no records for {host}"
            )));
        }
        Ok(ips)
    }

    async fn resolve_doh(
        &self,
        host: &str,
        cfg: &AppConfig,
        binding: Option<&ResolvedNicBinding>,
    ) -> MhsResult<Vec<IpAddr>> {
        let endpoint = resolve_doh_endpoint(cfg, self.allow_local_test_doh)?;
        let ep_host = endpoint
            .host_str()
            .unwrap_or("")
            .trim()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .trim_end_matches('.');
        let ep_port = endpoint.port_or_known_default().unwrap_or(443);

        let pinned_addrs: Vec<SocketAddr> = if let Ok(ep_ip) = ep_host.parse::<IpAddr>() {
            if let Some(b) = binding
                && !b.supports_family(IpFamily::from_addr(ep_ip))
            {
                return Err(MhsError::VpnKillSwitch(format!(
                    "bound adapter '{}' cannot reach DoH server IP {ep_ip}",
                    b.adapter_name
                )));
            }
            vec![SocketAddr::new(ep_ip, ep_port)]
        } else {
            let allow_local = self.allow_local_test_doh && is_loopback_host_name(ep_host);
            let bootstrap_ips = self.resolve_system(ep_host, binding).await?;
            let ssrf_ips: Vec<IpAddr> = bootstrap_ips
                .into_iter()
                .filter(|ip| {
                    if allow_local {
                        ip.is_loopback() && !is_non_loopback_internal(*ip)
                    } else {
                        !is_disallowed_internal_ip(*ip)
                    }
                })
                .collect();
            if ssrf_ips.is_empty() {
                return Err(MhsError::SsrfBlocked(format!(
                    "no allowed IP for DoH host {ep_host}"
                )));
            }

            let family_ips: Vec<IpAddr> = if let Some(b) = binding {
                ssrf_ips
                    .into_iter()
                    .filter(|ip| b.supports_family(IpFamily::from_addr(*ip)))
                    .collect()
            } else {
                ssrf_ips
            };
            if family_ips.is_empty() {
                let adapter_name = binding.map_or("", |b| b.adapter_name.as_str());
                return Err(MhsError::VpnKillSwitch(format!(
                    "bound adapter '{adapter_name}' lacks matching IP family for DoH host {ep_host}"
                )));
            }
            family_ips
                .into_iter()
                .map(|ip| SocketAddr::new(ip, ep_port))
                .collect()
        };

        let (client, relay_guard) = self
            .get_or_build_doh_client(ep_host, ep_port, &pinned_addrs, binding)
            .await?;

        let query_v4 = binding.is_none_or(|b| b.supports_family(IpFamily::V4));
        let query_v6 = binding.is_none_or(|b| b.supports_family(IpFamily::V6));
        let prefer_json_only = endpoint.path().ends_with("/resolve");

        let mut collected = Vec::new();
        let mut last_security_err: Option<MhsError> = None;

        if !prefer_json_only {
            let (v4_res, v6_res) = tokio::join!(
                async {
                    if query_v4 {
                        Some(query_doh_wire(&client, &endpoint, host, RecordType::A).await)
                    } else {
                        None
                    }
                },
                async {
                    if query_v6 {
                        Some(query_doh_wire(&client, &endpoint, host, RecordType::AAAA).await)
                    } else {
                        None
                    }
                }
            );
            for res in [v4_res, v6_res].into_iter().flatten() {
                match res {
                    Ok(mut ips) => collected.append(&mut ips),
                    Err(e @ (MhsError::VpnKillSwitch(_) | MhsError::SsrfBlocked(_))) => {
                        return Err(e);
                    }
                    Err(e) => {
                        if let Some(relay) = relay_guard.as_ref()
                            && let Some(rel_err) = relay.take_error_for_host(ep_host, ep_port)
                        {
                            return Err(rel_err);
                        }
                        last_security_err.get_or_insert(e);
                    }
                }
            }
        }

        if collected.is_empty() {
            let (v4_res, v6_res) = tokio::join!(
                async {
                    if query_v4 {
                        Some(query_doh_json(&client, &endpoint, host, "A").await)
                    } else {
                        None
                    }
                },
                async {
                    if query_v6 {
                        Some(query_doh_json(&client, &endpoint, host, "AAAA").await)
                    } else {
                        None
                    }
                }
            );
            for res in [v4_res, v6_res].into_iter().flatten() {
                match res {
                    Ok(mut ips) => collected.append(&mut ips),
                    Err(e @ (MhsError::VpnKillSwitch(_) | MhsError::SsrfBlocked(_))) => {
                        return Err(e);
                    }
                    Err(e) => {
                        if let Some(relay) = relay_guard.as_ref()
                            && let Some(rel_err) = relay.take_error_for_host(ep_host, ep_port)
                        {
                            return Err(rel_err);
                        }
                        last_security_err.get_or_insert(e);
                    }
                }
            }
        }

        drop(relay_guard);
        if collected.is_empty() {
            if let Some(err) = last_security_err
                && matches!(err, MhsError::VpnKillSwitch(_) | MhsError::SsrfBlocked(_))
            {
                return Err(err);
            }
            return Err(MhsError::NotFound(format!(
                "DoH lookup returned no addresses for {host}"
            )));
        }
        Ok(collected)
    }
}

impl DnsLookupBackend for HickoryDnsBackend {
    fn lookup_ips<'a>(
        &'a self,
        host: &'a str,
        cfg: &'a AppConfig,
        binding: Option<&'a ResolvedNicBinding>,
    ) -> Pin<Box<dyn Future<Output = MhsResult<Vec<IpAddr>>> + Send + 'a>> {
        Box::pin(async move {
            let mode = DnsMode::from_config(cfg);
            match mode {
                DnsMode::Encrypted => {
                    match self.resolve_doh(host, cfg, binding).await {
                        Ok(ips) => Ok(ips),
                        Err(e) if cfg.dns_fallback_to_system => {
                            // Never downgrade VpnKillSwitch or SSRF rejections into system fallback.
                            if matches!(e, MhsError::VpnKillSwitch(_) | MhsError::SsrfBlocked(_)) {
                                return Err(e);
                            }
                            self.resolve_system(host, binding).await
                        }
                        Err(e) => Err(e),
                    }
                }
                DnsMode::Plain => {
                    match self
                        .resolve_plain(host, &cfg.plain_dns_server, binding)
                        .await
                    {
                        Ok(ips) => Ok(ips),
                        Err(e) if cfg.dns_fallback_to_system => {
                            if matches!(e, MhsError::VpnKillSwitch(_) | MhsError::SsrfBlocked(_)) {
                                return Err(e);
                            }
                            self.resolve_system(host, binding).await
                        }
                        Err(e) => Err(e),
                    }
                }
                DnsMode::System => self.resolve_system(host, binding).await,
            }
        })
    }

    fn invalidate_caches(&self) {
        self.clear_cached_clients();
    }
}

fn ip_strategy_for_binding(binding: Option<&ResolvedNicBinding>) -> LookupIpStrategy {
    match binding {
        Some(b) if b.supports_family(IpFamily::V4) && !b.supports_family(IpFamily::V6) => {
            LookupIpStrategy::Ipv4Only
        }
        Some(b) if !b.supports_family(IpFamily::V4) && b.supports_family(IpFamily::V6) => {
            LookupIpStrategy::Ipv6Only
        }
        _ => LookupIpStrategy::Ipv4AndIpv6,
    }
}

fn parse_plain_dns_server(raw: &str) -> MhsResult<SocketAddr> {
    let trimmed = raw.trim();
    if let Ok(sa) = trimmed.parse::<SocketAddr>() {
        return Ok(sa);
    }
    let clean_ip = trimmed.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = clean_ip.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, 53));
    }
    Err(MhsError::InvalidUrl(format!(
        "invalid PlainDNS server address: {raw:?}"
    )))
}

fn resolve_doh_endpoint(cfg: &AppConfig, allow_local_test_doh: bool) -> MhsResult<Url> {
    let provider = DohProvider::from_str_name(&cfg.dns_provider);
    let url_str = match provider {
        DohProvider::Cloudflare => "https://1.1.1.1/dns-query".to_string(),
        DohProvider::Google => "https://8.8.8.8/resolve".to_string(),
        DohProvider::Quad9 => "https://9.9.9.9:5053/dns-query".to_string(),
        DohProvider::AdGuard => "https://94.140.14.14/resolve".to_string(),
        DohProvider::NextDns => {
            let id = cfg.nextdns_config_id.trim();
            if id.is_empty() {
                "https://dns.nextdns.io/dns-query".to_string()
            } else {
                let encoded: String = url::form_urlencoded::byte_serialize(id.as_bytes()).collect();
                format!("https://dns.nextdns.io/{encoded}")
            }
        }
        DohProvider::Custom => {
            let custom = cfg.custom_doh_url.trim();
            if custom.is_empty() {
                "https://cloudflare-dns.com/dns-query".to_string()
            } else {
                custom.to_string()
            }
        }
    };

    let parsed = validate_external_uri(&url_str, false)?;
    let is_https = parsed.scheme().eq_ignore_ascii_case("https");
    let host = parsed.host_str().unwrap_or("");
    if !is_https && !(allow_local_test_doh && is_loopback_host_name(host)) {
        return Err(MhsError::InvalidUrl(format!(
            "DoH endpoint must use https:// scheme: {url_str}"
        )));
    }
    let clean_host = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    if let Ok(ip) = clean_host.parse::<IpAddr>() {
        let allow_local = allow_local_test_doh && ip.is_loopback() && !is_non_loopback_internal(ip);
        if !allow_local && is_disallowed_internal_ip(ip) {
            return Err(MhsError::SsrfBlocked(format!(
                "DoH IP literal {ip} is blocked by SSRF policy"
            )));
        }
    } else {
        let allow_local = allow_local_test_doh && is_loopback_host_name(clean_host);
        if !allow_local && is_disallowed_hostname(clean_host) {
            return Err(MhsError::SsrfBlocked(format!(
                "disallowed DoH host: {clean_host}"
            )));
        }
    }
    Ok(parsed)
}

fn map_doh_http_error(resp: &reqwest::Response, fallback_msg: &str) -> MhsError {
    if let Some(tag) = resp
        .headers()
        .get(HEADER_MHS_ERROR)
        .and_then(|v| v.to_str().ok())
    {
        if tag.eq_ignore_ascii_case(ERR_TAG_KILL_SWITCH) {
            return MhsError::VpnKillSwitch("DoH relay blocked request by VPN kill-switch".into());
        }
        if tag.eq_ignore_ascii_case(ERR_TAG_SSRF) {
            return MhsError::SsrfBlocked("DoH relay blocked request by SSRF policy".into());
        }
    }
    MhsError::HttpStatus {
        status: resp.status().as_u16(),
        message: fallback_msg.into(),
    }
}

async fn read_bounded_bytes(mut resp: reqwest::Response, max_bytes: usize) -> MhsResult<Vec<u8>> {
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Err(MhsError::Io(io::Error::new(
            ErrorKind::InvalidData,
            "DoH response exceeds 512 KiB bound",
        )));
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| MhsError::Io(io::Error::other(e.to_string())))?
    {
        if out.len() + chunk.len() > max_bytes {
            return Err(MhsError::Io(io::Error::new(
                ErrorKind::InvalidData,
                "DoH response exceeds 512 KiB bound",
            )));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

async fn query_doh_wire(
    client: &reqwest::Client,
    endpoint: &Url,
    host: &str,
    rtype: RecordType,
) -> MhsResult<Vec<IpAddr>> {
    let mut fqdn = Name::from_ascii(host.trim().trim_end_matches('.'))
        .map_err(|e| MhsError::InvalidUrl(format!("invalid DNS name {host:?}: {e}")))?;
    fqdn.set_fqdn(true);

    let mut msg = Message::new();
    msg.set_id(0);
    msg.set_message_type(MessageType::Query);
    msg.set_op_code(OpCode::Query);
    msg.set_recursion_desired(true);
    msg.add_query(Query::query(fqdn, rtype));

    let wire_req = msg
        .to_vec()
        .map_err(|e| MhsError::Internal(format!("DNS query encode failed: {e}")))?;

    let resp = client
        .post(endpoint.as_str())
        .header(reqwest::header::CONTENT_TYPE, "application/dns-message")
        .header(reqwest::header::ACCEPT, "application/dns-message")
        .body(wire_req)
        .send()
        .await
        .map_err(|e| MhsError::Io(io::Error::other(e.to_string())))?;

    if !resp.status().is_success() {
        return Err(map_doh_http_error(&resp, "DoH wire query rejected"));
    }

    let is_dns_msg = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("application/dns-message"));
    let body = read_bounded_bytes(resp, MAX_DOH_RESPONSE_BYTES).await?;
    if !is_dns_msg && body.starts_with(b"{") {
        return Err(MhsError::Io(io::Error::new(
            ErrorKind::InvalidData,
            "DoH endpoint returned JSON instead of RFC 8484 wire",
        )));
    }

    let decoded = Message::from_vec(&body)
        .map_err(|e| MhsError::Io(io::Error::new(ErrorKind::InvalidData, e.to_string())))?;
    let mut ips = Vec::new();
    for rec in decoded.answers() {
        match rec.data() {
            RData::A(a) => ips.push(IpAddr::V4(a.0)),
            RData::AAAA(aaaa) => ips.push(IpAddr::V6(aaaa.0)),
            _ => {}
        }
    }
    Ok(ips)
}

async fn query_doh_json(
    client: &reqwest::Client,
    endpoint: &Url,
    host: &str,
    rr_type: &str,
) -> MhsResult<Vec<IpAddr>> {
    let mut url = endpoint.clone();
    {
        let mut qp = url.query_pairs_mut();
        qp.append_pair("name", host.trim().trim_end_matches('.'));
        qp.append_pair("type", rr_type);
    }

    let resp = client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/dns-json")
        .send()
        .await
        .map_err(|e| MhsError::Io(io::Error::other(e.to_string())))?;

    if !resp.status().is_success() {
        return Err(map_doh_http_error(&resp, "DoH JSON query rejected"));
    }

    let bytes = read_bounded_bytes(resp, MAX_DOH_RESPONSE_BYTES).await?;
    let val: serde_json::Value = serde_json::from_slice(&bytes)?;
    let mut ips = Vec::new();
    if let Some(answers) = val.get("Answer").and_then(|a| a.as_array()) {
        for ans in answers {
            let rtype = ans.get("type").and_then(|t| t.as_u64());
            if let Some(data) = ans.get("data").and_then(|d| d.as_str())
                && let Ok(ip) = data.trim().parse::<IpAddr>()
            {
                match (rtype, ip) {
                    (Some(1), IpAddr::V4(_)) | (Some(28), IpAddr::V6(_)) | (None, _) => {
                        ips.push(ip)
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(ips)
}

pub(crate) fn is_loopback_host_name(host: &str) -> bool {
    let clean = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    let lower = clean.to_ascii_lowercase();
    lower == "localhost"
        || lower.ends_with(".localhost")
        || clean
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback() && !is_non_loopback_internal(ip))
}

fn is_non_loopback_internal(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_disallowed_internal_ip(IpAddr::V4(v4)) && !v4.is_loopback(),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                // Reject ::ffff:127.0.0.1 even in AllowLoopbackLiteral mode to prevent IPv4-mapped bypasses.
                let _ = mapped;
                return true;
            }
            is_disallowed_internal_ip(IpAddr::V6(v6)) && !v6.is_loopback()
        }
    }
}

#[derive(Debug, Clone)]
struct CachedDnsRecord {
    ips: Vec<IpAddr>,
    expires_at: Instant,
}

struct ResolverInner {
    config: RwLock<AppConfig>,
    nic_manager: Arc<NicBindingManager>,
    loopback_policy: LoopbackPolicy,
    private_network_policy: PrivateNetworkPolicy,
    backend: Arc<dyn DnsLookupBackend>,
    cache: Mutex<HashMap<String, CachedDnsRecord>>,
}

/// DoH / PlainDNS / System DNS resolver enforcing SSRF and VPN NIC family isolation (`SEC-09`, Trap 6).
#[derive(Clone)]
pub struct HickorySsrfResolver {
    inner: Arc<ResolverInner>,
}

impl HickorySsrfResolver {
    /// Creates a production [`HickorySsrfResolver`] with strict [`PrivateNetworkPolicy::Deny`].
    pub fn new(
        config: AppConfig,
        nic_manager: Arc<NicBindingManager>,
        loopback_policy: LoopbackPolicy,
    ) -> Self {
        Self::with_private_network_policy(
            config,
            nic_manager,
            loopback_policy,
            PrivateNetworkPolicy::Deny,
        )
    }

    /// Creates a production [`HickorySsrfResolver`] with an explicit [`PrivateNetworkPolicy`].
    pub fn with_private_network_policy(
        config: AppConfig,
        nic_manager: Arc<NicBindingManager>,
        loopback_policy: LoopbackPolicy,
        private_network_policy: PrivateNetworkPolicy,
    ) -> Self {
        Self::with_backend_and_private_policy(
            config,
            nic_manager,
            loopback_policy,
            private_network_policy,
            Arc::new(HickoryDnsBackend::new()),
        )
    }

    /// Creates a [`HickorySsrfResolver`] permitting local HTTP custom DoH mocks in tests.
    pub fn new_for_tests(
        config: AppConfig,
        nic_manager: Arc<NicBindingManager>,
        loopback_policy: LoopbackPolicy,
    ) -> Self {
        Self::with_backend_and_private_policy(
            config,
            nic_manager,
            loopback_policy,
            PrivateNetworkPolicy::Deny,
            Arc::new(HickoryDnsBackend::new_for_tests()),
        )
    }

    /// Creates a [`HickorySsrfResolver`] with an injected [`DnsLookupBackend`] (strict [`PrivateNetworkPolicy::Deny`]).
    pub fn with_backend(
        config: AppConfig,
        nic_manager: Arc<NicBindingManager>,
        loopback_policy: LoopbackPolicy,
        backend: Arc<dyn DnsLookupBackend>,
    ) -> Self {
        Self::with_backend_and_private_policy(
            config,
            nic_manager,
            loopback_policy,
            PrivateNetworkPolicy::Deny,
            backend,
        )
    }

    /// Creates a [`HickorySsrfResolver`] with an explicit [`PrivateNetworkPolicy`] and injected [`DnsLookupBackend`].
    pub fn with_backend_and_private_policy(
        config: AppConfig,
        nic_manager: Arc<NicBindingManager>,
        loopback_policy: LoopbackPolicy,
        private_network_policy: PrivateNetworkPolicy,
        backend: Arc<dyn DnsLookupBackend>,
    ) -> Self {
        Self {
            inner: Arc::new(ResolverInner {
                config: RwLock::new(config),
                nic_manager,
                loopback_policy,
                private_network_policy,
                backend,
                cache: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Updates the DNS configuration snapshot and flushes stale cached entries.
    pub fn update_config(&self, cfg: AppConfig) {
        *self.inner.config.write().unwrap_or_else(|e| e.into_inner()) = cfg;
        self.flush_cache();
    }

    /// Flushes all cached DNS entries immediately (called on `AdapterChanged` / `VpnKillSwitchTripped`).
    pub fn flush_cache(&self) {
        self.inner
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.inner.backend.invalidate_caches();
    }

    /// Returns the configured [`LoopbackPolicy`].
    pub fn loopback_policy(&self) -> LoopbackPolicy {
        self.inner.loopback_policy
    }

    /// Returns the configured [`PrivateNetworkPolicy`].
    pub fn private_network_policy(&self) -> PrivateNetworkPolicy {
        self.inner.private_network_policy
    }

    /// Returns `true` when both [`PrivateNetworkPolicy::AllowRoutableLan`] and
    /// `AppConfig::allow_private_network_downloads` are enabled.
    pub fn allows_routable_private_lan(&self) -> bool {
        self.inner.private_network_policy == PrivateNetworkPolicy::AllowRoutableLan
            && self
                .inner
                .config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .allow_private_network_downloads
    }

    /// Validates a host string against SSRF rules before dialing or DNS lookup.
    pub fn validate_target_host(&self, host: &str) -> MhsResult<()> {
        self.validate_target_host_with_mode(host, self.allows_routable_private_lan())
    }

    /// Strictly validates a host string under public-only SSRF rules (ignoring `AllowRoutableLan`).
    pub(crate) fn validate_target_host_strict(&self, host: &str) -> MhsResult<()> {
        self.validate_target_host_with_mode(host, false)
    }

    fn validate_target_host_with_mode(&self, host: &str, allow_private_lan: bool) -> MhsResult<()> {
        let clean = host
            .trim()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .trim_end_matches('.');
        if clean.is_empty() {
            return Err(MhsError::SsrfBlocked("empty target host".into()));
        }
        if clean.contains('%') {
            return Err(MhsError::SsrfBlocked(format!(
                "scoped IPv6 zone host rejected: {clean}"
            )));
        }
        if self.inner.loopback_policy == LoopbackPolicy::AllowLoopbackLiteral
            && is_loopback_host_name(clean)
        {
            return Ok(());
        }
        if allow_private_lan {
            if is_always_blocked_ssrf_hostname(clean) {
                return Err(MhsError::SsrfBlocked(format!(
                    "host '{clean}' is blocked by SSRF policy"
                )));
            }
            return Ok(());
        }
        if is_disallowed_hostname(clean) {
            return Err(MhsError::SsrfBlocked(format!(
                "host '{clean}' is blocked by SSRF policy"
            )));
        }
        Ok(())
    }

    fn is_ip_allowed_with_mode(
        &self,
        requested_host_is_loopback: bool,
        ip: IpAddr,
        allow_private_lan: bool,
    ) -> bool {
        if self.inner.loopback_policy == LoopbackPolicy::AllowLoopbackLiteral
            && requested_host_is_loopback
            && ip.is_loopback()
            && !is_non_loopback_internal(ip)
        {
            return true;
        }
        if allow_private_lan {
            return !is_always_blocked_ssrf_ip(ip);
        }
        !is_disallowed_internal_ip(ip)
    }

    /// Resolves `host` to validated, NIC-compatible `IpAddr`s (zero DNS-rebinding TOCTOU).
    pub async fn resolve_ips_for_host(&self, host: &str) -> MhsResult<Vec<IpAddr>> {
        self.resolve_ips_for_host_with_mode(host, self.allows_routable_private_lan())
            .await
    }

    /// Resolves `host` strictly under public-only SSRF rules (`allow_private_lan = false`),
    /// regardless of [`PrivateNetworkPolicy::AllowRoutableLan`]. Uses an isolated DNS cache key.
    pub async fn resolve_ips_for_host_strict(&self, host: &str) -> MhsResult<Vec<IpAddr>> {
        self.resolve_ips_for_host_with_mode(host, false).await
    }

    async fn resolve_ips_for_host_with_mode(
        &self,
        host: &str,
        allow_private_lan: bool,
    ) -> MhsResult<Vec<IpAddr>> {
        let clean = host
            .trim()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .trim_end_matches('.');
        self.validate_target_host_with_mode(clean, allow_private_lan)?;

        let binding = self.inner.nic_manager.resolve_active_binding()?;

        // Handle literal IPs directly (including NIC family enforcement).
        if let Ok(ip) = clean.parse::<IpAddr>() {
            if !self.is_ip_allowed_with_mode(is_loopback_host_name(clean), ip, allow_private_lan) {
                return Err(MhsError::SsrfBlocked(format!(
                    "IP address {ip} is blocked by SSRF policy"
                )));
            }
            if let Some(ref b) = binding
                && !b.supports_family(IpFamily::from_addr(ip))
            {
                return Err(MhsError::VpnKillSwitch(format!(
                    "VPN kill-switch blocked {ip}: bound adapter '{}' lacks matching IP family",
                    b.adapter_name
                )));
            }
            return Ok(vec![ip]);
        }

        let lower = clean.to_ascii_lowercase();
        let req_is_localhost = lower == "localhost" || lower.ends_with(".localhost");
        let cfg = self
            .inner
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mode = DnsMode::from_config(&cfg);
        let nic_epoch = self.inner.nic_manager.epoch();
        let lan_flag = u8::from(allow_private_lan);
        let cache_key = format!(
            "{lower}|{mode:?}|{}|{}|{}|{nic_epoch}|lan={lan_flag}",
            cfg.dns_provider.trim(),
            cfg.plain_dns_server.trim(),
            cfg.custom_doh_url.trim()
        );

        let now = Instant::now();
        {
            let mut cache = self.inner.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rec) = cache.get(&cache_key) {
                if rec.expires_at > now {
                    return Self::filter_for_binding(&rec.ips, binding.as_ref());
                }
                cache.remove(&cache_key);
            }
        }

        let raw_ips = self
            .inner
            .backend
            .lookup_ips(&lower, &cfg, binding.as_ref())
            .await?;
        if raw_ips.is_empty() {
            return Err(MhsError::NotFound(format!(
                "DNS returned no addresses for {lower}"
            )));
        }

        let ssrf_safe: Vec<IpAddr> = raw_ips
            .into_iter()
            .filter(|ip| self.is_ip_allowed_with_mode(req_is_localhost, *ip, allow_private_lan))
            .collect();
        if ssrf_safe.is_empty() {
            return Err(MhsError::SsrfBlocked(format!(
                "all resolved addresses for '{lower}' are blocked by SSRF policy"
            )));
        }

        let ttl = match mode {
            DnsMode::Plain => PLAIN_DNS_CACHE_TTL,
            DnsMode::Encrypted | DnsMode::System => DOH_CACHE_TTL,
        };
        {
            let mut cache = self.inner.cache.lock().unwrap_or_else(|e| e.into_inner());
            if cache.len() >= MAX_DNS_CACHE_ENTRIES {
                cache.retain(|_, v| v.expires_at > now);
                if cache.len() >= MAX_DNS_CACHE_ENTRIES {
                    cache.clear();
                }
            }
            cache.insert(
                cache_key,
                CachedDnsRecord {
                    ips: ssrf_safe.clone(),
                    expires_at: Instant::now() + ttl,
                },
            );
        }

        Self::filter_for_binding(&ssrf_safe, binding.as_ref())
    }

    fn filter_for_binding(
        ips: &[IpAddr],
        binding: Option<&ResolvedNicBinding>,
    ) -> MhsResult<Vec<IpAddr>> {
        let Some(b) = binding else {
            return Ok(ips.to_vec());
        };
        let matching: Vec<IpAddr> = ips
            .iter()
            .copied()
            .filter(|ip| b.supports_family(IpFamily::from_addr(*ip)))
            .collect();
        if matching.is_empty() {
            return Err(MhsError::VpnKillSwitch(format!(
                "VPN kill-switch blocked transfer: resolved addresses have no IP family supported by bound adapter '{}'",
                b.adapter_name
            )));
        }
        Ok(matching)
    }

    /// Resolves `host` to `SocketAddr`s with `port` (used by `SubprocessLoopbackProxy`).
    pub async fn resolve_socket_addrs(&self, host: &str, port: u16) -> MhsResult<Vec<SocketAddr>> {
        let ips = self.resolve_ips_for_host(host).await?;
        Ok(ips
            .into_iter()
            .map(|ip| SocketAddr::new(ip, port))
            .collect())
    }

    /// Strictly resolves `host` to public-only `SocketAddr`s with `port` (used for PAC fetches).
    pub(crate) async fn resolve_socket_addrs_strict(
        &self,
        host: &str,
        port: u16,
    ) -> MhsResult<Vec<SocketAddr>> {
        let ips = self.resolve_ips_for_host_strict(host).await?;
        Ok(ips
            .into_iter()
            .map(|ip| SocketAddr::new(ip, port))
            .collect())
    }

    /// Resolves `host` to its primary IP and coarse GeoIP country code (`"UN"` / `"LO"` / `"BD"` / ...).
    pub async fn resolve_with_geoip(&self, host: &str) -> MhsResult<(IpAddr, &'static str)> {
        let ips = self.resolve_ips_for_host(host).await?;
        let primary = ips.iter().copied().find(IpAddr::is_ipv4).unwrap_or(ips[0]);
        Ok((primary, lookup_geoip_code(primary)))
    }
}

impl Resolve for HickorySsrfResolver {
    fn resolve(&self, name: ReqwestDnsName) -> Resolving {
        let resolver = self.clone();
        let host = name.as_str().to_string();
        Box::pin(async move {
            let ips = resolver
                .resolve_ips_for_host(&host)
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            let addrs: Addrs = Box::new(ips.into_iter().map(|ip| SocketAddr::new(ip, 0)));
            Ok(addrs)
        })
    }
}

/// Adapter implementing `reqwest::dns::Resolve` with strict public-only SSRF enforcement
/// (used for internal fetches such as PAC scripts that must never target private LANs).
#[derive(Clone)]
pub(crate) struct StrictSsrfReqwestResolver(pub(crate) HickorySsrfResolver);

impl Resolve for StrictSsrfReqwestResolver {
    fn resolve(&self, name: ReqwestDnsName) -> Resolving {
        let resolver = self.0.clone();
        let host = name.as_str().to_string();
        Box::pin(async move {
            let ips = resolver
                .resolve_ips_for_host_strict(&host)
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            let addrs: Addrs = Box::new(ips.into_iter().map(|ip| SocketAddr::new(ip, 0)));
            Ok(addrs)
        })
    }
}
