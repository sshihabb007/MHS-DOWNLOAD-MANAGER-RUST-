use std::collections::BTreeSet;
use std::io::{BufReader, Cursor};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::{Duration as ChronoDuration, Utc};
use mhs_app::{AddDownloadRequest, AppKernel, CliCommand};
use mhs_core::models::PairedRemoteDevice;
use mhs_net::LoopbackPolicy;
use mhs_servers::bridge_http::{
    BridgeHooks, BridgeServerOptions, start_bridge_server_with_options,
};
use mhs_servers::cli_exec::{CliExecOptions, run_cli_subcommand_with_io};
use mhs_servers::cnl2::{
    Cnl2ServerOptions, MAX_CNL2_BODY_BYTES, MAX_CNL2_LINKS_PER_REQUEST, decrypt_cnl2_payload,
    filter_safe_cnl2_urls, start_cnl2_server_with_options,
};
use mhs_servers::mcp_stdio::{
    MAX_MCP_LINE_CHARS, MCP_PROTOCOL_VERSION, MCP_SERVER_NAME, McpServerOptions, handle_mcp_line,
    mcp_tools_catalog, run_mcp_stdio_server_with_io,
};
use mhs_servers::remote_ui::{
    RemoteUiServerOptions, ensure_fresh_pairing_code, render_qr_matrix, render_qr_unicode,
    sha256_hex_lower, start_remote_ui_server_with_options,
};
use mhs_storage::{SecretsVault, StateStore};
use mhs_win32::is_handle_inheritable;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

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

async fn send_raw_http(port: u16, raw_request: &[u8]) -> (u16, String, Vec<u8>) {
    let mut stream = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port)))
        .await
        .expect("connect loopback");
    stream.write_all(raw_request).await.expect("write raw req");
    stream.flush().await.expect("flush raw req");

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

fn build_minimal_valid_torrent(name: &str) -> Vec<u8> {
    let announce = b"http://tracker.example.com/announce";
    let mut out = Vec::new();
    out.extend_from_slice(b"d8:announce");
    out.extend_from_slice(format!("{}:", announce.len()).as_bytes());
    out.extend_from_slice(announce);
    out.extend_from_slice(b"4:infod6:lengthi1024e4:name");
    out.extend_from_slice(format!("{}:{}", name.len(), name).as_bytes());
    out.extend_from_slice(b"12:piece lengthi16384e6:pieces20:01234567890123456789ee");
    out
}

fn find_compiled_mdm_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let deps_dir = exe.parent()?;
    let target_dir = deps_dir.parent()?;
    let candidate = target_dir.join("mdm.exe");
    candidate.is_file().then_some(candidate)
}

// ---------------------------------------------------------------------------
// Golden Suite D.4 & SEC-06 — Click'n'Load 2 (:9666)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn d4_sec06_cnl2_vectors_ssrf_caps_and_429_body_drain() {
    // 1. Golden vector decryption: BOTH cryptedZeroPad (with space->'+' & missing '=') and cryptedPkcs7
    let vectors_raw = std::fs::read_to_string(fixture_path("wire/cnl2_vectors.json"))
        .expect("read cnl2_vectors.json");
    let vec_json: Value = serde_json::from_str(&vectors_raw).expect("parse cnl2_vectors.json");
    let jk = vec_json["jk"].as_str().unwrap();
    let expected_plain = vec_json["expectedPlain"].as_str().unwrap();
    let crypted_zero = vec_json["cryptedZeroPad"].as_str().unwrap();
    let crypted_pkcs7 = vec_json["cryptedPkcs7"].as_str().unwrap();

    assert_eq!(
        decrypt_cnl2_payload(jk, crypted_zero).expect("decrypt cryptedZeroPad"),
        expected_plain
    );
    assert_eq!(
        decrypt_cnl2_payload(jk, crypted_pkcs7).expect("decrypt cryptedPkcs7"),
        expected_plain
    );
    assert!(decrypt_cnl2_payload("return 'not-32-hex';", crypted_pkcs7).is_err());
    assert!(decrypt_cnl2_payload(jk, "short").is_err());

    // 2. SSRF filtering and 500-link cap
    let mut mixed_lines = String::from(
        "http://127.0.0.1/secret.zip\n\
         https://localhost:8080/a.bin\n\
         http://169.254.169.254/latest/meta-data/\n\
         http://10.0.0.5/internal.iso\n\
         http://192.168.1.10/router.bin\n\
         http://172.16.0.1/corp.tar\n\
         http://[::1]/loopback.bin\n\
         http://metadata.google.internal/computeMetadata/v1/\n\
         file:///C:/Windows/System32/cmd.exe\n\
         javascript:alert(1)\n",
    );
    for idx in 0..550 {
        mixed_lines.push_str(&format!("https://cdn.example.com/item_{idx}.zip\n"));
    }
    let filtered = filter_safe_cnl2_urls(&mixed_lines);
    assert_eq!(filtered.len(), MAX_CNL2_LINKS_PER_REQUEST);
    assert!(
        filtered
            .iter()
            .all(|u| u.starts_with("https://cdn.example.com/item_"))
    );

    // 3. Start CNL2 server and verify socket non-inheritability + HTTP routes
    let tmp = TempDir::new().expect("tempdir");
    let (_store, kernel) = make_test_kernel(&tmp);
    let handle = start_cnl2_server_with_options(
        kernel.clone(),
        Cnl2ServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            ..Default::default()
        },
    )
    .await
    .expect("start CNL2 server");
    let port = handle.port();

    assert!(
        !is_handle_inheritable(handle.listener_raw_socket()).expect("query handle inheritability"),
        "CNL2 listening socket must have HANDLE_FLAG_INHERIT cleared"
    );

    let client = make_http_client();

    // Host guard rejects non-loopback
    let (bad_host_st, _, _) = send_raw_http(
        port,
        b"GET /jdcheck.js HTTP/1.1\r\nHost: evil.com\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(bad_host_st, 403);

    // OPTIONS * -> 204
    let (opt_st, opt_hdr, opt_body) = send_raw_http(
        port,
        format!("OPTIONS * HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://example.org\r\nConnection: close\r\n\r\n")
            .as_bytes(),
    )
    .await;
    assert_eq!(opt_st, 204);
    assert!(opt_body.is_empty());
    assert!(
        opt_hdr
            .to_ascii_lowercase()
            .contains("access-control-allow-private-network: true")
    );
    assert!(
        opt_hdr.to_ascii_lowercase().contains("vary: origin"),
        "CNL2 CORS response must emit Vary: Origin, got: {opt_hdr}"
    );

    // GET /jdcheck.js -> 200
    let jd = client
        .get(format!("http://127.0.0.1:{port}/jdcheck.js"))
        .header("Origin", "https://example.org")
        .send()
        .await
        .expect("GET /jdcheck.js");
    assert_eq!(jd.status().as_u16(), 200);
    assert_eq!(
        jd.headers().get("vary").and_then(|v| v.to_str().ok()),
        Some("Origin")
    );
    assert_eq!(
        jd.text().await.unwrap(),
        format!(
            "jdownloader=true;\nvar version='{}';\n",
            env!("CARGO_PKG_VERSION")
        )
    );

    // POST /flash/addcrypted2 with SSRF source stripped, archive password captured, and start=false
    let add_crypted = client
        .post(format!("http://127.0.0.1:{port}/flash/addcrypted2"))
        .header("Origin", "https://origin-one.example")
        .form(&[
            ("jk", jk),
            ("crypted", crypted_zero),
            ("source", "http://169.254.169.254/latest/meta-data/"),
            ("passwords", "secret123, backup456"),
        ])
        .send()
        .await
        .expect("POST /flash/addcrypted2");
    assert_eq!(add_crypted.status().as_u16(), 200);
    assert_eq!(add_crypted.text().await.unwrap(), "success\r\n");

    let items = kernel.items_snapshot();
    assert_eq!(items.len(), 2);
    for it in &items {
        assert_eq!(
            it.status(),
            mhs_core::models::DownloadStatus::Queued,
            "CNL2 must enqueue with start = false"
        );
        assert!(
            it.referer.is_empty(),
            "SSRF source referer must be stripped"
        );
        assert_eq!(it.archive_password.expose(), "secret123");
    }

    // POST /flash/add with purely SSRF URLs -> 400
    let ssrf_only = client
        .post(format!("http://127.0.0.1:{port}/flash/add"))
        .header("Origin", "https://origin-two.example")
        .form(&[("urls", "http://127.0.0.1/evil.exe\nhttp://10.0.0.1/a.zip")])
        .send()
        .await
        .expect("POST /flash/add ssrf");
    assert_eq!(ssrf_only.status().as_u16(), 400);

    // Body > 256 KiB -> 413 Payload Too Large
    let (st_413, _, _) = send_raw_http(
        port,
        format!(
            "POST /flash/add HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            MAX_CNL2_BODY_BYTES + 1
        )
        .as_bytes(),
    )
    .await;
    assert_eq!(st_413, 413);

    // Rate limit (10/min/origin) + Trap 7 large-body 429 drain without TCP RST!
    let flood_origin = "https://flood-origin.example";
    for i in 0..10 {
        let resp = client
            .post(format!("http://127.0.0.1:{port}/flash/add"))
            .header("Origin", flood_origin)
            .form(&[("urls", &format!("https://cdn.example.com/flood_{i}.bin"))])
            .send()
            .await
            .expect("flood request within quota");
        assert_eq!(resp.status().as_u16(), 200);
    }

    // 11th request from same origin sends a large (64 KiB) body; client MUST cleanly read 429 (no TCP RST!)
    let large_pad = "a".repeat(64 * 1024);
    let large_body = format!("urls=https%3A%2F%2Fcdn.example.com%2Fblocked.bin&pad={large_pad}");
    let resp_429 = client
        .post(format!("http://127.0.0.1:{port}/flash/add"))
        .header("Origin", flood_origin)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(large_body)
        .send()
        .await
        .expect("429 response with 64 KiB body must not reset TCP connection");
    assert_eq!(resp_429.status().as_u16(), 429);
    assert!(resp_429.text().await.unwrap().contains("Rate limit"));

    // Test POST /flash/addcrypted2 with cryptedPkcs7 as well (origin-pkcs7).
    let add_pkcs7 = client
        .post(format!("http://127.0.0.1:{port}/flash/addcrypted2"))
        .header("Origin", "https://origin-pkcs7.example")
        .form(&[("jk", jk), ("crypted", crypted_pkcs7)])
        .send()
        .await
        .expect("POST /flash/addcrypted2 pkcs7");
    assert_eq!(add_pkcs7.status().as_u16(), 200);
    assert_eq!(add_pkcs7.text().await.unwrap(), "success\r\n");

    // Exhaust the 20/min global cap across distinct origins:
    // 1 (addcrypted2) + 1 (ssrf 400) + 1 (413) + 10 (flood_origin) + 1 (pkcs7) = 14 consumed above; 6 more reaches 20.
    for g in 0..6 {
        let resp = client
            .post(format!("http://127.0.0.1:{port}/flash/add"))
            .header("Origin", format!("https://global-origin-{g}.example"))
            .form(&[("urls", &format!("https://cdn.example.com/global_{g}.bin"))])
            .send()
            .await
            .expect("global quota request");
        assert_eq!(resp.status().as_u16(), 200);
    }
    let global_429 = client
        .post(format!("http://127.0.0.1:{port}/flash/add"))
        .header("Origin", "https://brand-new-origin.example")
        .form(&[("urls", "https://cdn.example.com/over_global.bin")])
        .send()
        .await
        .expect("global 429 response");
    assert_eq!(global_429.status().as_u16(), 429);

    handle.shutdown_wait().await;

    // 4. Slowloris partial-body timeout -> 408 Request Timeout
    let slow_handle = start_cnl2_server_with_options(
        kernel,
        Cnl2ServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            body_read_timeout: Duration::from_millis(120),
            write_timeout: Duration::from_millis(500),
            ..Default::default()
        },
    )
    .await
    .expect("start slowloris test CNL2 server");
    let slow_port = slow_handle.port();
    let mut slow_stream = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], slow_port)))
        .await
        .expect("connect slowloris server");
    slow_stream
        .write_all(
            format!(
                "POST /flash/add HTTP/1.1\r\nHost: 127.0.0.1:{slow_port}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: 100\r\nConnection: close\r\n\r\nurls=https"
            )
            .as_bytes(),
        )
        .await
        .expect("write partial body");
    slow_stream.flush().await.expect("flush partial body");
    let mut slow_buf = Vec::new();
    let mut tmp_chunk = [0u8; 1024];
    loop {
        let n = tokio::time::timeout(Duration::from_secs(2), slow_stream.read(&mut tmp_chunk))
            .await
            .expect("slowloris 408 timeout")
            .expect("slowloris read");
        if n == 0 {
            break;
        }
        slow_buf.extend_from_slice(&tmp_chunk[..n]);
        if slow_buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let slow_head = String::from_utf8_lossy(&slow_buf);
    assert!(
        slow_head.starts_with("HTTP/1.1 408"),
        "expected HTTP 408 Request Timeout on stalled body, got: {slow_head}"
    );
    slow_handle.shutdown_wait().await;
}

// ---------------------------------------------------------------------------
// Golden Suite D.4 & SEC-07 — LAN Remote Web UI (:8463) & QR Rendering
// ---------------------------------------------------------------------------

#[tokio::test]
async fn d4_sec07_remote_ui_pairing_auth_csp_incognito_torrents_and_qr() {
    let tmp = TempDir::new().expect("tempdir");
    let (_store, kernel) = make_test_kernel(&tmp);

    // Pre-seed a v1.2.4 SHA-256 token hash (matching v1.2.4 PairedRemoteDevice.TokenHash)
    let legacy_raw_token = "legacy_v124_secret_token_9876543210";
    let legacy_hash = sha256_hex_lower(legacy_raw_token);
    {
        let mut cfg = (*kernel.config_snapshot()).clone();
        cfg.paired_remote_devices.push(PairedRemoteDevice {
            device_id: "dev-v124".to_string(),
            device_name: "Pixel 9 Pro".to_string(),
            token_hash: legacy_hash,
            paired_date: "2026-11-28 14:30:00".to_string(),
            last_seen_ip: "192.168.1.55".to_string(),
            ..Default::default()
        });
        // Set EMPTY expiry first to verify fail-closed expiry when remote_ui starts or checks expiry!
        cfg.remote_pairing_code = "12345678".to_string();
        cfg.remote_pairing_expires_utc = String::new();
        kernel.update_config(cfg).expect("seed config");
    }

    let handle = start_remote_ui_server_with_options(
        kernel.clone(),
        RemoteUiServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            ..Default::default()
        },
    )
    .await
    .expect("start remote UI");
    let port = handle.port();

    assert!(
        !is_handle_inheritable(handle.listener_raw_socket()).expect("query handle inheritability"),
        "Remote UI listening socket must have HANDLE_FLAG_INHERIT cleared"
    );

    let client = make_http_client();

    // 1. GET / returns dark SPA + distinct per-request 32-hex CSP nonces & frame-ancestors 'none'
    let r1 = client
        .get(format!("http://127.0.0.1:{port}/"))
        .send()
        .await
        .expect("GET / #1");
    assert_eq!(r1.status().as_u16(), 200);
    let csp1 = r1
        .headers()
        .get("content-security-policy")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(csp1.contains("frame-ancestors 'none'"));
    assert_eq!(
        r1.headers()
            .get("x-frame-options")
            .and_then(|v| v.to_str().ok()),
        Some("DENY")
    );
    let body1 = r1.text().await.unwrap();
    assert!(body1.contains("MHS Download Manager"));
    assert!(body1.contains("#pair="));
    assert!(
        !body1.contains("location.search"),
        "Remote UI must not extract pairing codes from query string"
    );

    let r2 = client
        .get(format!("http://127.0.0.1:{port}/"))
        .send()
        .await
        .expect("GET / #2");
    let csp2 = r2
        .headers()
        .get("content-security-policy")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_ne!(csp1, csp2, "CSP nonce must rotate per request");
    let nonce_prefix = "script-src 'nonce-";
    let start_idx = csp1.find(nonce_prefix).unwrap() + nonce_prefix.len();
    let nonce = &csp1[start_idx..start_idx + 32];
    assert!(
        nonce
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    );

    // 2. Host & Origin & Content-Type guards
    let (bad_host, _, _) = send_raw_http(
        port,
        b"GET /api/status HTTP/1.1\r\nHost: evil.com\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(bad_host, 403);

    let bad_origin = client
        .get(format!("http://127.0.0.1:{port}/api/status"))
        .header("Origin", "https://evil.com")
        .header("Authorization", format!("Bearer {legacy_raw_token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_origin.status().as_u16(), 403);

    let bad_ct = client
        .post(format!("http://127.0.0.1:{port}/api/add"))
        .header("Authorization", format!("Bearer {legacy_raw_token}"))
        .body("url=https://example.com/a.zip")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_ct.status().as_u16(), 415);

    // 3. Auth BEFORE body check (401 on oversized Content-Length when unauthenticated)
    let (unauth_401, _, _) = send_raw_http(
        port,
        format!(
            "POST /api/add HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: 99999999\r\nConnection: close\r\n\r\n"
        )
        .as_bytes(),
    )
    .await;
    assert_eq!(unauth_401, 401);

    // 4. Pre-existing v1.2.4 SHA-256 token authenticates cleanly!
    let legacy_status = client
        .get(format!("http://127.0.0.1:{port}/api/status"))
        .header("Authorization", format!("Bearer {legacy_raw_token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(legacy_status.status().as_u16(), 200);

    // Also confirm v1.2.4 shihab_config_full_v124.json paired device hashes deserialize compatibly.
    let v124_cfg_raw = std::fs::read_to_string(fixture_path("config/shihab_config_full_v124.json"))
        .expect("read shihab_config_full_v124.json");
    let v124_cfg: Value = serde_json::from_str(&v124_cfg_raw).expect("parse v124 config");
    let fixture_hash = v124_cfg["ShihabPairedRemoteDevices"][0]["ShihabTokenHash"]
        .as_str()
        .expect("fixture ShihabTokenHash");
    assert_eq!(fixture_hash, sha256_hex_lower(""));

    // 4b. Verify pairing ALSO accepts "device" payload field (Web UI path) in addition to "name" (extension path).
    {
        let mut cfg = (*kernel.config_snapshot()).clone();
        cfg.remote_pairing_code = "11223344".to_string();
        cfg.remote_pairing_expires_utc = (Utc::now() + ChronoDuration::minutes(10)).to_rfc3339();
        kernel.update_config(cfg).unwrap();
    }
    let pair_dev_resp = client
        .post(format!("http://127.0.0.1:{port}/api/pair"))
        .json(&json!({"code": "11223344", "device": "iPad Safari"}))
        .send()
        .await
        .unwrap();
    assert_eq!(pair_dev_resp.status().as_u16(), 200);
    assert!(
        kernel
            .config_snapshot()
            .paired_remote_devices
            .iter()
            .any(|d| d.device_name == "iPad Safari")
    );

    // 5. Fail-closed expiry: empty OR invalid OR past expiration MUST fail pairing with 403
    for bad_exp in [
        String::new(),
        "not-a-date".to_string(),
        (Utc::now() - ChronoDuration::minutes(1)).to_rfc3339(),
    ] {
        let mut cfg = (*kernel.config_snapshot()).clone();
        cfg.remote_pairing_code = "87654321".to_string();
        cfg.remote_pairing_expires_utc = bad_exp;
        kernel.update_config(cfg).unwrap();

        let exp_resp = client
            .post(format!("http://127.0.0.1:{port}/api/pair"))
            .json(&json!({"code": "87654321", "device": "ExpiredPhone"}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            exp_resp.status().as_u16(),
            403,
            "empty/invalid/expired pairing code must fail closed"
        );
    }

    // Wait: 3 failed attempts recorded so far. Set a valid fresh code and pair with "name" (extension payload)!
    {
        let mut cfg = (*kernel.config_snapshot()).clone();
        cfg.remote_pairing_code = "24681357".to_string();
        cfg.remote_pairing_expires_utc = (Utc::now() + ChronoDuration::minutes(10)).to_rfc3339();
        kernel.update_config(cfg).unwrap();
    }
    let pair_ok = client
        .post(format!("http://127.0.0.1:{port}/api/pair"))
        .header(
            "Origin",
            "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .json(&json!({"code": "24681357", "name": "Chrome Ext"}))
        .send()
        .await
        .unwrap();
    assert_eq!(pair_ok.status().as_u16(), 200);
    let pair_json: Value = pair_ok.json().await.unwrap();
    assert_eq!(pair_json["ok"], json!(true));
    let paired_token = pair_json["token"].as_str().unwrap().to_string();
    assert_eq!(paired_token.len(), 64);

    // Replaying the same single-use pairing code immediately fails (403)!
    let replay = client
        .post(format!("http://127.0.0.1:{port}/api/pair"))
        .json(&json!({"code": "24681357", "device": "Attacker"}))
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status().as_u16(), 403);

    // 6. POST /api/add accepts BOTH "name" and "fileName" AND honors "incognito"
    let add_normal = client
        .post(format!("http://127.0.0.1:{port}/api/add"))
        .header("Authorization", format!("Bearer {paired_token}"))
        .json(&json!({"url": "https://example.com/public.zip", "name": "public.zip"}))
        .send()
        .await
        .unwrap();
    assert_eq!(add_normal.status().as_u16(), 200);

    let add_priv = client
        .post(format!("http://127.0.0.1:{port}/api/add"))
        .header("Authorization", format!("Bearer {paired_token}"))
        .json(&json!({
            "url": "https://example.com/secret.zip",
            "fileName": "secret_via_ext.zip",
            "incognito": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(add_priv.status().as_u16(), 200);

    // /api/status and /api/list MUST hide ShihabIsPrivateIncognito items!
    for endpoint in ["/api/status", "/api/list"] {
        let st = client
            .get(format!("http://127.0.0.1:{port}{endpoint}"))
            .header("Authorization", format!("Bearer {paired_token}"))
            .send()
            .await
            .unwrap();
        assert_eq!(st.status().as_u16(), 200);
        let st_json: Value = st.json().await.unwrap();
        let arr = st_json["items"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["name"], json!("public.zip"));
    }

    let pub_id = kernel
        .items_snapshot()
        .into_iter()
        .find(|it| it.file_name == "public.zip")
        .unwrap()
        .id;
    let priv_id = kernel
        .items_snapshot()
        .into_iter()
        .find(|it| it.file_name == "secret_via_ext.zip")
        .unwrap()
        .id;

    // Remote UI MUST NOT allow acting on (pausing/removing/deleting) private/incognito downloads!
    for forbidden_act in ["pause", "remove", "delete"] {
        let priv_act = client
            .post(format!("http://127.0.0.1:{port}/api/action"))
            .header("Authorization", format!("Bearer {paired_token}"))
            .json(&json!({"action": forbidden_act, "id": &priv_id}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            priv_act.status().as_u16(),
            400,
            "Remote UI must refuse {forbidden_act} on private/incognito item"
        );
    }
    assert!(
        kernel.items_snapshot().iter().any(|it| it.id == priv_id),
        "Private/incognito item must remain untouched after Remote UI action attempts"
    );

    // 7. /api/action & /api/act enforce prefix >= 8 chars and block delete+all
    let short_prefix = client
        .post(format!("http://127.0.0.1:{port}/api/act"))
        .header("Authorization", format!("Bearer {paired_token}"))
        .json(&json!({"action": "pause", "id": &pub_id[..6]}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        short_prefix.status().as_u16(),
        400,
        "remote_ui must require prefix >= 8 chars"
    );

    let del_all = client
        .post(format!("http://127.0.0.1:{port}/api/action"))
        .header("Authorization", format!("Bearer {paired_token}"))
        .json(&json!({"action": "delete", "id": "all"}))
        .send()
        .await
        .unwrap();
    assert_eq!(del_all.status().as_u16(), 400);

    let pause_8 = client
        .post(format!("http://127.0.0.1:{port}/api/act"))
        .header("Authorization", format!("Bearer {paired_token}"))
        .json(&json!({"action": "pause", "id": &pub_id[..8]}))
        .send()
        .await
        .unwrap();
    assert_eq!(pause_8.status().as_u16(), 200);

    // 8. POST /api/torrent validates bencode 'd' and rejects invalid / >2MiB
    let bad_tor = client
        .post(format!("http://127.0.0.1:{port}/api/torrent"))
        .header("Authorization", format!("Bearer {paired_token}"))
        .json(&json!({"name": "bad.torrent", "torrentBase64": STANDARD.encode(b"not-bencode")}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_tor.status().as_u16(), 400);

    let valid_tor_bytes = build_minimal_valid_torrent("ubuntu.iso");
    let ok_tor = client
        .post(format!("http://127.0.0.1:{port}/api/torrent"))
        .header("Authorization", format!("Bearer {paired_token}"))
        .json(&json!({
            "name": "ubuntu.torrent",
            "torrentBase64": STANDARD.encode(&valid_tor_bytes)
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_tor.status().as_u16(), 200);
    assert!(
        kernel
            .items_snapshot()
            .iter()
            .any(|it| it.is_torrent && it.torrent_magnet_or_path.ends_with(".torrent"))
    );

    let (tor_413, _, _) = send_raw_http(
        port,
        format!(
            "POST /api/torrent HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {paired_token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            2 * 1024 * 1024 + 1
        )
        .as_bytes(),
    )
    .await;
    assert_eq!(tor_413, 413);

    // 9. Speedlimit, queue, and forget
    let spd = client
        .post(format!("http://127.0.0.1:{port}/api/speedlimit"))
        .header("Authorization", format!("Bearer {paired_token}"))
        .json(&json!({"enabled": true, "limitKb": 512}))
        .send()
        .await
        .unwrap();
    assert_eq!(spd.status().as_u16(), 200);
    let spd_json: Value = spd.json().await.unwrap();
    assert_eq!(spd_json["speedLimitEnabled"], json!(true));
    assert_eq!(spd_json["speedLimitKb"], json!(512));

    let q_stop = client
        .post(format!("http://127.0.0.1:{port}/api/queue"))
        .header("Authorization", format!("Bearer {paired_token}"))
        .json(&json!({"mode": "stop"}))
        .send()
        .await
        .unwrap();
    assert_eq!(q_stop.status().as_u16(), 200);

    let forget = client
        .post(format!("http://127.0.0.1:{port}/api/forget"))
        .header("Authorization", format!("Bearer {paired_token}"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(forget.status().as_u16(), 200);

    let after_forget = client
        .get(format!("http://127.0.0.1:{port}/api/status"))
        .header("Authorization", format!("Bearer {paired_token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(after_forget.status().as_u16(), 401);

    // 10. Rate limit on /api/pair (5 fails/min/IP -> 6th returns 429)
    // Already had 4 failed attempts from 127.0.0.1 above; one more reaches 5, next gets 429.
    for _ in 0..2 {
        let _ = client
            .post(format!("http://127.0.0.1:{port}/api/pair"))
            .json(&json!({"code": "00000000", "device": "Brute"}))
            .send()
            .await
            .unwrap();
    }
    let rl_429 = client
        .post(format!("http://127.0.0.1:{port}/api/pair"))
        .json(&json!({"code": "00000000", "device": "Brute"}))
        .send()
        .await
        .unwrap();
    assert_eq!(rl_429.status().as_u16(), 429);

    // 11. QR rendering
    let (w, mods) = render_qr_matrix("http://127.0.0.1:8463/#pair=12345678").expect("qr matrix");
    assert!(w >= 21 && mods.len() == w * w);
    let art = render_qr_unicode("http://127.0.0.1:8463/#pair=12345678").expect("qr unicode");
    assert!(art.contains('\u{2588}') && art.contains('\n'));

    handle.shutdown_wait().await;
}

// ---------------------------------------------------------------------------
// Golden Suite D.5 — 16-Tool MCP Stdio & 31-Cmd CLI Executor
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn d5_mcp_16_tools_json_rpc_boundaries_and_live_offline_execution() {
    let tmp = TempDir::new().expect("tempdir");
    let (store, kernel) = make_test_kernel(&tmp);

    let bridge = start_bridge_server_with_options(
        kernel.clone(),
        BridgeServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            use_ambient_app_paths: false,
            ..Default::default()
        },
    )
    .await
    .expect("start bridge");
    let bridge_port = bridge.port();

    let opts_live = McpServerOptions {
        custom_config_dir: Some(store.base_dir().to_path_buf()),
        store: Some(store.clone()),
        bridge_port_override: Some(bridge_port),
        video_info_hook: Some(Arc::new(|url, is_pl| {
            Ok(json!({"ok": true, "url": url, "isPlaylist": is_pl}).to_string())
        })),
        torrent_info_hook: Some(Arc::new(|target| {
            Ok(format!(
                "Name: {target}\nInfoHash: deadbeef\nTotalSize: 1.0 KB\nFiles: 1"
            ))
        })),
        check_updates_hook: Some(Arc::new(|| Ok("Up to date (v2.0.0).".to_string()))),
        probe_url_hook: Some(Arc::new(|url, _cfg| {
            if url.contains("127.0.0.1") {
                return Err("blocked outbound probe to internal/loopback host".to_string());
            }
            Ok(format!(
                "FinalURL: {url}\nFileName: test.bin\nSize: 1.0 KB (1024 bytes)\nResumable: True\nContentType: application/octet-stream"
            ))
        })),
    };

    // 1. initialize
    let init_raw = handle_mcp_line(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
        &opts_live,
    )
    .expect("initialize response");
    let init_val: Value = serde_json::from_str(&init_raw).unwrap();
    assert_eq!(init_val["id"], json!(1));
    assert_eq!(
        init_val["result"]["protocolVersion"],
        json!(MCP_PROTOCOL_VERSION)
    );
    assert_eq!(
        init_val["result"]["serverInfo"]["name"],
        json!(MCP_SERVER_NAME)
    );
    assert_eq!(
        init_val["result"]["serverInfo"]["version"],
        json!(env!("CARGO_PKG_VERSION"))
    );

    // 2. notifications produce NO output
    assert!(
        handle_mcp_line(
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            &opts_live
        )
        .is_none()
    );
    assert!(handle_mcp_line(r#"{"jsonrpc":"2.0","method":"tools/list"}"#, &opts_live).is_none());

    // 3. tools/list returns exact 16 tools
    let list_raw = handle_mcp_line(
        r#"{"jsonrpc":"2.0","id":"t1","method":"tools/list"}"#,
        &opts_live,
    )
    .expect("tools/list response");
    let list_val: Value = serde_json::from_str(&list_raw).unwrap();
    let tools = list_val["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 16);

    let expected_names: BTreeSet<&str> = [
        "list_downloads",
        "add_download",
        "pause_downloads",
        "resume_downloads",
        "remove_downloads",
        "start_queue",
        "stop_queue",
        "probe_url",
        "video_info",
        "playlist_info",
        "torrent_info",
        "start_video",
        "start_playlist",
        "start_gallery",
        "start_torrent",
        "check_updates",
    ]
    .into_iter()
    .collect();
    let actual_names: BTreeSet<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(actual_names, expected_names);
    assert_eq!(mcp_tools_catalog()["tools"].as_array().unwrap().len(), 16);

    // 4. Malformed JSON -> -32700, oversized line > 2_097_152 chars -> -32600 (via streaming reader)
    let bad_json_raw = handle_mcp_line("{broken", &opts_live).unwrap();
    let bad_json_val: Value = serde_json::from_str(&bad_json_raw).unwrap();
    assert_eq!(bad_json_val["error"]["code"], json!(-32700));

    let oversized = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"{}\"}}\n",
        "a".repeat(MAX_MCP_LINE_CHARS + 32)
    );
    let mut mcp_out = Vec::new();
    let rc = run_mcp_stdio_server_with_io(
        BufReader::new(Cursor::new(oversized.into_bytes())),
        &mut mcp_out,
        &opts_live,
    )
    .expect("bounded mcp loop");
    assert_eq!(rc, 0);
    let over_val: Value = serde_json::from_slice(&mcp_out).unwrap();
    assert_eq!(over_val["error"]["code"], json!(-32600));

    // 5. tools/call over live bridge: add_download, list_downloads, remove_downloads(deleteFile+all rejected)
    let call = |id: i64, name: &str, args: Value| -> Value {
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": args }
        })
        .to_string();
        let resp = handle_mcp_line(&req, &opts_live).expect("tools/call resp");
        let parsed: Value = serde_json::from_str(&resp).unwrap();
        parsed["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .into()
    };

    let add_text = call(
        2,
        "add_download",
        json!({"url": "https://cdn.example.com/mcp_file.zip", "start": false}),
    );
    assert!(add_text.as_str().unwrap().contains("Queued (http)"));

    let list_text = call(3, "list_downloads", json!({"search": "mcp_file"}));
    let rows: Value = serde_json::from_str(list_text.as_str().unwrap()).unwrap();
    let arr = rows.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    let item_id = arr[0]["id"].as_str().unwrap().to_string();

    let del_all_text = call(
        4,
        "remove_downloads",
        json!({"id": "all", "deleteFile": true}),
    );
    assert!(
        del_all_text
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("disallowed")
    );

    let pause_text = call(5, "pause_downloads", json!({"id": &item_id[..8]}));
    assert!(pause_text.as_str().unwrap().contains("via live engine"));

    let resume_text = call(51, "resume_downloads", json!({"id": &item_id[..8]}));
    assert!(
        resume_text
            .as_str()
            .unwrap()
            .contains("Started/resumed via live engine")
    );

    let sq_text = call(52, "start_queue", json!({}));
    assert!(sq_text.as_str().unwrap().contains("Main Download Queue"));
    let stopq_text = call(53, "stop_queue", json!({}));
    assert!(stopq_text.as_str().unwrap().contains("Main Download Queue"));

    let probe_err = call(54, "probe_url", json!({"url": "http://127.0.0.1/internal"}));
    assert!(probe_err.as_str().unwrap().contains("Probe error"));
    assert!(
        call(
            55,
            "video_info",
            json!({"url": "https://video.example.com/v1"})
        )
        .as_str()
        .unwrap()
        .contains("\"isPlaylist\":false")
    );
    assert!(
        call(
            56,
            "playlist_info",
            json!({"url": "https://video.example.com/pl"})
        )
        .as_str()
        .unwrap()
        .contains("\"isPlaylist\":true")
    );
    assert!(
        call(
            57,
            "torrent_info",
            json!({"target": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"})
        )
        .as_str()
        .unwrap()
        .contains("InfoHash: deadbeef")
    );
    assert!(
        call(
            58,
            "start_video",
            json!({"url": "https://video.example.com/watch?v=1", "format": "compatible", "audioOnly": true})
        )
        .as_str()
        .unwrap()
        .contains("Queued (ytdlp)")
    );
    assert!(
        call(
            59,
            "start_playlist",
            json!({"url": "https://video.example.com/list=1"})
        )
        .as_str()
        .unwrap()
        .contains("Queued (ytdlp)")
    );
    assert!(
        call(
            60,
            "start_gallery",
            json!({"url": "https://gallery.example.com/album/1"})
        )
        .as_str()
        .unwrap()
        .contains("Queued (gallery)")
    );
    assert!(
        call(
            61,
            "start_torrent",
            json!({"target": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"})
        )
        .as_str()
        .unwrap()
        .contains("Queued (torrent)")
    );
    assert_eq!(
        call(62, "check_updates", json!({})),
        json!("Up to date (v2.0.0).")
    );

    // Verify real hookless probe_url SSRF block and real local .torrent inspection
    let local_tor_path = tmp.path().join("mcp_local.torrent");
    std::fs::write(&local_tor_path, build_minimal_valid_torrent("debian.iso")).unwrap();
    let opts_unhooked = McpServerOptions {
        custom_config_dir: Some(store.base_dir().to_path_buf()),
        store: Some(store.clone()),
        bridge_port_override: Some(bridge_port),
        ..Default::default()
    };
    let ssrf_probe_raw = handle_mcp_line(
        &json!({
            "jsonrpc": "2.0",
            "id": 63,
            "method": "tools/call",
            "params": { "name": "probe_url", "arguments": {"url": "http://127.0.0.1:9/secret"} }
        })
        .to_string(),
        &opts_unhooked,
    )
    .unwrap();
    assert!(ssrf_probe_raw.contains("Probe error"));
    let local_tor_raw = handle_mcp_line(
        &json!({
            "jsonrpc": "2.0",
            "id": 64,
            "method": "tools/call",
            "params": { "name": "torrent_info", "arguments": {"target": local_tor_path.to_str().unwrap()} }
        })
        .to_string(),
        &opts_unhooked,
    )
    .unwrap();
    assert!(local_tor_raw.contains("debian.iso") && local_tor_raw.contains("InfoHash:"));

    let rem_text = call(
        6,
        "remove_downloads",
        json!({"id": &item_id, "deleteFile": false}),
    );
    assert!(rem_text.as_str().unwrap().contains("Removed"));

    bridge.shutdown_wait().await;

    // 6. Offline fallback when bridge is down
    let mut opts_offline = opts_live.clone();
    opts_offline.bridge_port_override = Some(1); // unreachable port
    let off_add = handle_mcp_line(
        &json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "add_download",
                "arguments": {"url": "https://cdn.example.com/offline_mcp.zip", "start": false}
            }
        })
        .to_string(),
        &opts_offline,
    )
    .unwrap();
    assert!(off_add.contains("Queued (http)"));

    let off_list = handle_mcp_line(
        &json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": { "name": "list_downloads", "arguments": {"search": "offline_mcp"} }
        })
        .to_string(),
        &opts_offline,
    )
    .unwrap();
    assert!(off_list.contains("offline_mcp.zip"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn d5_cli_31_subcommands_live_bridge_and_offline_fallback() {
    let tmp = TempDir::new().expect("tempdir");
    let (store, kernel) = make_test_kernel(&tmp);

    // Seed one item offline first
    kernel
        .add_capture(AddDownloadRequest {
            url: "https://cdn.example.com/cli_item.zip".to_string(),
            file_name: Some("cli_item.zip".to_string()),
            start_immediately: false,
            ..Default::default()
        })
        .unwrap();
    kernel.flush_downloads_now().unwrap();

    // 1. Live bridge path for `status --json`
    let bridge = start_bridge_server_with_options(
        kernel.clone(),
        BridgeServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            use_ambient_app_paths: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let live_opts = CliExecOptions {
        custom_config_dir: Some(store.base_dir().to_path_buf()),
        store: Some(store.clone()),
        bridge_port_override: Some(bridge.port()),
        ..Default::default()
    };
    let mut out = Vec::new();
    let mut err = Vec::new();
    let cmd = CliCommand::from_raw_args(&[
        "--cli".to_string(),
        "status".to_string(),
        "--json".to_string(),
    ]);
    let rc = run_cli_subcommand_with_io(&cmd, &live_opts, &mut out, &mut err).unwrap();
    assert_eq!(rc, 0);
    let parsed: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(parsed.as_array().unwrap().len(), 1);
    assert_eq!(parsed[0]["fileName"], json!("cli_item.zip"));

    out.clear();
    let sq_cmd = CliCommand::from_raw_args(&["start-queue".to_string()]);
    assert_eq!(
        run_cli_subcommand_with_io(&sq_cmd, &live_opts, &mut out, &mut err).unwrap(),
        0
    );
    assert!(String::from_utf8_lossy(&out).contains("Completed live command 'start-queue'"));

    bridge.shutdown_wait().await;

    // 2. Offline fallback path for `status --json` & `pair`
    let off_opts = CliExecOptions {
        custom_config_dir: Some(store.base_dir().to_path_buf()),
        store: Some(store.clone()),
        bridge_port_override: Some(1),
        ..Default::default()
    };

    out.clear();
    err.clear();
    let rc_off = run_cli_subcommand_with_io(&cmd, &off_opts, &mut out, &mut err).unwrap();
    assert_eq!(rc_off, 0);
    let parsed_off: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(parsed_off[0]["fileName"], json!("cli_item.zip"));

    // `pair` text output includes Unicode QR
    out.clear();
    let pair_cmd = CliCommand::from_raw_args(&["pair".to_string()]);
    let rc_pair = run_cli_subcommand_with_io(&pair_cmd, &off_opts, &mut out, &mut err).unwrap();
    assert_eq!(rc_pair, 0);
    let pair_text = String::from_utf8(out.clone()).unwrap();
    assert!(pair_text.contains("Remote Web UI URL"));
    assert!(pair_text.contains('\u{2588}'));

    // `delete all` fails closed with exit code 1
    out.clear();
    err.clear();
    let del_all = CliCommand::from_raw_args(&["delete".to_string(), "all".to_string()]);
    let rc_del = run_cli_subcommand_with_io(&del_all, &off_opts, &mut out, &mut err).unwrap();
    assert_eq!(rc_del, 1);

    // Additional CLI subcommands: torrent-info (--json + text), api on, start-queue, stop-queue, torrent-create, help
    let cli_tor_path = tmp.path().join("cli_test.torrent");
    std::fs::write(&cli_tor_path, build_minimal_valid_torrent("archlinux.iso")).unwrap();
    out.clear();
    err.clear();
    let tor_info_cmd = CliCommand::from_raw_args(&[
        "torrent-info".to_string(),
        cli_tor_path.to_str().unwrap().to_string(),
        "--json".to_string(),
    ]);
    assert_eq!(
        run_cli_subcommand_with_io(&tor_info_cmd, &off_opts, &mut out, &mut err).unwrap(),
        0
    );
    let tor_info_json: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(tor_info_json["name"], json!("archlinux.iso"));
    assert_eq!(tor_info_json["fileCount"], json!(1));

    out.clear();
    let api_cmd =
        CliCommand::from_raw_args(&["api".to_string(), "on".to_string(), "--json".to_string()]);
    assert_eq!(
        run_cli_subcommand_with_io(&api_cmd, &off_opts, &mut out, &mut err).unwrap(),
        0
    );
    let api_val: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(api_val["automationApiEnabled"], json!(true));

    out.clear();
    let help_cmd = CliCommand::from_raw_args(&["--help".to_string()]);
    assert_eq!(
        run_cli_subcommand_with_io(&help_cmd, &off_opts, &mut out, &mut err).unwrap(),
        0
    );
    assert!(
        String::from_utf8(out.clone())
            .unwrap()
            .contains("mdm.exe --mcp")
    );

    out.clear();
    err.clear();
    let missing_tcreate_src = tmp.path().join("does_not_exist_torrent_src");
    let tcreate_err_cmd = CliCommand::from_raw_args(&[
        "torrent-create".to_string(),
        missing_tcreate_src.to_string_lossy().into_owned(),
    ]);
    assert_eq!(
        run_cli_subcommand_with_io(&tcreate_err_cmd, &off_opts, &mut out, &mut err).unwrap(),
        1
    );

    let tor_src_dir = tmp.path().join("torrent_source_bundle");
    std::fs::create_dir_all(&tor_src_dir).unwrap();
    std::fs::write(
        tor_src_dir.join("payload.bin"),
        b"mhs-torrent-create-smoke-bytes",
    )
    .unwrap();
    let tor_out_file = tmp.path().join("created_bundle.torrent");
    out.clear();
    err.clear();
    let tcreate_ok_cmd = CliCommand::from_raw_args(&[
        "torrent-create".to_string(),
        tor_src_dir.to_string_lossy().into_owned(),
        tor_out_file.to_string_lossy().into_owned(),
    ]);
    assert_eq!(
        run_cli_subcommand_with_io(&tcreate_ok_cmd, &off_opts, &mut out, &mut err).unwrap(),
        0,
        "torrent-create failed: {}",
        String::from_utf8_lossy(&err)
    );
    assert!(tor_out_file.is_file());
    out.clear();
    err.clear();
    let tinfo_created_cmd = CliCommand::from_raw_args(&[
        "torrent-info".to_string(),
        tor_out_file.to_string_lossy().into_owned(),
        "--json".to_string(),
    ]);
    assert_eq!(
        run_cli_subcommand_with_io(&tinfo_created_cmd, &off_opts, &mut out, &mut err).unwrap(),
        0
    );
    let created_info: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(created_info["name"], json!("torrent_source_bundle"));
    assert_eq!(created_info["fileCount"], json!(1));

    // 3. Optional end-to-end compiled `mdm.exe` smoke test when `mdm.exe` is built in target dir
    if let Some(mdm_exe) = find_compiled_mdm_exe() {
        let cfg_dir = tmp.path().join("mdm_smoke_cfg");
        let cli_out = Command::new(&mdm_exe)
            .args([
                "--shihab-config-dir",
                cfg_dir.to_str().unwrap(),
                "--cli",
                "status",
                "--json",
            ])
            .output()
            .expect("spawn mdm.exe --cli status --json");
        assert!(
            cli_out.status.success(),
            "mdm.exe --cli status --json failed: {}",
            String::from_utf8_lossy(&cli_out.stderr)
        );
        let arr: Value = serde_json::from_slice(&cli_out.stdout).expect("valid JSON array");
        assert!(arr.is_array());

        let mut mcp_child = Command::new(&mdm_exe)
            .args(["--shihab-config-dir", cfg_dir.to_str().unwrap(), "--mcp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn mdm.exe --mcp");
        {
            use std::io::Write as _;
            let stdin = mcp_child.stdin.as_mut().unwrap();
            writeln!(
                stdin,
                r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{}}}}"#
            )
            .unwrap();
            writeln!(stdin, r#"{{"jsonrpc":"2.0","id":2,"method":"tools/list"}}"#).unwrap();
        }
        let mcp_out = mcp_child.wait_with_output().expect("wait mdm.exe --mcp");
        assert!(mcp_out.status.success());
        let stdout_str = String::from_utf8(mcp_out.stdout).unwrap();
        let lines: Vec<Value> = stdout_str
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["result"]["protocolVersion"], json!("2024-11-05"));
        assert_eq!(lines[1]["result"]["tools"].as_array().unwrap().len(), 16);
    }
}

// ---------------------------------------------------------------------------
// Round 1 Security & Protocol Regressions
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round1_live_bridge_403_does_not_fallback_to_offline_store() {
    let tmp = TempDir::new().expect("tempdir");
    let (store, kernel) = make_test_kernel(&tmp);

    let seeded = kernel
        .add_capture(AddDownloadRequest {
            url: "https://cdn.example.com/seeded_item.zip".to_string(),
            file_name: Some("seeded_item.zip".to_string()),
            start_immediately: false,
            ..Default::default()
        })
        .expect("seed item");
    kernel.flush_downloads_now().expect("flush seeded item");
    let before_disk = std::fs::read_to_string(store.downloads_path()).expect("read downloads.json");

    kernel
        .modify_config(|cfg| {
            cfg.automation_api_enabled = false;
        })
        .expect("disable automation api");

    let bridge = start_bridge_server_with_options(
        kernel.clone(),
        BridgeServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            use_ambient_app_paths: false,
            ..Default::default()
        },
    )
    .await
    .expect("start bridge");
    let bridge_port = bridge.port();

    let mcp_opts = McpServerOptions {
        custom_config_dir: Some(store.base_dir().to_path_buf()),
        store: Some(store.clone()),
        bridge_port_override: Some(bridge_port),
        ..Default::default()
    };

    for (id, name, args) in [
        (101, "list_downloads", json!({})),
        (
            102,
            "add_download",
            json!({"url": "https://cdn.example.com/should_not_persist.zip", "start": false}),
        ),
        (
            103,
            "remove_downloads",
            json!({"id": &seeded.id, "deleteFile": false}),
        ),
    ] {
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": args }
        })
        .to_string();
        let resp = handle_mcp_line(&req, &mcp_opts).expect("mcp reply");
        let parsed: Value = serde_json::from_str(&resp).unwrap();
        let text = parsed["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("Local Automation API is disabled"),
            "MCP {name} must surface live 403 without offline fallback, got: {text}"
        );
    }

    let cli_opts = CliExecOptions {
        custom_config_dir: Some(store.base_dir().to_path_buf()),
        store: Some(store.clone()),
        bridge_port_override: Some(bridge_port),
        ..Default::default()
    };

    for args in [
        vec!["status".to_string(), "--json".to_string()],
        vec![
            "add".to_string(),
            "https://cdn.example.com/cli_bypass.zip".to_string(),
        ],
        vec!["remove".to_string(), seeded.id.clone()],
    ] {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let cmd = CliCommand::from_raw_args(&args);
        let rc = run_cli_subcommand_with_io(&cmd, &cli_opts, &mut out, &mut err).unwrap();
        assert_eq!(rc, 1, "CLI {:?} must fail on live 403", args);
        let err_str = String::from_utf8(err).unwrap();
        assert!(
            err_str.contains("Local Automation API is disabled"),
            "CLI {:?} stderr must surface 403 error, got: {err_str}",
            args
        );
    }

    assert_eq!(kernel.items_snapshot().len(), 1);
    let after_disk =
        std::fs::read_to_string(store.downloads_path()).expect("re-read downloads.json");
    assert_eq!(
        after_disk, before_disk,
        "mehedi_downloads.json must remain untouched when live Bridge returns 403"
    );

    bridge.shutdown_wait().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round1_trickle_slowloris_post_api_pair_hits_cumulative_408_and_frees_slot() {
    let tmp = TempDir::new().expect("tempdir");
    let (_store, kernel) = make_test_kernel(&tmp);

    let handle = start_remote_ui_server_with_options(
        kernel,
        RemoteUiServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            body_read_timeout: Duration::from_millis(180),
            write_timeout: Duration::from_millis(500),
            ..Default::default()
        },
    )
    .await
    .expect("start remote UI");
    let port = handle.port();

    let mut stream = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port)))
        .await
        .expect("connect remote UI");
    stream
        .write_all(
            format!(
                "POST /api/pair HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: 40\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .expect("write headers");
    stream.flush().await.expect("flush headers");

    // Trickle 1 byte every 55ms (well below the 180ms budget per frame) so only a cumulative
    // deadline (`timeout_at`) fires at ~180ms rather than waiting 40 * 55ms = 2.2s.
    let mut trickle_aborted_early = false;
    for _ in 0..12 {
        tokio::time::sleep(Duration::from_millis(55)).await;
        if stream.write_all(b"{").await.is_err() {
            trickle_aborted_early = true;
            break;
        }
        let _ = stream.flush().await;
    }

    let mut resp_buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut resp_buf)).await;
    let resp_head = String::from_utf8_lossy(&resp_buf);
    assert!(
        resp_head.starts_with("HTTP/1.1 408") || trickle_aborted_early,
        "expected cumulative 408 timeout on trickle body, got: {resp_head}"
    );

    // Follow-up request succeeds immediately, confirming connection slot is healthy.
    let client = make_http_client();
    let ok = client
        .get(format!("http://127.0.0.1:{port}/"))
        .send()
        .await
        .expect("follow-up GET /");
    assert_eq!(ok.status().as_u16(), 200);

    handle.shutdown_wait().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round1_atomic_remote_config_rmw_preserves_concurrent_mutations() {
    let tmp = TempDir::new().expect("tempdir");
    let (store, kernel) = make_test_kernel(&tmp);

    let handle = start_remote_ui_server_with_options(
        kernel.clone(),
        RemoteUiServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            ..Default::default()
        },
    )
    .await
    .expect("start remote UI");
    let port = handle.port();

    let pair_url = format!("http://127.0.0.1:{port}/api/pair");
    let mut expected_devices = 0usize;
    let mut paired_tokens = Vec::new();

    for round in 0..10 {
        let code = ensure_fresh_pairing_code(&kernel, true).expect("rotate code");
        let k1 = kernel.clone();
        let k2 = kernel.clone();
        let url_clone = pair_url.clone();

        let (pair_res, limit_res, fresh_res) = tokio::join!(
            tokio::spawn(async move {
                make_http_client()
                    .post(url_clone)
                    .json(&json!({"code": code, "device": format!("Phone-{round}")}))
                    .send()
                    .await
            }),
            tokio::task::spawn_blocking(move || k1.set_global_speed_limit(true, 1000 + round)),
            tokio::task::spawn_blocking(move || ensure_fresh_pairing_code(&k2, false))
        );

        assert!(limit_res.unwrap().is_ok());
        assert!(fresh_res.unwrap().is_ok());
        let resp = pair_res.unwrap().expect("pair http response");
        if resp.status().as_u16() == 200 {
            let v: Value = resp.json().await.unwrap();
            paired_tokens.push(v["token"].as_str().unwrap().to_string());
            expected_devices += 1;
        }
    }

    assert!(expected_devices >= 1, "at least one pairing must succeed");
    kernel.set_global_speed_limit(true, 4096).unwrap();

    // Concurrent forget + toggle_integration must not clobber each other
    let forget_tok = paired_tokens.pop().unwrap();
    expected_devices -= 1;
    let forget_url = format!("http://127.0.0.1:{port}/api/forget");
    let k_toggle = kernel.clone();
    let init_bi = kernel.config_snapshot().browser_integration_enabled;
    let (forget_res, toggle_res) = tokio::join!(
        tokio::spawn(async move {
            make_http_client()
                .post(forget_url)
                .header("Authorization", format!("Bearer {forget_tok}"))
                .json(&json!({}))
                .send()
                .await
        }),
        tokio::task::spawn_blocking(move || k_toggle.toggle_integration())
    );
    assert_eq!(forget_res.unwrap().unwrap().status().as_u16(), 200);
    assert!(toggle_res.unwrap().is_ok());

    let final_cfg = kernel.config_snapshot();
    assert_eq!(final_cfg.global_speed_limit_kb, 4096);
    assert_eq!(final_cfg.browser_integration_enabled, !init_bi);
    assert_eq!(final_cfg.paired_remote_devices.len(), expected_devices);

    let disk_cfg = store.load_config().expect("load disk config");
    assert_eq!(disk_cfg.global_speed_limit_kb, 4096);
    assert_eq!(disk_cfg.browser_integration_enabled, !init_bi);
    assert_eq!(disk_cfg.paired_remote_devices.len(), expected_devices);

    handle.shutdown_wait().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round1_ssrf_blocked_on_video_info_ytdlp_gallery_and_remote_ui() {
    let tmp = TempDir::new().expect("tempdir");
    let (store, kernel) = make_test_kernel(&tmp);

    let resolver_called = Arc::new(AtomicBool::new(false));
    let resolver_flag = resolver_called.clone();
    let bridge = start_bridge_server_with_options(
        kernel.clone(),
        BridgeServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            use_ambient_app_paths: false,
            hooks: BridgeHooks {
                video_info_resolver: Some(Arc::new(move |_url, _is_pl| {
                    let f = resolver_flag.clone();
                    Box::pin(async move {
                        f.store(true, Ordering::SeqCst);
                        Ok(json!({"ok": true}))
                    })
                })),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .expect("start bridge");
    let bridge_port = bridge.port();
    let bridge_token = store.load_or_create_bridge_token().expect("bridge token");

    let remote_handle = start_remote_ui_server_with_options(
        kernel.clone(),
        RemoteUiServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            ..Default::default()
        },
    )
    .await
    .expect("start remote UI");
    let remote_port = remote_handle.port();

    let remote_tok = "round1_remote_ssrf_token_1234567890";
    kernel
        .modify_config(|cfg| {
            cfg.paired_remote_devices.push(PairedRemoteDevice {
                device_id: "r1dev".to_string(),
                device_name: "Test Client".to_string(),
                token_hash: sha256_hex_lower(remote_tok),
                ..Default::default()
            });
        })
        .unwrap();

    let hook_called = Arc::new(AtomicBool::new(false));
    let hook_flag = hook_called.clone();
    let hook_fn: mhs_servers::McpVideoInfoFn = Arc::new(move |_url, _is_pl| {
        hook_flag.store(true, Ordering::SeqCst);
        Ok("{\"ok\":true}".to_string())
    });

    let mcp_opts = McpServerOptions {
        custom_config_dir: Some(store.base_dir().to_path_buf()),
        store: Some(store.clone()),
        bridge_port_override: Some(bridge_port),
        video_info_hook: Some(hook_fn.clone()),
        ..Default::default()
    };
    let cli_opts = CliExecOptions {
        custom_config_dir: Some(store.base_dir().to_path_buf()),
        store: Some(store.clone()),
        bridge_port_override: Some(bridge_port),
        video_info_hook: Some(hook_fn),
        ..Default::default()
    };

    let client = make_http_client();
    let bad_urls = [
        "http://127.0.0.1:8080/watch?v=1",
        "http://localhost/playlist",
        "http://169.254.169.254/latest/meta-data/",
        "http://[::1]/internal",
        "http://metadata.google.internal/computeMetadata/v1/",
        "file:///C:/Windows/win.ini",
    ];

    for bad_url in bad_urls {
        // 1. Bridge POST /shihab/video-info -> 400
        let b_resp = client
            .post(format!("http://127.0.0.1:{bridge_port}/shihab/video-info"))
            .header("X-MHS-Bridge-Token", &bridge_token)
            .json(&json!({"url": bad_url}))
            .send()
            .await
            .expect("bridge video-info ssrf");
        assert_eq!(b_resp.status().as_u16(), 400, "bridge must block {bad_url}");

        // 2. MCP video_info, playlist_info, start_video, start_playlist, start_gallery -> Error
        for (idx, tool) in [
            "video_info",
            "playlist_info",
            "start_video",
            "start_playlist",
            "start_gallery",
        ]
        .iter()
        .enumerate()
        {
            let req = json!({
                "jsonrpc": "2.0",
                "id": 200 + idx,
                "method": "tools/call",
                "params": { "name": tool, "arguments": { "url": bad_url } }
            })
            .to_string();
            let raw = handle_mcp_line(&req, &mcp_opts).unwrap();
            let v: Value = serde_json::from_str(&raw).unwrap();
            let txt = v["result"]["content"][0]["text"].as_str().unwrap();
            assert!(
                txt.starts_with("Error:"),
                "MCP {tool} must block {bad_url}, got: {txt}"
            );
        }

        // 3. CLI video-info, playlist-info, video-get, playlist-get, gallery-get -> exit 1
        for sub in [
            "video-info",
            "playlist-info",
            "video-get",
            "playlist-get",
            "gallery-get",
        ] {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let cmd = CliCommand::from_raw_args(&[sub.to_string(), bad_url.to_string()]);
            let rc = run_cli_subcommand_with_io(&cmd, &cli_opts, &mut out, &mut err).unwrap();
            assert_eq!(rc, 1, "CLI {sub} must block {bad_url}");
        }

        // 4. LAN Remote UI POST /api/add & /api/torrent (url form) -> 400
        for route in ["/api/add", "/api/torrent"] {
            let r_resp = client
                .post(format!("http://127.0.0.1:{remote_port}{route}"))
                .header("Authorization", format!("Bearer {remote_tok}"))
                .json(&json!({"url": bad_url}))
                .send()
                .await
                .expect("remote add ssrf");
            assert_eq!(
                r_resp.status().as_u16(),
                400,
                "Remote UI {route} must block {bad_url}"
            );
        }
    }

    assert!(
        !resolver_called.load(Ordering::SeqCst),
        "Bridge video_info_resolver must never be invoked for SSRF/invalid URLs"
    );
    assert!(
        !hook_called.load(Ordering::SeqCst),
        "MCP/CLI video_info_hook must never be invoked for SSRF/invalid URLs"
    );
    assert!(
        kernel.items_snapshot().is_empty(),
        "No SSRF items may be queued"
    );

    remote_handle.shutdown_wait().await;
    bridge.shutdown_wait().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_video_and_playlist_info_succeed_above_2_5s_via_35s_live_bridge_timeout() {
    let tmp = TempDir::new().expect("tempdir");
    let (store, kernel) = make_test_kernel(&tmp);

    let hooks = BridgeHooks {
        video_info_resolver: Some(Arc::new(|url, is_pl| {
            Box::pin(async move {
                // Exceeds fast 2.5s `LIVE_BRIDGE_TIMEOUT`, well within 35s `VIDEO_INFO_LIVE_BRIDGE_TIMEOUT`.
                tokio::time::sleep(Duration::from_millis(2750)).await;
                Ok(json!({
                    "ok": true,
                    "url": url,
                    "isPlaylist": is_pl,
                    "slowLiveBridge": true
                }))
            })
        })),
        ..Default::default()
    };

    let bridge = start_bridge_server_with_options(
        kernel.clone(),
        BridgeServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            use_ambient_app_paths: false,
            hooks,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let bridge_port = bridge.port();

    // 1. MCP `playlist_info` succeeds over live bridge at ~2.75s without hitting 2.5s fallback
    let mcp_opts = McpServerOptions {
        custom_config_dir: Some(store.base_dir().to_path_buf()),
        store: Some(store.clone()),
        bridge_port_override: Some(bridge_port),
        ..Default::default()
    };
    let mcp_req = json!({
        "jsonrpc": "2.0",
        "id": 901,
        "method": "tools/call",
        "params": {
            "name": "playlist_info",
            "arguments": { "url": "https://video.example.com/playlist?list=PL123" }
        }
    })
    .to_string();
    let mcp_raw =
        tokio::task::spawn_blocking(move || handle_mcp_line(&mcp_req, &mcp_opts).unwrap())
            .await
            .expect("mcp spawn_blocking");
    let mcp_val: Value = serde_json::from_str(&mcp_raw).unwrap();
    let mcp_txt = mcp_val["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("");
    let mcp_body: Value = serde_json::from_str(mcp_txt).expect("valid bridge JSON from MCP");
    assert_eq!(mcp_body["slowLiveBridge"], json!(true));
    assert_eq!(mcp_body["isPlaylist"], json!(true));

    // 2. CLI `video-info` succeeds over live bridge at ~2.75s without hitting 2.5s fallback
    let cli_opts = CliExecOptions {
        custom_config_dir: Some(store.base_dir().to_path_buf()),
        store: Some(store.clone()),
        bridge_port_override: Some(bridge_port),
        ..Default::default()
    };
    let (rc, out_bytes) = tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let cmd = CliCommand::from_raw_args(&[
            "video-info".to_string(),
            "https://video.example.com/watch?v=slow".to_string(),
        ]);
        let rc = run_cli_subcommand_with_io(&cmd, &cli_opts, &mut out, &mut err).unwrap();
        (rc, out)
    })
    .await
    .expect("cli spawn_blocking");
    assert_eq!(rc, 0);
    let cli_body: Value = serde_json::from_slice(&out_bytes).expect("valid bridge JSON from CLI");
    assert_eq!(cli_body["slowLiveBridge"], json!(true));
    assert_eq!(cli_body["isPlaylist"], json!(false));

    bridge.shutdown_wait().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn med02_remote_ui_pair_concurrent_burst_enforces_limit_without_toctou() {
    let tmp = TempDir::new().expect("tempdir");
    let (_store, kernel) = make_test_kernel(&tmp);

    let handle = start_remote_ui_server_with_options(
        kernel,
        RemoteUiServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            ..Default::default()
        },
    )
    .await
    .expect("start remote UI");
    let port = handle.port();

    let mut tasks = Vec::new();
    for _ in 0..12 {
        let url = format!("http://127.0.0.1:{port}/api/pair");
        tasks.push(tokio::spawn(async move {
            make_http_client()
                .post(url)
                .json(&json!({"code": "00000000", "device": "Burst"}))
                .send()
                .await
                .expect("pair burst response")
                .status()
                .as_u16()
        }));
    }

    let mut count_403 = 0usize;
    let mut count_429 = 0usize;
    for t in tasks {
        match t.await.expect("join burst task") {
            403 => count_403 += 1,
            429 => count_429 += 1,
            other => panic!("unexpected status in pairing burst: {other}"),
        }
    }
    assert_eq!(
        count_403, 5,
        "at most 5 concurrent failed pairing attempts may pass rate limiter"
    );
    assert_eq!(
        count_429, 7,
        "remaining concurrent pairing attempts must receive 429"
    );

    handle.shutdown_wait().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn med07_mcp_remove_downloads_delete_file_requires_exact_full_id() {
    let tmp = TempDir::new().expect("tempdir");
    let tmp_root = mhs_win32::get_long_path_no_verbatim(tmp.path())
        .unwrap_or_else(|_| tmp.path().to_path_buf());
    let (store, kernel) = make_test_kernel(&tmp);

    let dl_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let dl_dir_str = dl_dir.to_string_lossy().into_owned();
    kernel
        .modify_config(|c| {
            for cat in &mut c.categories {
                cat.default_folder = dl_dir_str.clone();
            }
        })
        .expect("redirect category folders into tempdir");

    let seeded_live = kernel
        .add_capture(AddDownloadRequest {
            url: "https://cdn.example.com/live_target.bin".to_string(),
            file_name: Some("live_target.bin".to_string()),
            save_directory: Some(dl_dir_str.clone()),
            start_immediately: false,
            ..Default::default()
        })
        .expect("seed live item");
    let live_id = seeded_live.id.clone();
    let live_file = PathBuf::from(&seeded_live.save_directory).join(&seeded_live.file_name);
    assert!(
        live_file.starts_with(&tmp_root),
        "test file must stay isolated inside tempdir: {}",
        live_file.display()
    );
    std::fs::create_dir_all(live_file.parent().unwrap()).unwrap();
    std::fs::write(&live_file, b"important-live-payload").unwrap();

    let bridge = start_bridge_server_with_options(
        kernel.clone(),
        BridgeServerOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            use_ambient_app_paths: false,
            ..Default::default()
        },
    )
    .await
    .expect("start bridge");

    let opts_live = McpServerOptions {
        custom_config_dir: Some(store.base_dir().to_path_buf()),
        store: Some(store.clone()),
        bridge_port_override: Some(bridge.port()),
        ..Default::default()
    };

    let call_mcp = |opts: &McpServerOptions, id_arg: &str, del_file: bool| -> String {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 700,
            "method": "tools/call",
            "params": {
                "name": "remove_downloads",
                "arguments": { "id": id_arg, "deleteFile": del_file }
            }
        })
        .to_string();
        let raw = handle_mcp_line(&req, opts).expect("mcp reply");
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        parsed["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    };

    // 1. Live mode: 6-char and 8-char prefixes MUST be rejected when deleteFile=true
    for prefix in [&live_id[..6], &live_id[..8]] {
        let txt = call_mcp(&opts_live, prefix, true);
        assert!(
            txt.starts_with("Error:") && txt.to_ascii_lowercase().contains("exact full"),
            "MCP remove_downloads(deleteFile=true) must reject prefix {prefix:?}, got: {txt}"
        );
        assert!(
            live_file.exists(),
            "disk file must NOT be deleted when prefix {prefix:?} is rejected"
        );
        assert!(kernel.items_snapshot().iter().any(|it| it.id == live_id));
    }

    // Exact full ID succeeds in live mode
    let ok_live = call_mcp(&opts_live, &live_id, true);
    assert!(
        ok_live.contains("Deleted"),
        "expected Deleted on exact full ID, got: {ok_live}"
    );
    assert!(!kernel.items_snapshot().iter().any(|it| it.id == live_id));
    assert!(!live_file.exists());

    bridge.shutdown_wait().await;

    // 2. Offline mode: short prefix MUST also be rejected when deleteFile=true
    let seeded_off = kernel
        .add_capture(AddDownloadRequest {
            url: "https://cdn.example.com/offline_target.bin".to_string(),
            file_name: Some("offline_target.bin".to_string()),
            save_directory: Some(dl_dir.to_string_lossy().into_owned()),
            start_immediately: false,
            ..Default::default()
        })
        .expect("seed offline item");
    kernel.flush_downloads_now().expect("flush offline item");
    let off_id = seeded_off.id.clone();
    let offline_file = PathBuf::from(&seeded_off.save_directory).join(&seeded_off.file_name);
    assert!(
        offline_file.starts_with(&tmp_root),
        "offline test file must stay isolated inside tempdir: {}",
        offline_file.display()
    );
    std::fs::create_dir_all(offline_file.parent().unwrap()).unwrap();
    std::fs::write(&offline_file, b"important-offline-payload").unwrap();

    let opts_offline = McpServerOptions {
        custom_config_dir: Some(store.base_dir().to_path_buf()),
        store: Some(store.clone()),
        bridge_port_override: Some(1),
        ..Default::default()
    };

    let off_prefix_err = call_mcp(&opts_offline, &off_id[..6], true);
    assert!(
        off_prefix_err.starts_with("Error:")
            && off_prefix_err.to_ascii_lowercase().contains("exact full"),
        "offline MCP deleteFile=true must reject 6-char prefix, got: {off_prefix_err}"
    );
    assert!(offline_file.exists());

    let off_exact_ok = call_mcp(&opts_offline, &off_id, true);
    assert!(
        off_exact_ok.contains("Removed 1"),
        "offline MCP deleteFile=true must succeed on exact full ID, got: {off_exact_ok}"
    );
    assert!(!offline_file.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn version_manager_cli_versions_switch_version_and_clean_updates() {
    use mhs_app::{
        GitHubReleaseAsset, InstallMode, ReleaseCatalogEntry, ReleaseCatalogResult,
        VersionSwitchDirection,
    };

    let tmp = TempDir::new().expect("tempdir");
    let (store, _kernel) = make_test_kernel(&tmp);

    let mock_catalog = ReleaseCatalogResult {
        ok: true,
        current_version: "2.2.0".to_string(),
        install_mode: InstallMode::Portable,
        releases: vec![
            ReleaseCatalogEntry {
                tag_name: "v2.3.0".to_string(),
                version: "2.3.0".to_string(),
                release_title: "v2.3.0 Release".to_string(),
                release_notes: "Faster downloads".to_string(),
                html_url: "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/tag/v2.3.0".to_string(),
                published_at: "2026-12-24T12:00:00Z".to_string(),
                is_prerelease: false,
                is_current: false,
                is_latest: true,
                direction: Some(VersionSwitchDirection::Upgrade),
                install_mode: InstallMode::Portable,
                primary_asset: Some(GitHubReleaseAsset {
                    name: "MHS-Download-Manager-Portable-2.3.0-x64.exe".to_string(),
                    size: 5_242_880,
                    browser_download_url: "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/download/v2.3.0/MHS-Download-Manager-Portable-2.3.0-x64.exe".to_string(),
                    ..Default::default()
                }),
                sha256_sums_asset: Some(GitHubReleaseAsset {
                    name: "SHA256SUMS.txt".to_string(),
                    size: 128,
                    browser_download_url: "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/download/v2.3.0/SHA256SUMS.txt".to_string(),
                    ..Default::default()
                }),
                extension_zip_asset: None,
            },
            ReleaseCatalogEntry {
                tag_name: "v2.0.1".to_string(),
                version: "2.0.1".to_string(),
                release_title: "v2.0.1 Legacy".to_string(),
                release_notes: "Earlier release".to_string(),
                html_url: "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/tag/v2.0.1".to_string(),
                published_at: "2026-11-10T10:00:00Z".to_string(),
                is_prerelease: false,
                is_current: false,
                is_latest: false,
                direction: Some(VersionSwitchDirection::Rollback),
                install_mode: InstallMode::Portable,
                primary_asset: Some(GitHubReleaseAsset {
                    name: "MHS-Download-Manager-Portable-2.0.1-x64.exe".to_string(),
                    size: 4_800_000,
                    browser_download_url: "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/download/v2.0.1/MHS-Download-Manager-Portable-2.0.1-x64.exe".to_string(),
                    ..Default::default()
                }),
                sha256_sums_asset: None,
                extension_zip_asset: None,
            },
        ],
        error_message: String::new(),
    };

    let cat_for_hook = mock_catalog.clone();
    let cli_opts = CliExecOptions {
        custom_config_dir: Some(store.base_dir().to_path_buf()),
        store: Some(store.clone()),
        bridge_port_override: Some(1),
        list_releases_hook: Some(Arc::new(move |_inc_pre| Ok(cat_for_hook.clone()))),
        switch_version_hook: Some(Arc::new(|tag, allow_reinstall, verify_only| {
            Ok(format!(
                "mock-switch tag={tag} reinstall={allow_reinstall} verify_only={verify_only}"
            ))
        })),
        ..Default::default()
    };

    // 1. Seed a real leftover update staging directory inside store.base_dir()/updates/stage_cli
    let stage_dir = store.base_dir().join("updates").join("stage_cli_01");
    std::fs::create_dir_all(&stage_dir).unwrap();
    std::fs::write(stage_dir.join("Setup-2.0.1.exe"), vec![0x77u8; 3072]).unwrap();

    // 2. `versions --json` reports releases, directions, asset sizes, SHA-256 flags, and stagingBytes
    let mut out = Vec::new();
    let mut err = Vec::new();
    let versions_json_cmd =
        CliCommand::from_raw_args(&["versions".to_string(), "--json".to_string()]);
    assert_eq!(
        run_cli_subcommand_with_io(&versions_json_cmd, &cli_opts, &mut out, &mut err).unwrap(),
        0
    );
    let v_json: Value = serde_json::from_slice(&out).expect("valid versions JSON");
    assert_eq!(v_json["ok"], json!(true));
    assert_eq!(v_json["currentVersion"], json!("2.2.0"));
    assert_eq!(v_json["installMode"], json!("Portable"));
    assert!(v_json["stagingBytes"].as_u64().unwrap() >= 3072);
    let rels = v_json["releases"].as_array().unwrap();
    assert_eq!(rels.len(), 2);
    assert_eq!(rels[0]["tagName"], json!("v2.3.0"));
    assert_eq!(rels[0]["direction"], json!("upgrade"));
    assert_eq!(rels[0]["assetSize"], json!(5_242_880));
    assert_eq!(rels[0]["hasSha256"], json!(true));
    assert_eq!(rels[1]["tagName"], json!("v2.0.1"));
    assert_eq!(rels[1]["direction"], json!("rollback"));
    assert_eq!(rels[1]["hasSha256"], json!(false));

    // `versions` text table output
    out.clear();
    err.clear();
    let versions_txt_cmd = CliCommand::from_raw_args(&["versions".to_string()]);
    assert_eq!(
        run_cli_subcommand_with_io(&versions_txt_cmd, &cli_opts, &mut out, &mut err).unwrap(),
        0
    );
    let versions_txt = String::from_utf8(out.clone()).unwrap();
    assert!(versions_txt.contains("v2.3.0") && versions_txt.contains("upgrade"));
    assert!(versions_txt.contains("v2.0.1") && versions_txt.contains("rollback"));

    // 3. `switch-version` missing tag fails cleanly with exit 1
    out.clear();
    err.clear();
    let missing_tag_cmd =
        CliCommand::from_raw_args(&["switch-version".to_string(), "--json".to_string()]);
    assert_eq!(
        run_cli_subcommand_with_io(&missing_tag_cmd, &cli_opts, &mut out, &mut err).unwrap(),
        1
    );
    let miss_json: Value = serde_json::from_slice(&out).expect("missing tag JSON");
    assert_eq!(miss_json["ok"], json!(false));

    // 4. `switch-version v2.0.1 --verify-only --json` dispatches cleanly
    out.clear();
    err.clear();
    let sw_verify_cmd = CliCommand::from_raw_args(&[
        "switch-version".to_string(),
        "v2.0.1".to_string(),
        "--verify-only".to_string(),
        "--json".to_string(),
    ]);
    assert_eq!(
        run_cli_subcommand_with_io(&sw_verify_cmd, &cli_opts, &mut out, &mut err).unwrap(),
        0
    );
    let sw_json: Value = serde_json::from_slice(&out).expect("switch-version JSON");
    assert_eq!(sw_json["ok"], json!(true));
    assert_eq!(sw_json["tag"], json!("v2.0.1"));
    assert_eq!(sw_json["verifyOnly"], json!(true));
    assert!(
        sw_json["message"]
            .as_str()
            .unwrap()
            .contains("verify_only=true")
    );

    // 5. Real unhooked `clean-updates --json` removes stage_cli_01 and reclaims bytes -> 0 B remaining
    out.clear();
    err.clear();
    let clean_cmd = CliCommand::from_raw_args(&["clean-updates".to_string(), "--json".to_string()]);
    assert_eq!(
        run_cli_subcommand_with_io(&clean_cmd, &cli_opts, &mut out, &mut err).unwrap(),
        0
    );
    let clean_json: Value = serde_json::from_slice(&out).expect("clean-updates JSON");
    assert_eq!(clean_json["ok"], json!(true));
    assert!(clean_json["filesRemoved"].as_u64().unwrap() >= 1);
    assert!(clean_json["dirsRemoved"].as_u64().unwrap() >= 1);
    assert!(clean_json["bytesReclaimed"].as_u64().unwrap() >= 3072);
    assert_eq!(clean_json["remainingStagingBytes"], json!(0));
    assert!(!stage_dir.exists());
    assert!(!store.base_dir().join("updates").exists());

    // 6. `--help` lists all three new version-manager commands
    out.clear();
    let help_cmd = CliCommand::from_raw_args(&["help".to_string()]);
    assert_eq!(
        run_cli_subcommand_with_io(&help_cmd, &cli_opts, &mut out, &mut err).unwrap(),
        0
    );
    let help_txt = String::from_utf8(out).unwrap();
    assert!(help_txt.contains("versions"));
    assert!(help_txt.contains("switch-version"));
    assert!(help_txt.contains("clean-updates"));
}
