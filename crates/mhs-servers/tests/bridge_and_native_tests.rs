use std::collections::BTreeSet;
use std::io::Cursor;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener as StdTcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mhs_app::{AppKernel, UiEvent};
use mhs_core::compute_chromium_unpacked_ext_id;
use mhs_core::path_safety::strip_verbatim_prefix;
use mhs_net::LoopbackPolicy;
use mhs_servers::bridge_http::{
    BridgeHooks, BridgeServerHandle, BridgeServerOptions, MAX_CONCURRENT_BRIDGE_CONNECTIONS,
    MAX_JSON_BODY_BYTES, MAX_RELAY_BINARY_BODY_BYTES, YouTubeResolvedStream, YouTubeStreamsReply,
    start_bridge_server_with_options,
};
use mhs_servers::native_host::{
    INSTALLER_UPDATING_MESSAGE, MAX_NATIVE_MESSAGE_BYTES, NativeHostOptions, handle_native_frame,
    run_native_messaging_loop_with_io,
};
use mhs_storage::{SecretsVault, StateStore};
use mhs_win32::{acquire_installer_mutex, get_long_path_no_verbatim, is_handle_inheritable};
use reqwest::Method;
use serde_json::{Value, json};
use socket2::SockRef;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

fn fixture_path(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/v1_2_4_compat")
        .join(rel)
}

fn make_test_kernel(tmp: &TempDir) -> (Arc<StateStore>, Arc<AppKernel>) {
    let data_dir = tmp.path().join("appdata");
    let vault_key = tmp.path().join("vault.key");
    let vault = SecretsVault::with_test_identity("TESTUSER", "TESTPC", &data_dir, &vault_key)
        .with_dpapi_disabled();
    let store = Arc::new(StateStore::with_vault(Some(&data_dir), vault).expect("test state store"));
    let kernel =
        AppKernel::with_store(store.clone(), LoopbackPolicy::Deny).expect("test app kernel");
    (store, kernel)
}

fn make_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("reqwest client")
}

async fn start_isolated_bridge(
    kernel: Arc<AppKernel>,
    mut options: BridgeServerOptions,
) -> BridgeServerHandle {
    options.use_ambient_app_paths = false;
    start_bridge_server_with_options(kernel, options)
        .await
        .expect("start bridge server")
}

fn assert_mandatory_security_headers(headers: &reqwest::header::HeaderMap, expect_json_ct: bool) {
    if expect_json_ct {
        assert_eq!(
            headers
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json; charset=utf-8")
        );
    } else {
        assert!(
            headers.get(reqwest::header::CONTENT_TYPE).is_none(),
            "204 OPTIONS must omit Content-Type"
        );
    }
    assert_eq!(
        headers
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        headers
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert_eq!(
        headers.get("referrer-policy").and_then(|v| v.to_str().ok()),
        Some("no-referrer")
    );
    assert_eq!(
        headers.get("x-frame-options").and_then(|v| v.to_str().ok()),
        Some("DENY")
    );
}

fn assert_cors_headers(headers: &reqwest::header::HeaderMap, expected_origin: &str) {
    assert_eq!(
        headers
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some(expected_origin)
    );
    assert_eq!(
        headers.get("vary").and_then(|v| v.to_str().ok()),
        Some("Origin")
    );
    assert_eq!(
        headers
            .get("access-control-allow-private-network")
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );
    assert_eq!(
        headers
            .get("access-control-allow-methods")
            .and_then(|v| v.to_str().ok()),
        Some("GET, POST, OPTIONS")
    );
    assert_eq!(
        headers
            .get("access-control-allow-headers")
            .and_then(|v| v.to_str().ok()),
        Some("Content-Type, X-Shihab-Client, X-MHS-Bridge-Token, Authorization")
    );
}

async fn send_raw_http(port: u16, raw_request: &[u8]) -> (u16, String, Vec<u8>) {
    let mut stream = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port)))
        .await
        .expect("connect loopback");
    stream.write_all(raw_request).await.expect("write raw req");
    stream.flush().await.expect("flush raw req");
    read_raw_http_response(&mut stream).await
}

async fn read_raw_http_response(stream: &mut TcpStream) -> (u16, String, Vec<u8>) {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    let header_end;
    loop {
        let n = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut chunk))
            .await
            .expect("raw read timeout")
            .expect("raw read io");
        assert!(n > 0, "unexpected EOF before HTTP response headers");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos;
            break;
        }
    }

    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let status_code = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .expect("valid HTTP status code");

    let mut content_len = 0usize;
    for line in head.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse().unwrap_or(0);
        }
    }

    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_len {
        let n = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut chunk))
            .await
            .expect("raw body timeout")
            .expect("raw body io");
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_len);
    (status_code, head, body)
}

fn encode_native_frame(json_text: &str) -> Vec<u8> {
    let bytes = json_text.as_bytes();
    let len = u32::try_from(bytes.len()).expect("len fits u32");
    let mut out = Vec::with_capacity(4 + bytes.len());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(bytes);
    out
}

fn decode_native_frames(mut bytes: &[u8]) -> Vec<Value> {
    let mut frames = Vec::new();
    while !bytes.is_empty() {
        assert!(
            bytes.len() >= 4,
            "trailing partial native header bytes: {}",
            bytes.len()
        );
        let len = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
        bytes = &bytes[4..];
        assert!(bytes.len() >= len, "truncated native payload");
        let parsed: Value = serde_json::from_slice(&bytes[..len]).expect("valid native JSON reply");
        frames.push(parsed);
        bytes = &bytes[len..];
    }
    frames
}

// ---------------------------------------------------------------------------
// Golden Suite D.1 & SEC-04 — Ping 22-key Golden, Non-Inheritable Socket & Auth
// ---------------------------------------------------------------------------

#[tokio::test]
async fn d1_bridge_ping_22_keys_and_401_to_native_token_retry_200() {
    let tmp = TempDir::new().expect("tempdir");
    let (store, kernel) = make_test_kernel(&tmp);

    let handle = start_isolated_bridge(
        kernel.clone(),
        BridgeServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            ..Default::default()
        },
    )
    .await;
    let port = handle.port();

    // SEC-04 / Trap 4: Listening socket MUST NOT be inheritable by child processes.
    assert!(
        !is_handle_inheritable(handle.listener_raw_socket()).expect("query handle inheritability"),
        "Bridge listening socket must have HANDLE_FLAG_INHERIT cleared"
    );

    let client = make_http_client();
    let golden_raw = std::fs::read_to_string(fixture_path("wire/bridge_ping_golden.json"))
        .expect("read bridge_ping_golden.json");
    let golden_val: Value = serde_json::from_str(&golden_raw).expect("parse golden JSON");
    let golden_keys: BTreeSet<String> = golden_val
        .as_object()
        .expect("golden object")
        .keys()
        .cloned()
        .collect();
    assert_eq!(golden_keys.len(), 22);

    // Unauthenticated GET / and GET /shihab/ping both return 200 with exact 22 keys.
    for path in ["/", "/shihab/ping", "/SHIHAB/PING"] {
        let resp = client
            .get(format!("http://127.0.0.1:{port}{path}"))
            .send()
            .await
            .expect("get ping");
        assert_eq!(resp.status().as_u16(), 200);
        assert_mandatory_security_headers(resp.headers(), true);
        let body: Value = resp.json().await.expect("json ping");
        let obj = body.as_object().expect("ping object");
        let actual_keys: BTreeSet<String> = obj.keys().cloned().collect();
        assert_eq!(
            actual_keys, golden_keys,
            "ping keys mismatch for path {path}"
        );
        assert_eq!(obj.get("ok"), Some(&json!(true)));
        assert_eq!(obj.get("app"), Some(&json!("MHS Download Manager")));
        assert_eq!(
            obj.get("message"),
            Some(&json!("MHS Download Manager Bridge Ready"))
        );
        assert_eq!(obj.get("integrationEnabled"), Some(&json!(true)));
        assert_eq!(obj.get("forceKey"), Some(&json!("Ins")));
        assert_eq!(obj.get("preventKey"), Some(&json!("Alt")));
        assert_eq!(obj.get("minVideoSizeKb"), Some(&json!(300)));
    }

    // All non-ping endpoints MUST return 401 with 22-key BridgeStatusReply when unauthenticated.
    let unauth_checks = [
        (Method::POST, "/shihab/ping", Some(json!({}))),
        (
            Method::POST,
            "/shihab/capture",
            Some(json!({"url":"https://example.com/a.bin"})),
        ),
        (
            Method::POST,
            "/shihab/capture-batch",
            Some(json!({"links":[]})),
        ),
        (Method::POST, "/shihab/show", Some(json!({}))),
        (Method::POST, "/shihab/open-updater", Some(json!({}))),
        (Method::POST, "/shihab/exit", Some(json!({}))),
        (Method::POST, "/shihab/toggle", Some(json!({}))),
        (Method::POST, "/shihab/start-queue", Some(json!({}))),
        (Method::GET, "/shihab/relay-jobs?wait=0", None),
        (
            Method::POST,
            "/shihab/relay-chunk?jobId=x&offset=0&total=1",
            Some(json!({})),
        ),
        (
            Method::POST,
            "/shihab/relay-done?jobId=x&ok=1",
            Some(json!({})),
        ),
        (Method::GET, "/shihab/yt-streams?videoId=dQw4w9WgXcQ", None),
        (
            Method::POST,
            "/shihab/video-info",
            Some(json!({"url":"https://example.com"})),
        ),
        (Method::GET, "/shihab/api/status", None),
        (
            Method::POST,
            "/shihab/api/add",
            Some(json!({"url":"https://example.com/a.bin"})),
        ),
        (
            Method::POST,
            "/shihab/api/action",
            Some(json!({"action":"pause","id":"all"})),
        ),
        (Method::GET, "/shihab/nonexistent", None),
    ];

    for (method, path, body_opt) in unauth_checks {
        let mut req = client.request(method.clone(), format!("http://127.0.0.1:{port}{path}"));
        if let Some(body) = body_opt {
            req = req.json(&body);
        }
        let resp = req
            .header("X-MHS-Bridge-Token", "deadbeef")
            .send()
            .await
            .expect("send unauth");
        assert_eq!(
            resp.status().as_u16(),
            401,
            "{method} {path} must reject invalid token with 401"
        );
        assert_mandatory_security_headers(resp.headers(), true);
        let reply: Value = resp.json().await.expect("401 json");
        let obj = reply.as_object().expect("401 object");
        let keys: BTreeSet<String> = obj.keys().cloned().collect();
        assert_eq!(
            keys, golden_keys,
            "401 reply must carry 22-key BridgeStatusReply"
        );
        assert_eq!(obj.get("ok"), Some(&json!(false)));
    }

    // Extension 401 -> Native Messaging get-bridge-token -> retry 200 (both X-MHS-Bridge-Token & Bearer)
    let mut nh_opts = NativeHostOptions::new(port, Some(store.base_dir().to_path_buf()));
    nh_opts.store = Some(store.clone());
    let token_reply_raw = handle_native_frame(r#"{"action":"get-bridge-token"}"#, &nh_opts);
    let token_reply: Value = serde_json::from_str(&token_reply_raw).expect("token json");
    assert_eq!(token_reply.get("ok"), Some(&json!(true)));
    assert_eq!(token_reply.get("port"), Some(&json!(port)));
    let token = token_reply
        .get("token")
        .and_then(Value::as_str)
        .expect("token string")
        .to_string();
    assert_eq!(token.len(), 64);

    let retry_x_hdr = client
        .post(format!("http://127.0.0.1:{port}/shihab/show"))
        .header("X-MHS-Bridge-Token", &token)
        .json(&json!({}))
        .send()
        .await
        .expect("retry with X-MHS-Bridge-Token");
    assert_eq!(retry_x_hdr.status().as_u16(), 200);

    let retry_bearer = client
        .post(format!("http://127.0.0.1:{port}/shihab/show"))
        .header("Authorization", format!("Bearer {token}"))
        .json(&json!({}))
        .send()
        .await
        .expect("retry with Bearer");
    assert_eq!(retry_bearer.status().as_u16(), 200);

    handle.shutdown_wait().await;
}

// ---------------------------------------------------------------------------
// SEC-04 — Host, Origin Pinning, OPTIONS * + PNA, Caps & Connection Semaphore
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sec04_host_origin_pinning_options_pna_and_payload_limits() {
    let tmp = TempDir::new().expect("tempdir");
    let (store, kernel) = make_test_kernel(&tmp);

    // Load extension_id_goldens.json and compute one unpacked extension ID from a temp dir.
    let ext_goldens: Value = serde_json::from_str(
        &std::fs::read_to_string(fixture_path("wire/extension_id_goldens.json"))
            .expect("read extension_id_goldens.json"),
    )
    .expect("parse extension_id_goldens.json");
    let first_golden = &ext_goldens.as_array().expect("array")[0];
    let pinned_manifest_id = first_golden["extId"].as_str().expect("extId").to_string();
    assert_eq!(
        compute_chromium_unpacked_ext_id(first_golden["input"].as_str().unwrap()),
        pinned_manifest_id
    );

    let ext_dir = tmp.path().join("extension");
    std::fs::create_dir_all(&ext_dir).expect("create extension dir");
    let resolved_ext_dir = get_long_path_no_verbatim(&ext_dir).unwrap_or_else(|_| ext_dir.clone());
    let computed_dir_id = compute_chromium_unpacked_ext_id(strip_verbatim_prefix(
        &resolved_ext_dir.to_string_lossy(),
    ));

    // Write com.shihab.mehedi.idm.json in store.base_dir() pinning `pinned_manifest_id`.
    let manifest_path = store.base_dir().join("com.shihab.mehedi.idm.json");
    std::fs::write(
        &manifest_path,
        json!({
            "name": "com.shihab.mehedi.idm",
            "type": "stdio",
            "allowed_origins": [format!("chrome-extension://{pinned_manifest_id}/")]
        })
        .to_string(),
    )
    .expect("write manifest");

    let handle = start_isolated_bridge(
        kernel.clone(),
        BridgeServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            extra_extension_dirs: vec![ext_dir.clone()],
            ..Default::default()
        },
    )
    .await;
    let port = handle.port();
    let token = store.load_or_create_bridge_token().expect("token");
    let client = make_http_client();

    // 1. Untrusted Host headers -> 403
    for bad_host in [
        "evil.com",
        "127.0.0.1.evil.com",
        "127.0.0.1:notaport",
        "[::1]evil.com",
    ] {
        let raw =
            format!("GET /shihab/ping HTTP/1.1\r\nHost: {bad_host}\r\nConnection: close\r\n\r\n");
        let (status, head, _body) = send_raw_http(port, raw.as_bytes()).await;
        assert_eq!(
            status, 403,
            "Host {bad_host:?} must return 403, head={head}"
        );
    }
    // Missing Host -> 403
    let (no_host_status, _, _) = send_raw_http(
        port,
        b"GET /shihab/ping HTTP/1.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(no_host_status, 403, "Missing Host must return 403");

    // Loopback Host variants accepted
    for good_host in [
        format!("127.0.0.1:{port}"),
        format!("localhost:{port}"),
        format!("[::1]:{port}"),
        "::1".to_string(),
    ] {
        let raw =
            format!("GET /shihab/ping HTTP/1.1\r\nHost: {good_host}\r\nConnection: close\r\n\r\n");
        let (status, _, _) = send_raw_http(port, raw.as_bytes()).await;
        assert_eq!(status, 200, "Loopback Host {good_host:?} must return 200");
    }

    // 2. Origin guards: invalid origins -> 403
    for bad_origin in [
        "https://evil.com",
        "http://127.0.0.1",
        "null",
        "chrome-extension://short",
        "chrome-extension://zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
        "moz-extension://not-a-uuid",
    ] {
        let resp = client
            .get(format!("http://127.0.0.1:{port}/shihab/ping"))
            .header("Origin", bad_origin)
            .send()
            .await
            .expect("bad origin req");
        assert_eq!(
            resp.status().as_u16(),
            403,
            "Bad Origin {bad_origin} must return 403"
        );
        assert_mandatory_security_headers(resp.headers(), true);
        assert!(
            resp.headers().get("access-control-allow-origin").is_none(),
            "Rejected Origin must not receive ACAO"
        );
    }

    // Unpinned Chromium origin WITHOUT token -> 403 (since pinned set is non-empty!)
    let unpinned_origin = "chrome-extension://pppppppppppppppppppppppppppppppp";
    let unpinned_resp = client
        .get(format!("http://127.0.0.1:{port}/shihab/ping"))
        .header("Origin", unpinned_origin)
        .send()
        .await
        .expect("unpinned origin req");
    assert_eq!(unpinned_resp.status().as_u16(), 403);

    // Unpinned Chromium origin WITH valid Bridge Token -> 200 + CORS headers (portable extension support)
    let unpinned_with_tok = client
        .get(format!("http://127.0.0.1:{port}/shihab/ping"))
        .header("Origin", unpinned_origin)
        .header("X-MHS-Bridge-Token", &token)
        .send()
        .await
        .expect("unpinned + token");
    assert_eq!(unpinned_with_tok.status().as_u16(), 200);
    assert_cors_headers(unpinned_with_tok.headers(), unpinned_origin);

    // Pinned manifest ID, computed extension-dir ID, and Firefox UUID origin -> 200 + CORS
    let ff_origin = "moz-extension://12345678-1234-4abc-8def-0123456789ab";
    for allowed_origin in [
        format!("chrome-extension://{pinned_manifest_id}"),
        format!("chrome-extension://{computed_dir_id}"),
        ff_origin.to_string(),
    ] {
        let resp = client
            .get(format!("http://127.0.0.1:{port}/shihab/ping"))
            .header("Origin", &allowed_origin)
            .send()
            .await
            .expect("allowed origin ping");
        assert_eq!(resp.status().as_u16(), 200);
        assert_cors_headers(resp.headers(), &allowed_origin);

        // 401 from an allowed extension Origin MUST still emit CORS headers so extension can read 401 and refresh token
        let unauth_cors = client
            .post(format!("http://127.0.0.1:{port}/shihab/show"))
            .header("Origin", &allowed_origin)
            .json(&json!({}))
            .send()
            .await
            .expect("allowed origin 401");
        assert_eq!(unauth_cors.status().as_u16(), 401);
        assert_mandatory_security_headers(unauth_cors.headers(), true);
        assert_cors_headers(unauth_cors.headers(), &allowed_origin);
    }

    // 3. OPTIONS * & OPTIONS /shihab/capture -> 204 + PNA header, NO Content-Type
    let opt_star_raw = format!(
        "OPTIONS * HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: chrome-extension://{pinned_manifest_id}\r\nAccess-Control-Request-Private-Network: true\r\nConnection: close\r\n\r\n"
    );
    let (opt_status, opt_head, opt_body) = send_raw_http(port, opt_star_raw.as_bytes()).await;
    assert_eq!(
        opt_status, 204,
        "OPTIONS * must return 204, head={opt_head}"
    );
    assert!(opt_body.is_empty());
    assert!(
        opt_head
            .to_ascii_lowercase()
            .contains("access-control-allow-private-network: true"),
        "OPTIONS * must return Access-Control-Allow-Private-Network: true"
    );
    assert!(
        !opt_head.to_ascii_lowercase().contains("content-type:"),
        "204 OPTIONS * must omit Content-Type"
    );

    let opt_route = client
        .request(
            Method::OPTIONS,
            format!("http://127.0.0.1:{port}/shihab/capture"),
        )
        .header("Origin", format!("chrome-extension://{pinned_manifest_id}"))
        .header("Access-Control-Request-Private-Network", "true")
        .send()
        .await
        .expect("OPTIONS /shihab/capture");
    assert_eq!(opt_route.status().as_u16(), 204);
    assert_mandatory_security_headers(opt_route.headers(), false);
    assert_cors_headers(
        opt_route.headers(),
        &format!("chrome-extension://{pinned_manifest_id}"),
    );

    // 4. Body size caps: > 4 MiB JSON -> 413; > 32 MiB relay-chunk -> 413
    let raw_413_json = format!(
        "POST /shihab/capture HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-MHS-Bridge-Token: {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        MAX_JSON_BODY_BYTES + 1
    );
    let (st_json_413, _, _) = send_raw_http(port, raw_413_json.as_bytes()).await;
    assert_eq!(st_json_413, 413, "JSON body > 4 MiB must return 413");

    let raw_413_relay = format!(
        "POST /shihab/relay-chunk?jobId=abc&offset=0&total=1 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-MHS-Bridge-Token: {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        MAX_RELAY_BINARY_BODY_BYTES + 1
    );
    let (st_relay_413, _, _) = send_raw_http(port, raw_413_relay.as_bytes()).await;
    assert_eq!(st_relay_413, 413, "Relay body > 32 MiB must return 413");

    // 5. Header size cap (> 64 KiB) is rejected
    let big_val = "a".repeat(70 * 1024);
    let mut big_hdr_stream = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port)))
        .await
        .expect("connect for big header");
    let big_req =
        format!("GET /shihab/ping HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Big: {big_val}\r\n\r\n");
    let _ = big_hdr_stream.write_all(big_req.as_bytes()).await;
    let mut resp_buf = [0u8; 512];
    let n = tokio::time::timeout(Duration::from_secs(3), big_hdr_stream.read(&mut resp_buf))
        .await
        .expect("big header read timeout")
        .unwrap_or(0);
    if n > 0 {
        let head_line = String::from_utf8_lossy(&resp_buf[..n]);
        assert!(
            head_line.contains(" 431 ") || head_line.contains(" 400 "),
            "unexpected success on >64KiB header: {head_line}"
        );
    }

    handle.shutdown_wait().await;

    // 6. Empty pinned set allows any valid chrome-extension://[a-p]{32} Origin
    let tmp_empty = TempDir::new().expect("tempdir empty");
    let (_, kernel_empty) = make_test_kernel(&tmp_empty);
    let empty_handle = start_isolated_bridge(
        kernel_empty,
        BridgeServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            ..Default::default()
        },
    )
    .await;
    let empty_resp = client
        .get(format!(
            "http://127.0.0.1:{}/shihab/ping",
            empty_handle.port()
        ))
        .header("Origin", unpinned_origin)
        .send()
        .await
        .expect("empty pinned origin");
    assert_eq!(empty_resp.status().as_u16(), 200);
    assert_cors_headers(empty_resp.headers(), unpinned_origin);
    empty_handle.shutdown_wait().await;
}

// ---------------------------------------------------------------------------
// Golden Suite D.2 — All 17 Bridge Routes, SaveDir Sanitization & Hooks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn d2_all_17_bridge_routes_savedir_sanitization_api_gate_and_hooks() {
    let tmp = TempDir::new().expect("tempdir");
    let (store, kernel) = make_test_kernel(&tmp);
    let mut events_rx = kernel.subscribe_events();

    let exit_hook_hit = Arc::new(AtomicBool::new(false));
    let exit_hook_flag = exit_hook_hit.clone();

    let hooks = BridgeHooks {
        yt_streams_resolver: Some(Arc::new(|video_id, _visitor, _force| {
            Box::pin(async move {
                if video_id == "dQw4w9WgXcQ" {
                    YouTubeStreamsReply {
                        ok: true,
                        video_id,
                        title: "Sample Video".to_string(),
                        duration_sec: 212,
                        client_used: "VISIONOS".to_string(),
                        error: String::new(),
                        streams: vec![YouTubeResolvedStream {
                            itag: 18,
                            url: "https://cdn.example.com/video.mp4".to_string(),
                            mime_type: "video/mp4".to_string(),
                            codecs: "avc1".to_string(),
                            ext: "mp4".to_string(),
                            width: 640,
                            height: 360,
                            fps: 30,
                            resolution: "360p".to_string(),
                            track_role: "progressive".to_string(),
                            has_video: true,
                            has_audio: true,
                            size_bytes: 1_234_567,
                            bitrate: 500_000,
                            is_original_audio: true,
                            is_drc_audio: false,
                            is_hdr: false,
                            user_agent: "TestUA".to_string(),
                            audio_companion_url: String::new(),
                            audio_companion_bytes: -1,
                        }],
                    }
                } else {
                    YouTubeStreamsReply {
                        ok: false,
                        video_id,
                        error: "Invalid YouTube videoId.".to_string(),
                        ..Default::default()
                    }
                }
            })
        })),
        video_info_resolver: Some(Arc::new(|url, is_pl| {
            Box::pin(async move {
                Ok(json!({
                    "ok": true,
                    "url": url,
                    "isPlaylist": is_pl,
                    "title": "Probed Clip"
                }))
            })
        })),
        on_exit: Some(Arc::new(move || {
            exit_hook_flag.store(true, Ordering::SeqCst);
        })),
        ..Default::default()
    };

    let handle = start_isolated_bridge(
        kernel.clone(),
        BridgeServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            hooks,
            ..Default::default()
        },
    )
    .await;
    let port = handle.port();
    let token = store.load_or_create_bridge_token().expect("token");
    let client = make_http_client();

    // 1. POST /shihab/capture with blocked saveDir values -> sanitized to default folder!
    for blocked_dir in [
        r"C:\PROGRA~1\EvilDrop",
        r"C:\Windows\System32",
        r"\\attacker\share\drop",
    ] {
        let cap_resp = client
            .post(format!("http://127.0.0.1:{port}/shihab/capture"))
            .header("X-MHS-Bridge-Token", &token)
            .json(&json!({
                "url": "https://cdn.example.com/archive.zip",
                "fileName": "archive.zip",
                "saveDirectory": blocked_dir,
                "addToQueueOnly": true
            }))
            .send()
            .await
            .expect("capture post");
        assert_eq!(cap_resp.status().as_u16(), 200);
        let cap_json: Value = cap_resp.json().await.expect("capture json");
        assert_eq!(cap_json["ok"], json!(true));
    }

    let items = kernel.items_snapshot();
    assert_eq!(items.len(), 3);
    for it in &items {
        let lower = it.save_directory.to_ascii_lowercase();
        assert!(!lower.contains("progra~1"), "PROGRA~1 leaked: {lower}");
        assert!(
            !lower.contains("program files"),
            "Program Files leaked: {lower}"
        );
        assert!(!lower.contains("system32"), "System32 leaked: {lower}");
        assert!(!lower.starts_with(r"\\"), "UNC leaked: {lower}");
    }

    // Invalid capture URLs (including mailto:) -> 400
    for bad_url in ["javascript:alert(1)", "mailto:user@example.com"] {
        let bad_cap = client
            .post(format!("http://127.0.0.1:{port}/shihab/capture"))
            .header("X-MHS-Bridge-Token", &token)
            .json(&json!({"url": bad_url}))
            .send()
            .await
            .expect("bad capture");
        assert_eq!(
            bad_cap.status().as_u16(),
            400,
            "URL {bad_url} must return 400"
        );
    }

    // 2. POST /shihab/capture-batch
    let batch_resp = client
        .post(format!("http://127.0.0.1:{port}/shihab/capture-batch"))
        .header("X-MHS-Bridge-Token", &token)
        .json(&json!({
            "pageUrl": "https://example.com/downloads",
            "pageTitle": "Downloads",
            "cookies": "a=b",
            "userAgent": "Mozilla/5.0",
            "links": [
                {"url": "https://example.com/one.zip", "text": "one", "fileType": "zip", "referer": ""},
                {"url": "javascript:void(0)", "text": "bad", "fileType": "", "referer": ""},
                {"url": "mailto:test@example.com", "text": "mail", "fileType": "", "referer": ""},
                {"url": "https://example.com/two.mp4", "text": "two", "fileType": "mp4", "referer": ""}
            ]
        }))
        .send()
        .await
        .expect("capture-batch");
    assert_eq!(batch_resp.status().as_u16(), 200);
    let batch_json: Value = batch_resp.json().await.expect("batch json");
    assert_eq!(batch_json["ok"], json!(true));
    assert!(
        batch_json["message"]
            .as_str()
            .unwrap_or("")
            .contains("2 links")
    );

    // 3. POST /shihab/show, /shihab/open-updater, /shihab/toggle, /shihab/start-queue
    let show_resp = client
        .post(format!("http://127.0.0.1:{port}/shihab/show"))
        .header("X-MHS-Bridge-Token", &token)
        .json(&json!({}))
        .send()
        .await
        .expect("show");
    assert_eq!(show_resp.status().as_u16(), 200);

    let upd_resp = client
        .post(format!("http://127.0.0.1:{port}/shihab/open-updater"))
        .header("X-MHS-Bridge-Token", &token)
        .json(&json!({}))
        .send()
        .await
        .expect("open-updater");
    assert_eq!(upd_resp.status().as_u16(), 200);

    let toggle1 = client
        .post(format!("http://127.0.0.1:{port}/shihab/toggle"))
        .header("X-MHS-Bridge-Token", &token)
        .json(&json!({}))
        .send()
        .await
        .expect("toggle 1");
    assert_eq!(toggle1.status().as_u16(), 200);
    let t1_json: Value = toggle1.json().await.unwrap();
    assert_eq!(t1_json["integrationEnabled"], json!(false));

    let toggle2 = client
        .post(format!("http://127.0.0.1:{port}/shihab/toggle"))
        .header("X-MHS-Bridge-Token", &token)
        .json(&json!({}))
        .send()
        .await
        .expect("toggle 2");
    assert_eq!(toggle2.status().as_u16(), 200);
    let t2_json: Value = toggle2.json().await.unwrap();
    assert_eq!(t2_json["integrationEnabled"], json!(true));

    let sq_resp = client
        .post(format!("http://127.0.0.1:{port}/shihab/start-queue"))
        .header("X-MHS-Bridge-Token", &token)
        .json(&json!({}))
        .send()
        .await
        .expect("start-queue");
    assert_eq!(sq_resp.status().as_u16(), 200);

    // Confirm show, open-updater, and toggle emitted typed UiEvents.
    let mut saw_show = false;
    let mut saw_updater = false;
    let mut saw_toggle_false = false;
    while let Ok(ev) = events_rx.try_recv() {
        match ev {
            UiEvent::ShowMainWindowRequested => saw_show = true,
            UiEvent::OpenUpdaterRequested => saw_updater = true,
            UiEvent::IntegrationToggled { enabled: false } => saw_toggle_false = true,
            _ => {}
        }
    }
    assert!(saw_show && saw_updater && saw_toggle_false);

    // 4. GET /shihab/yt-streams & POST /shihab/video-info
    let yt_ok = client
        .get(format!(
            "http://127.0.0.1:{port}/shihab/yt-streams?videoId=dQw4w9WgXcQ&force=1"
        ))
        .header("X-MHS-Bridge-Token", &token)
        .send()
        .await
        .expect("yt-streams ok");
    assert_eq!(yt_ok.status().as_u16(), 200);
    let yt_json: Value = yt_ok.json().await.unwrap();
    assert_eq!(yt_json["ok"], json!(true));
    assert_eq!(yt_json["streams"].as_array().unwrap().len(), 1);

    let yt_bad = client
        .get(format!(
            "http://127.0.0.1:{port}/shihab/yt-streams?videoId=bad"
        ))
        .header("X-MHS-Bridge-Token", &token)
        .send()
        .await
        .expect("yt-streams bad");
    assert_eq!(yt_bad.status().as_u16(), 400);

    let vi_ok = client
        .post(format!("http://127.0.0.1:{port}/shihab/video-info"))
        .header("X-MHS-Bridge-Token", &token)
        .json(&json!({"url": "https://example.com/watch?v=1", "isPlaylist": true}))
        .send()
        .await
        .expect("video-info ok");
    assert_eq!(vi_ok.status().as_u16(), 200);
    let vi_json: Value = vi_ok.json().await.unwrap();
    assert_eq!(vi_json["isPlaylist"], json!(true));

    let vi_bad = client
        .post(format!("http://127.0.0.1:{port}/shihab/video-info"))
        .header("X-MHS-Bridge-Token", &token)
        .json(&json!({"url": "ftp://example.com/file.mp4"}))
        .send()
        .await
        .expect("video-info non-http");
    assert_eq!(vi_bad.status().as_u16(), 400);

    // 5. Automation API: /shihab/api/add, /shihab/api/status, /shihab/api/action
    let add_resp = client
        .post(format!("http://127.0.0.1:{port}/shihab/api/add"))
        .header("X-MHS-Bridge-Token", &token)
        .json(&json!({
            "url": "https://example.com/manual.iso",
            "fileName": "manual.iso",
            "saveDir": r"C:\Windows\System32",
            "incognito": true,
            "start": false
        }))
        .send()
        .await
        .expect("api add");
    assert_eq!(add_resp.status().as_u16(), 200);
    let add_json: Value = add_resp.json().await.unwrap();
    assert_eq!(add_json["ok"], json!(true));
    let added_id = add_json["id"].as_str().unwrap().to_string();

    let status_resp = client
        .get(format!(
            "http://127.0.0.1:{port}/shihab/api/status?id={}&limit=1",
            &added_id[..8]
        ))
        .header("X-MHS-Bridge-Token", &token)
        .send()
        .await
        .expect("api status");
    assert_eq!(status_resp.status().as_u16(), 200);
    let status_arr: Value = status_resp.json().await.unwrap();
    let row = &status_arr.as_array().unwrap()[0];
    assert_eq!(row["id"], json!(added_id));
    assert_eq!(row["private"], json!(true));
    assert!(
        !row["saveDir"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("system32")
    );

    // delete + all MUST return 400 Bad Request
    let del_all = client
        .post(format!("http://127.0.0.1:{port}/shihab/api/action"))
        .header("X-MHS-Bridge-Token", &token)
        .json(&json!({"action": "delete", "id": "all"}))
        .send()
        .await
        .expect("delete all");
    assert_eq!(del_all.status().as_u16(), 400);
    let del_all_json: Value = del_all.json().await.unwrap();
    assert_eq!(del_all_json["ok"], json!(false));

    // Short prefix (< 6 chars) rejected; >= 6 char prefix accepted
    let short_act = client
        .post(format!("http://127.0.0.1:{port}/shihab/api/action"))
        .header("X-MHS-Bridge-Token", &token)
        .json(&json!({"action": "pause", "id": &added_id[..4]}))
        .send()
        .await
        .expect("short prefix");
    assert_eq!(short_act.status().as_u16(), 400);

    let pause_act = client
        .post(format!("http://127.0.0.1:{port}/shihab/api/action"))
        .header("X-MHS-Bridge-Token", &token)
        .json(&json!({"action": "pause", "id": &added_id[..8]}))
        .send()
        .await
        .expect("pause prefix");
    assert_eq!(pause_act.status().as_u16(), 200);

    let remove_act = client
        .post(format!("http://127.0.0.1:{port}/shihab/api/action"))
        .header("X-MHS-Bridge-Token", &token)
        .json(&json!({"action": "remove", "id": &added_id}))
        .send()
        .await
        .expect("remove exact");
    assert_eq!(remove_act.status().as_u16(), 200);

    // Disable Automation API -> /shihab/api/* returns 403
    let mut cfg = (*kernel.config_snapshot()).clone();
    cfg.automation_api_enabled = false;
    kernel.update_config(cfg).expect("disable automation api");

    for (method, path, body) in [
        (Method::GET, "/shihab/api/status", None),
        (
            Method::POST,
            "/shihab/api/add",
            Some(json!({"url":"https://example.com/z.bin"})),
        ),
        (
            Method::POST,
            "/shihab/api/action",
            Some(json!({"action":"pause","id":"all"})),
        ),
    ] {
        let mut req = client
            .request(method, format!("http://127.0.0.1:{port}{path}"))
            .header("X-MHS-Bridge-Token", &token);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.expect("disabled api request");
        assert_eq!(resp.status().as_u16(), 403);
    }

    // 6. POST /shihab/exit -> 200 + ShutdownRequested + on_exit hook
    let exit_resp = client
        .post(format!("http://127.0.0.1:{port}/shihab/exit"))
        .header("X-MHS-Bridge-Token", &token)
        .json(&json!({}))
        .send()
        .await
        .expect("exit");
    assert_eq!(exit_resp.status().as_u16(), 200);
    let exit_json: Value = exit_resp.json().await.unwrap();
    assert_eq!(exit_json["ok"], json!(true));

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_shutdown = false;
    while Instant::now() < deadline {
        while let Ok(ev) = events_rx.try_recv() {
            if matches!(ev, UiEvent::ShutdownRequested) {
                saw_shutdown = true;
            }
        }
        if saw_shutdown && exit_hook_hit.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        saw_shutdown,
        "POST /shihab/exit must emit ShutdownRequested"
    );
    assert!(
        exit_hook_hit.load(Ordering::SeqCst),
        "POST /shihab/exit must invoke on_exit hook"
    );

    handle.shutdown_wait().await;
}

// ---------------------------------------------------------------------------
// Golden Suite D.2 — Notify Relay Wakeup (< 5 ms), Chunk, Done & 410 Gone
// ---------------------------------------------------------------------------

#[tokio::test]
async fn d2_relay_notify_wakeup_chunk_done_and_410_gone() {
    let tmp = TempDir::new().expect("tempdir");
    let (store, kernel) = make_test_kernel(&tmp);

    let handle = start_isolated_bridge(
        kernel.clone(),
        BridgeServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            ..Default::default()
        },
    )
    .await;
    let port = handle.port();
    let token = store.load_or_create_bridge_token().expect("token");
    let client = make_http_client();

    let target_path = tmp.path().join("relayed_video.bin");
    let relay_hub = kernel.relay_hub().clone();

    // Start long-poll BEFORE enqueuing the relay job.
    let poll_client = client.clone();
    let poll_token = token.clone();
    let poll_task = tokio::spawn(async move {
        let resp = poll_client
            .get(format!(
                "http://127.0.0.1:{port}/shihab/relay-jobs?wait=5000"
            ))
            .header("X-MHS-Bridge-Token", &poll_token)
            .send()
            .await
            .expect("long poll");
        assert_eq!(resp.status().as_u16(), 200);
        resp.json::<Value>().await.expect("relay-jobs json")
    });

    // Give the long-poll request 50ms to park on `tokio::sync::Notify`.
    tokio::time::sleep(Duration::from_millis(50)).await;

    let enqueued_at = Instant::now();
    let job_cancel = CancellationToken::new();
    let relay_hub_run = relay_hub.clone();
    let target_clone = target_path.clone();
    let dl_cancel = job_cancel.clone();
    let dl_task = tokio::spawn(async move {
        relay_hub_run
            .execute_relay_download(
                mhs_engine::RelayJobRequest {
                    url: "https://cdn.example.com/stream.mp4".to_string(),
                    source_tab_id: 7,
                    referer: "https://example.com/".to_string(),
                    origin: "https://example.com".to_string(),
                    omit_cookies: false,
                    expected_total_bytes: 11,
                },
                &target_clone,
                false,
                dl_cancel,
                None,
            )
            .await
    });

    let poll_reply = tokio::time::timeout(Duration::from_secs(2), poll_task)
        .await
        .expect("poll wakeup timeout")
        .expect("poll join");
    let wakeup_elapsed = enqueued_at.elapsed();
    assert!(
        wakeup_elapsed < Duration::from_millis(50),
        "Notify wakeup took {wakeup_elapsed:?} (expected < 5 ms steady-state, < 50 ms worst-case)"
    );

    assert_eq!(poll_reply["ok"], json!(true));
    let jobs = poll_reply["jobs"].as_array().expect("jobs array");
    assert_eq!(jobs.len(), 1);
    let job = &jobs[0];
    let job_id = job["jobId"].as_str().expect("jobId").to_string();
    assert_eq!(job["tabId"], json!(7));
    assert_eq!(job["url"], json!("https://cdn.example.com/stream.mp4"));
    assert_eq!(job["referrer"], json!("https://example.com/"));
    assert_eq!(job["origin"], json!("https://example.com"));
    assert_eq!(job["omitCookies"], json!(false));
    assert_eq!(job["totalBytes"], json!(11));

    // Upload chunk 1 & chunk 2, then /shihab/relay-done?ok=1
    let c1 = client
        .post(format!(
            "http://127.0.0.1:{port}/shihab/relay-chunk?jobId={job_id}&offset=0&total=11"
        ))
        .header("X-MHS-Bridge-Token", &token)
        .body("hello ")
        .send()
        .await
        .expect("chunk 1");
    assert_eq!(c1.status().as_u16(), 200);

    let c2 = client
        .post(format!(
            "http://127.0.0.1:{port}/shihab/relay-chunk?jobId={job_id}&offset=6&total=11"
        ))
        .header("X-MHS-Bridge-Token", &token)
        .body("world")
        .send()
        .await
        .expect("chunk 2");
    assert_eq!(c2.status().as_u16(), 200);

    let done = client
        .post(format!(
            "http://127.0.0.1:{port}/shihab/relay-done?jobId={job_id}&ok=1"
        ))
        .header("X-MHS-Bridge-Token", &token)
        .json(&json!({}))
        .send()
        .await
        .expect("relay-done");
    assert_eq!(done.status().as_u16(), 200);

    let written_bytes = dl_task
        .await
        .expect("dl join")
        .expect("execute_relay_download ok");
    assert_eq!(written_bytes, 11);
    assert_eq!(std::fs::read(&target_path).unwrap(), b"hello world");

    // Cancelled / unknown relay job returns 410 Gone
    let gone = client
        .post(format!(
            "http://127.0.0.1:{port}/shihab/relay-chunk?jobId={job_id}&offset=0&total=11"
        ))
        .header("X-MHS-Bridge-Token", &token)
        .body("late")
        .send()
        .await
        .expect("late chunk");
    assert_eq!(gone.status().as_u16(), 410);
    let gone_json: Value = gone.json().await.unwrap();
    assert_eq!(gone_json["ok"], json!(false));
    assert_eq!(gone_json["message"], json!("cancelled"));

    handle.shutdown_wait().await;
}

#[tokio::test]
async fn sec04_concurrent_connection_semaphore_caps_at_32() {
    let tmp = TempDir::new().expect("tempdir");
    let (store, kernel) = make_test_kernel(&tmp);

    let handle = start_isolated_bridge(
        kernel.clone(),
        BridgeServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            ..Default::default()
        },
    )
    .await;
    let port = handle.port();
    let token = store.load_or_create_bridge_token().expect("token");

    // Hold 32 active connections via long-poll GET /shihab/relay-jobs?wait=3000.
    let mut conns = Vec::with_capacity(MAX_CONCURRENT_BRIDGE_CONNECTIONS);
    for _ in 0..MAX_CONCURRENT_BRIDGE_CONNECTIONS {
        let mut s = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port)))
            .await
            .expect("connect slot");
        let req = format!(
            "GET /shihab/relay-jobs?wait=3000 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-MHS-Bridge-Token: {token}\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        conns.push(s);
    }

    // Wait briefly until all 32 accepts have acquired their semaphore permits.
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 33rd connection should be closed immediately by the connection gate without hanging.
    let mut extra = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port)))
        .await
        .expect("connect 33rd");
    let req33 =
        format!("GET /shihab/ping HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    let _ = extra.write_all(req33.as_bytes()).await;
    let mut buf = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_millis(500), extra.read(&mut buf))
        .await
        .expect("33rd connection must not hang waiting for a slot")
        .unwrap_or(0);
    assert_eq!(n, 0, "33rd connection beyond 32 max must be closed");

    drop(conns);
    handle.shutdown_wait().await;
}

// ---------------------------------------------------------------------------
// Golden Suite D.3 & SEC-05 — Native Messaging Host Framing, Actions & Mutex
// ---------------------------------------------------------------------------

#[tokio::test]
async fn d3_sec05_native_messaging_framing_actions_autolaunch_and_installer_mutex() {
    static MUTEX_TEST_GATE: Mutex<()> = Mutex::new(());

    let tmp = TempDir::new().expect("tempdir");
    let (store, kernel) = make_test_kernel(&tmp);

    // 1. Framing boundary tests (0-byte, >16 MiB, clean EOF, truncated <4B header, truncated payload)
    let mut opts_offline = NativeHostOptions::new(49999, Some(store.base_dir().to_path_buf()));
    opts_offline.store = Some(store.clone());
    opts_offline.is_installer_active = Some(Arc::new(|| false));
    opts_offline.is_instance_active = Some(Arc::new(|_| false));

    // Clean EOF -> Ok(0), 0 output bytes
    let mut out_eof = Vec::new();
    let code_eof = run_native_messaging_loop_with_io(
        Cursor::new(Vec::<u8>::new()),
        &mut out_eof,
        &opts_offline,
    )
    .expect("eof");
    assert_eq!(code_eof, 0);
    assert!(out_eof.is_empty());

    // Truncated <4B header -> Ok(1), 0 output bytes
    let mut out_trunc_hdr = Vec::new();
    let code_trunc_hdr = run_native_messaging_loop_with_io(
        Cursor::new(vec![1u8, 0u8]),
        &mut out_trunc_hdr,
        &opts_offline,
    )
    .expect("trunc hdr");
    assert_eq!(code_trunc_hdr, 1);
    assert!(out_trunc_hdr.is_empty());

    // Zero-length frame -> clean break Ok(0), 0 output bytes
    let mut out_zero = Vec::new();
    let code_zero = run_native_messaging_loop_with_io(
        Cursor::new(0u32.to_le_bytes()),
        &mut out_zero,
        &opts_offline,
    )
    .expect("zero frame");
    assert_eq!(code_zero, 0);
    assert!(out_zero.is_empty());

    // Oversized (> 16 MiB) frame -> clean break Ok(0), 0 output bytes
    let oversized_len = u32::try_from(MAX_NATIVE_MESSAGE_BYTES + 1).unwrap();
    let mut out_big = Vec::new();
    let code_big = run_native_messaging_loop_with_io(
        Cursor::new(oversized_len.to_le_bytes()),
        &mut out_big,
        &opts_offline,
    )
    .expect("oversized frame");
    assert_eq!(code_big, 0);
    assert!(out_big.is_empty());

    // Truncated payload -> clean break Ok(0), 0 output bytes
    let mut trunc_payload = Vec::new();
    trunc_payload.extend_from_slice(&20u32.to_le_bytes());
    trunc_payload.extend_from_slice(b"{\"act");
    let mut out_trunc_payload = Vec::new();
    let code_trunc_payload = run_native_messaging_loop_with_io(
        Cursor::new(trunc_payload),
        &mut out_trunc_payload,
        &opts_offline,
    )
    .expect("trunc payload");
    assert_eq!(code_trunc_payload, 0);
    assert!(out_trunc_payload.is_empty());

    // 2. Start live Bridge server and test all framed Native Messaging actions
    let yt_force_flags = Arc::new(Mutex::new(Vec::<bool>::new()));
    let yt_force_flags_ref = yt_force_flags.clone();
    let hooks = BridgeHooks {
        yt_streams_resolver: Some(Arc::new(move |video_id, _visitor, force| {
            let flags = yt_force_flags_ref.clone();
            Box::pin(async move {
                flags.lock().unwrap().push(force);
                YouTubeStreamsReply {
                    ok: true,
                    video_id,
                    title: "Native YT".to_string(),
                    duration_sec: 42,
                    client_used: "VISIONOS".to_string(),
                    error: String::new(),
                    streams: vec![YouTubeResolvedStream {
                        itag: 18,
                        url: "https://cdn.example.com/native.mp4".to_string(),
                        ..Default::default()
                    }],
                }
            })
        })),
        ..Default::default()
    };
    let handle = start_isolated_bridge(
        kernel.clone(),
        BridgeServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            hooks,
            ..Default::default()
        },
    )
    .await;
    let port = handle.port();

    let launch_count = Arc::new(AtomicUsize::new(0));
    let launch_count_ref = launch_count.clone();
    let mut opts_live = NativeHostOptions::new(port, Some(store.base_dir().to_path_buf()));
    opts_live.store = Some(store.clone());
    opts_live.is_installer_active = Some(Arc::new(|| false));
    opts_live.is_instance_active = Some(Arc::new(|_| true));
    opts_live.launch_app = Some(Arc::new(move |_| {
        launch_count_ref.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }));

    let mut stdin_bytes = Vec::new();
    stdin_bytes.extend_from_slice(&encode_native_frame(r#"{"action":"get-bridge-token"}"#));
    stdin_bytes.extend_from_slice(&encode_native_frame(r#"{"action":"ping"}"#));
    stdin_bytes.extend_from_slice(&encode_native_frame(
        r#"{"action":"yt-streams","videoId":"dQw4w9WgXcQ","visitorData":"abc"}"#,
    ));
    stdin_bytes.extend_from_slice(&encode_native_frame(
        r#"{"action":"yt-streams","videoId":"dQw4w9WgXcQ","visitorData":"abc","force":true}"#,
    ));
    stdin_bytes.extend_from_slice(&encode_native_frame(
        r#"{"action":"capture","capture":{"url":"https://example.com/native.zip","fileName":"native.zip","addToQueueOnly":true}}"#,
    ));
    stdin_bytes.extend_from_slice(&encode_native_frame(
        r#"{"action":"capture-batch","batch":{"pageUrl":"https://example.com","pageTitle":"P","cookies":"","userAgent":"UA","links":[{"url":"https://example.com/b1.bin","text":"b1","fileType":"bin","referer":""}]}}"#,
    ));
    stdin_bytes.extend_from_slice(&encode_native_frame(r#"{"action":"show"}"#));
    stdin_bytes.extend_from_slice(&encode_native_frame(r#"{"action":"open-updater"}"#));
    stdin_bytes.extend_from_slice(&encode_native_frame(r#"{"action":"toggle"}"#));
    stdin_bytes.extend_from_slice(&encode_native_frame(r#"{"action":"start-queue"}"#));

    let mut stdout_bytes = Vec::new();
    let exit_code = tokio::task::spawn_blocking(move || {
        run_native_messaging_loop_with_io(Cursor::new(stdin_bytes), &mut stdout_bytes, &opts_live)
            .map(|c| (c, stdout_bytes))
    })
    .await
    .expect("spawn_blocking join")
    .expect("native loop");
    assert_eq!(exit_code.0, 0);
    let replies = decode_native_frames(&exit_code.1);
    assert_eq!(replies.len(), 10);
    assert_eq!(replies[0]["ok"], json!(true));
    assert_eq!(replies[0]["port"], json!(port));
    assert_eq!(replies[1]["ok"], json!(true));
    assert_eq!(replies[1]["app"], json!("MHS Download Manager"));
    assert_eq!(replies[2]["ok"], json!(true));
    assert_eq!(replies[2]["streams"].as_array().unwrap().len(), 1);
    assert_eq!(replies[3]["ok"], json!(true));
    assert_eq!(replies[3]["streams"].as_array().unwrap().len(), 1);
    assert_eq!(*yt_force_flags.lock().unwrap(), vec![false, true]);
    assert_eq!(replies[4]["ok"], json!(true));
    assert_eq!(replies[5]["ok"], json!(true));
    assert_eq!(replies[6]["ok"], json!(true));
    assert_eq!(replies[7]["ok"], json!(true));
    assert_eq!(replies[8]["ok"], json!(true));
    assert_eq!(replies[8]["integrationEnabled"], json!(false));
    assert_eq!(replies[9]["ok"], json!(true));
    assert_eq!(launch_count.load(Ordering::SeqCst), 0);

    // Also test native "exit" action
    let mut exit_opts = NativeHostOptions::new(port, Some(store.base_dir().to_path_buf()));
    exit_opts.store = Some(store.clone());
    exit_opts.is_installer_active = Some(Arc::new(|| false));
    let exit_reply_raw = tokio::task::spawn_blocking(move || {
        handle_native_frame(r#"{"action":"exit"}"#, &exit_opts)
    })
    .await
    .unwrap();
    let exit_reply: Value = serde_json::from_str(&exit_reply_raw).unwrap();
    assert_eq!(exit_reply["ok"], json!(true));

    handle.shutdown_wait().await;

    // 3. Auto-launch path when bridge is offline -> detached launcher starts bridge -> capture succeeds!
    let tmp_launch = TempDir::new().expect("tempdir launch");
    let (launch_store, launch_kernel) = make_test_kernel(&tmp_launch);
    // Reserve an unused port briefly to get a free port number.
    let free_port = {
        let l = StdTcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let rt_handle = tokio::runtime::Handle::current();
    let launched_flag = Arc::new(AtomicBool::new(false));
    let launched_flag_ref = launched_flag.clone();
    let launched_server_slot: Arc<Mutex<Option<BridgeServerHandle>>> = Arc::new(Mutex::new(None));
    let launched_server_slot_ref = launched_server_slot.clone();

    let mut auto_opts =
        NativeHostOptions::new(free_port, Some(launch_store.base_dir().to_path_buf()));
    auto_opts.store = Some(launch_store.clone());
    auto_opts.is_installer_active = Some(Arc::new(|| false));
    auto_opts.is_instance_active = Some(Arc::new(|_| false));
    auto_opts.launch_poll_timeout = Duration::from_secs(3);
    auto_opts.launch_poll_interval = Duration::from_millis(40);
    auto_opts.launch_app = Some(Arc::new(move |p| {
        launched_flag_ref.store(true, Ordering::SeqCst);
        let k = launch_kernel.clone();
        let slot = launched_server_slot_ref.clone();
        rt_handle.spawn(async move {
            let srv = start_isolated_bridge(
                k,
                BridgeServerOptions {
                    bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), p),
                    ..Default::default()
                },
            )
            .await;
            *slot.lock().unwrap() = Some(srv);
        });
        Ok(())
    }));

    // Passive ping & yt-streams MUST NOT auto-launch
    let auto_opts_ping = auto_opts.clone();
    let passive_ping = tokio::task::spawn_blocking(move || {
        handle_native_frame(r#"{"action":"ping"}"#, &auto_opts_ping)
    })
    .await
    .unwrap();
    let passive_ping_val: Value = serde_json::from_str(&passive_ping).unwrap();
    assert_eq!(passive_ping_val["ok"], json!(false));
    assert!(
        !launched_flag.load(Ordering::SeqCst),
        "ping must NOT launch app"
    );

    let auto_opts_yt = auto_opts.clone();
    let passive_yt = tokio::task::spawn_blocking(move || {
        handle_native_frame(
            r#"{"action":"yt-streams","videoId":"dQw4w9WgXcQ"}"#,
            &auto_opts_yt,
        )
    })
    .await
    .unwrap();
    let passive_yt_val: Value = serde_json::from_str(&passive_yt).unwrap();
    assert_eq!(passive_yt_val["ok"], json!(false));
    assert!(
        !launched_flag.load(Ordering::SeqCst),
        "yt-streams must NOT launch app"
    );

    // Capture triggers launch, waits for /shihab/ping, and completes capture
    let cap_reply_raw = tokio::task::spawn_blocking(move || {
        handle_native_frame(
            r#"{"action":"capture","capture":{"url":"https://example.com/launched.zip","addToQueueOnly":true}}"#,
            &auto_opts,
        )
    })
    .await
    .unwrap();
    let cap_reply: Value = serde_json::from_str(&cap_reply_raw).unwrap();
    assert_eq!(cap_reply["ok"], json!(true));
    assert!(launched_flag.load(Ordering::SeqCst));
    let spawned_srv = launched_server_slot.lock().unwrap().take();
    if let Some(s) = spawned_srv {
        s.shutdown_wait().await;
    }

    // 4. Real Win32 InstallerActive mutex refusal (SEC-05)
    let launch_when_updating = Arc::new(AtomicBool::new(false));
    let launch_when_updating_ref = launch_when_updating.clone();
    let mut mut_opts =
        NativeHostOptions::new(free_port, Some(launch_store.base_dir().to_path_buf()));
    mut_opts.store = Some(launch_store.clone());
    // Leave `is_installer_active` as None so it uses real `mhs_win32::is_installer_mutex_active()`!
    mut_opts.launch_app = Some(Arc::new(move |_| {
        launch_when_updating_ref.store(true, Ordering::SeqCst);
        Ok(())
    }));

    let (tok_while_upd_raw, upd_refusal_raw) = tokio::task::spawn_blocking(move || {
        let _gate = MUTEX_TEST_GATE.lock().unwrap();
        let installer_guard = acquire_installer_mutex()
            .expect("acquire_installer_mutex")
            .expect("Local\\ShihabMehediIDM_InstallerActive must be free during test");

        // get-bridge-token STILL works even while installer mutex is active
        let tok_raw = handle_native_frame(r#"{"action":"get-bridge-token"}"#, &mut_opts);

        // capture / show MUST refuse with exact updating message and never invoke launcher
        let cap_raw = handle_native_frame(
            r#"{"action":"capture","capture":{"url":"https://example.com/blocked.zip"}}"#,
            &mut_opts,
        );

        drop(installer_guard);
        (tok_raw, cap_raw)
    })
    .await
    .unwrap();

    let tok_while_upd: Value = serde_json::from_str(&tok_while_upd_raw).unwrap();
    assert_eq!(tok_while_upd["ok"], json!(true));

    let upd_refusal: Value = serde_json::from_str(&upd_refusal_raw).unwrap();
    assert_eq!(upd_refusal["ok"], json!(false));
    assert_eq!(upd_refusal["message"], json!(INSTALLER_UPDATING_MESSAGE));
    assert!(
        !launch_when_updating.load(Ordering::SeqCst),
        "InstallerActive mutex must prevent launching mdm.exe"
    );
}

#[tokio::test]
async fn d1_bridge_bind_retries_until_previous_listener_releases_port() {
    let tmp = TempDir::new().expect("tempdir");
    let (_, kernel) = make_test_kernel(&tmp);

    let occupying = StdTcpListener::bind("127.0.0.1:0").expect("bind occupying listener");
    let port = occupying.local_addr().unwrap().port();

    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        drop(occupying);
    });

    let handle = start_isolated_bridge(
        kernel,
        BridgeServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            max_bind_retries: 15,
            bind_retry_delay: Duration::from_millis(30),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(handle.port(), port);
    handle.shutdown_wait().await;
}

// ---------------------------------------------------------------------------
// Round 1 Security & Framing Regressions (Bridge Timeouts + Native HTTP Client)
// ---------------------------------------------------------------------------

async fn assert_33rd_bridge_slot_rejected(port: u16) {
    let mut extra = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port)))
        .await
        .expect("connect 33rd");
    let req33 =
        format!("GET /shihab/ping HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    let _ = extra.write_all(req33.as_bytes()).await;
    let mut buf = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_millis(500), extra.read(&mut buf))
        .await
        .expect("33rd connection must not hang waiting for a slot")
        .unwrap_or(0);
    assert_eq!(n, 0, "33rd connection beyond 32 max must be closed");
}

#[tokio::test]
async fn round1_bridge_stalled_body_408_and_stalled_read_write_timeout_free_slots() {
    let tmp = TempDir::new().expect("tempdir");
    let (store, kernel) = make_test_kernel(&tmp);
    let token = store.load_or_create_bridge_token().expect("bridge token");

    let handle = start_isolated_bridge(
        kernel,
        BridgeServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            body_read_timeout: Duration::from_millis(160),
            write_timeout: Duration::from_millis(160),
            ..Default::default()
        },
    )
    .await;
    let port = handle.port();
    let client = reqwest::Client::builder()
        .no_proxy()
        .pool_max_idle_per_host(0)
        .timeout(Duration::from_secs(10))
        .build()
        .expect("no-pool reqwest client");

    // 0. Idle Notify long-poll (> write_timeout & body_read_timeout) MUST NOT prematurely time out.
    let long_poll_resp = client
        .get(format!(
            "http://127.0.0.1:{port}/shihab/relay-jobs?wait=420"
        ))
        .header("X-MHS-Bridge-Token", &token)
        .send()
        .await
        .expect("idle long-poll request");
    assert_eq!(long_poll_resp.status().as_u16(), 200);
    let lp_json: Value = long_poll_resp.json().await.expect("long-poll json");
    assert_eq!(lp_json["jobs"], json!([]));

    // Hold 31 active slots via idle long-poll requests.
    let mut held_slots = Vec::with_capacity(MAX_CONCURRENT_BRIDGE_CONNECTIONS - 1);
    for _ in 0..(MAX_CONCURRENT_BRIDGE_CONNECTIONS - 1) {
        let mut s = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port)))
            .await
            .expect("connect held slot");
        let req = format!(
            "GET /shihab/relay-jobs?wait=25000 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-MHS-Bridge-Token: {token}\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        held_slots.push(s);
    }
    tokio::time::sleep(Duration::from_millis(60)).await;

    // 1. Stalled POST /shihab/capture body after headers on slot 32 -> 408 + slot immediately freed.
    let mut stalled_body = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port)))
        .await
        .expect("connect stalled body client");
    let partial_req = format!(
        "POST /shihab/capture HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-MHS-Bridge-Token: {token}\r\nContent-Type: application/json\r\nContent-Length: 256\r\n\r\n{{\"url\":\"https://example.com"
    );
    stalled_body
        .write_all(partial_req.as_bytes())
        .await
        .expect("write partial POST");
    stalled_body.flush().await.unwrap();

    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_33rd_bridge_slot_rejected(port).await;

    let (status_408, head_408, body_408) = read_raw_http_response(&mut stalled_body).await;
    assert_eq!(status_408, 408);
    assert!(
        head_408.to_ascii_lowercase().contains("connection: close"),
        "408 response must include Connection: close, got:\n{head_408}"
    );
    let json_408: Value = serde_json::from_slice(&body_408).expect("408 JSON");
    assert_eq!(json_408["ok"], json!(false));
    assert_eq!(json_408["message"], json!("Request body read timed out"));

    // Wait briefly for connection teardown and verify slot 32 is free even while stalled_body stays in scope.
    let ping_after_408 = client
        .get(format!("http://127.0.0.1:{port}/shihab/ping"))
        .header("Connection", "close")
        .send()
        .await
        .expect("ping after 408 must succeed once slot is freed");
    assert_eq!(ping_after_408.status().as_u16(), 200);
    let _ = ping_after_408.text().await;
    drop(stalled_body);
    tokio::time::sleep(Duration::from_millis(50)).await;

    // 2. Stalled-read pipelined client hits write_timeout, disconnects, and frees slot 32.
    let stalled_reader = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port)))
        .await
        .expect("connect stalled reader");
    let _ = SockRef::from(&stalled_reader).set_recv_buffer_size(1024);
    let (held_read_half, mut write_half) = stalled_reader.into_split();

    let writer_cancel = CancellationToken::new();
    let writer_cancel_ref = writer_cancel.clone();
    let pipelined_batch =
        format!("GET /shihab/ping HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").repeat(200);
    let writer_task = tokio::spawn(async move {
        for _ in 0..80 {
            tokio::select! {
                biased;
                _ = writer_cancel_ref.cancelled() => return,
                res = write_half.write_all(pipelined_batch.as_bytes()) => {
                    if res.is_err() {
                        return;
                    }
                }
            }
        }
        writer_cancel_ref.cancelled().await;
    });

    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_33rd_bridge_slot_rejected(port).await;

    // Wait past write_timeout (160ms): server must disconnect stalled_reader and free slot 32.
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut recovered = false;
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(40)).await;
        if let Ok(resp) = client
            .get(format!("http://127.0.0.1:{port}/shihab/ping"))
            .send()
            .await
            && resp.status().as_u16() == 200
        {
            recovered = true;
            break;
        }
    }
    assert!(
        recovered,
        "stalled-read connection must hit write_timeout, disconnect, and free its semaphore slot"
    );

    writer_cancel.cancel();
    let _ = writer_task.await;
    drop(held_read_half);
    drop(held_slots);
    handle.shutdown_wait().await;
}

async fn spawn_mock_http_once(chunks: Vec<Vec<u8>>) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock listener");
    let port = listener.local_addr().unwrap().port();
    let server_task = tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut req_buf = [0u8; 2048];
            let _ = tokio::time::timeout(Duration::from_secs(2), sock.read(&mut req_buf)).await;
            for piece in chunks {
                if sock.write_all(&piece).await.is_err() {
                    break;
                }
                let _ = sock.flush().await;
            }
            let _ = sock.shutdown().await;
        }
    });
    (port, server_task)
}

async fn run_native_ping_against_mock(store: Arc<StateStore>, chunks: Vec<Vec<u8>>) -> Value {
    let (port, server_task) = spawn_mock_http_once(chunks).await;
    let mut opts = NativeHostOptions::new(port, Some(store.base_dir().to_path_buf()));
    opts.store = Some(store);

    let stdin_bytes = encode_native_frame(r#"{"action":"ping"}"#);
    let (exit_code, stdout_bytes) = tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        let code = run_native_messaging_loop_with_io(Cursor::new(stdin_bytes), &mut out, &opts)
            .expect("native loop");
        (code, out)
    })
    .await
    .expect("spawn_blocking join");
    let _ = server_task.await;

    assert_eq!(exit_code, 0);
    let mut frames = decode_native_frames(&stdout_bytes);
    assert_eq!(frames.len(), 1);
    frames.pop().unwrap()
}

#[tokio::test]
async fn round1_native_host_strict_chunked_trailers_and_truncation_oversize_rejections() {
    let tmp = TempDir::new().expect("tempdir");
    let (store, _kernel) = make_test_kernel(&tmp);

    // 1. Valid multi-chunk Transfer-Encoding: chunked with extensions, split header CRLFCRLF, and trailers
    let p1 = b"{\"ok\":true,\"app\":\"";
    let p2 = b"MHS Download Manager\",\"port\":45779}";
    let chunked_ok_resp = vec![
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Type: application/json\r\n\r"
            .to_vec(),
        format!(
            "\n{:x};ext=1\r\n{}\r\n{:x};foo=bar\r\n{}\r\n0;end=yes\r\nX-Checksum: 1234abcd\r\nX-Trailer: ok\r\n\r\n",
            p1.len(),
            std::str::from_utf8(p1).unwrap(),
            p2.len(),
            std::str::from_utf8(p2).unwrap(),
        )
        .into_bytes(),
    ];
    let ok_reply = run_native_ping_against_mock(store.clone(), chunked_ok_resp).await;
    assert_eq!(ok_reply["ok"], json!(true));
    assert_eq!(ok_reply["app"], json!("MHS Download Manager"));
    assert_eq!(ok_reply["port"], json!(45779));

    // 1b. Valid Transfer-Encoding: chunked with empty trailer section (0\r\n\r\n)
    let empty_trailer_body = br#"{"ok":true,"app":"MHS Download Manager"}"#;
    let empty_trailer_resp = vec![
        format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
            empty_trailer_body.len(),
            std::str::from_utf8(empty_trailer_body).unwrap(),
        )
        .into_bytes(),
    ];
    let empty_trailer_ok = run_native_ping_against_mock(store.clone(), empty_trailer_resp).await;
    assert_eq!(empty_trailer_ok["ok"], json!(true));

    // 2. Truncated Content-Length response MUST fail closed (never forwarding partial JSON)
    let truncated_cl = vec![
        b"HTTP/1.1 200 OK\r\nContent-Length: 48\r\n\r\n{\"ok\":true,\"app\":\"partial".to_vec(),
    ];
    let cl_err = run_native_ping_against_mock(store.clone(), truncated_cl).await;
    assert_eq!(cl_err["ok"], json!(false));
    assert!(
        cl_err["message"]
            .as_str()
            .unwrap_or("")
            .contains("truncated"),
        "expected truncated error message, got {cl_err}"
    );

    // 3a. Unterminated chunked stream (missing 0\r\n\r\n) MUST fail closed
    let valid_part = br#"{"ok":true,"app":"partial"}"#;
    let unterminated_chunked = vec![
        format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
            valid_part.len(),
            std::str::from_utf8(valid_part).unwrap(),
        )
        .into_bytes(),
    ];
    let chunk_trunc_err = run_native_ping_against_mock(store.clone(), unterminated_chunked).await;
    assert_eq!(chunk_trunc_err["ok"], json!(false));
    assert!(
        chunk_trunc_err["message"]
            .as_str()
            .unwrap_or("")
            .contains("truncated chunked"),
        "expected truncated chunked error, got {chunk_trunc_err}"
    );

    // 3b. Missing trailing CRLF after data chunk payload MUST fail closed
    let missing_crlf_chunk = vec![
        format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}0\r\n\r\n",
            valid_part.len(),
            std::str::from_utf8(valid_part).unwrap(),
        )
        .into_bytes(),
    ];
    let crlf_err = run_native_ping_against_mock(store.clone(), missing_crlf_chunk).await;
    assert_eq!(crlf_err["ok"], json!(false));
    assert!(
        crlf_err["message"]
            .as_str()
            .unwrap_or("")
            .contains("missing CRLF"),
        "expected missing CRLF error, got {crlf_err}"
    );

    // 3c. Unterminated chunked trailer block (missing final \r\n) MUST fail closed
    let truncated_trailer = vec![
        format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n0\r\nX-Incomplete: 1\r\n",
            valid_part.len(),
            std::str::from_utf8(valid_part).unwrap(),
        )
        .into_bytes(),
    ];
    let trailer_err = run_native_ping_against_mock(store.clone(), truncated_trailer).await;
    assert_eq!(trailer_err["ok"], json!(false));
    assert!(
        trailer_err["message"]
            .as_str()
            .unwrap_or("")
            .contains("truncated chunked"),
        "expected truncated trailer rejection, got {trailer_err}"
    );

    // 4a. Oversized > 64 KiB response headers rejected
    let oversized_hdr = format!(
        "HTTP/1.1 200 OK\r\nX-Pad: {}\r\n\r\n{{\"ok\":true}}",
        "A".repeat(66 * 1024)
    );
    let hdr_err =
        run_native_ping_against_mock(store.clone(), vec![oversized_hdr.into_bytes()]).await;
    assert_eq!(hdr_err["ok"], json!(false));
    assert!(
        hdr_err["message"].as_str().unwrap_or("").contains("64 KiB"),
        "expected 64 KiB header error, got {hdr_err}"
    );

    // 4b. Oversized > 4 MiB Content-Length rejected immediately at header parse time
    let oversized_cl = b"HTTP/1.1 200 OK\r\nContent-Length: 4194305\r\n\r\n{\"ok\":true}".to_vec();
    let cl_over_err = run_native_ping_against_mock(store.clone(), vec![oversized_cl]).await;
    assert_eq!(cl_over_err["ok"], json!(false));
    assert!(
        cl_over_err["message"]
            .as_str()
            .unwrap_or("")
            .contains("4 MiB"),
        "expected 4 MiB Content-Length error, got {cl_over_err}"
    );

    // 4c. Oversized > 4 MiB streaming response (no Content-Length) rejected
    let mut streaming_chunks = vec![b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec()];
    let one_mib = vec![b' '; 1024 * 1024];
    streaming_chunks.push(one_mib.clone());
    streaming_chunks.push(one_mib.clone());
    streaming_chunks.push(one_mib.clone());
    streaming_chunks.push(one_mib);
    streaming_chunks.push(b"{}".to_vec());
    let stream_over_err = run_native_ping_against_mock(store.clone(), streaming_chunks).await;
    assert_eq!(stream_over_err["ok"], json!(false));
    assert!(
        stream_over_err["message"]
            .as_str()
            .unwrap_or("")
            .contains("4 MiB"),
        "expected 4 MiB streaming error, got {stream_over_err}"
    );

    // 4d. Oversized > 4 MiB Transfer-Encoding: chunked declared chunk length rejected immediately
    let chunked_over =
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n400001\r\n{}".to_vec();
    let chunk_over_err = run_native_ping_against_mock(store, vec![chunked_over]).await;
    assert_eq!(chunk_over_err["ok"], json!(false));
    assert!(
        chunk_over_err["message"]
            .as_str()
            .unwrap_or("")
            .contains("4 MiB"),
        "expected 4 MiB chunked error, got {chunk_over_err}"
    );
}

#[tokio::test]
async fn bridge_capture_hooks_preserve_extension_metadata_and_headless_fallback_remains_intact() {
    use mhs_servers::bridge_http::{batch_capture_to_request, captured_link_to_add_request};

    // 1. GUI mode hooks route /shihab/capture & /shihab/capture-batch through AppKernel dialogs
    let tmp = TempDir::new().expect("temp dir");
    let (_, kernel) = make_test_kernel(&tmp);
    let token = kernel.store().load_or_create_bridge_token().expect("token");
    let mut ev_rx = kernel.subscribe_events();

    let cap_kernel = kernel.clone();
    let batch_kernel = kernel.clone();
    let handle = start_isolated_bridge(
        kernel.clone(),
        BridgeServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            hooks: BridgeHooks {
                on_capture: Some(Arc::new(move |dto| {
                    let req = captured_link_to_add_request(&dto);
                    let _ = cap_kernel.request_browser_capture(req);
                })),
                on_batch_capture: Some(Arc::new(move |dto| {
                    let req = batch_capture_to_request(&dto);
                    batch_kernel.request_browser_batch_capture(req);
                })),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;

    let client = make_http_client();
    let cap_resp = client
        .post(format!("http://127.0.0.1:{}/shihab/capture", handle.port()))
        .header("X-MHS-Bridge-Token", &token)
        .json(&json!({
            "url": "https://rr1---sn-abc.googlevideo.com/videoplayback?itag=137",
            "audioUrl": "https://rr1---sn-abc.googlevideo.com/videoplayback?itag=140",
            "audioSize": 321000,
            "fileName": "yt_1080p.mp4",
            "fileSize": 4560000,
            "mimeType": "video/mp4",
            "tabTitle": "Demo Video",
            "origin": "https://www.youtube.com",
            "omitCookies": false,
            "qualityLabel": "1080p",
            "referrer": "https://www.youtube.com/watch?v=123",
            "cookies": "PREF=xyz",
            "userAgent": "Mozilla/5.0 Test",
            "tabId": 7,
            "incognito": false,
            "postBody": "foo=bar",
            "silentMode": false
        }))
        .send()
        .await
        .expect("POST /shihab/capture");
    assert_eq!(cap_resp.status().as_u16(), 200);
    assert!(
        kernel.snapshot().items.is_empty(),
        "interactive capture with on_capture hook must NOT start downloading until confirmed"
    );

    let mut saw_capture = false;
    while let Ok(ev) = ev_rx.try_recv() {
        if let UiEvent::CaptureDialogRequested(req) = ev {
            assert_eq!(
                req.url,
                "https://rr1---sn-abc.googlevideo.com/videoplayback?itag=137"
            );
            assert_eq!(
                req.audio_url.as_deref(),
                Some("https://rr1---sn-abc.googlevideo.com/videoplayback?itag=140")
            );
            assert_eq!(req.audio_size, Some(321_000));
            assert_eq!(req.file_size, Some(4_560_000));
            assert_eq!(req.mime_type.as_deref(), Some("video/mp4"));
            assert_eq!(req.tab_title.as_deref(), Some("Demo Video"));
            assert_eq!(req.origin.as_deref(), Some("https://www.youtube.com"));
            assert_eq!(req.quality_label.as_deref(), Some("1080p"));
            assert_eq!(
                req.referer.as_deref(),
                Some("https://www.youtube.com/watch?v=123")
            );
            assert_eq!(req.cookies.as_deref(), Some("PREF=xyz"));
            assert_eq!(req.user_agent.as_deref(), Some("Mozilla/5.0 Test"));
            assert_eq!(req.tab_id, 7);
            assert_eq!(req.post_body.as_deref(), Some("foo=bar"));
            saw_capture = true;
        }
    }
    assert!(saw_capture, "expected CaptureDialogRequested from hook");

    let batch_resp = client
        .post(format!(
            "http://127.0.0.1:{}/shihab/capture-batch",
            handle.port()
        ))
        .header("X-MHS-Bridge-Token", &token)
        .json(&json!({
            "pageUrl": "https://example.com/files",
            "pageTitle": "Downloads",
            "cookies": "a=b",
            "userAgent": "TestUA",
            "links": [
                { "url": "https://example.com/a.zip", "text": "Archive A", "fileType": "zip", "referer": "https://example.com" }
            ],
            "startImmediately": false
        }))
        .send()
        .await
        .expect("POST /shihab/capture-batch");
    assert_eq!(batch_resp.status().as_u16(), 200);
    let mut saw_batch = false;
    while let Ok(ev) = ev_rx.try_recv() {
        if let UiEvent::BatchCaptureDialogRequested(batch) = ev {
            assert_eq!(batch.page_title, "Downloads");
            assert_eq!(batch.links.len(), 1);
            saw_batch = true;
        }
    }
    assert!(saw_batch, "expected BatchCaptureDialogRequested from hook");
    handle.shutdown_wait().await;

    // 2. Headless mode (on_capture = None) still calls kernel.add_capture directly
    let tmp_headless = TempDir::new().expect("temp dir headless");
    let (_, headless_kernel) = make_test_kernel(&tmp_headless);
    let h_token = headless_kernel
        .store()
        .load_or_create_bridge_token()
        .expect("headless token");
    let h_srv = start_isolated_bridge(
        headless_kernel.clone(),
        BridgeServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            ..Default::default()
        },
    )
    .await;
    let h_resp = client
        .post(format!("http://127.0.0.1:{}/shihab/capture", h_srv.port()))
        .header("X-MHS-Bridge-Token", &h_token)
        .json(&json!({
            "url": "https://cdn.example.org/headless.zip",
            "addToQueueOnly": true,
            "silentMode": false
        }))
        .send()
        .await
        .expect("headless capture");
    assert_eq!(h_resp.status().as_u16(), 200);
    assert_eq!(headless_kernel.snapshot().items.len(), 1);
    h_srv.shutdown_wait().await;
}

#[tokio::test]
async fn high04_batch_capture_propagates_incognito_flag() {
    use mhs_servers::bridge_http::batch_capture_to_request;

    // 1. Hook mode: incognito=true flows into BatchCaptureDialogRequested
    let tmp = TempDir::new().expect("temp dir");
    let (_, kernel) = make_test_kernel(&tmp);
    let token = kernel.store().load_or_create_bridge_token().expect("token");
    let mut ev_rx = kernel.subscribe_events();

    let batch_kernel = kernel.clone();
    let handle = start_isolated_bridge(
        kernel.clone(),
        BridgeServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            hooks: BridgeHooks {
                on_batch_capture: Some(Arc::new(move |dto| {
                    let req = batch_capture_to_request(&dto);
                    batch_kernel.request_browser_batch_capture(req);
                })),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;

    let client = make_http_client();
    let resp = client
        .post(format!(
            "http://127.0.0.1:{}/shihab/capture-batch",
            handle.port()
        ))
        .header("X-MHS-Bridge-Token", &token)
        .json(&json!({
            "pageUrl": "https://private.example.com/files",
            "pageTitle": "Private Files",
            "cookies": "sid=secret",
            "userAgent": "TestUA",
            "incognito": true,
            "links": [
                { "url": "https://private.example.com/a.zip", "text": "A", "fileType": "zip", "referer": "" }
            ],
            "startImmediately": false
        }))
        .send()
        .await
        .expect("POST /shihab/capture-batch incognito");
    assert_eq!(resp.status().as_u16(), 200);

    let mut saw_incognito_batch = false;
    while let Ok(ev) = ev_rx.try_recv() {
        if let UiEvent::BatchCaptureDialogRequested(batch) = ev {
            assert!(
                batch.incognito,
                "BatchCaptureRequest must preserve incognito=true"
            );
            saw_incognito_batch = true;
        }
    }
    assert!(saw_incognito_batch);
    handle.shutdown_wait().await;

    // 2. Headless mode: incognito=true marks created DownloadItems as is_private_incognito
    let tmp_h = TempDir::new().expect("temp dir headless");
    let (_, headless_kernel) = make_test_kernel(&tmp_h);
    let h_tok = headless_kernel
        .store()
        .load_or_create_bridge_token()
        .expect("headless token");
    let h_srv = start_isolated_bridge(
        headless_kernel.clone(),
        BridgeServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            ..Default::default()
        },
    )
    .await;
    let h_resp = client
        .post(format!(
            "http://127.0.0.1:{}/shihab/capture-batch",
            h_srv.port()
        ))
        .header("X-MHS-Bridge-Token", &h_tok)
        .json(&json!({
            "pageUrl": "https://private.example.com/files",
            "pageTitle": "Private Files",
            "incognito": true,
            "links": [
                { "url": "https://private.example.com/one.zip", "text": "one", "fileType": "zip", "referer": "" },
                { "url": "https://private.example.com/two.zip", "text": "two", "fileType": "zip", "referer": "" }
            ],
            "startImmediately": false
        }))
        .send()
        .await
        .expect("headless batch incognito");
    assert_eq!(h_resp.status().as_u16(), 200);
    let items = headless_kernel.items_snapshot();
    assert_eq!(items.len(), 2);
    assert!(
        items.iter().all(|it| it.is_private_incognito),
        "all headless batch items must inherit incognito=true"
    );
    h_srv.shutdown_wait().await;
}
