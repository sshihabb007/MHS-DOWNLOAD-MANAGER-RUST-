use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use mhs_core::error::{MhsError, MhsResult};
use mhs_core::models::AppConfig;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use zeroize::Zeroizing;

use crate::client::NetworkPolicyManager;
use crate::dns::{HickorySsrfResolver, LoopbackPolicy, StrictSsrfReqwestResolver};
use crate::nic_watcher::{IpFamily, NicBindingManager, ResolvedNicBinding, dial_tcp_bound};
use crate::pac::{PacEvaluator, PacRoute, parse_pac_route, sanitize_host_token};
use crate::relay::{LoopbackRelay, UpstreamConnection, UpstreamDialer};

/// Maximum concurrent connections accepted by [`SubprocessLoopbackProxy`] (`48`, matching C#).
pub const MAX_CONCURRENT_SUBPROCESS_CONNECTIONS: usize = 48;
/// Default concurrency cap for the internal NIC-bound relay when `bound_network_adapter` is set.
pub(crate) const INTERNAL_NIC_PROXY_MAX_CONNECTIONS: usize = 512;

const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const UPSTREAM_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
const PAC_FETCH_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub(crate) struct ProxyDeps {
    pub config: Arc<RwLock<AppConfig>>,
    pub nic_manager: Arc<NicBindingManager>,
    pub resolver: Arc<HickorySsrfResolver>,
    pub pac_evaluator: Arc<PacEvaluator>,
}

#[derive(Debug, Clone)]
enum UpstreamRoute {
    Direct,
    HttpProxy {
        host: String,
        port: u16,
        user: String,
        pass: Zeroizing<String>,
    },
    Socks5 {
        host: String,
        port: u16,
        user: String,
        pass: Zeroizing<String>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DialMode {
    Standard,
    StrictDirectOnly,
}

struct SubprocessDialer {
    deps: ProxyDeps,
    mode: DialMode,
}

impl UpstreamDialer for SubprocessDialer {
    fn dial<'a>(
        &'a self,
        target_host: &'a str,
        target_port: u16,
        full_url: &'a str,
        is_connect_tunnel: bool,
    ) -> Pin<Box<dyn Future<Output = MhsResult<UpstreamConnection>> + Send + 'a>> {
        Box::pin(connect_upstream_tcp(
            target_host,
            target_port,
            full_url,
            is_connect_tunnel,
            &self.deps,
            self.mode,
        ))
    }
}

/// Ephemeral authenticated loopback HTTP/`CONNECT` proxy for external child tools (`yt-dlp`, `gallery-dl`)
/// and internal VPN NIC (`IP_UNICAST_IF`) socket binding.
///
/// Binds `127.0.0.1:0` with `WSA_FLAG_NO_HANDLE_INHERIT`, uses constant-time Basic auth
/// (`mhs_<16hex>:<32hex>`), caps concurrency via semaphore across full `CONNECT` tunnel lifetimes,
/// and enforces SSRF + fail-closed VPN NIC binding (`IP_UNICAST_IF` / `IPV6_UNICAST_IF` + `bind`).
pub struct SubprocessLoopbackProxy {
    relay: LoopbackRelay,
}

impl SubprocessLoopbackProxy {
    /// Returns `true` when external subprocesses require the local proxy (SOCKS5, PAC, non-System DNS, or bound NIC).
    pub fn needs_local_relay(cfg: &AppConfig) -> bool {
        let p_mode = cfg.proxy_mode.trim();
        if (p_mode.eq_ignore_ascii_case("SOCKS5") || cfg.use_socks_proxy)
            && (!cfg.socks_host.trim().is_empty() || !cfg.proxy_address.trim().is_empty())
        {
            return true;
        }
        if p_mode.eq_ignore_ascii_case("PAC") && !cfg.pac_script_url.trim().is_empty() {
            return true;
        }
        if !cfg.dns_mode.trim().is_empty() && !cfg.dns_mode.trim().eq_ignore_ascii_case("System") {
            return true;
        }
        if !cfg.bound_network_adapter.trim().is_empty()
            && !crate::nic_watcher::is_any_adapter_spec(&cfg.bound_network_adapter)
        {
            return true;
        }
        false
    }

    /// Starts the ephemeral loopback proxy on `127.0.0.1:0` with `WSA_FLAG_NO_HANDLE_INHERIT` and cap `48`.
    pub async fn start(policy: Arc<NetworkPolicyManager>) -> MhsResult<Self> {
        Self::start_with_max_connections(policy, MAX_CONCURRENT_SUBPROCESS_CONNECTIONS).await
    }

    /// Starts the ephemeral loopback proxy with an explicit concurrent tunnel/connection cap.
    pub async fn start_with_max_connections(
        policy: Arc<NetworkPolicyManager>,
        max_connections: usize,
    ) -> MhsResult<Self> {
        let rt = tokio::runtime::Handle::current();
        Self::start_with_deps_and_handle(policy.proxy_deps(), max_connections, false, &rt)
    }

    pub(crate) fn start_with_deps_and_handle(
        deps: ProxyDeps,
        max_connections: usize,
        direct_only: bool,
        rt: &tokio::runtime::Handle,
    ) -> MhsResult<Self> {
        let mode = if direct_only {
            DialMode::StrictDirectOnly
        } else {
            DialMode::Standard
        };
        let dialer = Arc::new(SubprocessDialer { deps, mode });
        let relay = LoopbackRelay::start_with_handle(dialer, max_connections, rt)?;
        Ok(Self { relay })
    }

    /// Returns the bound loopback socket address (`127.0.0.1:<port>`).
    pub fn listen_addr(&self) -> SocketAddr {
        self.relay.listen_addr()
    }

    /// Returns the raw Win32 socket handle of the listener for inheritance checks.
    pub fn listener_raw_socket(&self) -> isize {
        self.relay.listener_raw_socket()
    }

    /// Returns the ephemeral `mhs_<16hex>` username.
    pub fn username(&self) -> &str {
        self.relay.username()
    }

    /// Returns the ephemeral `<32hex>` password.
    pub fn password(&self) -> &str {
        self.relay.password()
    }

    /// Returns the number of currently available concurrency semaphore permits.
    pub fn available_permits(&self) -> usize {
        self.relay.available_permits()
    }

    pub(crate) fn take_error_for_host(&self, host: &str, port: u16) -> Option<MhsError> {
        self.relay.take_error_for_host(host, port)
    }

    /// Returns the authenticated `http://mhs_<16hex>:<32hex>@127.0.0.1:<port>` proxy URL.
    pub fn proxy_url(&self) -> Zeroizing<String> {
        self.relay.proxy_url()
    }

    /// Returns the authenticated loopback relay URL so subprocess traffic always stays inside
    /// Rust's SSRF, VPN NIC binding, and upstream proxy enforcement without leaking credentials.
    pub fn effective_subprocess_proxy_url(&self) -> Zeroizing<String> {
        self.proxy_url()
    }

    /// Signals the accept loop to stop immediately.
    pub fn stop(&self) {
        self.relay.stop();
    }
}

pub(crate) async fn build_direct_nic_reqwest_client(
    deps: &ProxyDeps,
    binding: Option<&ResolvedNicBinding>,
) -> MhsResult<(reqwest::Client, Option<LoopbackRelay>)> {
    let builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(PAC_FETCH_TIMEOUT)
        .connect_timeout(UPSTREAM_CONNECT_TIMEOUT)
        .no_hickory_dns()
        .dns_resolver(Arc::new(StrictSsrfReqwestResolver(
            deps.resolver.as_ref().clone(),
        )));

    if binding.is_some() {
        let dialer = Arc::new(SubprocessDialer {
            deps: deps.clone(),
            mode: DialMode::StrictDirectOnly,
        });
        let relay = LoopbackRelay::start(dialer, 32).await?;
        let proxy = reqwest::Proxy::all(relay.proxy_url().as_str())
            .map_err(|e| MhsError::Internal(format!("NIC direct proxy URL error: {e}")))?;
        let client = builder
            .proxy(proxy)
            .build()
            .map_err(|e| MhsError::Internal(format!("NIC direct client build error: {e}")))?;
        Ok((client, Some(relay)))
    } else {
        let client = builder
            .no_proxy()
            .build()
            .map_err(|e| MhsError::Internal(format!("direct client build error: {e}")))?;
        Ok((client, None))
    }
}

async fn resolve_effective_route(
    full_url: &str,
    target_host: &str,
    deps: &ProxyDeps,
    binding: Option<&ResolvedNicBinding>,
    direct_only: bool,
) -> MhsResult<UpstreamRoute> {
    if direct_only {
        return Ok(UpstreamRoute::Direct);
    }
    let cfg = deps
        .config
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let mode = cfg.proxy_mode.trim();
    let user = cfg.proxy_user.trim().to_string();
    let pass = Zeroizing::new(cfg.proxy_password.expose().to_string());

    if mode.eq_ignore_ascii_case("SOCKS5") || cfg.use_socks_proxy {
        let raw_host = if !cfg.socks_host.trim().is_empty() {
            cfg.socks_host.trim()
        } else {
            cfg.proxy_address.trim()
        };
        let host = sanitize_host_token(raw_host).ok_or_else(|| {
            MhsError::InvalidUrl(format!(
                "SOCKS5 proxy enabled without a valid socks_host: {raw_host:?}"
            ))
        })?;
        let port = if cfg.socks_port > 0 && cfg.socks_port <= 65535 {
            cfg.socks_port as u16
        } else {
            1080
        };
        return Ok(UpstreamRoute::Socks5 {
            host,
            port,
            user,
            pass,
        });
    }

    if mode.eq_ignore_ascii_case("Manual") || cfg.use_http_proxy {
        let host = sanitize_host_token(cfg.proxy_address.trim()).ok_or_else(|| {
            MhsError::InvalidUrl(format!(
                "Manual HTTP proxy enabled without a valid proxy_address: {:?}",
                cfg.proxy_address
            ))
        })?;
        let port = if cfg.proxy_port > 0 && cfg.proxy_port <= 65535 {
            cfg.proxy_port as u16
        } else {
            8080
        };
        return Ok(UpstreamRoute::HttpProxy {
            host,
            port,
            user,
            pass,
        });
    }

    if mode.eq_ignore_ascii_case("PAC") && !cfg.pac_script_url.trim().is_empty() {
        let pac_url = cfg.pac_script_url.trim();
        let script = if let Some(cached) = deps.pac_evaluator.cached_script(pac_url) {
            cached
        } else {
            let (pac_client, _relay_guard) = build_direct_nic_reqwest_client(deps, binding).await?;
            deps.pac_evaluator
                .load_pac_script(pac_url, &pac_client, &deps.nic_manager, &deps.resolver)
                .await?
        };
        let token = crate::pac::evaluate_pac_find_proxy_for_url(&script, full_url, target_host);
        return match parse_pac_route(&token) {
            PacRoute::Direct => Ok(UpstreamRoute::Direct),
            PacRoute::HttpProxy { host, port } => Ok(UpstreamRoute::HttpProxy {
                host,
                port,
                user,
                pass,
            }),
            PacRoute::Socks5 { host, port } => Ok(UpstreamRoute::Socks5 {
                host,
                port,
                user,
                pass,
            }),
        };
    }

    Ok(UpstreamRoute::Direct)
}

async fn dial_addrs_respecting_nic_and_loopback(
    addrs: &[SocketAddr],
    binding: Option<&ResolvedNicBinding>,
    allow_loopback: bool,
) -> MhsResult<TcpStream> {
    if addrs.is_empty() {
        return Err(MhsError::Io(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            "no target socket addresses available",
        )));
    }

    let mut remote_addrs = Vec::new();
    let mut loopback_addrs = Vec::new();
    let mut family_incompatible = false;

    for &sa in addrs {
        let fam = IpFamily::from_socket_addr(sa);
        if let Some(b) = binding
            && !b.supports_family(fam)
        {
            family_incompatible = true;
            continue;
        }
        if sa.ip().is_loopback() && allow_loopback {
            loopback_addrs.push(sa);
        } else {
            remote_addrs.push(sa);
        }
    }

    if !remote_addrs.is_empty() {
        return dial_tcp_bound(&remote_addrs, binding, UPSTREAM_CONNECT_TIMEOUT).await;
    }
    if !loopback_addrs.is_empty() {
        // Bind to loopback only AFTER `binding.supports_family` and caller policy allow loopback.
        return dial_tcp_bound(&loopback_addrs, None, UPSTREAM_CONNECT_TIMEOUT).await;
    }
    if family_incompatible && let Some(b) = binding {
        return Err(MhsError::VpnKillSwitch(format!(
            "VPN kill-switch blocked connection: bound adapter '{}' lacks IP family for target",
            b.adapter_name
        )));
    }
    dial_tcp_bound(addrs, binding, UPSTREAM_CONNECT_TIMEOUT).await
}

async fn dial_proxy_endpoint(
    proxy_host: &str,
    proxy_port: u16,
    binding: Option<&ResolvedNicBinding>,
    resolver: &HickorySsrfResolver,
) -> MhsResult<TcpStream> {
    let clean = proxy_host.trim().trim_matches(['[', ']']);
    let addrs: Vec<SocketAddr> = if let Ok(ip) = clean.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, proxy_port)]
    } else {
        resolver.resolve_socket_addrs(clean, proxy_port).await?
    };

    // Allow explicitly configured loopback proxies (e.g. 127.0.0.1:9050) ONLY after confirming
    // active bound NIC status + IP family match; all non-loopback proxies enforce `IP_UNICAST_IF`.
    dial_addrs_respecting_nic_and_loopback(&addrs, binding, true).await
}

async fn connect_upstream_tcp(
    target_host: &str,
    target_port: u16,
    full_url: &str,
    is_connect_tunnel: bool,
    deps: &ProxyDeps,
    mode: DialMode,
) -> MhsResult<UpstreamConnection> {
    let strict_direct = mode == DialMode::StrictDirectOnly;
    // 1. Fail-closed VPN kill-switch validation before any DNS or socket call.
    let binding = deps.nic_manager.resolve_active_binding()?;

    // 2. Enforce SSRF host/IP policy on target BEFORE resolving or forwarding through any upstream proxy.
    if strict_direct {
        deps.resolver.validate_target_host_strict(target_host)?;
    } else {
        deps.resolver.validate_target_host(target_host)?;
    }

    let route =
        resolve_effective_route(full_url, target_host, deps, binding.as_ref(), strict_direct)
            .await?;
    match route {
        UpstreamRoute::Socks5 {
            host,
            port,
            user,
            pass,
        } => {
            let mut stream =
                dial_proxy_endpoint(&host, port, binding.as_ref(), &deps.resolver).await?;
            tokio::time::timeout(
                UPSTREAM_HANDSHAKE_TIMEOUT,
                socks5_connect_domain(&mut stream, target_host, target_port, &user, pass.as_str()),
            )
            .await
            .map_err(|_| {
                MhsError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "SOCKS5 upstream handshake timed out",
                ))
            })??;
            Ok(UpstreamConnection {
                stream,
                is_upstream_http_proxy: false,
                upstream_proxy_auth: None,
                tunnel_leftover: Vec::new(),
            })
        }
        UpstreamRoute::HttpProxy {
            host,
            port,
            user,
            pass,
        } => {
            let mut stream =
                dial_proxy_endpoint(&host, port, binding.as_ref(), &deps.resolver).await?;
            let auth_hdr = (!user.is_empty()).then(|| {
                let raw = Zeroizing::new(format!("{user}:{}", pass.as_str()));
                Zeroizing::new(format!("Basic {}", STANDARD.encode(raw.as_bytes())))
            });
            if is_connect_tunnel {
                let mut cmd = format!(
                    "CONNECT {target_host}:{target_port} HTTP/1.1\r\nHost: {target_host}:{target_port}\r\n"
                );
                if let Some(ref auth) = auth_hdr {
                    cmd.push_str("Proxy-Authorization: ");
                    cmd.push_str(auth.as_str());
                    cmd.push_str("\r\n");
                }
                cmd.push_str("\r\n");
                stream.write_all(cmd.as_bytes()).await?;
                let tunnel_leftover = tokio::time::timeout(
                    UPSTREAM_HANDSHAKE_TIMEOUT,
                    read_upstream_connect_200(&mut stream),
                )
                .await
                .map_err(|_| {
                    MhsError::Io(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "upstream HTTP proxy CONNECT timed out",
                    ))
                })??;
                Ok(UpstreamConnection {
                    stream,
                    is_upstream_http_proxy: false,
                    upstream_proxy_auth: None,
                    tunnel_leftover,
                })
            } else {
                Ok(UpstreamConnection {
                    stream,
                    is_upstream_http_proxy: true,
                    upstream_proxy_auth: auth_hdr,
                    tunnel_leftover: Vec::new(),
                })
            }
        }
        UpstreamRoute::Direct => {
            let addrs = if strict_direct {
                deps.resolver
                    .resolve_socket_addrs_strict(target_host, target_port)
                    .await?
            } else {
                deps.resolver
                    .resolve_socket_addrs(target_host, target_port)
                    .await?
            };
            let allow_loopback =
                deps.resolver.loopback_policy() == LoopbackPolicy::AllowLoopbackLiteral;
            let stream =
                dial_addrs_respecting_nic_and_loopback(&addrs, binding.as_ref(), allow_loopback)
                    .await?;
            Ok(UpstreamConnection {
                stream,
                is_upstream_http_proxy: false,
                upstream_proxy_auth: None,
                tunnel_leftover: Vec::new(),
            })
        }
    }
}

async fn read_upstream_connect_200(stream: &mut TcpStream) -> MhsResult<Vec<u8>> {
    let mut acc = Vec::with_capacity(512);
    let mut tmp = [0u8; 512];
    let hdr_end;
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Err(MhsError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "upstream HTTP proxy closed during CONNECT",
            )));
        }
        acc.extend_from_slice(&tmp[..n]);
        if let Some(pos) = acc.windows(4).position(|w| w == b"\r\n\r\n") {
            hdr_end = pos;
            break;
        }
        if acc.len() > 16_384 {
            return Err(MhsError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "upstream HTTP proxy CONNECT header exceeded 16 KiB",
            )));
        }
    }
    let text = String::from_utf8_lossy(&acc[..hdr_end]);
    let status_line = text.lines().next().unwrap_or("");
    if !status_line.contains(" 200 ") && !status_line.ends_with(" 200") {
        return Err(MhsError::Io(std::io::Error::other(format!(
            "upstream HTTP proxy refused CONNECT: {status_line}"
        ))));
    }
    Ok(acc[hdr_end + 4..].to_vec())
}

async fn socks5_connect_domain(
    stream: &mut TcpStream,
    target_host: &str,
    target_port: u16,
    user: &str,
    pass: &str,
) -> MhsResult<()> {
    let host_bytes = target_host.as_bytes();
    if host_bytes.is_empty() || host_bytes.len() > 255 {
        return Err(MhsError::InvalidUrl(
            "target host exceeds SOCKS5 255-byte domain limit".into(),
        ));
    }

    let has_auth = !user.is_empty();
    let greeting: &[u8] = if has_auth {
        &[0x05, 0x02, 0x00, 0x02]
    } else {
        &[0x05, 0x01, 0x00]
    };
    stream.write_all(greeting).await?;

    let mut choice = [0u8; 2];
    stream.read_exact(&mut choice).await?;
    if choice[0] != 0x05 || choice[1] == 0xFF {
        return Err(MhsError::Io(std::io::Error::other(
            "SOCKS5 proxy rejected authentication methods",
        )));
    }
    if choice[1] == 0x02 {
        let u_bytes = user.as_bytes();
        let p_bytes = pass.as_bytes();
        if u_bytes.len() > 255 || p_bytes.len() > 255 {
            return Err(MhsError::AuthRequired(
                "SOCKS5 credentials exceed RFC 1929 255-byte limit".into(),
            ));
        }
        let mut pkt = Zeroizing::new(Vec::with_capacity(3 + u_bytes.len() + p_bytes.len()));
        pkt.push(0x01);
        pkt.push(u_bytes.len() as u8);
        pkt.extend_from_slice(u_bytes);
        pkt.push(p_bytes.len() as u8);
        pkt.extend_from_slice(p_bytes);
        stream.write_all(&pkt).await?;

        let mut auth_resp = [0u8; 2];
        stream.read_exact(&mut auth_resp).await?;
        if auth_resp[1] != 0x00 {
            return Err(MhsError::AuthRequired(
                "SOCKS5 username/password authentication failed".into(),
            ));
        }
    }

    // Remote DNS resolution (`ATYP = 0x03`) guarantees zero local DNS leaks.
    let mut req = Vec::with_capacity(7 + host_bytes.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, host_bytes.len() as u8]);
    req.extend_from_slice(host_bytes);
    req.push((target_port >> 8) as u8);
    req.push((target_port & 0xFF) as u8);
    stream.write_all(&req).await?;

    let mut hdr = [0u8; 4];
    stream.read_exact(&mut hdr).await?;
    if hdr[1] != 0x00 {
        return Err(MhsError::Io(std::io::Error::other(format!(
            "SOCKS5 CONNECT failed with code {}",
            hdr[1]
        ))));
    }
    let skip_len = match hdr[3] {
        0x01 => 4 + 2,
        0x04 => 16 + 2,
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
