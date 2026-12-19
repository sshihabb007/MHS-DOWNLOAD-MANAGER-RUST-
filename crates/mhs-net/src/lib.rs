//! Layer 2 async HTTP/2 + DoH/PlainDNS + SSRF resolver, VPN NIC binding, PAC/SOCKS5, subprocess proxy and GeoIP.

pub mod client;
pub mod dns;
pub mod geoip;
pub mod grabber;
pub mod nic_watcher;
pub mod pac;
mod relay;
pub mod subprocess_proxy;

pub use client::{
    GOOGLEVIDEO_ANDROID_USER_AGENT, GOOGLEVIDEO_IOS_USER_AGENT, GOOGLEVIDEO_VISIONOS_USER_AGENT,
    HttpRequestSpec, MAX_HTML_INTERSTITIAL_BYTES, MAX_HTTP_REDIRECTS, MhsHttpClient,
    NetworkPolicyManager, ProbeMetadata, SecretUnsealer, append_googlevideo_query_range,
    detect_default_browser_user_agent, effective_default_user_agent, extract_filename_from_url,
    find_site_login_for_url, googlevideo_client_ua_for_url, is_direct_mobile_googlevideo_url,
    is_real_googlevideo_domain, is_same_http_origin, is_trusted_same_cluster_cookie_redirect,
    is_unexpected_html_error_payload, parse_content_disposition_name, sanitize_googlevideo_url,
    sanitize_media_cdn_url,
};
pub use dns::{
    DOH_CACHE_TTL, DnsLookupBackend, DnsMode, DohProvider, HickoryDnsBackend, HickorySsrfResolver,
    LoopbackPolicy, MAX_DNS_CACHE_ENTRIES, MAX_DOH_RESPONSE_BYTES, NicBoundRuntimeProvider,
    PLAIN_DNS_CACHE_TTL, PrivateNetworkPolicy,
};
pub use geoip::{format_country_badge_text, lookup_geoip_code};
pub use grabber::{
    GrabbedUrlItem, SiteGrabberPreset, SiteGrabberRequest, SiteGrabberResult, crawl_site,
};
pub use nic_watcher::{
    AdapterSource, IpFamily, NetworkAdapterInfo, NetworkEvent, NicBindingManager,
    ResolvedNicBinding, Win32AdapterSource, bind_socket_to_ipv4, bind_socket_to_nic,
    bind_socket_to_nic_with_port, bound_socket_bind_count, dial_tcp_bound,
    enumerate_live_adapter_names, enumerate_live_adapters, is_any_adapter_spec,
    resolve_binding_from_adapters,
};
pub use pac::{
    MAX_PAC_BYTES, PAC_CACHE_TTL, PacEvaluator, PacRoute, evaluate_pac_find_proxy_for_url,
    parse_pac_route, sanitize_host_token,
};
pub use subprocess_proxy::{MAX_CONCURRENT_SUBPROCESS_CONNECTIONS, SubprocessLoopbackProxy};
