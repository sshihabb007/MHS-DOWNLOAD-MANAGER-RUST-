use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::windows::io::AsRawSocket;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hickory_resolver::proto::op::{Message, MessageType, OpCode, ResponseCode};
use hickory_resolver::proto::rr::rdata::{A, AAAA};
use hickory_resolver::proto::rr::{Name, RData, Record, RecordType};
use mhs_core::checksum::ChecksumAlgo;
use mhs_core::error::{MhsError, MhsResult};
use mhs_core::models::AppConfig;
use mhs_net::{
    AdapterSource, DnsLookupBackend, GOOGLEVIDEO_ANDROID_USER_AGENT, GOOGLEVIDEO_IOS_USER_AGENT,
    GOOGLEVIDEO_VISIONOS_USER_AGENT, HickorySsrfResolver, HttpRequestSpec, IpFamily,
    LoopbackPolicy, NetworkAdapterInfo, NetworkEvent, NetworkPolicyManager, NicBindingManager,
    PacEvaluator, PacRoute, PrivateNetworkPolicy, ResolvedNicBinding, SubprocessLoopbackProxy,
    Win32AdapterSource, append_googlevideo_query_range, bind_socket_to_nic,
    bind_socket_to_nic_with_port, bound_socket_bind_count, evaluate_pac_find_proxy_for_url,
    format_country_badge_text, googlevideo_client_ua_for_url, is_direct_mobile_googlevideo_url,
    is_real_googlevideo_domain, is_trusted_same_cluster_cookie_redirect,
    is_unexpected_html_error_payload, lookup_geoip_code, parse_content_disposition_name,
    parse_pac_route, sanitize_media_cdn_url,
};
use reqwest::Method;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use windows_sys::Win32::Networking::WinSock::{IP_UNICAST_IF, IPPROTO_IP, getsockopt};

struct MockDnsBackend {
    records: RwLock<HashMap<String, Vec<IpAddr>>>,
    queries: AtomicUsize,
}

impl MockDnsBackend {
    fn new(entries: Vec<(&str, Vec<IpAddr>)>) -> Self {
        let mut map = HashMap::new();
        for (host, ips) in entries {
            map.insert(host.to_ascii_lowercase(), ips);
        }
        Self {
            records: RwLock::new(map),
            queries: AtomicUsize::new(0),
        }
    }

    fn query_count(&self) -> usize {
        self.queries.load(Ordering::SeqCst)
    }
}

impl DnsLookupBackend for MockDnsBackend {
    fn lookup_ips<'a>(
        &'a self,
        host: &'a str,
        _cfg: &'a AppConfig,
        _binding: Option<&'a ResolvedNicBinding>,
    ) -> Pin<Box<dyn Future<Output = MhsResult<Vec<IpAddr>>> + Send + 'a>> {
        Box::pin(async move {
            self.queries.fetch_add(1, Ordering::SeqCst);
            let key = host.trim().trim_end_matches('.').to_ascii_lowercase();
            let guard = self.records.read().unwrap();
            guard
                .get(&key)
                .cloned()
                .ok_or_else(|| MhsError::NotFound(format!("no mock DNS record for {key}")))
        })
    }
}

struct MockAdapterSource {
    adapters: RwLock<Vec<NetworkAdapterInfo>>,
}

impl MockAdapterSource {
    fn new(adapters: Vec<NetworkAdapterInfo>) -> Self {
        Self {
            adapters: RwLock::new(adapters),
        }
    }

    fn set_adapters(&self, adapters: Vec<NetworkAdapterInfo>) {
        *self.adapters.write().unwrap() = adapters;
    }
}

impl AdapterSource for MockAdapterSource {
    fn list_adapters(&self) -> MhsResult<Vec<NetworkAdapterInfo>> {
        Ok(self.adapters.read().unwrap().clone())
    }
}

fn make_adapter(
    name: &str,
    is_up: bool,
    ipv4: Vec<Ipv4Addr>,
    if_v4: u32,
    ipv6: Vec<Ipv6Addr>,
    if_v6: u32,
) -> NetworkAdapterInfo {
    NetworkAdapterInfo {
        adapter_id: format!("{{{name}-ID}}"),
        name: name.to_string(),
        description: format!("{name} Virtual Adapter"),
        if_index_v4: if_v4,
        if_index_v6: if_v6,
        is_up,
        is_loopback: false,
        ipv4_addrs: ipv4,
        ipv6_addrs: ipv6,
    }
}

async fn read_http_request(
    stream: &mut tokio::net::TcpStream,
) -> (String, String, String, Vec<u8>) {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];
    let header_end;
    loop {
        let n = stream.read(&mut tmp).await.unwrap();
        assert!(n > 0, "unexpected EOF reading HTTP request");
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos;
            break;
        }
    }
    let head_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head_str.split("\r\n");
    let first = lines.next().unwrap_or("").to_string();
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();

    let mut content_len = 0usize;
    let mut headers_lower = String::new();
    for line in lines {
        headers_lower.push_str(line);
        headers_lower.push('\n');
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("Content-Length")
        {
            content_len = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_len {
        let n = stream.read(&mut tmp).await.unwrap();
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_len);
    (method, target, headers_lower, body)
}

#[tokio::test]
async fn ssrf_blocks_private_and_metadata_ips_post_dns() {
    let cases = [
        (
            "meta-v4.example",
            IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
        ),
        ("rfc1918-10.example", IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))),
        (
            "rfc1918-192.example",
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)),
        ),
        ("cgnat.example", IpAddr::V4(Ipv4Addr::new(100, 64, 1, 1))),
        ("rebind-lo.example", IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))),
        (
            "mapped-lo.example",
            IpAddr::V6("::ffff:127.0.0.1".parse().unwrap()),
        ),
        (
            "aws-v6.example",
            IpAddr::V6("fd00:ec2::254".parse().unwrap()),
        ),
    ];

    for (host, ip) in cases {
        let backend = Arc::new(MockDnsBackend::new(vec![(host, vec![ip])]));
        let nic = Arc::new(NicBindingManager::with_source(
            "",
            Arc::new(MockAdapterSource::new(vec![])),
        ));
        let resolver = HickorySsrfResolver::with_backend(
            AppConfig::default(),
            nic,
            LoopbackPolicy::Deny,
            backend,
        );
        let err = resolver.resolve_ips_for_host(host).await.unwrap_err();
        assert!(
            matches!(err, MhsError::SsrfBlocked(_)),
            "expected SsrfBlocked for {host} -> {ip}, got {err:?}"
        );
    }

    // Even with AllowLoopbackLiteral, an external domain rebinding to 127.0.0.1 or 169.254.169.254 is blocked!
    let rebind_backend = Arc::new(MockDnsBackend::new(vec![(
        "evil-rebind.example",
        vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))],
    )]));
    let nic = Arc::new(NicBindingManager::with_source(
        "",
        Arc::new(MockAdapterSource::new(vec![])),
    ));
    let allow_lo = HickorySsrfResolver::with_backend(
        AppConfig::default(),
        nic,
        LoopbackPolicy::AllowLoopbackLiteral,
        rebind_backend,
    );
    let rebind_err = allow_lo
        .resolve_ips_for_host("evil-rebind.example")
        .await
        .unwrap_err();
    assert!(
        matches!(rebind_err, MhsError::SsrfBlocked(_)),
        "expected SsrfBlocked on external domain rebinding to 127.0.0.1, got {rebind_err:?}"
    );
    let literal_lo = allow_lo.resolve_ips_for_host("127.0.0.1").await.unwrap();
    assert_eq!(literal_lo, vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))]);
}

#[tokio::test]
async fn cross_origin_redirect_strips_credentials_and_blocks_internal_redirect() {
    let listener_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port_b = listener_b.local_addr().unwrap().port();
    let listener_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port_a = listener_a.local_addr().unwrap().port();

    let srv_b = tokio::spawn(async move {
        let (mut sock, _) = listener_b.accept().await.unwrap();
        let (method, target, headers, body) = read_http_request(&mut sock).await;
        sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .await
            .unwrap();
        (method, target, headers, body)
    });

    let srv_a = tokio::spawn(async move {
        let (mut sock, _) = listener_a.accept().await.unwrap();
        let _req = read_http_request(&mut sock).await;
        let resp = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://127.0.0.1:{port_b}/final\r\nSet-Cookie: hop=leaked; Path=/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        sock.write_all(resp.as_bytes()).await.unwrap();
    });

    let nic = Arc::new(NicBindingManager::with_source(
        "",
        Arc::new(MockAdapterSource::new(vec![])),
    ));
    let policy = NetworkPolicyManager::with_components(
        AppConfig::default(),
        nic,
        LoopbackPolicy::AllowLoopbackLiteral,
    );
    let client = policy.http_client().unwrap();

    let mut req = HttpRequestSpec::new(Method::POST, format!("http://127.0.0.1:{port_a}/start"));
    req.auth_basic = Some(("alice".to_string(), "supersecret".to_string()));
    req.cookies = Some("session=topsecret".to_string());
    req.referer = Some(format!("http://127.0.0.1:{port_a}/page"));
    req.origin = Some(format!("http://127.0.0.1:{port_a}"));
    req.post_body = Some(bytes::Bytes::from_static(b"secret=payload"));

    let resp = client.send(req).await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    srv_a.await.unwrap();
    let (method_b, target_b, headers_b, body_b) = srv_b.await.unwrap();

    assert_eq!(method_b, "POST");
    assert_eq!(target_b, "/final");
    let lower_b = headers_b.to_ascii_lowercase();
    assert!(
        !lower_b.contains("authorization:"),
        "Authorization leaked cross-origin: {headers_b}"
    );
    assert!(
        !lower_b.contains("cookie:"),
        "Cookie leaked cross-origin: {headers_b}"
    );
    assert!(
        !lower_b.contains("referer:"),
        "Referer leaked cross-origin: {headers_b}"
    );
    assert!(
        !lower_b.contains("origin:"),
        "Origin leaked cross-origin: {headers_b}"
    );
    assert!(
        body_b.is_empty(),
        "POST body leaked cross-origin: {body_b:?}"
    );

    // Redirect to metadata / internal host must be blocked
    let listener_evil = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port_evil = listener_evil.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut sock, _) = listener_evil.accept().await.unwrap();
        let _ = read_http_request(&mut sock).await;
        sock.write_all(
            b"HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    });
    let err = client
        .send(HttpRequestSpec::new(
            Method::GET,
            format!("http://127.0.0.1:{port_evil}/redir"),
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(err, MhsError::SsrfBlocked(_)),
        "expected SsrfBlocked on metadata redirect, got {err:?}"
    );
}

#[tokio::test]
async fn same_origin_and_archive_org_cookie_cluster_rules() {
    let a = url::Url::parse("https://archive.org/download/item/file.zip").unwrap();
    let b = url::Url::parse("https://ia800123.us.archive.org/10/items/file.zip").unwrap();
    let c_http = url::Url::parse("http://ia800123.us.archive.org/10/items/file.zip").unwrap();
    let d_evil = url::Url::parse("https://archive.org.attacker.example/file.zip").unwrap();

    assert!(is_trusted_same_cluster_cookie_redirect(&a, &b));
    assert!(is_trusted_same_cluster_cookie_redirect(&b, &a));
    assert!(!is_trusted_same_cluster_cookie_redirect(&a, &c_http));
    assert!(!is_trusted_same_cluster_cookie_redirect(&a, &d_evil));

    // Live same-origin redirect preserves and merges Set-Cookie across hops
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        let (mut s1, _) = listener.accept().await.unwrap();
        let (_, t1, h1, _) = read_http_request(&mut s1).await;
        assert_eq!(t1, "/hop1");
        assert!(h1.to_ascii_lowercase().contains("cookie: c1=one"));
        s1.write_all(
            b"HTTP/1.1 302 Found\r\nLocation: /hop2\r\nSet-Cookie: c2=two; Path=/; HttpOnly\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();

        let (mut s2, _) = listener.accept().await.unwrap();
        let (_, t2, h2, _) = read_http_request(&mut s2).await;
        assert_eq!(t2, "/hop2");
        s2.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .await
            .unwrap();
        h2
    });

    let nic = Arc::new(NicBindingManager::with_source(
        "",
        Arc::new(MockAdapterSource::new(vec![])),
    ));
    let policy = NetworkPolicyManager::with_components(
        AppConfig::default(),
        nic,
        LoopbackPolicy::AllowLoopbackLiteral,
    );
    let client = policy.http_client().unwrap();
    let mut req = HttpRequestSpec::new(Method::GET, format!("http://127.0.0.1:{port}/hop1"));
    req.cookies = Some("c1=one".to_string());
    let resp = client.send(req).await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let hop2_headers = srv.await.unwrap().to_ascii_lowercase();
    assert!(
        hop2_headers.contains("c1=one"),
        "missing c1: {hop2_headers}"
    );
    assert!(
        hop2_headers.contains("c2=two"),
        "missing c2: {hop2_headers}"
    );
}

#[tokio::test]
async fn down_missing_and_ipv6_on_ipv4_only_bound_nic_fail_closed() {
    // 1. Missing real adapter fails closed
    let real_nic = Arc::new(NicBindingManager::new("NonexistentVpnAdapter_XYZ_9999"));
    let err_missing = real_nic.resolve_active_binding().unwrap_err();
    assert!(
        matches!(err_missing, MhsError::VpnKillSwitch(_)),
        "expected VpnKillSwitch for missing NIC, got {err_missing:?}"
    );

    // 2. Down adapter fails closed
    let src = Arc::new(MockAdapterSource::new(vec![make_adapter(
        "ProtonVPN",
        false,
        vec![Ipv4Addr::new(10, 8, 0, 2)],
        17,
        vec![],
        0,
    )]));
    let nic = Arc::new(NicBindingManager::with_source("ProtonVPN", src.clone()));
    let err_down = nic.resolve_active_binding().unwrap_err();
    assert!(matches!(err_down, MhsError::VpnKillSwitch(_)));

    // 3. Up IPv4-only adapter rejects IPv6 socket bind & IPv6 literal & IPv6-only DNS
    src.set_adapters(vec![make_adapter(
        "ProtonVPN",
        true,
        vec![Ipv4Addr::new(10, 8, 0, 2)],
        17,
        vec![],
        0,
    )]);
    let binding = nic.resolve_active_binding().unwrap().unwrap();
    let sock6 = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP)).unwrap();
    let err_bind6 = bind_socket_to_nic(&sock6, &binding, IpFamily::V6).unwrap_err();
    assert!(matches!(err_bind6, MhsError::VpnKillSwitch(_)));

    let cfg = AppConfig {
        bound_network_adapter: "ProtonVPN".to_string(),
        ..Default::default()
    };
    let backend = Arc::new(MockDnsBackend::new(vec![
        (
            "v6only.example",
            vec![IpAddr::V6("2001:4860:4860::8888".parse().unwrap())],
        ),
        (
            "dualstack.example",
            vec![
                IpAddr::V6("2001:4860:4860::8888".parse().unwrap()),
                IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
            ],
        ),
    ]));
    let resolver = Arc::new(HickorySsrfResolver::with_backend(
        cfg.clone(),
        nic.clone(),
        LoopbackPolicy::Deny,
        backend,
    ));

    let err_dns6 = resolver
        .resolve_ips_for_host("v6only.example")
        .await
        .unwrap_err();
    assert!(
        matches!(err_dns6, MhsError::VpnKillSwitch(_)),
        "expected VpnKillSwitch for IPv6-only DNS on IPv4-only NIC, got {err_dns6:?}"
    );

    // Dual-stack DNS must filter out IPv6 on IPv4-only bound NIC!
    let filtered = resolver
        .resolve_ips_for_host("dualstack.example")
        .await
        .unwrap();
    assert_eq!(filtered, vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))]);

    // MhsHttpClient must reject IPv6 literal target when bound NIC has no IPv6
    let policy = NetworkPolicyManager::with_resolver(cfg, nic, resolver);
    let client = policy.http_client().unwrap();
    let err_lit6 = client
        .send(HttpRequestSpec::new(
            Method::GET,
            "http://[2001:4860:4860::8888]/test",
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(err_lit6, MhsError::VpnKillSwitch(_)),
        "expected VpnKillSwitch for IPv6 literal on IPv4-only NIC, got {err_lit6:?}"
    );
}

#[test]
fn real_windows_adapter_sets_ip_unicast_if_network_byte_order() {
    let src = Win32AdapterSource::new();
    let adapters = src.list_adapters().unwrap();
    if let Some(up_v4) = adapters
        .iter()
        .find(|a| a.is_up && !a.is_loopback && !a.ipv4_addrs.is_empty() && a.if_index_v4 > 0)
    {
        let binding = ResolvedNicBinding {
            adapter_name: up_v4.name.clone(),
            adapter_id: up_v4.adapter_id.clone(),
            ipv4: Some(up_v4.ipv4_addrs[0]),
            ipv6: up_v4.ipv6_addrs.first().copied(),
            if_index_v4: up_v4.if_index_v4,
            if_index_v6: up_v4.if_index_v6,
        };
        let sock = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
        bind_socket_to_nic(&sock, &binding, IpFamily::V4).unwrap();

        let local = sock.local_addr().unwrap().as_socket_ipv4().unwrap();
        assert_eq!(*local.ip(), up_v4.ipv4_addrs[0]);

        // WinSock setsockopt(IP_UNICAST_IF) accepts the interface index in network byte order
        // (htonl(if_index)) while getsockopt(IP_UNICAST_IF) returns the resolved index in host byte order.
        let mut opt_val: u32 = 0;
        let mut opt_len: i32 = std::mem::size_of::<u32>() as i32;
        // SAFETY: Querying `IP_UNICAST_IF` into a valid `u32` buffer on a live Winsock handle.
        let rc = unsafe {
            getsockopt(
                sock.as_raw_socket() as usize,
                IPPROTO_IP,
                IP_UNICAST_IF,
                (&mut opt_val as *mut u32).cast::<u8>(),
                &mut opt_len,
            )
        };
        assert_eq!(rc, 0);
        assert_eq!(opt_val, up_v4.if_index_v4);

        // Cross-check: passing host-byte-order directly without `.to_be()` does NOT resolve to `if_index_v4`.
        if up_v4.if_index_v4 != up_v4.if_index_v4.to_be() {
            let sock_wrong = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
            let raw_host = up_v4.if_index_v4;
            // SAFETY: Probing invalid host-byte-order `IP_UNICAST_IF` argument in unit test.
            let rc_wrong = unsafe {
                windows_sys::Win32::Networking::WinSock::setsockopt(
                    sock_wrong.as_raw_socket() as usize,
                    IPPROTO_IP,
                    IP_UNICAST_IF,
                    (&raw_host as *const u32).cast::<u8>(),
                    std::mem::size_of::<u32>() as i32,
                )
            };
            if rc_wrong == 0 {
                let mut got_wrong: u32 = 0;
                let mut got_len: i32 = std::mem::size_of::<u32>() as i32;
                // SAFETY: Reading back option on `sock_wrong`.
                let rc_get = unsafe {
                    getsockopt(
                        sock_wrong.as_raw_socket() as usize,
                        IPPROTO_IP,
                        IP_UNICAST_IF,
                        (&mut got_wrong as *mut u32).cast::<u8>(),
                        &mut got_len,
                    )
                };
                if rc_get == 0 {
                    assert_ne!(got_wrong, up_v4.if_index_v4);
                }
            }
        }
    }
}

#[tokio::test]
async fn adapter_changed_bumps_pool_epoch_rebuilds_client_and_flushes_dns_cache() {
    let src = Arc::new(MockAdapterSource::new(vec![make_adapter(
        "VPN0",
        true,
        vec![Ipv4Addr::new(10, 9, 0, 2)],
        9,
        vec![],
        0,
    )]));
    let nic = Arc::new(NicBindingManager::with_source("VPN0", src.clone()));
    let mut rx = nic.subscribe();

    let backend = Arc::new(MockDnsBackend::new(vec![(
        "cache-test.example",
        vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))],
    )]));
    let cfg = AppConfig {
        bound_network_adapter: "VPN0".to_string(),
        dns_mode: "PlainDNS".to_string(),
        plain_dns_server: "1.1.1.1".to_string(),
        ..Default::default()
    };

    let resolver = Arc::new(HickorySsrfResolver::with_backend(
        cfg.clone(),
        nic.clone(),
        LoopbackPolicy::Deny,
        backend.clone(),
    ));
    let policy = NetworkPolicyManager::with_resolver(cfg, nic.clone(), resolver.clone());

    let _ = resolver
        .resolve_ips_for_host("cache-test.example")
        .await
        .unwrap();
    let _ = resolver
        .resolve_ips_for_host("cache-test.example")
        .await
        .unwrap();
    assert_eq!(
        backend.query_count(),
        1,
        "expected second DNS lookup to hit cache"
    );

    let epoch_before = policy.pool_epoch();
    let _client_before = policy.build_client().unwrap();

    // Flip adapter down -> notifies AdapterChanged & VpnKillSwitchTripped
    src.set_adapters(vec![make_adapter("VPN0", false, vec![], 9, vec![], 0)]);
    nic.notify_adapter_changed();

    let ev1 = rx.recv().await.unwrap();
    assert!(matches!(ev1, NetworkEvent::AdapterChanged { .. }));
    let ev2 = rx.recv().await.unwrap();
    assert!(matches!(ev2, NetworkEvent::VpnKillSwitchTripped { .. }));

    let epoch_after = policy.pool_epoch();
    assert!(epoch_after > epoch_before, "pool epoch did not advance");
    assert!(matches!(
        policy.build_client(),
        Err(MhsError::VpnKillSwitch(_))
    ));

    // Restore adapter -> epoch bumps again and DNS cache was flushed
    src.set_adapters(vec![make_adapter(
        "VPN0",
        true,
        vec![Ipv4Addr::new(10, 9, 0, 3)],
        9,
        vec![],
        0,
    )]);
    nic.notify_adapter_changed();
    assert!(policy.pool_epoch() > epoch_after);
    let _client_rebuilt = policy.build_client().unwrap();

    let _ = resolver
        .resolve_ips_for_host("cache-test.example")
        .await
        .unwrap();
    assert_eq!(
        backend.query_count(),
        2,
        "DNS cache was not flushed after AdapterChanged"
    );
}

#[tokio::test]
async fn doh_and_plain_dns_honor_no_system_fallback() {
    // 1. Local RFC 8484 DoH mock server
    let doh_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let doh_port = doh_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut sock, _) = doh_listener.accept().await.unwrap();
        let (method, _target, headers, body) = read_http_request(&mut sock).await;
        assert_eq!(method, "POST");
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("application/dns-message")
        );
        let q = Message::from_vec(&body).unwrap();
        let mut resp_msg = Message::new();
        resp_msg.set_id(q.id());
        resp_msg.set_message_type(MessageType::Response);
        resp_msg.set_op_code(OpCode::Query);
        resp_msg.set_response_code(ResponseCode::NoError);
        resp_msg.add_queries(q.queries().iter().cloned());
        let qname = q.queries()[0].name().clone();
        let qtype = q.queries()[0].query_type();
        if qtype == RecordType::A {
            resp_msg.add_answer(Record::from_rdata(
                qname,
                60,
                RData::A(A::new(93, 184, 216, 34)),
            ));
        } else if qtype == RecordType::AAAA {
            resp_msg.add_answer(Record::from_rdata(
                qname,
                60,
                RData::AAAA(AAAA::new(
                    0x2606, 0x2800, 0x0220, 1, 0x0248, 0x1893, 0x25c8, 0x1946,
                )),
            ));
        }
        let wire = resp_msg.to_vec().unwrap();
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/dns-message\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            wire.len()
        );
        sock.write_all(hdr.as_bytes()).await.unwrap();
        sock.write_all(&wire).await.unwrap();
    });

    let nic = Arc::new(NicBindingManager::with_source(
        "",
        Arc::new(MockAdapterSource::new(vec![])),
    ));
    let cfg = AppConfig {
        dns_mode: "Encrypted".to_string(),
        dns_provider: "Custom".to_string(),
        custom_doh_url: format!("http://127.0.0.1:{doh_port}/dns-query"),
        dns_fallback_to_system: false,
        ..Default::default()
    };

    let resolver = HickorySsrfResolver::new_for_tests(cfg, nic, LoopbackPolicy::Deny);
    let ips = resolver.resolve_ips_for_host("example.com").await.unwrap();
    assert!(ips.contains(&IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))));

    // 2. Unreachable PlainDNS with dns_fallback_to_system == false must NOT fall back to system DNS for localhost/example.com
    let plain_cfg = AppConfig {
        dns_mode: "PlainDNS".to_string(),
        plain_dns_server: "127.0.0.1:1".to_string(),
        dns_fallback_to_system: false,
        ..Default::default()
    };
    let nic2 = Arc::new(NicBindingManager::with_source(
        "",
        Arc::new(MockAdapterSource::new(vec![])),
    ));
    let plain_res = HickorySsrfResolver::new_for_tests(plain_cfg, nic2, LoopbackPolicy::Deny);
    assert!(plain_res.resolve_ips_for_host("example.com").await.is_err());

    // 3. Working local UDP PlainDNS mock server
    let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let udp_port = udp.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut buf = [0u8; 512];
        for _ in 0..2 {
            let Ok((len, peer)) = udp.recv_from(&mut buf).await else {
                break;
            };
            let req_msg = Message::from_vec(&buf[..len]).unwrap();
            let mut resp_msg = Message::new();
            resp_msg.set_id(req_msg.id());
            resp_msg.set_message_type(MessageType::Response);
            resp_msg.set_op_code(OpCode::Query);
            resp_msg.set_response_code(ResponseCode::NoError);
            resp_msg.add_queries(req_msg.queries().iter().cloned());
            let qname = req_msg.queries()[0].name().clone();
            if req_msg.queries()[0].query_type() == RecordType::A {
                resp_msg.add_answer(Record::from_rdata(qname, 60, RData::A(A::new(1, 1, 1, 1))));
            }
            let wire = resp_msg.to_vec().unwrap();
            let _ = udp.send_to(&wire, peer).await;
        }
    });
    let ok_plain = AppConfig {
        dns_mode: "Plain".to_string(),
        plain_dns_server: format!("127.0.0.1:{udp_port}"),
        dns_fallback_to_system: false,
        ..Default::default()
    };
    let nic3 = Arc::new(NicBindingManager::with_source(
        "",
        Arc::new(MockAdapterSource::new(vec![])),
    ));
    let ok_res = HickorySsrfResolver::new_for_tests(ok_plain, nic3, LoopbackPolicy::Deny);
    let plain_ips = ok_res
        .resolve_ips_for_host("cloudflare-test.example")
        .await
        .unwrap();
    assert!(plain_ips.contains(&IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
    let _ = Name::root();
}

#[tokio::test]
async fn pac_evaluator_matches_subset_and_rejects_unc_and_reparse() {
    let pac = r#"
    function FindProxyForURL(url, host) {
        if (isPlainHostName(host)) { return "DIRECT"; }
        if (dnsDomainIs(host, ".corp.internal")) { return "PROXY 10.20.30.40:8080; DIRECT"; }
        if (shExpMatch(url, "https://video.example/*")) { return "SOCKS5 127.0.0.1:9050"; }
        if (shExpMatch(host, "*.cdn.example")) { return "PROXY cdn-gw.example:3128"; }
        return "DIRECT";
    }
    "#;

    assert_eq!(
        evaluate_pac_find_proxy_for_url(pac, "http://intranet/home", "intranet"),
        "DIRECT"
    );
    assert_eq!(
        evaluate_pac_find_proxy_for_url(pac, "http://git.corp.internal/repo", "git.corp.internal"),
        "PROXY 10.20.30.40:8080"
    );
    assert_eq!(
        evaluate_pac_find_proxy_for_url(pac, "https://video.example/watch?v=1", "video.example"),
        "SOCKS5 127.0.0.1:9050"
    );
    assert_eq!(
        parse_pac_route("SOCKS5 127.0.0.1:9050"),
        PacRoute::Socks5 {
            host: "127.0.0.1".to_string(),
            port: 9050
        }
    );
    assert_eq!(
        evaluate_pac_find_proxy_for_url(
            pac,
            "https://edge1.cdn.example/a.bin",
            "edge1.cdn.example"
        ),
        "PROXY cdn-gw.example:3128"
    );
    assert_eq!(
        parse_pac_route("PROXY cdn-gw.example:3128"),
        PacRoute::HttpProxy {
            host: "cdn-gw.example".to_string(),
            port: 3128
        }
    );
    assert_eq!(
        evaluate_pac_find_proxy_for_url(pac, "https://other.example/", "other.example"),
        "DIRECT"
    );

    // Local PAC security checks: reject UNC, non-.pac/.dat, >512 KiB, and NTFS junction reparse point
    let eval = PacEvaluator::new();
    let nic = Arc::new(NicBindingManager::with_source(
        "",
        Arc::new(MockAdapterSource::new(vec![])),
    ));
    let resolver = Arc::new(HickorySsrfResolver::new(
        AppConfig::default(),
        nic.clone(),
        LoopbackPolicy::Deny,
    ));
    let client = reqwest::Client::new();

    assert!(matches!(
        eval.load_pac_script(r"\\evil-server\share\proxy.pac", &client, &nic, &resolver)
            .await
            .unwrap_err(),
        MhsError::PathUnsafe(_)
    ));
    assert!(matches!(
        eval.load_pac_script(
            "file://evil-server/share/proxy.pac",
            &client,
            &nic,
            &resolver
        )
        .await
        .unwrap_err(),
        MhsError::PathUnsafe(_)
    ));

    let tmp = tempfile::tempdir().unwrap();
    let pac_file = tmp.path().join("valid.pac");
    std::fs::write(&pac_file, pac).unwrap();
    let loaded = eval
        .load_pac_script(pac_file.to_str().unwrap(), &client, &nic, &resolver)
        .await
        .unwrap();
    assert!(loaded.contains("FindProxyForURL"));

    let bad_ext = tmp.path().join("bad.txt");
    std::fs::write(&bad_ext, pac).unwrap();
    assert!(matches!(
        eval.load_pac_script(bad_ext.to_str().unwrap(), &client, &nic, &resolver)
            .await
            .unwrap_err(),
        MhsError::PathUnsafe(_)
    ));

    // Create a junction directory via `cmd /C mklink /J` or PowerShell? No: create junction via Win32 or check?
    // Actually `std::os::windows::fs::symlink_dir` might require Developer Mode, while `cmd /C mklink /J` works WITHOUT admin or dev mode!
    let target_dir = tmp.path().join("target_dir");
    std::fs::create_dir(&target_dir).unwrap();
    std::fs::write(target_dir.join("junc.pac"), pac).unwrap();
    let junction_dir = tmp.path().join("junction_dir");
    let status = std::process::Command::new("cmd.exe")
        .args([
            "/C",
            "mklink",
            "/J",
            junction_dir.to_str().unwrap(),
            target_dir.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    if status.success() {
        let junc_pac = junction_dir.join("junc.pac");
        assert!(matches!(
            eval.load_pac_script(junc_pac.to_str().unwrap(), &client, &nic, &resolver)
                .await
                .unwrap_err(),
            MhsError::PathUnsafe(_)
        ));
    }
}

#[tokio::test]
async fn subprocess_proxy_enforces_407_auth_connect_tunnel_and_non_inheritable_socket() {
    let nic = Arc::new(NicBindingManager::with_source(
        "",
        Arc::new(MockAdapterSource::new(vec![])),
    ));
    let policy = NetworkPolicyManager::with_components(
        AppConfig::default(),
        nic,
        LoopbackPolicy::AllowLoopbackLiteral,
    );
    let proxy = SubprocessLoopbackProxy::start(policy).await.unwrap();

    // Non-inheritable socket invariant (Trap 4)
    assert!(!mhs_win32::is_handle_inheritable(proxy.listener_raw_socket()).unwrap());
    assert!(proxy.username().starts_with("mhs_"));
    assert_eq!(proxy.username().len(), 20);
    assert_eq!(proxy.password().len(), 32);

    let proxy_addr = proxy.listen_addr();

    // 1. Missing Proxy-Authorization -> 407
    {
        let mut s = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
        s.write_all(b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n")
            .await
            .unwrap();
        let mut resp = [0u8; 512];
        let n = s.read(&mut resp).await.unwrap();
        let text = String::from_utf8_lossy(&resp[..n]);
        assert!(text.starts_with("HTTP/1.1 407"), "expected 407, got {text}");
    }

    // 2. Wrong Proxy-Authorization -> 407
    {
        let mut s = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
        let bad_auth = STANDARD.encode("mhs_0000000000000000:wrongpassword");
        let req = format!(
            "CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\nProxy-Authorization: Basic {bad_auth}\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = [0u8; 512];
        let n = s.read(&mut resp).await.unwrap();
        let text = String::from_utf8_lossy(&resp[..n]);
        assert!(text.starts_with("HTTP/1.1 407"), "expected 407, got {text}");
    }

    // 3. Valid auth + CONNECT tunnel to local echo server
    let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_port = echo_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut sock, _) = echo_listener.accept().await.unwrap();
        let mut buf = [0u8; 64];
        let n = sock.read(&mut buf).await.unwrap();
        sock.write_all(&buf[..n]).await.unwrap();
    });

    {
        let mut s = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
        let good_auth = STANDARD.encode(format!("{}:{}", proxy.username(), proxy.password()));
        let req = format!(
            "CONNECT 127.0.0.1:{echo_port} HTTP/1.1\r\nHost: 127.0.0.1:{echo_port}\r\nProxy-Authorization: Basic {good_auth}\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();

        let mut hdr_buf = Vec::new();
        let mut tmp = [0u8; 256];
        loop {
            let n = s.read(&mut tmp).await.unwrap();
            assert!(n > 0);
            hdr_buf.extend_from_slice(&tmp[..n]);
            if hdr_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        let hdr_text = String::from_utf8_lossy(&hdr_buf);
        assert!(
            hdr_text.starts_with("HTTP/1.1 200"),
            "expected 200 on CONNECT, got {hdr_text}"
        );

        s.write_all(b"ping-tunnel").await.unwrap();
        let mut echo_resp = [0u8; 11];
        s.read_exact(&mut echo_resp).await.unwrap();
        assert_eq!(&echo_resp, b"ping-tunnel");
    }

    // 4. SSRF-blocked target via CONNECT must fail (never 200)
    {
        let mut s = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
        let good_auth = STANDARD.encode(format!("{}:{}", proxy.username(), proxy.password()));
        let req = format!(
            "CONNECT 169.254.169.254:80 HTTP/1.1\r\nHost: 169.254.169.254:80\r\nProxy-Authorization: Basic {good_auth}\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = [0u8; 512];
        let n = s.read(&mut resp).await.unwrap();
        let text = String::from_utf8_lossy(&resp[..n]);
        assert!(
            !text.starts_with("HTTP/1.1 200"),
            "SSRF target allowed by proxy CONNECT: {text}"
        );
    }

    // 5. Plain HTTP forwarding via reqwest::Proxy
    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_port = http_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut sock, _) = http_listener.accept().await.unwrap();
        let (method, target, headers, _) = read_http_request(&mut sock).await;
        assert_eq!(method, "GET");
        assert_eq!(target, "/hello?x=1");
        assert!(
            !headers
                .to_ascii_lowercase()
                .contains("proxy-authorization:")
        );
        sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nworld")
            .await
            .unwrap();
    });

    let proxied_client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(proxy.proxy_url().as_str()).unwrap())
        .build()
        .unwrap();
    let body = proxied_client
        .get(format!("http://127.0.0.1:{http_port}/hello?x=1"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(body, "world");

    proxy.stop();
}

#[tokio::test]
async fn content_disposition_probe_url_html_guard_and_geoip() {
    assert_eq!(
        parse_content_disposition_name(
            "attachment; filename*=UTF-8''%E0%A6%AC%E0%A6%BE%E0%A6%82%E0%A6%B2%E0%A6%BE%20file.zip"
        )
        .as_deref(),
        Some("বাংলা file.zip")
    );
    assert_eq!(
        parse_content_disposition_name("attachment; filename=\"=?UTF-8?B?UmVwb3J0IDIwMjYucGRm?=\"")
            .as_deref(),
        Some("Report 2026.pdf")
    );
    assert_eq!(
        parse_content_disposition_name("attachment; filename==?UTF-8?Q?hello_world.txt?=")
            .as_deref(),
        Some("hello world.txt")
    );
    assert_eq!(
        parse_content_disposition_name("attachment; filename=my%20archive%20(1).tar.gz").as_deref(),
        Some("my archive (1).tar.gz")
    );

    // HTML-instead-of-file guard
    assert!(is_unexpected_html_error_payload(
        "installer.exe",
        "text/html; charset=utf-8",
        1024,
        b"<!DOCTYPE html><html><title>Login</title></html>"
    ));
    assert!(!is_unexpected_html_error_payload(
        "page.html",
        "text/html",
        1024,
        b"<html></html>"
    ));
    assert!(!is_unexpected_html_error_payload(
        "installer.exe",
        "application/octet-stream",
        1024,
        b"MZ\x90\x00\x03\x00"
    ));

    // GeoIP parity
    assert_eq!(lookup_geoip_code("127.0.0.1".parse().unwrap()), "LO");
    assert_eq!(lookup_geoip_code("10.1.2.3".parse().unwrap()), "LO");
    assert_eq!(lookup_geoip_code("103.105.0.1".parse().unwrap()), "BD");
    assert_eq!(lookup_geoip_code("103.10.0.1".parse().unwrap()), "SG");
    assert_eq!(lookup_geoip_code("8.8.8.8".parse().unwrap()), "US");
    assert_eq!(lookup_geoip_code("5.1.1.1".parse().unwrap()), "DE");
    assert_eq!(lookup_geoip_code("126.1.1.1".parse().unwrap()), "JP");
    assert_eq!(lookup_geoip_code("2a00:1450::1".parse().unwrap()), "DE");
    assert_eq!(
        format_country_badge_text("bd", Some("103.105.0.1")),
        "[BD] 103.105.0.1"
    );

    // probe_url: 206 Partial Content + Content-Disposition + Repr-Digest + 403 own-UA fallback + 405 HEAD fallback
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        // Conn 1: return 403 to default UA, forcing own-UA retry
        let (mut s1, _) = listener.accept().await.unwrap();
        let (m1, _, h1, _) = read_http_request(&mut s1).await;
        assert_eq!(m1, "GET");
        assert!(h1.to_ascii_lowercase().contains("mozilla/5.0"));
        s1.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();

        // Conn 2: own-UA retry succeeds with 206 (x-goog-hash allowed on 206; Repr-Digest ignored on 206)
        let (mut s2, _) = listener.accept().await.unwrap();
        let (m2, _, h2, _) = read_http_request(&mut s2).await;
        assert_eq!(m2, "GET");
        assert!(h2.to_ascii_lowercase().contains("mhs-download-manager/"));
        s2.write_all(
            b"HTTP/1.1 206 Partial Content\r\n\
            Content-Range: bytes 0-0/1048576\r\n\
            Content-Length: 1\r\n\
            Content-Type: application/zip\r\n\
            Content-Disposition: attachment; filename*=UTF-8''sample%20pack.zip\r\n\
            ETag: \"d41d8cd98f00b204e9800998ecf8427e\"\r\n\
            Repr-Digest: sha-256=:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=:\r\n\
            Connection: close\r\n\r\nX",
        )
        .await
        .unwrap();

        // Conn 3 & 4: 405 on GET Range -> HEAD fallback returning 200 OK with Repr-Digest
        let (mut s3, _) = listener.accept().await.unwrap();
        let (m3, _, _, _) = read_http_request(&mut s3).await;
        assert_eq!(m3, "GET");
        s3.write_all(
            b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();

        let (mut s4, _) = listener.accept().await.unwrap();
        let (m4, _, _, _) = read_http_request(&mut s4).await;
        assert_eq!(m4, "HEAD");
        s4.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Length: 2048\r\nAccept-Ranges: bytes\r\nContent-Type: application/octet-stream\r\nRepr-Digest: sha-256=:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=:\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    });

    let nic = Arc::new(NicBindingManager::with_source(
        "",
        Arc::new(MockAdapterSource::new(vec![])),
    ));
    let policy = NetworkPolicyManager::with_components(
        AppConfig::default(),
        nic,
        LoopbackPolicy::AllowLoopbackLiteral,
    );
    let client = policy.http_client().unwrap();

    let meta1 = client
        .probe_url(&format!("http://127.0.0.1:{port}/dl"), None)
        .await
        .unwrap();
    assert!(meta1.success);
    assert_eq!(meta1.content_length, 1_048_576);
    assert!(meta1.accepts_ranges);
    assert_eq!(meta1.suggested_file_name, "sample pack.zip");
    // Repr-Digest and ETag are intentionally ignored on HTTP 206 partial responses per C# parity.
    assert_eq!(meta1.digest_spec, None);
    assert_eq!(meta1.server_country_code, "LO");

    let meta2 = client
        .probe_url(&format!("http://127.0.0.1:{port}/head_only.bin"), None)
        .await
        .unwrap();
    assert!(meta2.success);
    assert_eq!(meta2.content_length, 2048);
    assert!(meta2.accepts_ranges);
    assert_eq!(meta2.suggested_file_name, "head_only.bin");
    assert_eq!(
        meta2.digest_spec.as_ref().map(|d| d.algo),
        Some(ChecksumAlgo::Sha256)
    );

    // HTML-instead-of-binary interstitial guard (<= 512 KiB rejected; > 512 KiB or .html allowed)
    assert!(mhs_net::is_unexpected_html_error_payload(
        "installer.exe",
        "text/html; charset=utf-8",
        1024,
        b"<!DOCTYPE html><html><body>Login</body></html>"
    ));
    assert!(!mhs_net::is_unexpected_html_error_payload(
        "docs.html",
        "text/html",
        1024,
        b"<!DOCTYPE html><html></html>"
    ));
    assert!(!mhs_net::is_unexpected_html_error_payload(
        "big.iso",
        "text/html",
        1_048_576,
        b"<!DOCTYPE html>"
    ));
}

#[tokio::test]
async fn network_restored_debounces_and_doh_json_resolve_works() {
    // 1. Debounced NetworkEvent::NetworkRestored fires once after settle window
    let src = Arc::new(MockAdapterSource::new(vec![make_adapter(
        "eth0",
        false,
        vec![],
        3,
        vec![],
        0,
    )]));
    let nic = Arc::new(NicBindingManager::with_source_and_debounce(
        "eth0",
        src.clone(),
        std::time::Duration::from_millis(60),
    ));
    let mut rx = nic.subscribe();

    src.set_adapters(vec![make_adapter(
        "eth0",
        true,
        vec![Ipv4Addr::new(10, 0, 5, 2)],
        3,
        vec![],
        0,
    )]);
    nic.notify_adapter_changed();
    nic.notify_adapter_changed();

    let mut saw_restored = false;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Ok(ev)) =
            tokio::time::timeout(std::time::Duration::from_millis(400), rx.recv()).await
            && matches!(ev, NetworkEvent::NetworkRestored { .. })
        {
            saw_restored = true;
            break;
        }
    }
    assert!(saw_restored, "expected debounced NetworkRestored event");

    // 2. DoH application/dns-json (/resolve) path
    let json_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let json_port = json_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut sock, _) = json_listener.accept().await.unwrap();
        let (method, target, _, _) = read_http_request(&mut sock).await;
        assert_eq!(method, "GET");
        assert!(target.starts_with("/resolve?"));
        let body = r#"{"Status":0,"Answer":[{"name":"json.example.","type":1,"TTL":120,"data":"93.184.216.34"}]}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/dns-json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        sock.write_all(resp.as_bytes()).await.unwrap();
    });

    let cfg = AppConfig {
        dns_mode: "Encrypted (DoH)".to_string(),
        dns_provider: "Custom".to_string(),
        custom_doh_url: format!("http://127.0.0.1:{json_port}/resolve"),
        dns_fallback_to_system: false,
        ..Default::default()
    };

    let resolver = HickorySsrfResolver::new_for_tests(
        cfg,
        Arc::new(NicBindingManager::with_source(
            "",
            Arc::new(MockAdapterSource::new(vec![])),
        )),
        LoopbackPolicy::Deny,
    );
    let ips = resolver.resolve_ips_for_host("json.example").await.unwrap();
    assert_eq!(ips, vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))]);
}

#[tokio::test]
async fn subprocess_proxy_routes_socks5h_with_auth_and_enforces_host_ssrf() {
    let socks_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let socks_port = socks_listener.local_addr().unwrap().port();

    let socks_task = tokio::spawn(async move {
        let (mut sock, _) = socks_listener.accept().await.unwrap();
        // Greeting: version=5, nmethods=2, methods=[0x00, 0x02]
        let mut hdr = [0u8; 2];
        sock.read_exact(&mut hdr).await.unwrap();
        assert_eq!(hdr[0], 0x05);
        let mut methods = vec![0u8; usize::from(hdr[1])];
        sock.read_exact(&mut methods).await.unwrap();
        assert!(methods.contains(&0x02));
        sock.write_all(&[0x05, 0x02]).await.unwrap();

        // RFC 1929 user/pass subnegotiation
        let mut ver = [0u8; 1];
        sock.read_exact(&mut ver).await.unwrap();
        assert_eq!(ver[0], 0x01);
        let mut ulen = [0u8; 1];
        sock.read_exact(&mut ulen).await.unwrap();
        let mut ubuf = vec![0u8; usize::from(ulen[0])];
        sock.read_exact(&mut ubuf).await.unwrap();
        let mut plen = [0u8; 1];
        sock.read_exact(&mut plen).await.unwrap();
        let mut pbuf = vec![0u8; usize::from(plen[0])];
        sock.read_exact(&mut pbuf).await.unwrap();
        assert_eq!(ubuf, b"proxyuser");
        assert_eq!(pbuf, b"proxypass");
        sock.write_all(&[0x01, 0x00]).await.unwrap();

        // CONNECT request must arrive with ATYP=0x03 (remote DNS domain)
        let mut req = [0u8; 5];
        sock.read_exact(&mut req).await.unwrap();
        assert_eq!(&req[..4], &[0x05, 0x01, 0x00, 0x03]);
        let mut domain = vec![0u8; usize::from(req[4])];
        sock.read_exact(&mut domain).await.unwrap();
        assert_eq!(domain, b"remote.example.com");
        let mut port_bytes = [0u8; 2];
        sock.read_exact(&mut port_bytes).await.unwrap();
        assert_eq!(u16::from_be_bytes(port_bytes), 443);

        sock.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
            .await
            .unwrap();
        let mut data = [0u8; 9];
        sock.read_exact(&mut data).await.unwrap();
        assert_eq!(&data, b"socks5-ok");
        sock.write_all(b"socks5-reply").await.unwrap();
    });

    let cfg = AppConfig {
        proxy_mode: "SOCKS5".to_string(),
        use_socks_proxy: true,
        socks_host: "127.0.0.1".to_string(),
        socks_port: i32::from(socks_port),
        proxy_user: "proxyuser".to_string(),
        proxy_password: mhs_core::secret::SecretString::new_plain("proxypass".to_string()),
        ..Default::default()
    };

    assert!(SubprocessLoopbackProxy::needs_local_relay(&cfg));
    let nic = Arc::new(NicBindingManager::with_source(
        "",
        Arc::new(MockAdapterSource::new(vec![])),
    ));
    let policy = NetworkPolicyManager::with_components(cfg, nic, LoopbackPolicy::Deny);
    let proxy = SubprocessLoopbackProxy::start(policy).await.unwrap();
    let good_auth = STANDARD.encode(format!("{}:{}", proxy.username(), proxy.password()));

    // Loopback target must still be blocked under LoopbackPolicy::Deny even with upstream SOCKS5
    {
        let mut s = tokio::net::TcpStream::connect(proxy.listen_addr())
            .await
            .unwrap();
        let req = format!(
            "CONNECT 127.0.0.1:443 HTTP/1.1\r\nHost: 127.0.0.1:443\r\nProxy-Authorization: Basic {good_auth}\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = [0u8; 256];
        let n = s.read(&mut resp).await.unwrap();
        assert!(String::from_utf8_lossy(&resp[..n]).starts_with("HTTP/1.1 403"));
    }

    // Valid remote hostname routes through upstream SOCKS5 using ATYP=0x03 remote DNS
    {
        let mut s = tokio::net::TcpStream::connect(proxy.listen_addr())
            .await
            .unwrap();
        let req = format!(
            "CONNECT remote.example.com:443 HTTP/1.1\r\nHost: remote.example.com:443\r\nProxy-Authorization: Basic {good_auth}\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut hdr = Vec::new();
        let mut tmp = [0u8; 256];
        loop {
            let n = s.read(&mut tmp).await.unwrap();
            assert!(n > 0);
            hdr.extend_from_slice(&tmp[..n]);
            if hdr.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        assert!(String::from_utf8_lossy(&hdr).starts_with("HTTP/1.1 200"));
        s.write_all(b"socks5-ok").await.unwrap();
        let mut reply = [0u8; 12];
        s.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"socks5-reply");
    }

    socks_task.await.unwrap();
    proxy.stop();
}

#[tokio::test]
async fn bound_nic_routes_client_pac_and_doh_via_bound_connector_and_blocks_ipv6_leak() {
    // 1. Unbound config must preserve zero-proxy fast path (no internal relay started)
    let unbound_nic = Arc::new(NicBindingManager::with_source(
        "",
        Arc::new(MockAdapterSource::new(vec![])),
    ));
    let unbound_policy = NetworkPolicyManager::with_components(
        AppConfig::default(),
        unbound_nic,
        LoopbackPolicy::Deny,
    );
    let _ = unbound_policy.http_client().unwrap();
    assert_eq!(unbound_policy.internal_nic_proxy_addr(), None);

    // 2. Bound IPv4-only NIC lazily starts internal NIC relay and enforces IP_UNICAST_IF + kill-switch
    let src = Arc::new(MockAdapterSource::new(vec![make_adapter(
        "ProtonVPN",
        true,
        vec![Ipv4Addr::new(10, 8, 0, 2)],
        17,
        vec![],
        0,
    )]));
    let nic = Arc::new(NicBindingManager::with_source("ProtonVPN", src.clone()));
    let cfg = AppConfig {
        bound_network_adapter: "ProtonVPN".to_string(),
        ..Default::default()
    };
    let policy = NetworkPolicyManager::with_components(
        cfg,
        nic.clone(),
        LoopbackPolicy::AllowLoopbackLiteral,
    );
    let client = policy.http_client().unwrap();
    assert!(policy.internal_nic_proxy_addr().is_some());

    // IPv6 literal target fails closed on IPv4-only bound NIC
    assert!(matches!(
        client
            .send(HttpRequestSpec::new(
                Method::GET,
                "http://[2001:db8::1]/test"
            ))
            .await
            .unwrap_err(),
        MhsError::VpnKillSwitch(_)
    ));

    // IPv6 SOCKS5 and Manual HTTP proxies fail closed on IPv4-only bound NIC
    let socks6_cfg = AppConfig {
        bound_network_adapter: "ProtonVPN".to_string(),
        proxy_mode: "SOCKS5".to_string(),
        use_socks_proxy: true,
        socks_host: "2001:db8::1".to_string(),
        socks_port: 1080,
        ..Default::default()
    };
    let socks6_policy =
        NetworkPolicyManager::with_components(socks6_cfg, nic.clone(), LoopbackPolicy::Deny);
    assert!(matches!(
        socks6_policy.build_client(),
        Err(MhsError::VpnKillSwitch(_))
    ));

    let http6_cfg = AppConfig {
        bound_network_adapter: "ProtonVPN".to_string(),
        proxy_mode: "Manual".to_string(),
        use_http_proxy: true,
        proxy_address: "2001:db8::1".to_string(),
        proxy_port: 8080,
        ..Default::default()
    };
    let http6_policy =
        NetworkPolicyManager::with_components(http6_cfg, nic.clone(), LoopbackPolicy::Deny);
    assert!(matches!(
        http6_policy.build_client(),
        Err(MhsError::VpnKillSwitch(_))
    ));

    // 3. ensure_pac_loaded with bound NIC succeeds when UP (including loopback PAC proxy route) and fails closed when DOWN or IPv6
    let pac_ipv6_cfg = AppConfig {
        bound_network_adapter: "ProtonVPN".to_string(),
        proxy_mode: "PAC".to_string(),
        pac_script_url: "http://[2001:db8::1]/proxy.pac".to_string(),
        ..Default::default()
    };
    let pac_ipv6_policy = NetworkPolicyManager::with_components(
        pac_ipv6_cfg,
        nic.clone(),
        LoopbackPolicy::AllowLoopbackLiteral,
    );
    let pac_ipv6_client = pac_ipv6_policy.http_client().unwrap();
    assert!(matches!(
        pac_ipv6_client.ensure_pac_loaded().await.unwrap_err(),
        MhsError::VpnKillSwitch(_)
    ));

    // Mock loopback upstream HTTP proxy + PAC server
    let up_proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_proxy_port = up_proxy_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut sock, _) = up_proxy_listener.accept().await.unwrap();
        let (m, _, _, _) = read_http_request(&mut sock).await;
        assert_eq!(m, "GET");
        sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\npac-via")
            .await
            .unwrap();
    });

    let pac_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pac_port = pac_listener.local_addr().unwrap().port();
    let pac_script_v4 = format!(
        "function FindProxyForURL(url, host) {{ if (shExpMatch(host, \"*v6proxy*\")) {{ return \"PROXY [::1]:8080\"; }} return \"PROXY 127.0.0.1:{up_proxy_port}\"; }}"
    );
    tokio::spawn(async move {
        let (mut sock, _) = pac_listener.accept().await.unwrap();
        let (_, _, _, _) = read_http_request(&mut sock).await;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-ns-proxy-autoconfig\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            pac_script_v4.len(),
            pac_script_v4
        );
        sock.write_all(resp.as_bytes()).await.unwrap();
    });

    let pac_cfg = AppConfig {
        bound_network_adapter: "ProtonVPN".to_string(),
        proxy_mode: "PAC".to_string(),
        pac_script_url: format!("http://127.0.0.1:{pac_port}/proxy.pac"),
        ..Default::default()
    };
    let pac_policy = NetworkPolicyManager::with_components(
        pac_cfg,
        nic.clone(),
        LoopbackPolicy::AllowLoopbackLiteral,
    );
    let pac_client = pac_policy.http_client().unwrap();
    pac_client.ensure_pac_loaded().await.unwrap();

    // PAC resolving to PROXY [::1]:8080 must fail closed on IPv4-only bound NIC
    assert!(matches!(
        pac_client
            .send(HttpRequestSpec::new(
                Method::GET,
                "http://v6proxy.example/test"
            ))
            .await
            .unwrap_err(),
        MhsError::VpnKillSwitch(_)
    ));

    // PAC resolving to PROXY 127.0.0.1:<port> succeeds cleanly when bound NIC is IPv4-only UP
    let pac_resp = pac_client
        .send(HttpRequestSpec::new(Method::GET, "http://ok.example/file"))
        .await
        .unwrap();
    assert_eq!(pac_resp.text().await.unwrap(), "pac-via");

    // 4. Bound DoH on IPv4-only NIC queries ONLY A (never AAAA) and fails closed on IPv6 DoH endpoints
    let doh_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let doh_port = doh_listener.local_addr().unwrap().port();
    let seen_v6_query = Arc::new(AtomicUsize::new(0));
    let seen_v6_clone = seen_v6_query.clone();
    tokio::spawn(async move {
        let (mut sock, _) = doh_listener.accept().await.unwrap();
        let (_, _, _, body) = read_http_request(&mut sock).await;
        let q = Message::from_vec(&body).unwrap();
        if q.queries()[0].query_type() == RecordType::AAAA {
            seen_v6_clone.fetch_add(1, Ordering::Relaxed);
        }
        let mut resp_msg = Message::new();
        resp_msg.set_id(q.id());
        resp_msg.set_message_type(MessageType::Response);
        resp_msg.set_op_code(OpCode::Query);
        resp_msg.set_response_code(ResponseCode::NoError);
        resp_msg.add_queries(q.queries().iter().cloned());
        resp_msg.add_answer(Record::from_rdata(
            q.queries()[0].name().clone(),
            60,
            RData::A(A::new(93, 184, 216, 34)),
        ));
        let wire = resp_msg.to_vec().unwrap();
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/dns-message\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            wire.len()
        );
        sock.write_all(hdr.as_bytes()).await.unwrap();
        sock.write_all(&wire).await.unwrap();
    });

    let doh_cfg = AppConfig {
        bound_network_adapter: "ProtonVPN".to_string(),
        dns_mode: "Encrypted".to_string(),
        dns_provider: "Custom".to_string(),
        custom_doh_url: format!("http://127.0.0.1:{doh_port}/dns-query"),
        dns_fallback_to_system: false,
        ..Default::default()
    };
    let doh_res = HickorySsrfResolver::new_for_tests(doh_cfg, nic.clone(), LoopbackPolicy::Deny);
    let ips = doh_res
        .resolve_ips_for_host("bound-doh.example")
        .await
        .unwrap();
    assert_eq!(ips, vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))]);
    assert_eq!(seen_v6_query.load(Ordering::Relaxed), 0);

    // IPv6 DoH endpoint (both public and loopback ::1) must fail closed on IPv4-only bound NIC
    for bad_doh in [
        "https://[2001:db8::1]/dns-query",
        "http://[::1]:443/dns-query",
    ] {
        let bad_doh_cfg = AppConfig {
            bound_network_adapter: "ProtonVPN".to_string(),
            dns_mode: "Encrypted".to_string(),
            dns_provider: "Custom".to_string(),
            custom_doh_url: bad_doh.to_string(),
            dns_fallback_to_system: true,
            ..Default::default()
        };
        let bad_res =
            HickorySsrfResolver::new_for_tests(bad_doh_cfg, nic.clone(), LoopbackPolicy::Deny);
        assert!(
            matches!(
                bad_res
                    .resolve_ips_for_host("example.com")
                    .await
                    .unwrap_err(),
                MhsError::VpnKillSwitch(_)
            ),
            "expected VpnKillSwitch for {bad_doh}"
        );
    }

    // Switching bound NIC to down fails closed for client, PAC, and DoH
    src.set_adapters(vec![make_adapter(
        "ProtonVPN",
        false,
        vec![],
        17,
        vec![],
        0,
    )]);
    nic.notify_adapter_changed();
    assert!(matches!(
        pac_policy.build_client(),
        Err(MhsError::VpnKillSwitch(_))
    ));
    assert!(matches!(
        doh_res
            .resolve_ips_for_host("bound-doh2.example")
            .await
            .unwrap_err(),
        MhsError::VpnKillSwitch(_)
    ));

    // Reconfiguring back to unbound ("") tears down internal NIC proxy cleanly
    policy.update_config(AppConfig::default());
    let _ = policy.http_client().unwrap();
    assert_eq!(policy.internal_nic_proxy_addr(), None);

    // 5. Real Windows NIC test (if host has an active UP IPv4 adapter): prove real IP_UNICAST_IF socket bind count increases via MhsHttpClient
    let real_src = Win32AdapterSource::new();
    if let Some(up_v4) = real_src
        .list_adapters()
        .unwrap()
        .into_iter()
        .find(|a| a.is_up && !a.is_loopback && !a.ipv4_addrs.is_empty() && a.if_index_v4 > 0)
    {
        let nic_ip = up_v4.ipv4_addrs[0];
        let nic_proxy_listener = TcpListener::bind((nic_ip, 0)).await.unwrap();
        let nic_proxy_port = nic_proxy_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = nic_proxy_listener.accept().await.unwrap();
            let (m, _, _, _) = read_http_request(&mut sock).await;
            assert_eq!(m, "GET");
            sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\nreal-if-ok!",
            )
            .await
            .unwrap();
        });

        let real_cfg = AppConfig {
            bound_network_adapter: up_v4.name.clone(),
            proxy_mode: "Manual".to_string(),
            use_http_proxy: true,
            proxy_address: nic_ip.to_string(),
            proxy_port: i32::from(nic_proxy_port),
            ..Default::default()
        };
        let real_nic = Arc::new(NicBindingManager::new(up_v4.name));
        let real_policy =
            NetworkPolicyManager::with_components(real_cfg, real_nic, LoopbackPolicy::Deny);
        let real_client = real_policy.http_client().unwrap();
        let binds_before = bound_socket_bind_count();
        let body = real_client
            .send(HttpRequestSpec::new(Method::GET, "http://example.com/live"))
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(body, "real-if-ok!");
        assert!(
            bound_socket_bind_count() > binds_before,
            "expected MhsHttpClient bound dial to call bind_socket_to_nic (IP_UNICAST_IF)"
        );
    }
}

#[tokio::test]
async fn subprocess_proxy_holds_semaphore_permit_for_connect_tunnel_lifetime() {
    let nic = Arc::new(NicBindingManager::with_source(
        "",
        Arc::new(MockAdapterSource::new(vec![])),
    ));
    let policy = NetworkPolicyManager::with_components(
        AppConfig::default(),
        nic,
        LoopbackPolicy::AllowLoopbackLiteral,
    );
    let proxy = SubprocessLoopbackProxy::start_with_max_connections(policy, 1)
        .await
        .unwrap();
    assert_eq!(proxy.available_permits(), 1);

    let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_port = echo_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        for _ in 0..2 {
            let Ok((mut sock, _)) = echo_listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 64];
                while let Ok(n) = sock.read(&mut buf).await {
                    if n == 0 || sock.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    let good_auth = STANDARD.encode(format!("{}:{}", proxy.username(), proxy.password()));

    // Open Tunnel #1 and hold it open
    let mut s1 = tokio::net::TcpStream::connect(proxy.listen_addr())
        .await
        .unwrap();
    let req = format!(
        "CONNECT 127.0.0.1:{echo_port} HTTP/1.1\r\nHost: 127.0.0.1:{echo_port}\r\nProxy-Authorization: Basic {good_auth}\r\n\r\n"
    );
    s1.write_all(req.as_bytes()).await.unwrap();
    let mut hdr = Vec::new();
    let mut tmp = [0u8; 256];
    loop {
        let n = s1.read(&mut tmp).await.unwrap();
        assert!(n > 0);
        hdr.extend_from_slice(&tmp[..n]);
        if hdr.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    assert!(String::from_utf8_lossy(&hdr).starts_with("HTTP/1.1 200"));

    // Give the spawned tunnel task a tick to enter copy_bidirectional; permit must STILL be held!
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert_eq!(
        proxy.available_permits(),
        0,
        "semaphore permit leaked prematurely after CONNECT upgrade"
    );

    // Concurrent client #2 must be rejected/dropped while Tunnel #1 holds the only permit
    {
        let mut s2 = tokio::net::TcpStream::connect(proxy.listen_addr())
            .await
            .unwrap();
        let _ = s2.write_all(req.as_bytes()).await;
        let mut buf2 = [0u8; 128];
        let res = tokio::time::timeout(std::time::Duration::from_millis(250), s2.read(&mut buf2))
            .await
            .unwrap();
        assert_eq!(
            res.unwrap_or(0),
            0,
            "second concurrent tunnel should be dropped at cap"
        );
    }

    // Tunnel #1 remains healthy
    s1.write_all(b"alive").await.unwrap();
    let mut echo = [0u8; 5];
    s1.read_exact(&mut echo).await.unwrap();
    assert_eq!(&echo, b"alive");

    // Closing Tunnel #1 releases the permit so Connection #3 succeeds
    drop(s1);
    let mut restored = false;
    for _ in 0..20 {
        if proxy.available_permits() == 1 {
            restored = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        restored,
        "permit was not released after CONNECT tunnel closed"
    );

    let mut s3 = tokio::net::TcpStream::connect(proxy.listen_addr())
        .await
        .unwrap();
    s3.write_all(req.as_bytes()).await.unwrap();
    hdr.clear();
    loop {
        let n = s3.read(&mut tmp).await.unwrap();
        assert!(n > 0);
        hdr.extend_from_slice(&tmp[..n]);
        if hdr.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    assert!(String::from_utf8_lossy(&hdr).starts_with("HTTP/1.1 200"));
    proxy.stop();
}

#[tokio::test]
async fn doh_custom_url_blocks_ssrf_ip_literals_and_internal_hosts() {
    let nic = Arc::new(NicBindingManager::with_source(
        "",
        Arc::new(MockAdapterSource::new(vec![])),
    ));
    for bad_url in [
        "https://169.254.169.254/dns-query",
        "https://10.0.0.1/dns-query",
        "https://127.0.0.1/dns-query",
        "https://[::ffff:127.0.0.1]/dns-query",
        "https://localhost/dns-query",
        "https://metadata.google.internal/dns-query",
    ] {
        let cfg = AppConfig {
            dns_mode: "Encrypted".to_string(),
            dns_provider: "Custom".to_string(),
            custom_doh_url: bad_url.to_string(),
            dns_fallback_to_system: true,
            ..Default::default()
        };
        let resolver = HickorySsrfResolver::new(cfg, nic.clone(), LoopbackPolicy::Deny);
        let err = resolver
            .resolve_ips_for_host("example.com")
            .await
            .unwrap_err();
        assert!(
            matches!(err, MhsError::SsrfBlocked(_)),
            "expected SsrfBlocked for custom DoH {bad_url}, got {err:?}"
        );
    }
}

#[tokio::test]
async fn public_url_redirect_to_loopback_blocked_even_under_allow_loopback_literal() {
    let secret_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let secret_port = secret_listener.local_addr().unwrap().port();
    let secret_hits = Arc::new(AtomicUsize::new(0));
    let secret_hits_clone = secret_hits.clone();
    let secret_accept = tokio::spawn(async move {
        if let Ok(Ok((mut _s, _))) = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            secret_listener.accept(),
        )
        .await
        {
            secret_hits_clone.fetch_add(1, Ordering::Relaxed);
        }
    });

    // Mock HTTP proxy serves a public origin URL redirecting back to 127.0.0.1
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = proxy_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut sock, _) = proxy_listener.accept().await.unwrap();
        let (_, _, _, _) = read_http_request(&mut sock).await;
        let resp = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{secret_port}/admin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        sock.write_all(resp.as_bytes()).await.unwrap();
    });

    let cfg = AppConfig {
        proxy_mode: "Manual".to_string(),
        use_http_proxy: true,
        proxy_address: "127.0.0.1".to_string(),
        proxy_port: i32::from(proxy_port),
        ..Default::default()
    };
    let nic = Arc::new(NicBindingManager::with_source(
        "",
        Arc::new(MockAdapterSource::new(vec![])),
    ));
    let policy =
        NetworkPolicyManager::with_components(cfg, nic, LoopbackPolicy::AllowLoopbackLiteral);
    let client = policy.http_client().unwrap();

    let err = client
        .send(HttpRequestSpec::new(
            Method::GET,
            "http://public.example/start",
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(err, MhsError::SsrfBlocked(_)),
        "expected SsrfBlocked on public->loopback redirect, got {err:?}"
    );
    secret_accept.await.unwrap();
    assert_eq!(secret_hits.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn hop0_url_userinfo_stripped_when_force_strip_or_cross_origin() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (_, _, headers, _) = read_http_request(&mut sock).await;
            assert!(
                !headers.to_ascii_lowercase().contains("authorization:"),
                "URL userinfo leaked Authorization header on Hop 0: {headers}"
            );
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .unwrap();
        }
    });

    let nic = Arc::new(NicBindingManager::with_source(
        "",
        Arc::new(MockAdapterSource::new(vec![])),
    ));
    let policy = NetworkPolicyManager::with_components(
        AppConfig::default(),
        nic,
        LoopbackPolicy::AllowLoopbackLiteral,
    );
    let client = policy.http_client().unwrap();

    let mut req1 = HttpRequestSpec::new(
        Method::GET,
        format!("http://alice:topsecret@127.0.0.1:{port}/hop0-force"),
    );
    req1.force_strip_credentials = true;
    assert_eq!(client.send(req1).await.unwrap().status().as_u16(), 200);

    let mut req2 = HttpRequestSpec::new(
        Method::GET,
        format!("http://bob:hunter2@127.0.0.1:{port}/hop0-cross"),
    );
    req2.origin_url = Some("https://other.example/".to_string());
    assert_eq!(client.send(req2).await.unwrap().status().as_u16(), 200);

    srv.await.unwrap();
}

#[tokio::test]
async fn probe_url_skips_local_dns_under_socks5_and_manual_proxy() {
    // 1. SOCKS5 proxy probe must perform ZERO local DNS queries
    let socks_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let socks_port = socks_listener.local_addr().unwrap().port();
    let socks_srv = tokio::spawn(async move {
        let (mut sock, _) = socks_listener.accept().await.unwrap();
        let mut g = [0u8; 2];
        sock.read_exact(&mut g).await.unwrap();
        let mut ms = vec![0u8; usize::from(g[1])];
        sock.read_exact(&mut ms).await.unwrap();
        sock.write_all(&[0x05, 0x00]).await.unwrap();

        let mut req = [0u8; 5];
        sock.read_exact(&mut req).await.unwrap();
        assert_eq!(&req[..4], &[0x05, 0x01, 0x00, 0x03]);
        let mut dom = vec![0u8; usize::from(req[4])];
        sock.read_exact(&mut dom).await.unwrap();
        assert_eq!(dom, b"remote-probe.example");
        let mut port_b = [0u8; 2];
        sock.read_exact(&mut port_b).await.unwrap();
        sock.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
            .await
            .unwrap();

        let (m, _, _, _) = read_http_request(&mut sock).await;
        assert_eq!(m, "GET");
        sock.write_all(
            b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/4096\r\nContent-Length: 1\r\nConnection: close\r\n\r\nZ",
        )
        .await
        .unwrap();
    });

    let spy_backend = Arc::new(MockDnsBackend::new(vec![(
        "remote-probe.example",
        vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))],
    )]));
    let nic = Arc::new(NicBindingManager::with_source(
        "",
        Arc::new(MockAdapterSource::new(vec![])),
    ));
    let socks_cfg = AppConfig {
        proxy_mode: "SOCKS5".to_string(),
        use_socks_proxy: true,
        socks_host: "127.0.0.1".to_string(),
        socks_port: i32::from(socks_port),
        ..Default::default()
    };
    let resolver = Arc::new(HickorySsrfResolver::with_backend(
        socks_cfg.clone(),
        nic.clone(),
        LoopbackPolicy::Deny,
        spy_backend.clone(),
    ));
    let policy = NetworkPolicyManager::with_resolver(socks_cfg, nic.clone(), resolver);
    let client = policy.http_client().unwrap();

    let meta = client
        .probe_url("http://remote-probe.example/archive.zip", None)
        .await
        .unwrap();
    assert!(meta.success);
    assert_eq!(meta.content_length, 4096);
    assert_eq!(
        spy_backend.query_count(),
        0,
        "SOCKS5 probe_url leaked local DNS query"
    );
    socks_srv.await.unwrap();

    // 2. Manual HTTP proxy probe must also perform ZERO local DNS queries
    let http_proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_proxy_port = http_proxy_listener.local_addr().unwrap().port();
    let http_srv = tokio::spawn(async move {
        let (mut sock, _) = http_proxy_listener.accept().await.unwrap();
        let (m, _, _, _) = read_http_request(&mut sock).await;
        assert_eq!(m, "GET");
        sock.write_all(
            b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/8192\r\nContent-Length: 1\r\nConnection: close\r\n\r\nQ",
        )
        .await
        .unwrap();
    });

    let manual_cfg = AppConfig {
        proxy_mode: "Manual".to_string(),
        use_http_proxy: true,
        proxy_address: "127.0.0.1".to_string(),
        proxy_port: i32::from(http_proxy_port),
        ..Default::default()
    };
    let resolver2 = Arc::new(HickorySsrfResolver::with_backend(
        manual_cfg.clone(),
        nic.clone(),
        LoopbackPolicy::Deny,
        spy_backend.clone(),
    ));
    let policy2 = NetworkPolicyManager::with_resolver(manual_cfg, nic, resolver2);
    let client2 = policy2.http_client().unwrap();
    let meta2 = client2
        .probe_url("http://remote-probe2.example/archive.zip", None)
        .await
        .unwrap();
    assert!(meta2.success);
    assert_eq!(meta2.content_length, 8192);
    assert_eq!(
        spy_backend.query_count(),
        0,
        "Manual HTTP proxy probe_url leaked local DNS query"
    );
    http_srv.await.unwrap();
}

#[tokio::test]
async fn nic_watcher_drop_safe_after_os_watcher_start() {
    let nic = NicBindingManager::new("");
    nic.start_os_watcher().unwrap();
    let clone = nic.clone();
    clone.notify_adapter_changed();
    drop(clone);
    drop(nic);
}

#[tokio::test]
async fn round1_empty_socks5_and_manual_proxy_fail_closed_and_port_unicast_if() {
    // 1. SOCKS5 or Manual proxy enabled with empty/invalid host MUST fail closed (never clearnet no_proxy!)
    for (mode, use_socks, use_http, socks_host, proxy_addr) in [
        ("SOCKS5", false, false, "", ""),
        ("None", true, false, "   ", ""),
        ("Manual", false, false, "", ""),
        ("None", false, true, "", "   "),
        ("SOCKS5", true, false, "bad host!", ""),
    ] {
        let cfg = AppConfig {
            proxy_mode: mode.to_string(),
            use_socks_proxy: use_socks,
            use_http_proxy: use_http,
            socks_host: socks_host.to_string(),
            proxy_address: proxy_addr.to_string(),
            ..Default::default()
        };
        let unbound = NetworkPolicyManager::with_components(
            cfg.clone(),
            Arc::new(NicBindingManager::with_source(
                "",
                Arc::new(MockAdapterSource::new(vec![])),
            )),
            LoopbackPolicy::AllowLoopbackLiteral,
        );
        assert!(
            matches!(unbound.build_client(), Err(MhsError::InvalidUrl(_))),
            "expected fail-closed InvalidUrl on unbound {mode} empty proxy"
        );

        let bound = NetworkPolicyManager::with_components(
            cfg,
            Arc::new(NicBindingManager::with_source(
                "VPN0",
                Arc::new(MockAdapterSource::new(vec![make_adapter(
                    "VPN0",
                    true,
                    vec![Ipv4Addr::new(10, 8, 0, 2)],
                    17,
                    vec![],
                    0,
                )])),
            )),
            LoopbackPolicy::Deny,
        );
        assert!(
            matches!(bound.build_client(), Err(MhsError::InvalidUrl(_))),
            "expected fail-closed InvalidUrl on VPN-bound {mode} empty proxy"
        );
    }

    // 2. bind_socket_to_nic_with_port sets IP_UNICAST_IF for port > 0, bumps bound_socket_bind_count,
    //    returns AddrInUse on collision, and VpnKillSwitch on family mismatch.
    let adapters = Win32AdapterSource::new().list_adapters().unwrap();
    if let Some(up_v4) = adapters
        .iter()
        .find(|a| a.is_up && !a.is_loopback && !a.ipv4_addrs.is_empty() && a.if_index_v4 > 0)
    {
        let binding = ResolvedNicBinding {
            adapter_name: up_v4.name.clone(),
            adapter_id: up_v4.adapter_id.clone(),
            ipv4: Some(up_v4.ipv4_addrs[0]),
            ipv6: up_v4.ipv6_addrs.first().copied(),
            if_index_v4: up_v4.if_index_v4,
            if_index_v6: up_v4.if_index_v6,
        };
        // Reserve a free port on up_v4.ipv4_addrs[0] temporarily, release, and re-bind via explicit port > 0
        let probe = TcpListener::bind((up_v4.ipv4_addrs[0], 0)).await.unwrap();
        let free_port = probe.local_addr().unwrap().port();
        drop(probe);

        let before = bound_socket_bind_count();
        let sock = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
        bind_socket_to_nic_with_port(&sock, &binding, IpFamily::V4, free_port).unwrap();
        assert!(bound_socket_bind_count() > before);
        assert_eq!(
            sock.local_addr().unwrap().as_socket_ipv4().unwrap().port(),
            free_port
        );

        let mut opt_val: u32 = 0;
        let mut opt_len: i32 = std::mem::size_of::<u32>() as i32;
        // SAFETY: Querying `IP_UNICAST_IF` into a valid `u32` buffer.
        let rc = unsafe {
            getsockopt(
                sock.as_raw_socket() as usize,
                IPPROTO_IP,
                IP_UNICAST_IF,
                (&mut opt_val as *mut u32).cast::<u8>(),
                &mut opt_len,
            )
        };
        assert_eq!(rc, 0);
        assert_eq!(opt_val, up_v4.if_index_v4);

        // Collision on explicit port > 0 returns MhsError::Io(AddrInUse) (NOT masked as VpnKillSwitch!)
        sock.listen(8).unwrap();
        let collide = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
        let err =
            bind_socket_to_nic_with_port(&collide, &binding, IpFamily::V4, free_port).unwrap_err();
        assert!(
            matches!(err, MhsError::Io(ref e) if e.kind() == std::io::ErrorKind::AddrInUse),
            "expected AddrInUse on explicit port collision, got {err:?}"
        );
    }
}

#[tokio::test]
async fn googlevideo_client_ua_probe_header_hygiene_and_query_range_parity() {
    // 1. Direct helper checks (client UAs, domain detection, raw query range rewriting)
    assert!(is_real_googlevideo_domain(
        "https://rr1---sn-abc.googlevideo.com/videoplayback?itag=140"
    ));
    assert!(is_real_googlevideo_domain(
        "https://googlevideo.com/videoplayback"
    ));
    assert!(!is_real_googlevideo_domain(
        "https://evilgooglevideo.com/videoplayback"
    ));
    assert!(!is_real_googlevideo_domain(
        "http://127.0.0.1:8080/videoplayback"
    ));

    assert_eq!(
        googlevideo_client_ua_for_url(
            "https://rr1---sn-abc.googlevideo.com/videoplayback?c=VISIONOS"
        ),
        Some(GOOGLEVIDEO_VISIONOS_USER_AGENT)
    );
    assert_eq!(
        googlevideo_client_ua_for_url(
            "https://rr1---sn-abc.googlevideo.com/videoplayback?c=visionos"
        ),
        Some(GOOGLEVIDEO_VISIONOS_USER_AGENT)
    );
    assert_eq!(
        googlevideo_client_ua_for_url("https://rr1---sn-abc.googlevideo.com/videoplayback?c=IOS"),
        Some(GOOGLEVIDEO_IOS_USER_AGENT)
    );
    assert_eq!(
        googlevideo_client_ua_for_url(
            "https://rr1---sn-abc.googlevideo.com/videoplayback?c=ANDROID"
        ),
        Some(GOOGLEVIDEO_ANDROID_USER_AGENT)
    );
    assert_eq!(
        googlevideo_client_ua_for_url(
            "https://rr1---sn-abc.googlevideo.com/videoplayback?c=ANDROID_VR"
        ),
        Some(GOOGLEVIDEO_ANDROID_USER_AGENT)
    );
    assert_eq!(
        googlevideo_client_ua_for_url("https://rr1---sn-abc.googlevideo.com/videoplayback?c=WEB"),
        None
    );
    assert_eq!(
        googlevideo_client_ua_for_url("http://127.0.0.1:8080/videoplayback?c=VISIONOS"),
        None
    );

    let rewritten = append_googlevideo_query_range(
        "https://rr1---sn-abc.googlevideo.com/videoplayback?itag=137&range=0-99&bytestart=0&byteend=99&sig=abc%2Bdef%3D",
        1024,
        2047,
    );
    assert!(
        rewritten.contains("sig=abc%2Bdef%3D"),
        "signature percent encoding must be preserved: {rewritten}"
    );
    assert!(rewritten.ends_with("&range=1024-2047"), "got: {rewritten}");
    assert!(
        !rewritten.contains("bytestart=")
            && !rewritten.contains("byteend=")
            && !rewritten.contains("range=0-99")
    );

    // 2. Wire-level proxy server captures exact HTTP headers and URIs for real googlevideo.com domains
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = listener.local_addr().unwrap().port();
    let captured_requests = Arc::new(std::sync::Mutex::new(Vec::<(String, String, String)>::new()));
    let cap_clone = Arc::clone(&captured_requests);

    let srv = tokio::spawn(async move {
        // Expect exactly 3 wire requests:
        // (1) c=VISIONOS send (mobile probe short-circuits with 0 requests!)
        // (2) c=WEB probe (?range=0-511)
        // (3) c=WEB ranged send (?range=1024-2047)
        for idx in 0..3 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (method, path, raw_req, _) = read_http_request(&mut sock).await;
            cap_clone.lock().unwrap().push((method, path, raw_req));
            let resp = if idx == 0 {
                b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-65535/23810000\r\nContent-Length: 4\r\nConnection: close\r\n\r\naudo".as_slice()
            } else {
                b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 4\r\nConnection: close\r\n\r\nvid0".as_slice()
            };
            sock.write_all(resp).await.unwrap();
        }
    });

    let cfg = AppConfig {
        proxy_mode: "Manual".to_string(),
        use_http_proxy: true,
        proxy_address: "127.0.0.1".to_string(),
        proxy_port: i32::from(proxy_port),
        ..Default::default()
    };
    let nic = Arc::new(NicBindingManager::with_source(
        "",
        Arc::new(MockAdapterSource::new(vec![])),
    ));
    let resolver = Arc::new(HickorySsrfResolver::with_backend(
        cfg.clone(),
        nic.clone(),
        LoopbackPolicy::Deny,
        Arc::new(MockDnsBackend::new(vec![])),
    ));
    let policy = NetworkPolicyManager::with_resolver(cfg, nic, resolver);
    let client = policy.http_client().unwrap();

    // A. Mobile c=VISIONOS probe with clen > 0 short-circuits without hitting wire
    let mob_probe_url = "http://rr1---sn-test.googlevideo.com/videoplayback?itag=140&clen=23810000&c=VISIONOS&mime=audio%2Fmp4&range=0-100";
    let mob_meta = client.probe_url(mob_probe_url, None).await.unwrap();
    assert!(mob_meta.success);
    assert_eq!(mob_meta.content_length, 23_810_000);
    assert!(mob_meta.accepts_ranges);
    assert!(
        !mob_meta.final_url.contains("range="),
        "probe must sanitize stale range: {}",
        mob_meta.final_url
    );
    assert_eq!(
        captured_requests.lock().unwrap().len(),
        0,
        "mobile InnerTube probe with clen>0 must short-circuit"
    );

    // B. Mobile c=VISIONOS send overrides UA and strips browser Referer/Origin/Cookie
    let mut mob_send = HttpRequestSpec::new(
        Method::GET,
        "http://rr1---sn-test.googlevideo.com/videoplayback?itag=140&clen=23810000&c=VISIONOS",
    );
    mob_send.user_agent = Some("Mozilla/5.0 Chrome/120.0.0.0".to_string());
    mob_send.referer = Some("https://www.youtube.com/watch?v=test".to_string());
    mob_send.origin = Some("https://www.youtube.com".to_string());
    mob_send.cookies = Some("VISITOR=secret_cookie".to_string());
    mob_send.range = Some((0, Some(65_535)));
    let resp0 = client.send(mob_send).await.unwrap();
    assert_eq!(resp0.status().as_u16(), 206);

    // C. Non-mobile c=WEB probe sends GET ?range=0-511 (no HEAD fallback) and preserves signature
    let web_url = "http://rr2---sn-test.googlevideo.com/videoplayback?itag=137&clen=123456&c=WEB&sig=abc%2Bdef%3D";
    let web_meta = client.probe_url(web_url, None).await.unwrap();
    assert!(web_meta.success);
    assert_eq!(web_meta.content_length, 123_456);
    assert!(web_meta.accepts_ranges);
    assert!(!web_meta.final_url.contains("range=0-511"));

    // D. Non-mobile c=WEB ranged send uses ?range=1024-2047 and omits Range header
    let mut web_send = HttpRequestSpec::new(Method::GET, web_url);
    web_send.range = Some((1024, Some(2047)));
    let resp2 = client.send(web_send).await.unwrap();
    assert_eq!(resp2.status().as_u16(), 200);

    srv.await.unwrap();
    let reqs = captured_requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 3);

    let lower0 = reqs[0].2.to_ascii_lowercase();
    assert_eq!(reqs[0].0, "GET");
    assert!(
        lower0.contains(&format!(
            "user-agent: {}",
            GOOGLEVIDEO_VISIONOS_USER_AGENT.to_ascii_lowercase()
        )),
        "expected VisionOS UA override on wire: {lower0}"
    );
    assert!(
        lower0.contains("range: bytes=0-65535"),
        "expected Range header on mobile stream: {lower0}"
    );
    assert!(
        !lower0.contains("referer:"),
        "mobile googlevideo must strip Referer: {lower0}"
    );
    assert!(
        !lower0.contains("origin:"),
        "mobile googlevideo must strip Origin: {lower0}"
    );
    assert!(
        !lower0.contains("secret_cookie"),
        "mobile googlevideo must strip cookies: {lower0}"
    );

    let lower1 = reqs[1].2.to_ascii_lowercase();
    assert_eq!(reqs[1].0, "GET");
    assert!(
        reqs[1].1.contains("sig=abc%2Bdef%3D"),
        "signature must stay intact: {}",
        reqs[1].1
    );
    assert!(
        reqs[1].1.contains("range=0-511"),
        "non-mobile probe must use ?range=0-511: {}",
        reqs[1].1
    );
    assert!(
        !lower1.contains("\r\nrange:"),
        "non-mobile googlevideo probe must omit HTTP Range header: {lower1}"
    );

    let lower2 = reqs[2].2.to_ascii_lowercase();
    assert_eq!(reqs[2].0, "GET");
    assert!(
        reqs[2].1.contains("range=1024-2047"),
        "non-mobile ranged fetch must use ?range=1024-2047: {}",
        reqs[2].1
    );
    assert!(
        !lower2.contains("\r\nrange:"),
        "non-mobile googlevideo fetch must omit HTTP Range header: {lower2}"
    );
}

#[tokio::test]
async fn sanitize_media_cdn_url_android_vr_and_probe_head_fallback() {
    // 1. Facebook fbcdn.net URL: strip bytestart/byteend/alr while preserving raw base64 efg=...== verbatim
    let fb_url = "https://scontent.fdac207-1.fna.fbcdn.net/v/t42.1790-2/12345.mp4?efg=eyJ2ZW5jb2RlX3RhZyI6ImRhc2hfdjRfMTA4MHBfaGcyNjQifQ==&bytestart=0&byteend=524287&alr=yes&_nc_cat=104&oe=6789ABCD";
    let clean_fb = sanitize_media_cdn_url(fb_url);
    assert_eq!(
        clean_fb,
        "https://scontent.fdac207-1.fna.fbcdn.net/v/t42.1790-2/12345.mp4?efg=eyJ2ZW5jb2RlX3RhZyI6ImRhc2hfdjRfMTA4MHBfaGcyNjQifQ==&_nc_cat=104&oe=6789ABCD"
    );
    assert!(clean_fb.contains("efg=eyJ2ZW5jb2RlX3RhZyI6ImRhc2hfdjRfMTA4MHBfaGcyNjQifQ=="));
    assert!(!clean_fb.contains("bytestart="));
    assert!(!clean_fb.contains("byteend="));
    assert!(!clean_fb.contains("alr="));

    // Instagram cdninstagram.com & generic host carrying efg=
    let ig_url = "https://scontent.cdninstagram.com/v/t50.2886-16/reel.mp4?bytestart=1024&byteend=2047&efg=abc==&alr=yes";
    assert_eq!(
        sanitize_media_cdn_url(ig_url),
        "https://scontent.cdninstagram.com/v/t50.2886-16/reel.mp4?efg=abc=="
    );
    let efg_other = "http://127.0.0.1:8080/fb.mp4?efg=Zm9v==&bytestart=0&byteend=99&alr=yes";
    assert_eq!(
        sanitize_media_cdn_url(efg_other),
        "http://127.0.0.1:8080/fb.mp4?efg=Zm9v=="
    );
    // Unrelated URL without fbcdn/cdninstagram/efg stays verbatim
    let plain_url = "https://cdn.example.com/file.mp4?bytestart=0&byteend=99&alr=yes";
    assert_eq!(sanitize_media_cdn_url(plain_url), plain_url);

    // 2. ANDROID_VR recognized by both is_direct_mobile_googlevideo_url and googlevideo_client_ua_for_url
    let android_vr_url =
        "https://rr3---sn-test.googlevideo.com/videoplayback?itag=248&c=ANDROID_VR&clen=4096";
    assert!(is_direct_mobile_googlevideo_url(android_vr_url));
    assert_eq!(
        googlevideo_client_ua_for_url(android_vr_url),
        Some(GOOGLEVIDEO_ANDROID_USER_AGENT)
    );
    let android_vr_bui_long = "https://rr3---sn-test.googlevideo.com/videoplayback?itag=248&c=ANDROID_VR&bui=abc&dur=120.0";
    assert!(!is_direct_mobile_googlevideo_url(android_vr_bui_long));

    // 3. probe_url_with_spec HEAD fallback on 403 -> 200 OK, and preserves original 403 when HEAD also fails
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        // Case A (/head-recovers.bin): GET default UA -> 403, GET own UA -> 403, HEAD -> 200 OK
        for _ in 0..2 {
            let (mut s, _) = listener.accept().await.unwrap();
            let (m, _, _, _) = read_http_request(&mut s).await;
            assert_eq!(m, "GET");
            s.write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        }
        let (mut s_head, _) = listener.accept().await.unwrap();
        let (m_head, _, _, _) = read_http_request(&mut s_head).await;
        assert_eq!(m_head, "HEAD");
        s_head
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 4096\r\nAccept-Ranges: bytes\r\nContent-Type: video/mp4\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();

        // Case B (/preserve-403.bin): GET default UA -> 403, GET own UA -> 403, HEAD -> 405
        for _ in 0..2 {
            let (mut s, _) = listener.accept().await.unwrap();
            let (m, _, _, _) = read_http_request(&mut s).await;
            assert_eq!(m, "GET");
            s.write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        }
        let (mut s_head2, _) = listener.accept().await.unwrap();
        let (m_head2, _, _, _) = read_http_request(&mut s_head2).await;
        assert_eq!(m_head2, "HEAD");
        s_head2
            .write_all(
                b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
    });

    let nic = Arc::new(NicBindingManager::with_source(
        "",
        Arc::new(MockAdapterSource::new(vec![])),
    ));
    let policy = NetworkPolicyManager::with_components(
        AppConfig::default(),
        nic,
        LoopbackPolicy::AllowLoopbackLiteral,
    );
    let client = policy.http_client().unwrap();

    let recovered = client
        .probe_url(&format!("http://127.0.0.1:{port}/head-recovers.bin"), None)
        .await
        .unwrap();
    assert!(recovered.success);
    assert_eq!(recovered.content_length, 4096);
    assert!(recovered.accepts_ranges);

    let failed = client
        .probe_url(&format!("http://127.0.0.1:{port}/preserve-403.bin"), None)
        .await
        .unwrap();
    assert!(!failed.success);
    assert_eq!(
        failed.status_code, 403,
        "must preserve original GET 403 status when HEAD fallback returns 405"
    );
    srv.await.unwrap();
}

#[tokio::test]
async fn private_lan_dns_policy_allows_routable_bdix_when_enabled_and_blocks_strict_and_imds() {
    let backend = Arc::new(MockDnsBackend::new(vec![
        (
            "dflix.live",
            vec![IpAddr::V4(Ipv4Addr::new(172, 16, 172, 166))],
        ),
        (
            "cgnat-cdn.example",
            vec![IpAddr::V4(Ipv4Addr::new(100, 64, 10, 5))],
        ),
        (
            "alibaba-imds.example",
            vec![IpAddr::V4(Ipv4Addr::new(100, 100, 100, 200))],
        ),
        (
            "aws-imds.example",
            vec![IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))],
        ),
        (
            "aws-v6-imds.example",
            vec![IpAddr::V6("fd00:ec2::254".parse().unwrap())],
        ),
        (
            "rebind-lo.example",
            vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))],
        ),
    ]));
    let nic = Arc::new(NicBindingManager::with_source(
        "",
        Arc::new(MockAdapterSource::new(vec![])),
    ));

    // 1. AllowRoutableLan + allow_private_network_downloads = true -> permits routable LAN/BDIX/CGNAT
    let cfg_enabled = AppConfig {
        allow_private_network_downloads: true,
        ..Default::default()
    };
    let lan_resolver = HickorySsrfResolver::with_backend_and_private_policy(
        cfg_enabled.clone(),
        nic.clone(),
        LoopbackPolicy::Deny,
        PrivateNetworkPolicy::AllowRoutableLan,
        backend.clone(),
    );
    assert_eq!(
        lan_resolver.private_network_policy(),
        PrivateNetworkPolicy::AllowRoutableLan
    );
    assert!(lan_resolver.allows_routable_private_lan());

    assert_eq!(
        lan_resolver
            .resolve_ips_for_host("dflix.live")
            .await
            .unwrap(),
        vec![IpAddr::V4(Ipv4Addr::new(172, 16, 172, 166))]
    );
    assert_eq!(
        lan_resolver
            .resolve_ips_for_host("cgnat-cdn.example")
            .await
            .unwrap(),
        vec![IpAddr::V4(Ipv4Addr::new(100, 64, 10, 5))]
    );
    assert_eq!(
        lan_resolver
            .resolve_ips_for_host("172.16.172.166")
            .await
            .unwrap(),
        vec![IpAddr::V4(Ipv4Addr::new(172, 16, 172, 166))]
    );

    // Strict resolution uses an isolated cache key (lan=0) and MUST still block dflix.live!
    assert!(matches!(
        lan_resolver
            .resolve_ips_for_host_strict("dflix.live")
            .await
            .unwrap_err(),
        MhsError::SsrfBlocked(_)
    ));

    // Loopback, link-local/IMDS, Alibaba IMDS, AWS IPv6 IMDS, and .internal are ALWAYS blocked!
    for always_blocked in [
        "alibaba-imds.example",
        "aws-imds.example",
        "aws-v6-imds.example",
        "rebind-lo.example",
        "127.0.0.1",
        "169.254.169.254",
        "100.100.100.200",
        "metadata.google.internal",
    ] {
        let err = lan_resolver
            .resolve_ips_for_host(always_blocked)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MhsError::SsrfBlocked(_)),
            "expected SsrfBlocked for always-blocked target {always_blocked}, got {err:?}"
        );
    }

    // 2. Disabling AppConfig::allow_private_network_downloads immediately blocks private LAN targets
    lan_resolver.update_config(AppConfig {
        allow_private_network_downloads: false,
        ..Default::default()
    });
    assert!(!lan_resolver.allows_routable_private_lan());
    assert!(matches!(
        lan_resolver
            .resolve_ips_for_host("dflix.live")
            .await
            .unwrap_err(),
        MhsError::SsrfBlocked(_)
    ));
    assert!(matches!(
        lan_resolver
            .resolve_ips_for_host("172.16.172.166")
            .await
            .unwrap_err(),
        MhsError::SsrfBlocked(_)
    ));

    // 3. PrivateNetworkPolicy::Deny blocks private LAN even when allow_private_network_downloads = true
    let strict_resolver = HickorySsrfResolver::with_backend_and_private_policy(
        cfg_enabled,
        nic,
        LoopbackPolicy::Deny,
        PrivateNetworkPolicy::Deny,
        backend,
    );
    assert_eq!(
        strict_resolver.private_network_policy(),
        PrivateNetworkPolicy::Deny
    );
    assert!(!strict_resolver.allows_routable_private_lan());
    assert!(matches!(
        strict_resolver
            .resolve_ips_for_host("dflix.live")
            .await
            .unwrap_err(),
        MhsError::SsrfBlocked(_)
    ));

    // 4. GeoIP classifies CGNAT 100.64.0.0/10 and IPv6 ULA as "LO"
    assert_eq!(lookup_geoip_code("100.64.10.5".parse().unwrap()), "LO");
    assert_eq!(lookup_geoip_code("172.16.172.166".parse().unwrap()), "LO");
    assert_eq!(lookup_geoip_code("fd12:3456::1".parse().unwrap()), "LO");
}

#[tokio::test]
async fn private_lan_redirect_boundaries_block_public_to_private_and_private_to_imds_or_loopback() {
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = proxy_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = proxy_listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let (_method, target, _headers, _body) = read_http_request(&mut sock).await;
                let resp = if target.ends_with("/redir-to-lan-ip") {
                    "HTTP/1.1 302 Found\r\nLocation: http://172.16.172.166/secret.mkv\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else if target.ends_with("/redir-to-dflix") {
                    "HTTP/1.1 302 Found\r\nLocation: http://dflix.live/secret.mkv\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else if target.ends_with("/redir-to-loopback") {
                    "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:80/admin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else if target.ends_with("/redir-to-imds") {
                    "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else if target.ends_with("/redir-to-alibaba-imds") {
                    "HTTP/1.1 302 Found\r\nLocation: http://100.100.100.200/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else if target.ends_with("/redir-to-lan-peer") {
                    "HTTP/1.1 302 Found\r\nLocation: http://10.16.100.244/final.mkv\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nlan-ok"
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    // PAC routes public.example, 172.16.172.166, 10.16.100.244, and dflix-origin.live to the local mock
    // proxy, while leaving dflix.live DIRECT so redirect SSRF checks execute resolve_ips_for_host_strict.
    let tmp = tempfile::tempdir().unwrap();
    let pac_path = tmp.path().join("redirect_policy.pac");
    let pac_script = format!(
        r#"function FindProxyForURL(url, host) {{
            if (shExpMatch(host, "public.example")) {{ return "PROXY 127.0.0.1:{proxy_port}"; }}
            if (shExpMatch(host, "172.16.172.166")) {{ return "PROXY 127.0.0.1:{proxy_port}"; }}
            if (shExpMatch(host, "10.16.100.244")) {{ return "PROXY 127.0.0.1:{proxy_port}"; }}
            if (shExpMatch(host, "dflix-origin.live")) {{ return "PROXY 127.0.0.1:{proxy_port}"; }}
            return "DIRECT";
        }}"#
    );
    std::fs::write(&pac_path, pac_script).unwrap();

    let backend = Arc::new(MockDnsBackend::new(vec![
        (
            "public.example",
            vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))],
        ),
        (
            "dflix.live",
            vec![IpAddr::V4(Ipv4Addr::new(172, 16, 172, 166))],
        ),
        (
            "dflix-origin.live",
            vec![IpAddr::V4(Ipv4Addr::new(172, 16, 172, 166))],
        ),
    ]));
    let nic = Arc::new(NicBindingManager::with_source(
        "",
        Arc::new(MockAdapterSource::new(vec![])),
    ));
    let cfg = AppConfig {
        allow_private_network_downloads: true,
        proxy_mode: "PAC".to_string(),
        pac_script_url: pac_path.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let resolver = Arc::new(HickorySsrfResolver::with_backend_and_private_policy(
        cfg.clone(),
        nic.clone(),
        LoopbackPolicy::Deny,
        PrivateNetworkPolicy::AllowRoutableLan,
        backend,
    ));
    let policy = NetworkPolicyManager::with_resolver(cfg, nic.clone(), resolver);
    let client = policy.http_client().unwrap();

    // 1. Public domain redirecting 302 to 172.16.172.166 OR to dflix.live (172.16.172.166) is BLOCKED
    for pub_url in [
        "http://public.example/redir-to-lan-ip",
        "http://public.example/redir-to-dflix",
    ] {
        let err = client
            .send(HttpRequestSpec::new(Method::GET, pub_url))
            .await
            .unwrap_err();
        assert!(
            matches!(err, MhsError::SsrfBlocked(_)),
            "expected SsrfBlocked for public->private redirect via {pub_url}, got {err:?}"
        );
    }

    // 2. Private LAN target (both literal 172.16.172.166 and domain dflix-origin.live) redirecting
    //    302 to 127.0.0.1, 169.254.169.254, or 100.100.100.200 is ALWAYS BLOCKED
    for bad_priv_redir in [
        "http://172.16.172.166/redir-to-loopback",
        "http://172.16.172.166/redir-to-imds",
        "http://172.16.172.166/redir-to-alibaba-imds",
        "http://dflix-origin.live/redir-to-loopback",
        "http://dflix-origin.live/redir-to-imds",
        "http://dflix-origin.live/redir-to-alibaba-imds",
    ] {
        let err = client
            .send(HttpRequestSpec::new(Method::GET, bad_priv_redir))
            .await
            .unwrap_err();
        assert!(
            matches!(err, MhsError::SsrfBlocked(_)),
            "expected SsrfBlocked for private->always-blocked redirect via {bad_priv_redir}, got {err:?}"
        );
    }

    // 3. Private LAN -> Private LAN redirect succeeds under AllowRoutableLan
    let ok_resp = client
        .send(HttpRequestSpec::new(
            Method::GET,
            "http://172.16.172.166/redir-to-lan-peer",
        ))
        .await
        .unwrap();
    assert_eq!(ok_resp.status().as_u16(), 200);
    assert_eq!(ok_resp.text().await.unwrap(), "lan-ok");

    // 4. PAC script fetches stay strictly public-only even under AllowRoutableLan
    let bad_pac_cfg = AppConfig {
        allow_private_network_downloads: true,
        proxy_mode: "PAC".to_string(),
        pac_script_url: "http://172.16.172.166/proxy.pac".to_string(),
        ..Default::default()
    };
    let bad_pac_policy = NetworkPolicyManager::with_components_and_private_policy(
        bad_pac_cfg,
        nic,
        LoopbackPolicy::Deny,
        PrivateNetworkPolicy::AllowRoutableLan,
    );
    let bad_pac_client = bad_pac_policy.http_client().unwrap();
    assert!(matches!(
        bad_pac_client.ensure_pac_loaded().await.unwrap_err(),
        MhsError::SsrfBlocked(_)
    ));
}
