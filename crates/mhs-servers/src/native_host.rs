use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mhs_core::error::{MhsError, MhsResult};
use mhs_core::models::BridgeStatusReply;
use mhs_core::serde_compat::strip_utf8_bom;
use mhs_storage::StateStore;
use mhs_win32::{
    instance_mutex_name, is_installer_mutex_active, is_named_mutex_active,
    spawn_detached_shell_execute,
};
use serde::Deserialize;
use serde_json::json;

use crate::bridge_http::YouTubeStreamsReply;

/// Maximum Native Messaging frame length (`16 MiB`) matching Chrome/Firefox & `NativeMessagingHost.cs`.
pub const MAX_NATIVE_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
/// Exact refusal message emitted when `Local\ShihabMehediIDM_InstallerActive` is held.
pub const INSTALLER_UPDATING_MESSAGE: &str =
    "MHS Download Manager is updating; please retry in a moment.";

const MAX_NATIVE_HTTP_HEADER_BYTES: usize = 65_536;
const MAX_NATIVE_HTTP_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_LAUNCH_POLL_TIMEOUT: Duration = Duration::from_millis(3200);
const DEFAULT_LAUNCH_POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Hook returning whether the installer mutex is active (defaults to `mhs_win32::is_installer_mutex_active`).
pub type NativeBoolProbeFn = Arc<dyn Fn() -> bool + Send + Sync>;
/// Hook returning whether a desktop instance mutex is active for `port`.
pub type NativeInstanceProbeFn = Arc<dyn Fn(u16) -> bool + Send + Sync>;
/// Hook launching `mdm.exe /fromhost` detached when the bridge is offline.
pub type NativeLauncherFn = Arc<dyn Fn(u16) -> MhsResult<()> + Send + Sync>;
/// Optional offline fallback resolver for `action: "yt-streams"` (Phase 5 `mhs-media`).
pub type NativeYtStreamsFn = Arc<dyn Fn(&str, &str) -> YouTubeStreamsReply + Send + Sync>;

/// Configuration and injectable hooks for [`run_native_messaging_loop_with_io`] & [`handle_native_frame`].
#[derive(Clone)]
pub struct NativeHostOptions {
    pub bridge_port: u16,
    pub custom_config_dir: Option<PathBuf>,
    pub store: Option<Arc<StateStore>>,
    pub is_installer_active: Option<NativeBoolProbeFn>,
    pub is_instance_active: Option<NativeInstanceProbeFn>,
    pub launch_app: Option<NativeLauncherFn>,
    pub yt_streams_fallback: Option<NativeYtStreamsFn>,
    pub launch_poll_timeout: Duration,
    pub launch_poll_interval: Duration,
}

impl NativeHostOptions {
    /// Creates default production options for `bridge_port` and optional `--shihab-config-dir`.
    pub fn new(bridge_port: u16, custom_config_dir: Option<PathBuf>) -> Self {
        Self {
            bridge_port,
            custom_config_dir,
            store: None,
            is_installer_active: None,
            is_instance_active: None,
            launch_app: None,
            yt_streams_fallback: None,
            launch_poll_timeout: DEFAULT_LAUNCH_POLL_TIMEOUT,
            launch_poll_interval: DEFAULT_LAUNCH_POLL_INTERVAL,
        }
    }

    fn resolve_store(&self) -> MhsResult<Arc<StateStore>> {
        if let Some(ref s) = self.store {
            return Ok(s.clone());
        }
        Ok(Arc::new(StateStore::new(
            self.custom_config_dir.as_deref(),
        )?))
    }

    fn check_installer_active(&self) -> bool {
        match self.is_installer_active {
            Some(ref probe) => probe(),
            None => is_installer_mutex_active(),
        }
    }

    fn check_instance_active(&self) -> bool {
        match self.is_instance_active {
            Some(ref probe) => probe(self.bridge_port),
            None => is_named_mutex_active(&instance_mutex_name(self.bridge_port)),
        }
    }

    fn invoke_launch_app(&self) -> MhsResult<()> {
        if let Some(ref launcher) = self.launch_app {
            return launcher(self.bridge_port);
        }
        let exe = std::env::current_exe()?;
        spawn_detached_shell_execute(&exe, "/fromhost", false)
            .map_err(|e| MhsError::Io(std::io::Error::other(e.to_string())))
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NativeEnvelope {
    action: Option<String>,
    capture: Option<serde_json::Value>,
    batch: Option<serde_json::Value>,
    video_id: Option<String>,
    visitor_data: Option<String>,
    force: Option<bool>,
}

enum HeaderRead {
    CleanEof,
    Truncated,
    Length(usize),
}

/// Runs the Chrome/Firefox Native Messaging 4-byte LE stdio loop on `stdin`/`stdout`.
///
/// Never writes any diagnostic text to `stdout`.
pub fn run_native_messaging_loop(
    bridge_port: u16,
    custom_config_dir: Option<&Path>,
) -> MhsResult<i32> {
    let options = NativeHostOptions::new(bridge_port, custom_config_dir.map(Path::to_path_buf));
    run_native_messaging_loop_with_options(&options)
}

/// Runs the Chrome/Firefox Native Messaging 4-byte LE stdio loop with explicit [`NativeHostOptions`].
pub fn run_native_messaging_loop_with_options(options: &NativeHostOptions) -> MhsResult<i32> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    run_native_messaging_loop_with_io(stdin.lock(), stdout.lock(), options)
}

/// Runs the Native Messaging 4-byte LE framed JSON loop over arbitrary `Read`/`Write` streams.
pub fn run_native_messaging_loop_with_io<R: Read, W: Write>(
    mut reader: R,
    mut writer: W,
    options: &NativeHostOptions,
) -> MhsResult<i32> {
    loop {
        let msg_len = match read_frame_header(&mut reader)? {
            HeaderRead::CleanEof => break,
            HeaderRead::Truncated => return Ok(1),
            HeaderRead::Length(len) => len,
        };

        if msg_len == 0 || msg_len > MAX_NATIVE_MESSAGE_BYTES {
            break;
        }

        let mut payload = vec![0u8; msg_len];
        if !read_exact_payload(&mut reader, &mut payload)? {
            break;
        }

        let input_json = String::from_utf8_lossy(&payload);
        let reply_json = handle_native_frame(&input_json, options);
        let reply_bytes = reply_json.as_bytes();
        let reply_bytes = if reply_bytes.len() > MAX_NATIVE_MESSAGE_BYTES {
            br#"{"ok":false,"app":"MHS Download Manager","message":"NativeHost reply exceeded 16 MiB limit"}"#
        } else {
            reply_bytes
        };

        let out_len = u32::try_from(reply_bytes.len())
            .map_err(|_| MhsError::Internal("native reply length overflow".into()))?;
        writer.write_all(&out_len.to_le_bytes())?;
        writer.write_all(reply_bytes)?;
        writer.flush()?;
    }

    Ok(0)
}

/// Processes a single UTF-8 JSON Native Messaging frame according to `NativeMessagingHost.cs`.
pub fn handle_native_frame(raw_json: &str, options: &NativeHostOptions) -> String {
    let clean = raw_json.trim_start_matches('\u{FEFF}').trim();
    let env: NativeEnvelope = match serde_json::from_str(clean) {
        Ok(v) => v,
        Err(err) => return build_native_error_json(&format!("NativeHost error: {err}")),
    };

    let action = env
        .action
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| "ping".to_string());

    if action == "get-bridge-token" {
        return match options
            .resolve_store()
            .and_then(|s| s.load_or_create_bridge_token())
        {
            Ok(token) => json!({
                "ok": true,
                "port": options.bridge_port,
                "token": token,
            })
            .to_string(),
            Err(err) => build_native_error_json(&format!("NativeHost error: {err}")),
        };
    }

    // Passive ping NEVER auto-launches mdm.exe.
    if action == "ping" {
        return match get_local_ping(options.bridge_port, Duration::from_millis(600)) {
            Ok(body) => body,
            Err(err) => build_native_error_json(&format!("NativeHost error: {err}")),
        };
    }

    // yt-streams proxies /shihab/yt-streams (or optional Phase 5 fallback) and NEVER auto-launches mdm.exe.
    if action == "yt-streams" {
        return handle_yt_streams(&env, options);
    }

    if options.check_installer_active() {
        return build_native_error_json(INSTALLER_UPDATING_MESSAGE);
    }

    if ensure_desktop_app_running(options) == LaunchGuardStatus::InstallerActive {
        return build_native_error_json(INSTALLER_UPDATING_MESSAGE);
    }

    let result = match action.as_str() {
        "capture" => match env.capture {
            Some(cap) => post_local_json(options, "/shihab/capture", &cap.to_string()),
            None => get_local_ping(options.bridge_port, Duration::from_millis(800)),
        },
        "capture-batch" => match env.batch {
            Some(batch) => post_local_json(options, "/shihab/capture-batch", &batch.to_string()),
            None => get_local_ping(options.bridge_port, Duration::from_millis(800)),
        },
        "show" => post_local_json(options, "/shihab/show", "{}"),
        "open-updater" => post_local_json(options, "/shihab/open-updater", "{}"),
        "toggle" => post_local_json(options, "/shihab/toggle", "{}"),
        "start-queue" => post_local_json(options, "/shihab/start-queue", "{}"),
        "exit" => post_local_json(options, "/shihab/exit", "{}"),
        _ => get_local_ping(options.bridge_port, Duration::from_millis(800)),
    };

    match result {
        Ok(body) => body,
        Err(err) => build_native_error_json(&format!("NativeHost error: {err}")),
    }
}

fn handle_yt_streams(env: &NativeEnvelope, options: &NativeHostOptions) -> String {
    let video_id = env.video_id.as_deref().unwrap_or("").trim();
    if video_id.is_empty() {
        let reply = YouTubeStreamsReply {
            ok: false,
            video_id: String::new(),
            error: "Invalid YouTube videoId.".to_string(),
            ..Default::default()
        };
        return serde_json::to_string(&reply)
            .unwrap_or_else(|_| r#"{"ok":false,"error":"Invalid YouTube videoId."}"#.to_string());
    }

    let visitor_data = env.visitor_data.as_deref().unwrap_or("").trim();
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("videoId", video_id);
    if !visitor_data.is_empty() {
        query.append_pair("visitorData", visitor_data);
    }
    if env.force == Some(true) {
        query.append_pair("force", "1");
    }
    let path = format!("/shihab/yt-streams?{}", query.finish());

    let token = options
        .resolve_store()
        .and_then(|s| s.load_or_create_bridge_token())
        .ok();

    if let Ok((status, body)) = http_loopback_request(
        options.bridge_port,
        "GET",
        &path,
        token.as_deref(),
        None,
        Duration::from_millis(9000),
    ) && (status == 200 || status == 400)
        && serde_json::from_str::<serde_json::Value>(&body).is_ok()
    {
        return body;
    }

    if let Some(ref fallback) = options.yt_streams_fallback {
        let reply = fallback(video_id, visitor_data);
        if let Ok(text) = serde_json::to_string(&reply) {
            return text;
        }
    }

    let offline_reply = YouTubeStreamsReply {
        ok: false,
        video_id: video_id.to_string(),
        error: "MHS Download Manager bridge is offline".to_string(),
        ..Default::default()
    };
    serde_json::to_string(&offline_reply).unwrap_or_else(|_| {
        r#"{"ok":false,"error":"MHS Download Manager bridge is offline"}"#.to_string()
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaunchGuardStatus {
    ReadyOrTimeout,
    InstallerActive,
}

fn ensure_desktop_app_running(options: &NativeHostOptions) -> LaunchGuardStatus {
    if get_local_ping(options.bridge_port, Duration::from_millis(500)).is_ok() {
        return LaunchGuardStatus::ReadyOrTimeout;
    }

    if options.check_installer_active() {
        return LaunchGuardStatus::InstallerActive;
    }

    if !options.check_instance_active() {
        let _ = options.invoke_launch_app();
    }

    let deadline = Instant::now() + options.launch_poll_timeout;
    let poll_interval = options.launch_poll_interval.max(Duration::from_millis(10));
    while Instant::now() < deadline {
        std::thread::sleep(poll_interval);
        if get_local_ping(options.bridge_port, Duration::from_millis(400)).is_ok() {
            return LaunchGuardStatus::ReadyOrTimeout;
        }
    }

    LaunchGuardStatus::ReadyOrTimeout
}

fn get_local_ping(port: u16, timeout: Duration) -> Result<String, String> {
    let effective = timeout.max(Duration::from_millis(250));
    let (status, body) = http_loopback_request(port, "GET", "/shihab/ping", None, None, effective)?;
    if (200..300).contains(&status) {
        Ok(body)
    } else {
        Err(format!("Bridge /shihab/ping returned HTTP {status}"))
    }
}

fn post_local_json(
    options: &NativeHostOptions,
    path: &str,
    json_body: &str,
) -> Result<String, String> {
    let token = options
        .resolve_store()
        .and_then(|s| s.load_or_create_bridge_token())
        .ok();
    let (status, body) = http_loopback_request(
        options.bridge_port,
        "POST",
        path,
        token.as_deref(),
        Some(json_body.as_bytes()),
        Duration::from_millis(3000),
    )?;
    if (200..300).contains(&status) || serde_json::from_str::<serde_json::Value>(&body).is_ok() {
        Ok(body)
    } else {
        Err(format!("Bridge {path} returned HTTP {status}"))
    }
}

pub(crate) fn http_loopback_request(
    port: u16,
    method: &str,
    path_and_query: &str,
    token: Option<&str>,
    body: Option<&[u8]>,
    timeout: Duration,
) -> Result<(u16, String), String> {
    if port == 0 {
        return Err("invalid bridge port 0".to_string());
    }
    if path_and_query.chars().any(|c| c.is_control()) {
        return Err("bridge request path contains disallowed control characters".to_string());
    }
    let clean_token = if let Some(tok) = token {
        let trimmed = tok.trim();
        if trimmed.chars().any(|c| c.is_control()) {
            return Err("bridge token contains disallowed control characters".to_string());
        }
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    } else {
        None
    };
    let deadline = std::time::Instant::now() + timeout;
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let mut stream =
        TcpStream::connect_timeout(&addr, timeout).map_err(|e| format!("connect failed: {e}"))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let mut req = Vec::with_capacity(256 + body.map_or(0, <[u8]>::len));
    let _ = write!(
        req,
        "{method} {path_and_query} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n"
    );
    if let Some(trimmed) = clean_token {
        let _ = write!(req, "X-MHS-Bridge-Token: {trimmed}\r\n");
    }
    if let Some(payload) = body {
        let _ = write!(
            req,
            "Content-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\n",
            payload.len()
        );
        req.extend_from_slice(b"\r\n");
        req.extend_from_slice(payload);
    } else {
        req.extend_from_slice(b"\r\n");
    }

    stream
        .write_all(&req)
        .and_then(|()| stream.flush())
        .map_err(|e| format!("write failed: {e}"))?;

    let mut raw = Vec::with_capacity(2048);
    let mut chunk = [0u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut content_len: Option<usize> = None;
    let mut is_chunked = false;
    let mut status_code: u16 = 0;

    loop {
        let now = std::time::Instant::now();
        if now >= deadline {
            return Err("read failed: timed out waiting for bridge HTTP response".to_string());
        }
        let rem = deadline.saturating_duration_since(now);
        let _ = stream.set_read_timeout(Some(rem));
        let n = match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(ref e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("read failed: {e}")),
        };
        if raw.len().saturating_add(n)
            > MAX_NATIVE_HTTP_HEADER_BYTES + MAX_NATIVE_HTTP_RESPONSE_BYTES + 512 * 1024
        {
            return Err("bridge HTTP response exceeded 4 MiB limit".to_string());
        }
        let prev_len = raw.len();
        raw.extend_from_slice(&chunk[..n]);

        if header_end.is_none() {
            let scan_from = prev_len.saturating_sub(3);
            if let Some(rel) = find_subslice(&raw[scan_from..], b"\r\n\r\n") {
                let pos = scan_from + rel;
                if pos + 4 > MAX_NATIVE_HTTP_HEADER_BYTES {
                    return Err("bridge HTTP response headers exceeded 64 KiB limit".to_string());
                }
                let (parsed_status, parsed_len, parsed_chunked) =
                    parse_http_response_headers(&raw[..pos])?;
                header_end = Some(pos);
                status_code = parsed_status;
                content_len = parsed_len;
                is_chunked = parsed_chunked;
            } else if raw.len() >= MAX_NATIVE_HTTP_HEADER_BYTES {
                return Err("bridge HTTP response headers exceeded 64 KiB limit".to_string());
            }
        }

        if let Some(h_end) = header_end {
            let body_slice = &raw[h_end + 4..];
            if is_chunked {
                match check_chunked_status(body_slice) {
                    ChunkedParseState::Complete => break,
                    ChunkedParseState::Malformed(msg) => return Err(msg),
                    ChunkedParseState::Incomplete => {
                        if body_slice.len() > MAX_NATIVE_HTTP_RESPONSE_BYTES + 512 * 1024 {
                            return Err("chunked response exceeded 4 MiB limit".to_string());
                        }
                    }
                }
            } else if let Some(expected) = content_len {
                if body_slice.len() >= expected {
                    break;
                }
            } else if body_slice.len() > MAX_NATIVE_HTTP_RESPONSE_BYTES {
                return Err("bridge HTTP response exceeded 4 MiB limit".to_string());
            }
        }
    }

    let Some(h_end) = header_end else {
        return Err("incomplete HTTP response headers".to_string());
    };
    let raw_body = &raw[h_end + 4..];
    let decoded_body = if is_chunked {
        decode_chunked_body(raw_body)?
    } else if let Some(expected) = content_len {
        if raw_body.len() < expected {
            return Err(format!(
                "truncated bridge HTTP response body: expected {expected} bytes, got {}",
                raw_body.len()
            ));
        }
        raw_body[..expected].to_vec()
    } else {
        raw_body.to_vec()
    };

    let clean_bytes = strip_utf8_bom(&decoded_body);
    let body_str = String::from_utf8_lossy(clean_bytes).into_owned();
    Ok((status_code, body_str))
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_http_response_headers(head_bytes: &[u8]) -> Result<(u16, Option<usize>, bool), String> {
    let head_str = std::str::from_utf8(head_bytes)
        .map_err(|_| "non-UTF8 HTTP response headers".to_string())?;
    let mut lines = head_str.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| "missing HTTP status line".to_string())?;
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| "invalid HTTP status line".to_string())?;

    let mut content_len: Option<usize> = None;
    let mut is_chunked = false;
    for line in lines {
        if line.contains('\r') || line.contains('\n') {
            return Err("malformed HTTP response header line".to_string());
        }
        if line.is_empty() {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            let k_trim = k.trim();
            let v_trim = v.trim();
            if k_trim.eq_ignore_ascii_case("content-length") {
                if v_trim.is_empty() || !v_trim.bytes().all(|b| b.is_ascii_digit()) {
                    return Err("invalid Content-Length header".to_string());
                }
                let parsed = v_trim.parse::<usize>().map_err(|_| {
                    "bridge HTTP response Content-Length exceeded 4 MiB limit".to_string()
                })?;
                if parsed > MAX_NATIVE_HTTP_RESPONSE_BYTES {
                    return Err(
                        "bridge HTTP response Content-Length exceeded 4 MiB limit".to_string()
                    );
                }
                if let Some(prev) = content_len {
                    if prev != parsed {
                        return Err("conflicting Content-Length headers".to_string());
                    }
                } else {
                    content_len = Some(parsed);
                }
            } else if k_trim.eq_ignore_ascii_case("transfer-encoding")
                && v_trim
                    .split(',')
                    .any(|tok| tok.trim().eq_ignore_ascii_case("chunked"))
            {
                is_chunked = true;
            }
        }
    }

    if is_chunked && content_len.is_some() {
        return Err("conflicting Transfer-Encoding and Content-Length headers".to_string());
    }

    Ok((status_code, content_len, is_chunked))
}

enum ChunkedParseState {
    Complete,
    Incomplete,
    Malformed(String),
}

fn check_chunked_status(input: &[u8]) -> ChunkedParseState {
    parse_chunked_body(input, None)
}

fn decode_chunked_body(input: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    match parse_chunked_body(input, Some(&mut out)) {
        ChunkedParseState::Complete => Ok(out),
        ChunkedParseState::Incomplete => Err("truncated chunked response body".to_string()),
        ChunkedParseState::Malformed(msg) => Err(msg),
    }
}

fn parse_chunked_body(mut input: &[u8], mut out: Option<&mut Vec<u8>>) -> ChunkedParseState {
    let mut total_decoded: usize = 0;

    while let Some(crlf) = find_subslice(input, b"\r\n") {
        let line_bytes = &input[..crlf];
        if line_bytes.contains(&b'\n') || line_bytes.contains(&b'\r') {
            return ChunkedParseState::Malformed("bare CR/LF in chunk header".to_string());
        }
        let Ok(size_line) = std::str::from_utf8(line_bytes) else {
            return ChunkedParseState::Malformed("non-UTF8 chunk header".to_string());
        };
        let hex_raw = size_line.split(';').next().unwrap_or("");
        let hex_part = hex_raw.trim_matches(|c| c == ' ' || c == '\t');
        if hex_part.is_empty() || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return ChunkedParseState::Malformed("invalid chunk size".to_string());
        }
        let Ok(chunk_len) = usize::from_str_radix(hex_part, 16) else {
            return ChunkedParseState::Malformed("chunk size overflow".to_string());
        };

        input = &input[crlf + 2..];
        if chunk_len == 0 {
            if input.starts_with(b"\r\n") {
                return ChunkedParseState::Complete;
            }
            if input.starts_with(b"\n") {
                return ChunkedParseState::Malformed(
                    "invalid CR/LF after terminating zero chunk".to_string(),
                );
            }
            if let Some(end_pos) = find_subslice(input, b"\r\n\r\n") {
                if end_pos + 4 > MAX_NATIVE_HTTP_HEADER_BYTES {
                    return ChunkedParseState::Malformed(
                        "chunked trailers exceeded 64 KiB limit".to_string(),
                    );
                }
                let Ok(trailer_str) = std::str::from_utf8(&input[..end_pos]) else {
                    return ChunkedParseState::Malformed("non-UTF8 chunked trailers".to_string());
                };
                for line in trailer_str.split("\r\n") {
                    if line.is_empty()
                        || line.contains('\r')
                        || line.contains('\n')
                        || !line.contains(':')
                    {
                        return ChunkedParseState::Malformed(
                            "malformed chunked trailer header".to_string(),
                        );
                    }
                }
                return ChunkedParseState::Complete;
            }
            if input.len() >= MAX_NATIVE_HTTP_HEADER_BYTES {
                return ChunkedParseState::Malformed(
                    "chunked trailers exceeded 64 KiB limit".to_string(),
                );
            }
            return ChunkedParseState::Incomplete;
        }

        let Some(next_total) = total_decoded.checked_add(chunk_len) else {
            return ChunkedParseState::Malformed(
                "chunked response exceeded 4 MiB limit".to_string(),
            );
        };
        if next_total > MAX_NATIVE_HTTP_RESPONSE_BYTES {
            return ChunkedParseState::Malformed(
                "chunked response exceeded 4 MiB limit".to_string(),
            );
        }
        total_decoded = next_total;

        let Some(needed) = chunk_len.checked_add(2) else {
            return ChunkedParseState::Malformed("chunk size overflow".to_string());
        };
        if input.len() < needed {
            if input.len() > chunk_len && input[chunk_len] != b'\r' {
                return ChunkedParseState::Malformed(
                    "missing CRLF after chunk payload".to_string(),
                );
            }
            return ChunkedParseState::Incomplete;
        }
        if &input[chunk_len..chunk_len + 2] != b"\r\n" {
            return ChunkedParseState::Malformed("missing CRLF after chunk payload".to_string());
        }

        if let Some(buf) = out.as_deref_mut() {
            buf.extend_from_slice(&input[..chunk_len]);
        }
        input = &input[needed..];
    }

    if input.len() >= MAX_NATIVE_HTTP_HEADER_BYTES {
        return ChunkedParseState::Malformed(
            "chunked header line exceeded 64 KiB limit".to_string(),
        );
    }
    ChunkedParseState::Incomplete
}

fn build_native_error_json(message: &str) -> String {
    let reply = BridgeStatusReply {
        ok: false,
        app: Some("MHS Download Manager".to_string()),
        version: Some(env!("CARGO_PKG_VERSION").to_string()),
        message: Some(message.to_string()),
        ..Default::default()
    };
    serde_json::to_string(&reply).unwrap_or_else(|_| {
        format!(
            r#"{{"ok":false,"app":"MHS Download Manager","message":{}}}"#,
            serde_json::to_string(message).unwrap_or_else(|_| "\"error\"".to_string())
        )
    })
}

fn read_frame_header<R: Read>(reader: &mut R) -> MhsResult<HeaderRead> {
    let mut buf = [0u8; 4];
    let mut offset = 0usize;
    while offset < 4 {
        match reader.read(&mut buf[offset..]) {
            Ok(0) => {
                return Ok(if offset == 0 {
                    HeaderRead::CleanEof
                } else {
                    HeaderRead::Truncated
                });
            }
            Ok(n) => offset += n,
            Err(ref e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(MhsError::Io(e)),
        }
    }
    let len = u32::from_le_bytes(buf) as usize;
    Ok(HeaderRead::Length(len))
}

fn read_exact_payload<R: Read>(reader: &mut R, dst: &mut [u8]) -> MhsResult<bool> {
    let mut offset = 0usize;
    while offset < dst.len() {
        match reader.read(&mut dst[offset..]) {
            Ok(0) => return Ok(false),
            Ok(n) => offset += n,
            Err(ref e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(MhsError::Io(e)),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn http_loopback_request_rejects_control_chars_in_token_and_path() {
        let crlf_tok = http_loopback_request(
            45779,
            "GET",
            "/shihab/ping",
            Some("tok\r\nX-Evil: 1"),
            None,
            Duration::from_millis(200),
        )
        .unwrap_err();
        assert!(
            crlf_tok.contains("control characters"),
            "expected control char error, got {crlf_tok}"
        );

        let crlf_path = http_loopback_request(
            45779,
            "GET",
            "/shihab/ping\r\nEvil: 1",
            Some("clean-token"),
            None,
            Duration::from_millis(200),
        )
        .unwrap_err();
        assert!(
            crlf_path.contains("control characters"),
            "expected control char error on path, got {crlf_path}"
        );
    }

    #[test]
    fn http_loopback_request_enforces_overall_deadline_across_trickle_reads() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind trickle server");
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                let mut req_buf = [0u8; 512];
                let _ = stream.read(&mut req_buf);
                // Trickle chunks every 45ms indefinitely past a 120ms client deadline:
                // per-read timeouts never expire, so only an overall Instant deadline stops it promptly.
                for _ in 0..15 {
                    if stream.write_all(b"HTTP/1.1 ").is_err() {
                        break;
                    }
                    let _ = stream.flush();
                    std::thread::sleep(Duration::from_millis(45));
                }
            }
        });

        let start = Instant::now();
        let err = http_loopback_request(
            port,
            "GET",
            "/shihab/ping",
            None,
            None,
            Duration::from_millis(120),
        )
        .unwrap_err();
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_millis(500),
            "trickle response bypassed overall timeout deadline ({elapsed:?}): {err}"
        );
        assert!(
            err.to_ascii_lowercase().contains("timed out")
                || err.to_ascii_lowercase().contains("10060"),
            "expected timeout error, got {err}"
        );
        let _ = srv.join();
    }
}
