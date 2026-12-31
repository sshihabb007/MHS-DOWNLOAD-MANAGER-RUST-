use std::collections::HashMap;
use std::error::Error as StdError;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

use arc_swap::ArcSwap;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use mhs_core::checksum::{ExpectedChecksum, extract_server_digest_spec};
use mhs_core::error::{MhsError, MhsResult};
use mhs_core::models::{AppConfig, SiteLoginCredential};
use mhs_core::path_safety::sanitize_file_name;
use mhs_core::ssrf::{
    is_always_blocked_ssrf_hostname, is_browser_service_worker_virtual_url, is_disallowed_hostname,
    is_routable_private_lan_hostname, is_routable_private_lan_ip, validate_external_uri,
};
use regex::Regex;
use reqwest::Method;
use reqwest::header::{
    ACCEPT, ACCEPT_RANGES, AUTHORIZATION, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE,
    CONTENT_TYPE, COOKIE, ETAG, HeaderMap, HeaderName, HeaderValue, IF_RANGE, LAST_MODIFIED,
    LOCATION, ORIGIN, RANGE, REFERER, SET_COOKIE, USER_AGENT,
};
use url::Url;

use crate::dns::{
    HickorySsrfResolver, LoopbackPolicy, PrivateNetworkPolicy, is_loopback_host_name,
};
use crate::geoip::lookup_geoip_code;
use crate::nic_watcher::{IpFamily, NetworkEvent, NicBindingManager, ResolvedNicBinding};
use crate::pac::{PacEvaluator, PacRoute, parse_pac_route, sanitize_host_token};
use crate::relay::{ERR_TAG_KILL_SWITCH, ERR_TAG_SSRF, HEADER_MHS_ERROR};
use crate::subprocess_proxy::{
    INTERNAL_NIC_PROXY_MAX_CONNECTIONS, ProxyDeps, SubprocessLoopbackProxy,
    build_direct_nic_reqwest_client,
};

/// Maximum HTTP redirect hops allowed per request (`10`, matching C# `MaxHttpRedirects`).
pub const MAX_HTTP_REDIRECTS: usize = 10;
/// Threshold (`512 KiB`) under which an HTML response for a binary target is treated as an error page.
pub const MAX_HTML_INTERSTITIAL_BYTES: i64 = 512 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(25);
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const OWN_FALLBACK_USER_AGENT: &str = concat!("MHS-Download-Manager/", env!("CARGO_PKG_VERSION"));

/// Apple VisionOS YouTube InnerTube User-Agent matching C# `MehediYouTubeInnerTubeResolver.ShihabVisionOsUserAgent`.
pub const GOOGLEVIDEO_VISIONOS_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";
/// Android YouTube InnerTube User-Agent matching C# `MehediYouTubeInnerTubeResolver.ShihabAndroidUserAgent`.
pub const GOOGLEVIDEO_ANDROID_USER_AGENT: &str =
    "com.google.android.youtube/20.10.38 (Linux; U; Android 14) gzip";
/// iOS YouTube InnerTube User-Agent matching C# `MehediYouTubeInnerTubeResolver.MehediIosUserAgent`.
pub const GOOGLEVIDEO_IOS_USER_AGENT: &str =
    "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)";

fn content_range_total_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| Regex::new(r"/(\d+)").expect("valid Content-Range regex"))
}

fn cd_ext_param_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| {
        Regex::new(r#"(?i)filename\*\s*=\s*(?:"([^"]+)"|([^;\r\n]+))"#)
            .expect("valid Content-Disposition filename* regex")
    })
}

fn cd_quoted_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| {
        Regex::new(r#"(?i)filename\s*=\s*"((?:\\.|[^"])+)""#)
            .expect("valid Content-Disposition quoted filename regex")
    })
}

fn cd_unquoted_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| {
        Regex::new(r"(?i)filename\s*=\s*([^;\r\n]+)")
            .expect("valid Content-Disposition unquoted filename regex")
    })
}

fn rfc2047_word_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| {
        Regex::new(r"=\?([^?\r\n]+)\?([BbQq])\?([^?\r\n]+)\?=")
            .expect("valid RFC 2047 encoded-word regex")
    })
}

#[derive(Clone)]
struct CachedClients {
    epoch: u64,
    primary_client: reqwest::Client,
}

pub type SecretUnsealer = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Coordinates DNS mode, VPN NIC binding, proxy/PAC routing, and HTTP/2 client pool eviction (`SEC-09`).
pub struct NetworkPolicyManager {
    config: Arc<ArcSwap<AppConfig>>,
    nic_manager: Arc<NicBindingManager>,
    resolver: Arc<HickorySsrfResolver>,
    pac_evaluator: Arc<PacEvaluator>,
    pool_epoch: AtomicU64,
    last_nic_epoch: AtomicU64,
    cached_clients: Mutex<Option<CachedClients>>,
    internal_nic_proxy: Mutex<Option<Arc<SubprocessLoopbackProxy>>>,
    watcher_started: Mutex<bool>,
    secret_unsealer: RwLock<Option<SecretUnsealer>>,
}

impl Drop for NetworkPolicyManager {
    fn drop(&mut self) {
        if let Some(proxy) = self
            .internal_nic_proxy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            proxy.stop();
        }
    }
}

impl NetworkPolicyManager {
    /// Creates a [`NetworkPolicyManager`] with production [`LoopbackPolicy::Deny`].
    pub fn new(config: AppConfig) -> Arc<Self> {
        let nic = Arc::new(NicBindingManager::new(config.bound_network_adapter.clone()));
        Self::with_components(config, nic, LoopbackPolicy::Deny)
    }

    /// Creates a [`NetworkPolicyManager`] from an explicit [`NicBindingManager`] and [`LoopbackPolicy`]
    /// with strict [`PrivateNetworkPolicy::Deny`].
    pub fn with_components(
        config: AppConfig,
        nic_manager: Arc<NicBindingManager>,
        loopback_policy: LoopbackPolicy,
    ) -> Arc<Self> {
        Self::with_components_and_private_policy(
            config,
            nic_manager,
            loopback_policy,
            PrivateNetworkPolicy::Deny,
        )
    }

    /// Creates a [`NetworkPolicyManager`] from an explicit [`NicBindingManager`], [`LoopbackPolicy`],
    /// and [`PrivateNetworkPolicy`].
    pub fn with_components_and_private_policy(
        config: AppConfig,
        nic_manager: Arc<NicBindingManager>,
        loopback_policy: LoopbackPolicy,
        private_network_policy: PrivateNetworkPolicy,
    ) -> Arc<Self> {
        let resolver = Arc::new(HickorySsrfResolver::with_private_network_policy(
            config.clone(),
            nic_manager.clone(),
            loopback_policy,
            private_network_policy,
        ));
        Self::with_resolver(config, nic_manager, resolver)
    }

    /// Creates a [`NetworkPolicyManager`] with a pre-built [`HickorySsrfResolver`] (for tests or custom backends).
    pub fn with_resolver(
        config: AppConfig,
        nic_manager: Arc<NicBindingManager>,
        resolver: Arc<HickorySsrfResolver>,
    ) -> Arc<Self> {
        let nic_epoch = nic_manager.epoch();
        let mgr = Arc::new(Self {
            config: Arc::new(ArcSwap::from_pointee(config)),
            nic_manager,
            resolver,
            pac_evaluator: Arc::new(PacEvaluator::new()),
            pool_epoch: AtomicU64::new(1),
            last_nic_epoch: AtomicU64::new(nic_epoch),
            cached_clients: Mutex::new(None),
            internal_nic_proxy: Mutex::new(None),
            watcher_started: Mutex::new(false),
            secret_unsealer: RwLock::new(None),
        });
        mgr.ensure_event_listener();
        mgr
    }

    pub fn set_secret_unsealer(&self, unsealer: SecretUnsealer) {
        *self
            .secret_unsealer
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(unsealer);
    }

    pub fn unseal_secret(&self, raw: &str) -> Option<String> {
        if raw.is_empty() {
            return Some(String::new());
        }
        let guard = self
            .secret_unsealer
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ref f) = *guard {
            return f(raw);
        }
        let is_sealed = raw.starts_with("dpapi2:")
            || raw.starts_with("aes3:")
            || raw.starts_with("aes2:")
            || raw.starts_with("dpapi:");
        if is_sealed {
            None
        } else {
            Some(raw.to_string())
        }
    }

    pub(crate) fn proxy_deps(&self) -> ProxyDeps {
        ProxyDeps {
            config: self.config.clone(),
            nic_manager: self.nic_manager.clone(),
            resolver: self.resolver.clone(),
            pac_evaluator: self.pac_evaluator.clone(),
        }
    }

    /// Returns the listening socket address of the internal NIC-bound loopback relay when active.
    pub fn internal_nic_proxy_addr(&self) -> Option<SocketAddr> {
        self.internal_nic_proxy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|p| p.listen_addr())
    }

    fn take_internal_proxy_error(&self, host: &str, port: u16) -> Option<MhsError> {
        self.internal_nic_proxy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|p| p.take_error_for_host(host, port))
    }

    fn ensure_event_listener(self: &Arc<Self>) {
        let mut started = self
            .watcher_started
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if *started {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        *started = true;
        let mut rx = self.nic_manager.subscribe();
        let weak = Arc::downgrade(self);
        rt.spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(
                        NetworkEvent::AdapterChanged { .. }
                        | NetworkEvent::VpnKillSwitchTripped { .. },
                    ) => {
                        if let Some(this) = weak.upgrade() {
                            this.sync_nic_epoch();
                        } else {
                            break;
                        }
                    }
                    Ok(NetworkEvent::NetworkRestored { .. }) => {
                        if let Some(this) = weak.upgrade() {
                            this.on_network_restored();
                        } else {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        if let Some(this) = weak.upgrade() {
                            this.sync_nic_epoch();
                        } else {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    fn sync_nic_epoch(&self) {
        let cur_nic = self.nic_manager.epoch();
        let prev = self.last_nic_epoch.swap(cur_nic, Ordering::AcqRel);
        if cur_nic != prev {
            self.evict_pools_and_caches();
        }
    }

    fn evict_pools_and_caches(&self) {
        self.pool_epoch.fetch_add(1, Ordering::AcqRel);
        *self
            .cached_clients
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        if let Some(prev_proxy) = self
            .internal_nic_proxy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            prev_proxy.stop();
        }
        self.resolver.flush_cache();
        self.pac_evaluator.clear_cache();
    }

    /// Returns the monotonic HTTP pool epoch (bumps on every NIC change or kill-switch event).
    pub fn pool_epoch(&self) -> u64 {
        self.sync_nic_epoch();
        self.pool_epoch.load(Ordering::Acquire)
    }

    /// Updates the active configuration snapshot, syncing NIC binding, DNS resolver, and evicting pools.
    pub fn update_config(&self, cfg: AppConfig) {
        let adapter = cfg.bound_network_adapter.clone();
        self.config.store(Arc::new(cfg.clone()));
        self.resolver.update_config(cfg);
        self.nic_manager.set_bound_adapter(adapter);
        self.evict_pools_and_caches();
    }

    /// Returns a lock-free shared snapshot of the current [`AppConfig`].
    pub fn config_snapshot(&self) -> Arc<AppConfig> {
        self.config.load_full()
    }

    /// Returns the shared [`NicBindingManager`].
    pub fn nic_manager(&self) -> &Arc<NicBindingManager> {
        &self.nic_manager
    }

    /// Returns the shared [`HickorySsrfResolver`].
    pub fn resolver(&self) -> &Arc<HickorySsrfResolver> {
        &self.resolver
    }

    /// Returns the shared [`PacEvaluator`].
    pub fn pac_evaluator(&self) -> &Arc<PacEvaluator> {
        &self.pac_evaluator
    }

    /// Explicitly notifies the policy manager that the VPN kill-switch tripped.
    pub fn on_vpn_kill_switch_tripped(&self, _reason: &str) {
        self.evict_pools_and_caches();
    }

    /// Explicitly notifies the policy manager that network connectivity restored.
    pub fn on_network_restored(&self) {
        self.sync_nic_epoch();
    }

    fn base_client_builder(&self) -> reqwest::ClientBuilder {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .referer(false)
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            .pool_idle_timeout(POOL_IDLE_TIMEOUT)
            .pool_max_idle_per_host(128)
            .tcp_nodelay(true)
            .tcp_keepalive(Duration::from_secs(15))
            .http2_initial_stream_window_size(Some(2 * 1024 * 1024))
            .http2_initial_connection_window_size(Some(8 * 1024 * 1024))
            .http2_adaptive_window(true)
            .no_hickory_dns()
            .dns_resolver(self.resolver.clone())
    }

    fn build_direct_unbound_client(&self, cfg: &AppConfig) -> MhsResult<reqwest::Client> {
        let mut builder = self.base_client_builder();
        let proxy_mode = cfg.proxy_mode.trim();
        let socks_host = if !cfg.socks_host.trim().is_empty() {
            cfg.socks_host.trim()
        } else {
            cfg.proxy_address.trim()
        };

        if proxy_mode.eq_ignore_ascii_case("SOCKS5") || cfg.use_socks_proxy {
            let clean_host = sanitize_host_token(socks_host).ok_or_else(|| {
                MhsError::InvalidUrl(format!(
                    "SOCKS5 proxy enabled without a valid socks_host: {socks_host:?}"
                ))
            })?;
            let port = if cfg.socks_port > 0 && cfg.socks_port <= 65535 {
                cfg.socks_port as u16
            } else {
                1080
            };
            let proxy_url = format_host_port_url("socks5h", &clean_host, port);
            let mut proxy = reqwest::Proxy::all(&proxy_url)
                .map_err(|e| MhsError::InvalidUrl(format!("invalid SOCKS5 proxy URL: {e}")))?
                .no_proxy(reqwest::NoProxy::from_string("localhost,127.0.0.1,::1"));
            if !cfg.proxy_user.trim().is_empty() {
                proxy = proxy.basic_auth(cfg.proxy_user.trim(), cfg.proxy_password.expose());
            }
            builder = builder.proxy(proxy);
        } else if proxy_mode.eq_ignore_ascii_case("Manual") || cfg.use_http_proxy {
            let raw_host = cfg.proxy_address.trim();
            let clean_host = sanitize_host_token(raw_host).ok_or_else(|| {
                MhsError::InvalidUrl(format!(
                    "Manual HTTP proxy enabled without a valid proxy_address: {raw_host:?}"
                ))
            })?;
            let port = if cfg.proxy_port > 0 && cfg.proxy_port <= 65535 {
                cfg.proxy_port as u16
            } else {
                8080
            };
            let proxy_url = format_host_port_url("http", &clean_host, port);
            let mut proxy = reqwest::Proxy::all(&proxy_url)
                .map_err(|e| MhsError::InvalidUrl(format!("invalid HTTP proxy URL: {e}")))?
                .no_proxy(reqwest::NoProxy::from_string("localhost,127.0.0.1,::1"));
            if !cfg.proxy_user.trim().is_empty() {
                proxy = proxy.basic_auth(cfg.proxy_user.trim(), cfg.proxy_password.expose());
            }
            builder = builder.proxy(proxy);
        } else if proxy_mode.eq_ignore_ascii_case("PAC") && !cfg.pac_script_url.trim().is_empty() {
            let pac_source = cfg.pac_script_url.trim().to_string();
            let pac_eval = self.pac_evaluator.clone();
            let p_user = cfg.proxy_user.trim().to_string();
            let p_pass = cfg.proxy_password.expose().to_string();
            let custom_proxy = reqwest::Proxy::custom(move |url| {
                let host = url.host_str().unwrap_or("");
                if is_loopback_host_name(host) {
                    return None;
                }
                let directive = pac_eval.evaluate_cached(&pac_source, url.as_str(), host);
                match parse_pac_route(&directive) {
                    PacRoute::Direct => None,
                    PacRoute::HttpProxy { host, port } => {
                        let proxy_url = format_host_port_url("http", &host, port);
                        if let Ok(mut parsed) = Url::parse(&proxy_url) {
                            if !p_user.is_empty() {
                                let _ = parsed.set_username(&p_user);
                                let _ = parsed.set_password(Some(&p_pass));
                            }
                            return Some(parsed);
                        }
                        None
                    }
                    PacRoute::Socks5 { host, port } => {
                        let proxy_url = format_host_port_url("socks5h", &host, port);
                        if let Ok(mut parsed) = Url::parse(&proxy_url) {
                            if !p_user.is_empty() {
                                let _ = parsed.set_username(&p_user);
                                let _ = parsed.set_password(Some(&p_pass));
                            }
                            return Some(parsed);
                        }
                        None
                    }
                }
            });
            builder = builder.proxy(custom_proxy);
        } else if proxy_mode.eq_ignore_ascii_case("System") {
            // Leave reqwest's system proxy auto-detection enabled when no VPN NIC binding is configured.
        } else {
            builder = builder.no_proxy();
        }

        builder
            .build()
            .map_err(|e| MhsError::Internal(format!("failed to build reqwest client: {e}")))
    }

    fn get_or_start_internal_nic_proxy(&self) -> MhsResult<Arc<SubprocessLoopbackProxy>> {
        let mut guard = self
            .internal_nic_proxy
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ref existing) = *guard {
            return Ok(existing.clone());
        }
        let rt = tokio::runtime::Handle::try_current().map_err(|_| {
            MhsError::Internal(
                "VPN-bound NetworkPolicyManager requires an active Tokio runtime".into(),
            )
        })?;
        let proxy = Arc::new(SubprocessLoopbackProxy::start_with_deps_and_handle(
            self.proxy_deps(),
            INTERNAL_NIC_PROXY_MAX_CONNECTIONS,
            false,
            &rt,
        )?);
        *guard = Some(proxy.clone());
        Ok(proxy)
    }

    fn build_bound_nic_client(&self) -> MhsResult<reqwest::Client> {
        let nic_proxy = self.get_or_start_internal_nic_proxy()?;
        // Route ALL outbound traffic for a bound VPN NIC through the internal loopback relay so every
        // upstream TCP dial executes `dial_tcp_bound` (`IP_UNICAST_IF` / `IPV6_UNICAST_IF` + `bind`),
        // eliminating `reqwest::local_address` `[::]:0` weak-host fallbacks completely.
        let proxy = reqwest::Proxy::all(nic_proxy.proxy_url().as_str())
            .map_err(|e| MhsError::Internal(format!("internal NIC proxy URL error: {e}")))?;
        self.base_client_builder()
            .proxy(proxy)
            .build()
            .map_err(|e| {
                MhsError::Internal(format!("failed to build NIC-bound reqwest client: {e}"))
            })
    }

    fn validate_static_proxy_family(
        cfg: &AppConfig,
        binding: &ResolvedNicBinding,
    ) -> MhsResult<()> {
        let mode = cfg.proxy_mode.trim();
        let socks_host = if !cfg.socks_host.trim().is_empty() {
            cfg.socks_host.trim()
        } else {
            cfg.proxy_address.trim()
        };

        if mode.eq_ignore_ascii_case("SOCKS5") || cfg.use_socks_proxy {
            let clean = sanitize_host_token(socks_host).ok_or_else(|| {
                MhsError::InvalidUrl(format!(
                    "SOCKS5 proxy enabled without a valid socks_host: {socks_host:?}"
                ))
            })?;
            if let Ok(ip) = clean.trim_matches(['[', ']']).parse::<IpAddr>()
                && !binding.supports_family(IpFamily::from_addr(ip))
            {
                return Err(MhsError::VpnKillSwitch(format!(
                    "VPN kill-switch blocked SOCKS5 proxy {ip}: bound adapter '{}' lacks matching IP family",
                    binding.adapter_name
                )));
            }
        } else if mode.eq_ignore_ascii_case("Manual") || cfg.use_http_proxy {
            let clean = sanitize_host_token(cfg.proxy_address.trim()).ok_or_else(|| {
                MhsError::InvalidUrl(format!(
                    "Manual HTTP proxy enabled without a valid proxy_address: {:?}",
                    cfg.proxy_address
                ))
            })?;
            if let Ok(ip) = clean.trim_matches(['[', ']']).parse::<IpAddr>()
                && !binding.supports_family(IpFamily::from_addr(ip))
            {
                return Err(MhsError::VpnKillSwitch(format!(
                    "VPN kill-switch blocked HTTP proxy {ip}: bound adapter '{}' lacks matching IP family",
                    binding.adapter_name
                )));
            }
        }
        Ok(())
    }

    fn get_or_build_clients(&self) -> MhsResult<(CachedClients, Option<ResolvedNicBinding>)> {
        self.sync_nic_epoch();
        let binding = self.nic_manager.resolve_active_binding()?;
        let cur_epoch = self.pool_epoch.load(Ordering::Acquire);

        let cfg = self.config_snapshot();
        if let Some(ref b) = binding {
            Self::validate_static_proxy_family(&cfg, b)?;
        }

        {
            let guard = self
                .cached_clients
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = guard.as_ref()
                && cached.epoch == cur_epoch
            {
                return Ok((cached.clone(), binding));
            }
        }

        let primary_client = if binding.is_some() {
            self.build_bound_nic_client()?
        } else {
            if let Some(prev) = self
                .internal_nic_proxy
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                prev.stop();
            }
            self.build_direct_unbound_client(&cfg)?
        };

        let cached = CachedClients {
            epoch: cur_epoch,
            primary_client,
        };
        if self.pool_epoch.load(Ordering::Acquire) == cur_epoch {
            *self
                .cached_clients
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(cached.clone());
        }
        Ok((cached, binding))
    }

    /// Builds or returns the pooled [`reqwest::Client`] enforcing current NIC binding and proxy policy.
    pub fn build_client(&self) -> MhsResult<reqwest::Client> {
        let (bundle, _) = self.get_or_build_clients()?;
        Ok(bundle.primary_client)
    }

    async fn validate_hop_against_binding(
        &self,
        url: &Url,
        binding: &ResolvedNicBinding,
    ) -> MhsResult<()> {
        let cfg = self.config_snapshot();
        Self::validate_static_proxy_family(&cfg, binding)?;

        let mode = cfg.proxy_mode.trim();
        let mut is_proxied_via_remote_host = mode.eq_ignore_ascii_case("SOCKS5")
            || cfg.use_socks_proxy
            || mode.eq_ignore_ascii_case("Manual")
            || cfg.use_http_proxy;

        if !is_proxied_via_remote_host
            && mode.eq_ignore_ascii_case("PAC")
            && !cfg.pac_script_url.trim().is_empty()
        {
            let target_host = url.host_str().unwrap_or("");
            let directive = self.pac_evaluator.evaluate_cached(
                cfg.pac_script_url.trim(),
                url.as_str(),
                target_host,
            );
            match parse_pac_route(&directive) {
                PacRoute::Direct => {}
                PacRoute::HttpProxy { host, .. } | PacRoute::Socks5 { host, .. } => {
                    is_proxied_via_remote_host = true;
                    let clean_proxy = host.trim().trim_matches(['[', ']']);
                    if let Ok(ip) = clean_proxy.parse::<IpAddr>() {
                        let fam = IpFamily::from_addr(ip);
                        if !binding.supports_family(fam) {
                            return Err(MhsError::VpnKillSwitch(format!(
                                "VPN kill-switch blocked PAC proxy {ip}: bound adapter '{}' lacks {fam:?} address",
                                binding.adapter_name
                            )));
                        }
                    } else if !clean_proxy.is_empty() {
                        self.resolver.resolve_ips_for_host(clean_proxy).await?;
                    }
                }
            }
        }

        let host = url.host_str().unwrap_or("");
        let clean = host.trim_matches(['[', ']']);
        if let Ok(ip) = clean.parse::<IpAddr>() {
            let fam = IpFamily::from_addr(ip);
            if !binding.supports_family(fam) {
                return Err(MhsError::VpnKillSwitch(format!(
                    "VPN kill-switch blocked {ip}: bound adapter '{}' lacks {fam:?} address",
                    binding.adapter_name
                )));
            }
        } else if !is_proxied_via_remote_host && !clean.is_empty() {
            // Enforce SSRF and bound IP family compatibility before issuing request to relay.
            self.resolver.resolve_ips_for_host(clean).await?;
        }
        Ok(())
    }

    /// Returns `true` when `url` is configured to route through an external proxy (SOCKS5, Manual HTTP, or PAC proxy)
    /// that performs DNS resolution remotely.
    pub fn uses_remote_dns_proxy_for_url(&self, url: &Url) -> bool {
        let cfg = self.config_snapshot();
        let mode = cfg.proxy_mode.trim();
        let socks_host = if !cfg.socks_host.trim().is_empty() {
            cfg.socks_host.trim()
        } else {
            cfg.proxy_address.trim()
        };
        if (mode.eq_ignore_ascii_case("SOCKS5") || cfg.use_socks_proxy) && !socks_host.is_empty() {
            return true;
        }
        if (mode.eq_ignore_ascii_case("Manual") || cfg.use_http_proxy)
            && !cfg.proxy_address.trim().is_empty()
        {
            return true;
        }
        if mode.eq_ignore_ascii_case("PAC") && !cfg.pac_script_url.trim().is_empty() {
            let host = url.host_str().unwrap_or("");
            if self
                .pac_evaluator
                .cached_script(cfg.pac_script_url.trim())
                .is_none()
            {
                return true;
            }
            let directive =
                self.pac_evaluator
                    .evaluate_cached(cfg.pac_script_url.trim(), url.as_str(), host);
            return !matches!(parse_pac_route(&directive), PacRoute::Direct);
        }
        false
    }

    /// Selects the [`reqwest::Client`] enforcing current NIC binding and proxy policy for `url`.
    pub(crate) async fn client_for_url(&self, url: &Url) -> MhsResult<reqwest::Client> {
        let (bundle, binding) = self.get_or_build_clients()?;
        if let Some(ref b) = binding {
            self.validate_hop_against_binding(url, b).await?;
        }
        Ok(bundle.primary_client)
    }

    /// Constructs a [`MhsHttpClient`] bound to this policy manager.
    pub fn http_client(self: &Arc<Self>) -> MhsResult<MhsHttpClient> {
        let binding = self.nic_manager.resolve_active_binding()?;
        if let Some(ref b) = binding {
            Self::validate_static_proxy_family(&self.config_snapshot(), b)?;
        }
        if binding.is_none() || tokio::runtime::Handle::try_current().is_ok() {
            let _ = self.build_client()?;
        }
        Ok(MhsHttpClient {
            policy: self.clone(),
        })
    }
}

/// Request descriptor for [`MhsHttpClient::send`] supporting range headers, credentials, and safe redirects.
#[derive(Debug, Clone)]
pub struct HttpRequestSpec {
    pub method: Method,
    pub url: String,
    pub headers: HeaderMap,
    pub cookies: Option<String>,
    pub omit_cookies: bool,
    pub referer: Option<String>,
    pub origin: Option<String>,
    pub auth_basic: Option<(String, String)>,
    pub post_body: Option<Bytes>,
    pub range: Option<(i64, Option<i64>)>,
    pub if_range: Option<String>,
    pub user_agent: Option<String>,
    pub force_strip_credentials: bool,
    pub origin_url: Option<String>,
    pub retry_own_ua_on_403_412: bool,
}

impl HttpRequestSpec {
    /// Creates a basic request specification for `method` and `url`.
    pub fn new(method: Method, url: impl Into<String>) -> Self {
        Self {
            method,
            url: url.into(),
            headers: HeaderMap::new(),
            cookies: None,
            omit_cookies: false,
            referer: None,
            origin: None,
            auth_basic: None,
            post_body: None,
            range: None,
            if_range: None,
            user_agent: None,
            force_strip_credentials: false,
            origin_url: None,
            retry_own_ua_on_403_412: false,
        }
    }

    /// Creates a `GET` request specification intended for lightweight URL metadata probing.
    pub fn probe_get(url: impl Into<String>) -> Self {
        let mut spec = Self::new(Method::GET, url);
        spec.retry_own_ua_on_403_412 = true;
        spec
    }
}

/// Metadata extracted by [`MhsHttpClient::probe_url`] matching `ShihabProbeMetadata`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeMetadata {
    pub success: bool,
    pub final_url: String,
    pub suggested_file_name: String,
    pub content_type: String,
    pub content_length: i64,
    pub accepts_ranges: bool,
    pub last_modified: String,
    pub etag: String,
    pub digest_spec: Option<ExpectedChecksum>,
    pub server_ip: String,
    pub server_country_code: String,
    pub is_html_page: bool,
    pub is_hls_playlist: bool,
    pub status_code: u16,
    pub error_message: Option<String>,
}

impl Default for ProbeMetadata {
    fn default() -> Self {
        Self {
            success: false,
            final_url: String::new(),
            suggested_file_name: "download.bin".to_string(),
            content_type: String::new(),
            content_length: -1,
            accepts_ranges: false,
            last_modified: String::new(),
            etag: String::new(),
            digest_spec: None,
            server_ip: String::new(),
            server_country_code: "UN".to_string(),
            is_html_page: false,
            is_hls_playlist: false,
            status_code: 0,
            error_message: None,
        }
    }
}

/// High-level async HTTP/2 + SOCKS5 + PAC + VPN-NIC client enforcing SSRF and cross-origin redirect hygiene.
#[derive(Clone)]
pub struct MhsHttpClient {
    policy: Arc<NetworkPolicyManager>,
}

impl MhsHttpClient {
    /// Creates an [`MhsHttpClient`] attached to `policy`.
    pub fn new(policy: Arc<NetworkPolicyManager>) -> Self {
        Self { policy }
    }

    /// Returns the owning [`NetworkPolicyManager`].
    pub fn policy(&self) -> &Arc<NetworkPolicyManager> {
        &self.policy
    }

    /// Ensures PAC scripts (when `proxy_mode == "PAC"`) are preloaded before request dispatch.
    pub async fn ensure_pac_loaded(&self) -> MhsResult<()> {
        let cfg = self.policy.config_snapshot();
        if cfg.proxy_mode.trim().eq_ignore_ascii_case("PAC")
            && !cfg.pac_script_url.trim().is_empty()
        {
            let pac_url = cfg.pac_script_url.trim();
            if self.policy.pac_evaluator.cached_script(pac_url).is_some() {
                return Ok(());
            }
            let binding = self.policy.nic_manager.resolve_active_binding()?;
            if let Ok(parsed) = Url::parse(pac_url)
                && (parsed.scheme().eq_ignore_ascii_case("http")
                    || parsed.scheme().eq_ignore_ascii_case("https"))
            {
                let pac_host = parsed.host_str().unwrap_or("");
                self.policy.resolver.validate_target_host_strict(pac_host)?;
                let clean = pac_host.trim_matches(['[', ']']);
                if let Ok(ip) = clean.parse::<IpAddr>() {
                    if let Some(ref b) = binding
                        && !b.supports_family(IpFamily::from_addr(ip))
                    {
                        let fam = IpFamily::from_addr(ip);
                        return Err(MhsError::VpnKillSwitch(format!(
                            "VPN kill-switch blocked PAC fetch from {ip}: bound adapter '{}' lacks {fam:?} address",
                            b.adapter_name
                        )));
                    }
                } else if !clean.is_empty() {
                    self.policy
                        .resolver
                        .resolve_ips_for_host_strict(clean)
                        .await?;
                }
            }

            let deps = self.policy.proxy_deps();
            let (direct_client, relay_guard) =
                build_direct_nic_reqwest_client(&deps, binding.as_ref()).await?;
            let load_res = self
                .policy
                .pac_evaluator
                .load_pac_script(
                    pac_url,
                    &direct_client,
                    &self.policy.nic_manager,
                    &self.policy.resolver,
                )
                .await;
            if let Err(err) = load_res {
                if let Some(ref relay) = relay_guard
                    && let Ok(parsed) = Url::parse(pac_url)
                {
                    let pac_host = parsed.host_str().unwrap_or("").trim_matches(['[', ']']);
                    let pac_port = parsed.port_or_known_default().unwrap_or(80);
                    if let Some(rel_err) = relay.take_error_for_host(pac_host, pac_port) {
                        return Err(rel_err);
                    }
                }
                return Err(err);
            }
        }
        Ok(())
    }

    /// Executes `spec` following up to `MAX_HTTP_REDIRECTS` (10) SSRF-checked hops and stripping cross-origin secrets.
    pub async fn send(&self, spec: HttpRequestSpec) -> MhsResult<reqwest::Response> {
        self.send_inner(spec, true).await
    }

    /// Executes a single HTTP hop for `spec` with full SSRF, NIC, PAC, and proxy policy checks
    /// without following `30x` redirects internally (used when callers must enforce strict origin
    /// allowlists before dialing any redirect `Location`).
    pub async fn send_no_redirects(&self, spec: HttpRequestSpec) -> MhsResult<reqwest::Response> {
        self.send_inner(spec, false).await
    }

    async fn send_inner(
        &self,
        spec: HttpRequestSpec,
        follow_redirects: bool,
    ) -> MhsResult<reqwest::Response> {
        let initial_uri = validate_http_only_url(&spec.url)?;
        let initial_host = initial_uri.host_str().unwrap_or("");
        self.policy.resolver.validate_target_host(initial_host)?;
        let _ = self.policy.nic_manager.resolve_active_binding()?;
        self.ensure_pac_loaded().await?;

        let initial_was_loopback_literal = self.policy.resolver.loopback_policy()
            == LoopbackPolicy::AllowLoopbackLiteral
            && is_loopback_host_name(initial_host);
        let mut initial_resolved_is_private_lan: Option<bool> =
            if self.policy.resolver.allows_routable_private_lan()
                && is_routable_private_lan_hostname(initial_host)
            {
                Some(true)
            } else {
                None
            };
        let origin_uri = spec
            .origin_url
            .as_deref()
            .and_then(|u| Url::parse(u.trim()).ok());

        let same_cluster_initial = origin_uri
            .as_ref()
            .is_none_or(|orig| is_trusted_same_cluster_cookie_redirect(orig, &initial_uri));
        let mut strip_auth_only = !spec.force_strip_credentials
            && same_cluster_initial
            && origin_uri
                .as_ref()
                .is_some_and(|orig| !is_same_http_origin(orig, &initial_uri));
        let mut strip_creds = spec.force_strip_credentials || !same_cluster_initial;

        let mut active_cookies = if !strip_creds && !spec.omit_cookies {
            spec.cookies.clone().unwrap_or_default()
        } else {
            String::new()
        };

        let mut current_url = initial_uri.clone();
        if strip_creds || strip_auth_only {
            strip_userinfo(&mut current_url);
        }
        let mut current_method = spec.method.clone();
        let mut current_post_body = if !strip_creds && !strip_auth_only {
            spec.post_body.clone()
        } else {
            None
        };

        let mut tried_own_ua = false;
        let mut active_ua_override: Option<String> = None;
        let cfg_snapshot = self.policy.config_snapshot();

        let mut hop = 0usize;
        while hop <= MAX_HTTP_REDIRECTS {
            // Re-check bound NIC before every hop so mid-redirect VPN drop fails closed.
            let _ = self.policy.nic_manager.resolve_active_binding()?;
            let client = self.policy.client_for_url(&current_url).await?;

            let is_real_gv = is_real_googlevideo_domain(current_url.as_str());
            let gv_client_ua = if is_real_gv {
                googlevideo_client_ua_for_url(current_url.as_str())
            } else {
                None
            };
            let is_direct_gv = is_direct_mobile_googlevideo_url(current_url.as_str());
            let strip_gv_browser_headers = is_direct_gv || gv_client_ua.is_some();
            let use_gv_query_range = is_real_gv
                && !is_direct_gv
                && matches!(spec.range, Some((s, Some(e))) if s >= 0 && e >= s);

            let effective_req_url =
                if use_gv_query_range && let Some((start, Some(end))) = spec.range {
                    append_googlevideo_query_range(current_url.as_str(), start, end)
                } else {
                    current_url.to_string()
                };

            let mut req_builder = client.request(current_method.clone(), &effective_req_url);

            let default_ua_owned: String;
            let ua = match gv_client_ua
                .or(active_ua_override.as_deref())
                .or(spec.user_agent.as_deref())
                .filter(|s| !s.trim().is_empty())
            {
                Some(explicit) => explicit,
                None => {
                    default_ua_owned = effective_default_user_agent(&cfg_snapshot);
                    default_ua_owned.as_str()
                }
            };
            req_builder = req_builder.header(USER_AGENT, ua);
            req_builder = req_builder.header(ACCEPT, "*/*");
            req_builder = req_builder.header("Want-Repr-Digest", "sha-256=9, md5=3");

            // Copy caller-specified extra headers, scrubbing sensitive headers across origins.
            for (name, value) in &spec.headers {
                let lower = name.as_str().to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "user-agent" | "host" | "range" | "if-range" | "want-repr-digest"
                ) {
                    continue;
                }
                if lower == "content-type" && current_post_body.is_none() {
                    continue;
                }
                if (strip_creds || strip_auth_only)
                    && matches!(
                        lower.as_str(),
                        "authorization" | "proxy-authorization" | "referer" | "origin"
                    )
                {
                    continue;
                }
                if strip_gv_browser_headers && matches!(lower.as_str(), "referer" | "origin") {
                    continue;
                }
                if (strip_creds || spec.omit_cookies || strip_gv_browser_headers)
                    && lower == "cookie"
                {
                    continue;
                }
                req_builder = req_builder.header(name, value);
            }

            if !(strip_creds || strip_auth_only) {
                if !strip_gv_browser_headers {
                    if let Some(ref referer) = spec.referer
                        && !referer.trim().is_empty()
                    {
                        req_builder = req_builder.header(REFERER, referer.trim());
                    }
                    if let Some(ref origin) = spec.origin
                        && !origin.trim().is_empty()
                    {
                        req_builder = req_builder.header(ORIGIN, origin.trim());
                    }
                }
                if let Some((ref user, ref pass)) = spec.auth_basic
                    && !user.trim().is_empty()
                {
                    let encoded = STANDARD.encode(format!("{user}:{pass}"));
                    req_builder = req_builder.header(AUTHORIZATION, format!("Basic {encoded}"));
                } else if let Some(cred) =
                    find_site_login_for_url(current_url.as_str(), &cfg_snapshot.site_logins)
                    && !cred.user_name.trim().is_empty()
                {
                    let plain_pass = if !cred.password.expose().is_empty() {
                        Some(cred.password.expose().to_string())
                    } else if let Some(raw) = cred.password.raw_persisted() {
                        self.policy.unseal_secret(raw)
                    } else {
                        Some(String::new())
                    };
                    if let Some(pw) = plain_pass {
                        let encoded = STANDARD.encode(format!("{}:{}", cred.user_name.trim(), pw));
                        req_builder = req_builder.header(AUTHORIZATION, format!("Basic {encoded}"));
                    }
                }
            }

            if !strip_creds
                && !spec.omit_cookies
                && !strip_gv_browser_headers
                && !active_cookies.is_empty()
            {
                req_builder = req_builder.header(COOKIE, active_cookies.as_str());
            }

            if !use_gv_query_range
                && let Some((start, end_opt)) = spec.range
                && start >= 0
            {
                let range_val = match end_opt {
                    Some(end) if end >= start => format!("bytes={start}-{end}"),
                    _ => format!("bytes={start}-"),
                };
                req_builder = req_builder.header(RANGE, range_val);
                if let Some(ref if_range) = spec.if_range
                    && !if_range.trim().is_empty()
                {
                    req_builder = req_builder.header(IF_RANGE, if_range.trim());
                }
            }

            if !strip_creds
                && !strip_auth_only
                && current_method == Method::POST
                && spec.range.is_none_or(|(s, _)| s <= 0)
                && let Some(ref body) = current_post_body
            {
                if !spec.headers.contains_key(CONTENT_TYPE) {
                    req_builder =
                        req_builder.header(CONTENT_TYPE, "application/x-www-form-urlencoded");
                }
                req_builder = req_builder.body(body.clone());
            }

            let cur_host = current_url
                .host_str()
                .unwrap_or("")
                .trim_matches(['[', ']'])
                .to_string();
            let cur_port = current_url.port_or_known_default().unwrap_or(80);
            let resp = match req_builder.send().await {
                Ok(r) => r,
                Err(e) => {
                    if let Some(proxy_err) =
                        self.policy.take_internal_proxy_error(&cur_host, cur_port)
                    {
                        return Err(proxy_err);
                    }
                    return Err(map_reqwest_error(e));
                }
            };
            if let Some(tag) = resp
                .headers()
                .get(HEADER_MHS_ERROR)
                .and_then(|v| v.to_str().ok())
            {
                if tag.eq_ignore_ascii_case(ERR_TAG_KILL_SWITCH) {
                    let body_msg = resp.text().await.unwrap_or_default();
                    return Err(MhsError::VpnKillSwitch(if body_msg.is_empty() {
                        "VPN kill-switch blocked request".into()
                    } else {
                        body_msg
                    }));
                }
                if tag.eq_ignore_ascii_case(ERR_TAG_SSRF) {
                    let body_msg = resp.text().await.unwrap_or_default();
                    return Err(MhsError::SsrfBlocked(if body_msg.is_empty() {
                        "SSRF policy blocked request".into()
                    } else {
                        body_msg
                    }));
                }
            }
            let status = resp.status().as_u16();

            if spec.retry_own_ua_on_403_412
                && !tried_own_ua
                && (status == 403 || status == 412)
                && !is_real_googlevideo_domain(current_url.as_str())
            {
                tried_own_ua = true;
                active_ua_override = Some(OWN_FALLBACK_USER_AGENT.to_string());
                continue;
            }

            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if !follow_redirects {
                    return Ok(resp);
                }
                if hop == 0 && initial_resolved_is_private_lan.is_none() {
                    initial_resolved_is_private_lan =
                        if !self.policy.resolver.allows_routable_private_lan()
                            || initial_was_loopback_literal
                        {
                            Some(false)
                        } else if is_routable_private_lan_hostname(initial_host) {
                            Some(true)
                        } else if !self.policy.uses_remote_dns_proxy_for_url(&initial_uri) {
                            // Hits warm DNS cache populated by Hop 0 resolution (~1 µs).
                            // Fail-closed: mixed public+private DNS records are treated as public (`false`)
                            // so they cannot pivot into private LAN hosts on redirect.
                            let resolved_private = match self
                                .policy
                                .resolver
                                .resolve_ips_for_host(initial_host)
                                .await
                            {
                                Ok(ips) => {
                                    !ips.is_empty()
                                        && ips.iter().all(|ip| is_routable_private_lan_ip(*ip))
                                }
                                Err(_) => false,
                            };
                            Some(resolved_private)
                        } else {
                            Some(false)
                        };
                }
                if !strip_creds && !spec.omit_cookies {
                    active_cookies = merge_cookie_headers(&active_cookies, resp.headers());
                }
                let loc = resp
                    .headers()
                    .get(LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        MhsError::InvalidUrl("redirect response missing Location header".into())
                    })?;

                let mut next_uri = current_url.join(loc).map_err(|e| {
                    MhsError::InvalidUrl(format!("invalid redirect Location {loc:?}: {e}"))
                })?;
                if !next_uri.scheme().eq_ignore_ascii_case("http")
                    && !next_uri.scheme().eq_ignore_ascii_case("https")
                {
                    return Err(MhsError::SsrfBlocked(format!(
                        "blocked non-HTTP(S) redirect scheme: {}",
                        next_uri.scheme()
                    )));
                }
                let next_host = next_uri.host_str().unwrap_or("").to_string();
                if next_host.is_empty() {
                    return Err(MhsError::InvalidUrl("redirect URL missing host".into()));
                }

                // 1. Always block loopback, link-local/IMDS, Alibaba IMDS, unspecified, multicast,
                //    and `.internal` hosts on redirect unless Hop 0 itself was an explicit loopback
                //    literal under `LoopbackPolicy::AllowLoopbackLiteral` redirecting to loopback.
                let allow_loopback_redirect =
                    initial_was_loopback_literal && is_loopback_host_name(&next_host);
                if is_always_blocked_ssrf_hostname(&next_host) && !allow_loopback_redirect {
                    return Err(MhsError::SsrfBlocked(format!(
                        "blocked redirect to loopback, internal, or cloud metadata host: {next_host}"
                    )));
                }

                // 2. Enforce origin-aware private-network / SSRF redirect policy BEFORE dialing next hop,
                //    including on same-origin / same-cluster redirects to stop DNS rebinding.
                let origin_is_private_lan = initial_resolved_is_private_lan.unwrap_or(false);
                if !origin_is_private_lan && !initial_was_loopback_literal {
                    // Hop 0 was a PUBLIC internet host: NEVER allow redirecting to private LAN,
                    // loopback, `*.local`, or a domain resolving to private/internal IPs.
                    if is_disallowed_hostname(&next_host) {
                        return Err(MhsError::SsrfBlocked(format!(
                            "blocked redirect from public origin to internal/private/loopback host: {next_host}"
                        )));
                    }
                    if !self.policy.uses_remote_dns_proxy_for_url(&next_uri) {
                        self.policy
                            .resolver
                            .resolve_ips_for_host_strict(&next_host)
                            .await?;
                    } else {
                        self.policy
                            .resolver
                            .validate_target_host_strict(&next_host)?;
                    }
                } else if origin_is_private_lan {
                    // Hop 0 was a routable private LAN / ISP / BDIX host: permit private->private
                    // and private->public redirects while step (1) and HickorySsrfResolver continue
                    // blocking loopback and cloud metadata/link-local targets.
                    self.policy.resolver.validate_target_host(&next_host)?;
                } else if !allow_loopback_redirect {
                    // Hop 0 was an explicit loopback literal (`AllowLoopbackLiteral`):
                    // allow loopback->loopback, public targets, and (when AllowRoutableLan is active)
                    // routable private LAN targets; block non-loopback internal targets otherwise.
                    self.policy.resolver.validate_target_host(&next_host)?;
                }

                let same_cluster = is_trusted_same_cluster_cookie_redirect(&initial_uri, &next_uri);
                if !same_cluster {
                    strip_creds = true;
                    strip_auth_only = true;
                    active_cookies.clear();
                    current_post_body = None;
                    strip_userinfo(&mut next_uri);
                } else if !is_same_http_origin(&initial_uri, &next_uri) {
                    strip_auth_only = true;
                    current_post_body = None;
                    strip_userinfo(&mut next_uri);
                }

                if strip_creds || strip_auth_only {
                    strip_userinfo(&mut next_uri);
                }

                if matches!(status, 301..=303) && current_method == Method::POST {
                    current_method = Method::GET;
                    current_post_body = None;
                }

                current_url = next_uri;
                hop += 1;
                continue;
            }

            return Ok(resp);
        }

        Err(MhsError::Io(std::io::Error::other(format!(
            "too many HTTP redirects (> {MAX_HTTP_REDIRECTS})"
        ))))
    }

    /// Probes `url` using `GET Range: bytes=0-0` (falling back to `HEAD`), populating [`ProbeMetadata`].
    pub async fn probe_url(
        &self,
        url: &str,
        extra_headers: Option<&HeaderMap>,
    ) -> MhsResult<ProbeMetadata> {
        let mut spec = HttpRequestSpec::new(Method::GET, url);
        if let Some(hdrs) = extra_headers {
            spec.headers = hdrs.clone();
        }
        spec.retry_own_ua_on_403_412 = true;
        self.probe_url_with_spec(spec).await
    }

    /// Probes a URL with full [`HttpRequestSpec`] context (cookies, referer, Basic auth, UA).
    pub async fn probe_url_with_spec(
        &self,
        base_spec: HttpRequestSpec,
    ) -> MhsResult<ProbeMetadata> {
        let parsed = validate_http_only_url(&base_spec.url)?;
        let host = parsed.host_str().unwrap_or("");
        self.policy.resolver.validate_target_host(host)?;
        let _ = self.policy.nic_manager.resolve_active_binding()?;
        self.ensure_pac_loaded().await?;

        let mut meta = ProbeMetadata {
            final_url: parsed.to_string(),
            suggested_file_name: extract_filename_from_url(parsed.as_str()),
            ..ProbeMetadata::default()
        };

        let clean_host = host.trim().trim_start_matches('[').trim_end_matches(']');
        if let Ok(ip) = clean_host.parse::<IpAddr>() {
            meta.server_ip = ip.to_string();
            meta.server_country_code = lookup_geoip_code(ip).to_string();
        } else if !self.policy.uses_remote_dns_proxy_for_url(&parsed)
            && let Ok((ip, cc)) = self.policy.resolver.resolve_with_geoip(host).await
        {
            meta.server_ip = ip.to_string();
            meta.server_country_code = cc.to_string();
        }

        if is_real_googlevideo_domain(parsed.as_str()) {
            let (clean_gv, clen_opt) = sanitize_googlevideo_url(parsed.as_str());
            meta.final_url = clean_gv.clone();
            if let Some(clen) = clen_opt
                && let Ok(clen_i64) = i64::try_from(clen)
                && clen_i64 > 0
            {
                meta.content_length = clen_i64;
                meta.accepts_ranges = true;
                meta.success = true;
            }
            if let Some(mime) = extract_query_param_lossy(&clean_gv, "mime")
                && !mime.trim().is_empty()
            {
                meta.content_type = mime;
            }

            if is_direct_mobile_googlevideo_url(&clean_gv) && meta.content_length > 0 {
                meta.status_code = 200;
                if meta.content_type.is_empty() {
                    meta.content_type = "video/mp4".to_string();
                }
                return Ok(meta);
            }

            let mini_slice_url = append_googlevideo_query_range(&clean_gv, 0, 511);
            let mut gv_spec = base_spec;
            gv_spec.method = Method::GET;
            gv_spec.url = mini_slice_url;
            gv_spec.range = None;
            gv_spec.retry_own_ua_on_403_412 = false;

            match self.send(gv_spec).await {
                Ok(resp) => {
                    let code = resp.status().as_u16();
                    if code == 200 || code == 206 {
                        let prev_clen = meta.content_length;
                        let prev_mime = meta.content_type.clone();
                        populate_probe_from_response(&mut meta, &resp);
                        let (cleaned_final, _) = sanitize_googlevideo_url(resp.url().as_str());
                        meta.final_url = strip_query_range_keys(&cleaned_final);
                        if prev_clen > 0 {
                            meta.content_length = prev_clen;
                        } else if code == 200 && meta.content_length <= 512 {
                            meta.content_length = -1;
                        }
                        if meta.content_type.is_empty() && !prev_mime.is_empty() {
                            meta.content_type = prev_mime;
                        }
                        meta.accepts_ranges = true;
                        meta.success = true;
                    } else {
                        meta.status_code = code;
                        meta.success = false;
                        meta.error_message = Some(format!("HTTP {code}"));
                    }
                    return Ok(meta);
                }
                Err(
                    e @ (MhsError::SsrfBlocked(_)
                    | MhsError::VpnKillSwitch(_)
                    | MhsError::InvalidUrl(_)),
                ) => return Err(e),
                Err(e) => {
                    meta.success = clen_opt.is_some_and(|c| c > 0);
                    meta.error_message = Some(e.to_string());
                    return Ok(meta);
                }
            }
        }

        // Primary probe: GET Range: bytes=0-0
        let mut range_spec = base_spec.clone();
        range_spec.method = Method::GET;
        range_spec.range = Some((0, Some(0)));
        range_spec.retry_own_ua_on_403_412 = true;

        let mut primary_non_2xx_status: Option<u16> = None;
        match self.send(range_spec).await {
            Ok(resp) => {
                let code = resp.status().as_u16();
                if resp.status().is_success() {
                    populate_probe_from_response(&mut meta, &resp);
                    meta.success = true;
                    return Ok(meta);
                }
                if code == 404
                    && (is_browser_service_worker_virtual_url(parsed.as_str())
                        || is_browser_service_worker_virtual_url(resp.url().as_str()))
                {
                    meta.status_code = 404;
                    meta.success = false;
                    meta.error_message = Some(
                        "Browser Service Worker virtual download (e.g. WeTransfer local-bartender) cannot be downloaded externally; please download it directly in your browser."
                            .to_string(),
                    );
                    return Ok(meta);
                }
                primary_non_2xx_status = Some(code);
            }
            Err(
                e @ (MhsError::SsrfBlocked(_)
                | MhsError::VpnKillSwitch(_)
                | MhsError::InvalidUrl(_)),
            ) => {
                return Err(e);
            }
            Err(_) => {}
        }

        // Fallback probe: HEAD
        let mut head_spec = base_spec;
        head_spec.method = Method::HEAD;
        head_spec.range = None;
        head_spec.retry_own_ua_on_403_412 = true;

        match self.send(head_spec).await {
            Ok(resp) => {
                let code = resp.status().as_u16();
                if resp.status().is_success() {
                    populate_probe_from_response(&mut meta, &resp);
                    meta.success = true;
                } else {
                    let preserved = primary_non_2xx_status.unwrap_or(code);
                    meta.status_code = preserved;
                    meta.success = false;
                    meta.error_message = Some(format!("HTTP {preserved}"));
                }
                Ok(meta)
            }
            Err(
                e @ (MhsError::SsrfBlocked(_)
                | MhsError::VpnKillSwitch(_)
                | MhsError::InvalidUrl(_)),
            ) => Err(e),
            Err(e) => {
                if let Some(preserved) = primary_non_2xx_status {
                    meta.status_code = preserved;
                    meta.error_message = Some(format!("HTTP {preserved}"));
                } else {
                    meta.error_message = Some(e.to_string());
                }
                meta.success = false;
                Ok(meta)
            }
        }
    }
}

fn populate_probe_from_response(meta: &mut ProbeMetadata, resp: &reqwest::Response) {
    let final_url = resp.url().as_str();
    meta.final_url = final_url.to_string();
    meta.suggested_file_name = extract_filename_from_url(final_url);
    meta.status_code = resp.status().as_u16();

    let headers = resp.headers();
    if let Some(ct) = headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok()) {
        meta.content_type = ct.to_string();
    }
    if let Some(lm) = headers.get(LAST_MODIFIED).and_then(|v| v.to_str().ok()) {
        meta.last_modified = lm.to_string();
    }
    if let Some(etag) = headers.get(ETAG).and_then(|v| v.to_str().ok()) {
        meta.etag = etag.to_string();
    }

    let hdr_pairs: Vec<(String, String)> = headers
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|val| (k.as_str().to_string(), val.to_string()))
        })
        .collect();
    meta.digest_spec = extract_server_digest_spec(meta.status_code, &hdr_pairs);

    if let Some(cd) = headers
        .get(CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        && let Some(parsed_name) = parse_content_disposition_name(cd)
    {
        meta.suggested_file_name = sanitize_file_name(&parsed_name);
    }

    let content_range = headers
        .get(CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let accept_ranges = headers
        .get(ACCEPT_RANGES)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    if meta.status_code == 206 && !content_range.is_empty() {
        meta.accepts_ranges = true;
        if let Some(caps) = content_range_total_rx().captures(content_range)
            && let Ok(total) = caps[1].parse::<i64>()
        {
            meta.content_length = total;
        }
    } else {
        if accept_ranges.to_ascii_lowercase().contains("bytes") {
            meta.accepts_ranges = true;
        }
        if let Some(cl_hdr) = headers
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<i64>().ok())
        {
            meta.content_length = cl_hdr;
        }
    }

    let ct_lower = meta.content_type.to_ascii_lowercase();
    if ct_lower.contains("text/html") {
        meta.is_html_page = true;
    }
    if ct_lower.contains("mpegurl") || meta.final_url.to_ascii_lowercase().contains(".m3u8") {
        meta.is_hls_playlist = true;
    }
}

fn validate_http_only_url(raw: &str) -> MhsResult<Url> {
    let parsed = validate_external_uri(raw, false)?;
    if !parsed.scheme().eq_ignore_ascii_case("http")
        && !parsed.scheme().eq_ignore_ascii_case("https")
    {
        return Err(MhsError::InvalidUrl(format!(
            "unsupported HTTP scheme: {}",
            parsed.scheme()
        )));
    }
    Ok(parsed)
}

fn map_reqwest_error(err: reqwest::Error) -> MhsError {
    let mut cur: Option<&(dyn StdError + 'static)> = Some(&err);
    while let Some(src) = cur {
        if let Some(mhs) = src.downcast_ref::<MhsError>() {
            return match mhs {
                MhsError::SsrfBlocked(m) => MhsError::SsrfBlocked(m.clone()),
                MhsError::VpnKillSwitch(m) => MhsError::VpnKillSwitch(m.clone()),
                MhsError::InvalidUrl(m) => MhsError::InvalidUrl(m.clone()),
                MhsError::PathUnsafe(m) => MhsError::PathUnsafe(m.clone()),
                other => MhsError::Internal(other.to_string()),
            };
        }
        cur = src.source();
    }
    MhsError::Io(std::io::Error::other(err.to_string()))
}

fn format_host_port_url(scheme: &str, host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("{scheme}://[{host}]:{port}")
    } else {
        format!("{scheme}://{host}:{port}")
    }
}

fn strip_userinfo(url: &mut Url) {
    let _ = url.set_username("");
    let _ = url.set_password(None);
}

/// Returns `true` if `url_str` targets `googlevideo.com` or `*.googlevideo.com`.
pub fn is_real_googlevideo_domain(url_str: &str) -> bool {
    let Ok(u) = Url::parse(url_str.trim()) else {
        return false;
    };
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    host == "googlevideo.com" || host.ends_with(".googlevideo.com")
}

/// Returns the matching YouTube InnerTube client `User-Agent` for a `googlevideo.com` URL
/// (`c=VISIONOS`, `c=IOS`, `c=ANDROID`, `c=ANDROID_VR`), matching `ShihabHttpTransport.cs:704-729`.
pub fn googlevideo_client_ua_for_url(url_str: &str) -> Option<&'static str> {
    if !is_real_googlevideo_domain(url_str) {
        return None;
    }
    let client = extract_query_param_lossy(url_str, "c")?;
    if client.eq_ignore_ascii_case("VISIONOS") {
        Some(GOOGLEVIDEO_VISIONOS_USER_AGENT)
    } else if client.eq_ignore_ascii_case("IOS") {
        Some(GOOGLEVIDEO_IOS_USER_AGENT)
    } else if client.eq_ignore_ascii_case("ANDROID") || client.eq_ignore_ascii_case("ANDROID_VR") {
        Some(GOOGLEVIDEO_ANDROID_USER_AGENT)
    } else {
        None
    }
}

/// Returns `true` when `url_str` is a direct mobile/InnerTube GoogleVideo stream URL.
pub fn is_direct_mobile_googlevideo_url(url_str: &str) -> bool {
    if !is_real_googlevideo_domain(url_str) {
        return false;
    }
    let Ok(u) = Url::parse(url_str.trim()) else {
        return false;
    };
    let mut client_val = None;
    let mut has_bui = false;
    let mut dur_sec: Option<f64> = None;
    for (k, v) in u.query_pairs() {
        if k.eq_ignore_ascii_case("c") {
            client_val = Some(v.into_owned());
        } else if k.eq_ignore_ascii_case("bui") && !v.is_empty() {
            has_bui = true;
        } else if k.eq_ignore_ascii_case("dur")
            && let Ok(d) = v.parse::<f64>()
        {
            dur_sec = Some(d);
        }
    }
    match client_val.as_deref() {
        Some(c) if c.eq_ignore_ascii_case("VISIONOS") => true,
        Some(c)
            if c.eq_ignore_ascii_case("ANDROID")
                || c.eq_ignore_ascii_case("ANDROID_VR")
                || c.eq_ignore_ascii_case("IOS") =>
        {
            !(has_bui && dur_sec.is_some_and(|d| d > 55.0))
        }
        _ => false,
    }
}

/// Strips GoogleVideo throttling/streaming query params (`alr`, `rn`, `rbuf`, `ump`, `sabr`, and
/// unsigned `range` unless listed in `sparams`) and extracts parsed `clen` if present.
pub fn sanitize_googlevideo_url(raw_url: &str) -> (String, Option<u64>) {
    let Ok(parsed) = Url::parse(raw_url.trim()) else {
        return (raw_url.to_string(), None);
    };
    let Some(raw_query) = parsed.query() else {
        return (raw_url.to_string(), None);
    };
    if raw_query.is_empty() {
        return (raw_url.to_string(), None);
    }

    let mut parsed_clen: Option<u64> = None;
    let mut range_is_signed = false;
    let pairs: Vec<&str> = raw_query.split('&').filter(|p| !p.is_empty()).collect();

    for &pair in &pairs {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        let decoded = decode_percent_encoded_bytes(v, "utf-8");
        if k.eq_ignore_ascii_case("clen")
            && let Ok(cl) = decoded.parse::<u64>()
            && cl > 0
        {
            parsed_clen = Some(cl);
        } else if k.eq_ignore_ascii_case("sparams") {
            for sp in decoded.split(',') {
                if sp.trim().eq_ignore_ascii_case("range") {
                    range_is_signed = true;
                }
            }
        }
    }

    let mut kept = Vec::with_capacity(pairs.len());
    for &pair in &pairs {
        let key = pair.split_once('=').map_or(pair, |(k, _)| k);
        if key.eq_ignore_ascii_case("alr")
            || key.eq_ignore_ascii_case("rn")
            || key.eq_ignore_ascii_case("rbuf")
            || key.eq_ignore_ascii_case("ump")
            || key.eq_ignore_ascii_case("sabr")
        {
            continue;
        }
        if !range_is_signed && key.eq_ignore_ascii_case("range") {
            continue;
        }
        kept.push(pair);
    }

    rebuild_url_with_raw_query(&parsed, &kept)
        .map_or_else(|| (raw_url.to_string(), parsed_clen), |u| (u, parsed_clen))
}

/// Strips streaming byte-range/pacing query parameters (`bytestart`, `byteend`, `alr`) on
/// Facebook/Instagram CDN URLs (`fbcdn.net`, `cdninstagram.com`, or URLs carrying an `efg=`
/// query parameter) while preserving raw query parameter encoding (e.g. base64 `efg=...==`).
pub fn sanitize_media_cdn_url(raw_url: &str) -> String {
    let Ok(parsed) = Url::parse(raw_url.trim()) else {
        return raw_url.to_string();
    };
    let Some(raw_query) = parsed.query() else {
        return raw_url.to_string();
    };
    if raw_query.is_empty() {
        return raw_url.to_string();
    }

    let host = parsed
        .host_str()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let is_meta_cdn_host = host == "fbcdn.net"
        || host.ends_with(".fbcdn.net")
        || host == "cdninstagram.com"
        || host.ends_with(".cdninstagram.com");

    let pairs: Vec<&str> = raw_query.split('&').filter(|p| !p.is_empty()).collect();
    let has_efg_param = pairs.iter().any(|pair| {
        pair.split_once('=')
            .is_some_and(|(k, _)| k.eq_ignore_ascii_case("efg"))
    });

    if !is_meta_cdn_host && !has_efg_param {
        return raw_url.to_string();
    }

    let mut stripped_any = false;
    let mut kept = Vec::with_capacity(pairs.len());
    for &pair in &pairs {
        let key = pair.split_once('=').map_or(pair, |(k, _)| k);
        if key.eq_ignore_ascii_case("bytestart")
            || key.eq_ignore_ascii_case("byteend")
            || key.eq_ignore_ascii_case("alr")
        {
            stripped_any = true;
            continue;
        }
        kept.push(pair);
    }

    if !stripped_any {
        return raw_url.to_string();
    }

    rebuild_url_with_raw_query(&parsed, &kept).unwrap_or_else(|| raw_url.to_string())
}

/// Strips any stale `range`, `bytestart`, or `byteend` query parameters and appends `range={start}-{end}`.
pub fn append_googlevideo_query_range(raw_url: &str, start: i64, end: i64) -> String {
    let stripped = strip_query_range_keys(raw_url);
    let Ok(parsed) = Url::parse(stripped.trim()) else {
        let sep = if stripped.contains('?') { '&' } else { '?' };
        return format!("{stripped}{sep}range={start}-{end}");
    };
    let mut kept: Vec<String> = parsed
        .query()
        .unwrap_or("")
        .split('&')
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect();
    kept.push(format!("range={start}-{end}"));
    let refs: Vec<&str> = kept.iter().map(String::as_str).collect();
    rebuild_url_with_raw_query(&parsed, &refs).unwrap_or(stripped)
}

fn strip_query_range_keys(raw_url: &str) -> String {
    let Ok(parsed) = Url::parse(raw_url.trim()) else {
        return raw_url.to_string();
    };
    let Some(raw_query) = parsed.query() else {
        return raw_url.to_string();
    };
    let kept: Vec<&str> = raw_query
        .split('&')
        .filter(|p| !p.is_empty())
        .filter(|pair| {
            let key = pair.split_once('=').map_or(*pair, |(k, _)| k);
            !(key.eq_ignore_ascii_case("range")
                || key.eq_ignore_ascii_case("bytestart")
                || key.eq_ignore_ascii_case("byteend"))
        })
        .collect();
    rebuild_url_with_raw_query(&parsed, &kept).unwrap_or_else(|| raw_url.to_string())
}

fn rebuild_url_with_raw_query(parsed: &Url, kept: &[&str]) -> Option<String> {
    let mut base = parsed.clone();
    base.set_query(None);
    base.set_fragment(None);
    let mut out = base.to_string();
    if !kept.is_empty() {
        out.push('?');
        out.push_str(&kept.join("&"));
    }
    if let Some(frag) = parsed.fragment() {
        out.push('#');
        out.push_str(frag);
    }
    Some(out)
}

fn extract_query_param_lossy(raw_url: &str, target_key: &str) -> Option<String> {
    let parsed = Url::parse(raw_url.trim()).ok()?;
    for (k, v) in parsed.query_pairs() {
        if k.eq_ignore_ascii_case(target_key) {
            return Some(v.into_owned());
        }
    }
    None
}

/// Checks whether two HTTP(S) URLs share the exact same scheme, host, and effective port.
pub fn is_same_http_origin(a: &Url, b: &Url) -> bool {
    a.scheme().eq_ignore_ascii_case(b.scheme())
        && a.host_str()
            .unwrap_or("")
            .trim_end_matches('.')
            .eq_ignore_ascii_case(b.host_str().unwrap_or("").trim_end_matches('.'))
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Returns `true` when `next_uri` shares `initial_uri`'s origin OR both are HTTPS under
/// a trusted same-site CDN cluster (`archive.org`, `googlevideo.com`, `fbcdn.net`).
pub fn is_trusted_same_cluster_cookie_redirect(initial_uri: &Url, next_uri: &Url) -> bool {
    if is_same_http_origin(initial_uri, next_uri) {
        return true;
    }
    if !initial_uri.scheme().eq_ignore_ascii_case("https")
        || !next_uri.scheme().eq_ignore_ascii_case("https")
    {
        return false;
    }
    let h1 = initial_uri
        .host_str()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let h2 = next_uri
        .host_str()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_ascii_lowercase();
    const TRUSTED_HTTPS_CLUSTERS: &[&str] = &["archive.org", "googlevideo.com", "fbcdn.net"];
    TRUSTED_HTTPS_CLUSTERS.iter().any(|&root| {
        let in_root = |host: &str| {
            host == root
                || (host.len() > root.len()
                    && host.ends_with(root)
                    && host.as_bytes()[host.len() - root.len() - 1] == b'.')
        };
        in_root(&h1) && in_root(&h2)
    })
}

fn merge_cookie_headers(existing: &str, resp_headers: &HeaderMap) -> String {
    let set_cookies: Vec<&str> = resp_headers
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    if set_cookies.is_empty() {
        return existing.to_string();
    }

    let mut jar: HashMap<String, (String, String)> = HashMap::new();
    let mut order: Vec<String> = Vec::new();

    if !existing.trim().is_empty() {
        for part in existing.split(';') {
            let trimmed = part.trim();
            if let Some((k, v)) = trimmed.split_once('=') {
                let key = k.trim();
                if !key.is_empty() {
                    let lower = key.to_ascii_lowercase();
                    if !jar.contains_key(&lower) {
                        order.push(lower.clone());
                    }
                    jar.insert(lower, (key.to_string(), v.trim().to_string()));
                }
            }
        }
    }

    for raw in set_cookies {
        let kv_part = raw.split(';').next().unwrap_or("").trim();
        if let Some((k, v)) = kv_part.split_once('=') {
            let key = k.trim();
            if !key.is_empty() {
                let lower = key.to_ascii_lowercase();
                if !jar.contains_key(&lower) {
                    order.push(lower.clone());
                }
                jar.insert(lower, (key.to_string(), v.trim().to_string()));
            }
        }
    }

    let mut out = String::new();
    for (idx, lower) in order.iter().enumerate() {
        if let Some((orig_key, val)) = jar.get(lower) {
            if idx > 0 {
                out.push_str("; ");
            }
            out.push_str(orig_key);
            out.push('=');
            out.push_str(val);
        }
    }
    out
}

/// Checks if a binary download received a small (`<= 512 KiB`) HTML error/login interstitial payload.
pub fn is_unexpected_html_error_payload(
    file_name: &str,
    content_type: &str,
    content_length: i64,
    sniff: &[u8],
) -> bool {
    let ext = std::path::Path::new(file_name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))
        .unwrap_or_default();

    if ext.is_empty()
        || matches!(
            ext.as_str(),
            ".html"
                | ".htm"
                | ".xhtml"
                | ".mhtml"
                | ".svg"
                | ".xml"
                | ".txt"
                | ".php"
                | ".asp"
                | ".aspx"
                | ".jsp"
        )
    {
        return false;
    }

    let ct_lower = content_type.to_ascii_lowercase();
    let ct_html = ct_lower.contains("text/html") || ct_lower.contains("application/xhtml");

    let mut start = 0usize;
    while start < sniff.len()
        && matches!(
            sniff[start],
            b' ' | b'\t' | b'\r' | b'\n' | 0xEF | 0xBB | 0xBF
        )
    {
        start += 1;
    }
    let body_looks_html = if sniff.len().saturating_sub(start) > 5 {
        let take = (sniff.len() - start).min(128);
        let head = String::from_utf8_lossy(&sniff[start..start + take]).to_ascii_lowercase();
        head.starts_with("<!doctype html")
            || head.starts_with("<html")
            || head.starts_with("<head")
            || head.contains("<title>")
    } else {
        false
    };

    if !ct_html && !body_looks_html {
        return false;
    }
    content_length <= 0 || content_length <= MAX_HTML_INTERSTITIAL_BYTES
}

/// Parses RFC 5987 (`filename*=charset'lang'value`), RFC 2047 (`=?charset?B|Q?...?=`),
/// and `%XX`-encoded filenames from an HTTP `Content-Disposition` header value.
pub fn parse_content_disposition_name(header: &str) -> Option<String> {
    if header.trim().is_empty() {
        return None;
    }

    if let Some(caps) = cd_ext_param_rx().captures(header) {
        let raw_ext = caps
            .get(1)
            .map(|m| m.as_str().trim())
            .filter(|s| !s.is_empty())
            .or_else(|| caps.get(2).map(|m| m.as_str().trim().trim_matches('"')))
            .unwrap_or("");
        if let Some(q1) = raw_ext.find('\'')
            && let Some(rel_q2) = raw_ext[q1 + 1..].find('\'')
        {
            let charset = raw_ext[..q1].trim();
            let encoded = raw_ext[q1 + 1 + rel_q2 + 1..].trim();
            let decoded = decode_percent_encoded_bytes(encoded, charset);
            if !decoded.trim().is_empty() {
                return Some(decoded.trim().to_string());
            }
        } else if !raw_ext.is_empty() {
            let decoded = decode_percent_encoded_bytes(raw_ext, "utf-8");
            if !decoded.trim().is_empty() {
                return Some(decoded.trim().to_string());
            }
        }
    }

    if let Some(caps) = cd_quoted_rx().captures(header) {
        let unescaped = caps[1]
            .replace("\\\"", "\"")
            .replace("\\\\", "\\")
            .trim()
            .to_string();
        let decoded = decode_content_disposition_token(&unescaped);
        if !decoded.is_empty() {
            return Some(decoded);
        }
    }

    if let Some(caps) = cd_unquoted_rx().captures(header) {
        let unquoted = caps[1].trim().trim_matches('"');
        let decoded = decode_content_disposition_token(unquoted);
        if !decoded.is_empty() {
            return Some(decoded);
        }
    }

    None
}

/// Extracts and sanitizes a fallback filename from a URL path (`download.bin` if missing).
pub fn extract_filename_from_url(url_str: &str) -> String {
    if let Ok(parsed) = Url::parse(url_str.trim())
        && let Some(last) = parsed.path_segments().and_then(|mut s| s.next_back())
    {
        let decoded = decode_percent_encoded_bytes(last, "utf-8");
        let trimmed = decoded.trim();
        if !trimmed.is_empty() {
            return sanitize_file_name(trimmed);
        }
    }
    "download.bin".to_string()
}

fn decode_content_disposition_token(raw: &str) -> String {
    if raw.trim().is_empty() {
        return String::new();
    }
    let mut cur = raw.to_string();
    if cur.contains("=?") {
        cur = decode_rfc2047_encoded_words(&cur);
    }
    if cur.contains('%') {
        let pct = decode_percent_encoded_bytes(&cur, "utf-8");
        if !pct.trim().is_empty() {
            cur = pct;
        }
    }
    cur.trim().to_string()
}

fn decode_rfc2047_encoded_words(input: &str) -> String {
    rfc2047_word_rx()
        .replace_all(input, |caps: &regex::Captures<'_>| {
            let charset = caps[1].trim();
            let enc_kind = caps[2].to_ascii_uppercase();
            let data = &caps[3];
            if enc_kind == "B" {
                match STANDARD.decode(data) {
                    Ok(raw) => decode_bytes_with_charset(&raw, charset),
                    Err(_) => caps[0].to_string(),
                }
            } else {
                let bytes = decode_q_encoding_bytes(data);
                decode_bytes_with_charset(&bytes, charset)
            }
        })
        .into_owned()
}

fn decode_q_encoding_bytes(data: &str) -> Vec<u8> {
    let raw = data.as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] == b'_' {
            out.push(b' ');
            i += 1;
        } else if raw[i] == b'='
            && i + 2 < raw.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(raw[i + 1]), hex_nibble(raw[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    out
}

fn decode_percent_encoded_bytes(input: &str, charset: &str) -> String {
    let raw = input.as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] == b'%'
            && i + 2 < raw.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(raw[i + 1]), hex_nibble(raw[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    decode_bytes_with_charset(&out, charset)
}

fn decode_bytes_with_charset(bytes: &[u8], charset: &str) -> String {
    let lower = charset.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "utf-8" || lower == "utf8" {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    if lower == "iso-8859-1" || lower == "latin1" || lower == "latin-1" {
        return bytes.iter().map(|&b| char::from(b)).collect();
    }
    if lower == "windows-1252" || lower == "cp1252" {
        return bytes.iter().map(|&b| decode_cp1252_byte(b)).collect();
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn decode_cp1252_byte(b: u8) -> char {
    match b {
        0x80 => '\u{20AC}',
        0x82 => '\u{201A}',
        0x83 => '\u{0192}',
        0x84 => '\u{201E}',
        0x85 => '\u{2026}',
        0x86 => '\u{2020}',
        0x87 => '\u{2021}',
        0x88 => '\u{02C6}',
        0x89 => '\u{2030}',
        0x8A => '\u{0160}',
        0x8B => '\u{2039}',
        0x8C => '\u{0152}',
        0x8E => '\u{017D}',
        0x91 => '\u{2018}',
        0x92 => '\u{2019}',
        0x93 => '\u{201C}',
        0x94 => '\u{201D}',
        0x95 => '\u{2022}',
        0x96 => '\u{2013}',
        0x97 => '\u{2014}',
        0x98 => '\u{02DC}',
        0x99 => '\u{2122}',
        0x9A => '\u{0161}',
        0x9B => '\u{203A}',
        0x9C => '\u{0153}',
        0x9E => '\u{017E}',
        0x9F => '\u{0178}',
        other => char::from(other),
    }
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Ensures `HeaderName`/`HeaderValue` helpers stay cleanly imported when needed externally.
#[allow(dead_code)]
fn _validate_header_pair(k: &str, v: &str) -> Option<(HeaderName, HeaderValue)> {
    Some((
        HeaderName::from_bytes(k.as_bytes()).ok()?,
        HeaderValue::from_str(v).ok()?,
    ))
}

pub fn find_site_login_for_url<'a>(
    url: &str,
    site_logins: &'a [SiteLoginCredential],
) -> Option<&'a SiteLoginCredential> {
    if url.trim().is_empty() || site_logins.is_empty() {
        return None;
    }
    let parsed = Url::parse(url.trim()).ok()?;
    let target_host = parsed.host_str()?.to_ascii_lowercase();
    if target_host.is_empty() {
        return None;
    }
    let target_scheme = parsed.scheme().to_ascii_lowercase();
    let target_port = parsed.port_or_known_default();
    let raw_path = parsed.path();
    let target_path = if raw_path.is_empty() {
        "/".to_string()
    } else {
        raw_path.to_ascii_lowercase()
    };

    for cred in site_logins {
        let mut pat = cred.server_pattern.trim().to_ascii_lowercase();
        if pat.is_empty() {
            continue;
        }
        let mut required_scheme = "";
        for (prefix, scheme) in [
            ("https://", "https"),
            ("http://", "http"),
            ("ftps://", "ftps"),
            ("ftp://", "ftp"),
        ] {
            if let Some(rest) = pat.strip_prefix(prefix) {
                required_scheme = scheme;
                pat = rest.to_string();
                break;
            }
        }
        if !required_scheme.is_empty() && required_scheme != target_scheme {
            continue;
        }

        let (mut pat_host, pat_path) = match pat.find('/') {
            Some(idx) => (pat[..idx].trim_end_matches(':').to_string(), &pat[idx..]),
            None => (pat.trim_end_matches(':').to_string(), ""),
        };
        if let Some(colon) = pat_host.rfind(':')
            && colon > 0
            && !pat_host.contains(']')
            && let Ok(explicit_port) = pat_host[colon + 1..].parse::<u16>()
        {
            if target_port != Some(explicit_port) {
                continue;
            }
            pat_host.truncate(colon);
        }
        if pat_host.is_empty() {
            continue;
        }

        let host_matches = if let Some(apex) = pat_host.strip_prefix("*.") {
            let dot_suffix = format!(".{apex}");
            target_host == apex || target_host.ends_with(&dot_suffix)
        } else {
            target_host == pat_host
        };
        if !host_matches {
            continue;
        }

        if !pat_path.is_empty() && pat_path != "/" {
            let norm_pat = pat_path.trim_end_matches('/');
            if target_path != norm_pat && !target_path.starts_with(&format!("{norm_pat}/")) {
                continue;
            }
        }

        return Some(cred);
    }
    None
}

pub fn detect_default_browser_user_agent() -> String {
    static CACHED: OnceLock<String> = OnceLock::new();
    CACHED
        .get_or_init(|| {
            const FALLBACK_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/135.0.0.0 Safari/537.36";
            let prog_id = mhs_win32::reg_read_sz(
                mhs_win32::RegHive::CurrentUser,
                mhs_win32::RegView::Default,
                r"Software\Microsoft\Windows\Shell\Associations\UrlAssociations\https\UserChoice",
                Some("ProgId"),
            )
            .ok()
            .flatten()
            .unwrap_or_default();

            let mut exe_path = String::new();
            if !prog_id.trim().is_empty() {
                let cmd_subkey = format!(r"{}\shell\open\command", prog_id.trim());
                if let Ok(Some(raw_cmd)) = mhs_win32::reg_read_sz(
                    mhs_win32::RegHive::ClassesRoot,
                    mhs_win32::RegView::Default,
                    &cmd_subkey,
                    None,
                ) {
                    let trimmed = raw_cmd.trim();
                    if let Some(after_quote) = trimmed.strip_prefix('"') {
                        if let Some(end_q) = after_quote.find('"') {
                            exe_path = after_quote[..end_q].to_string();
                        }
                    } else if let Some(sp) = trimmed.find(' ') {
                        exe_path = trimmed[..sp].to_string();
                    } else {
                        exe_path = trimmed.to_string();
                    }
                }
            }

            if !exe_path.is_empty() {
                let p = std::path::Path::new(&exe_path);
                if p.is_file() {
                    let major = mhs_win32::get_file_major_version(p).unwrap_or(0);
                    let exe_lower = p
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if exe_lower.contains("firefox")
                        || exe_lower.contains("librewolf")
                        || exe_lower.contains("waterfox")
                        || exe_lower.contains("zen")
                    {
                        let ff = if major >= 90 { major } else { 136 };
                        return format!(
                            "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:{ff}.0) Gecko/20100101 Firefox/{ff}.0"
                        );
                    }
                    if exe_lower.contains("msedge") {
                        let ed = if major >= 100 { major } else { 135 };
                        return format!(
                            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{ed}.0.0.0 Safari/537.36 Edg/{ed}.0.0.0"
                        );
                    }
                    if major >= 100 {
                        return format!(
                            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36"
                        );
                    }
                }
            }
            FALLBACK_UA.to_string()
        })
        .clone()
}

pub fn effective_default_user_agent(cfg: &AppConfig) -> String {
    let raw = cfg.default_user_agent.trim();
    if raw.is_empty()
        || raw.eq_ignore_ascii_case("auto")
        || (cfg.auto_detect_browser_user_agent && raw.contains("Chrome/131.0.0.0"))
    {
        return detect_default_browser_user_agent();
    }
    raw.to_string()
}

#[cfg(test)]
mod site_login_tests {
    use super::*;
    use mhs_core::secret::SecretString;

    #[test]
    fn site_login_matches_scheme_wildcard_port_and_path() {
        let logins = vec![
            SiteLoginCredential {
                server_pattern: "https://*.example.com:8443/private".to_string(),
                user_name: "alice".to_string(),
                password: SecretString::new_plain("secret".to_string()),
                ..Default::default()
            },
            SiteLoginCredential {
                server_pattern: "files.test.org/dl".to_string(),
                user_name: "bob".to_string(),
                password: SecretString::new_plain("pw".to_string()),
                ..Default::default()
            },
        ];

        assert_eq!(
            find_site_login_for_url("https://cdn.example.com:8443/private/a.zip", &logins)
                .map(|c| c.user_name.as_str()),
            Some("alice")
        );
        assert_eq!(
            find_site_login_for_url("https://example.com:8443/private", &logins)
                .map(|c| c.user_name.as_str()),
            Some("alice")
        );
        assert!(
            find_site_login_for_url("http://cdn.example.com:8443/private/a.zip", &logins).is_none()
        );
        assert!(
            find_site_login_for_url("https://cdn.example.com:443/private/a.zip", &logins).is_none()
        );
        assert!(
            find_site_login_for_url("https://cdn.example.com:8443/private2/a.zip", &logins)
                .is_none()
        );
        assert_eq!(
            find_site_login_for_url("http://files.test.org/dl/item.bin", &logins)
                .map(|c| c.user_name.as_str()),
            Some("bob")
        );
    }
}
