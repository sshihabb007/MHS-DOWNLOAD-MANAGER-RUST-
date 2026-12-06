use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::fmt::Write as _;
use std::io::Write as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::windows::io::AsRawSocket;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use chrono::{DateTime, Duration as ChronoDuration, Local, Utc};
use http::header::{
    AUTHORIZATION, CACHE_CONTROL, CONNECTION, CONTENT_TYPE, HOST, ORIGIN, REFERRER_POLICY, VARY,
    X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use mhs_app::{AddDownloadRequest, AppKernel, StatusFilter, validate_torrent_payload_bytes};
use mhs_core::error::{MhsError, MhsResult};
use mhs_core::format::{format_bytes, format_speed_with_suffix};
use mhs_core::models::{AppConfig, PairedRemoteDevice};
use mhs_core::ssrf::{is_disallowed_hostname, validate_external_uri};
use mhs_engine::MAIN_QUEUE_NAME;
use mhs_net::{AdapterSource, Win32AdapterSource};
use mhs_storage::{generate_random_eight_digit_code, generate_secure_random_hex_token};
use mhs_win32::acl::{apply_restricted_dir_acl, create_restricted_file, get_netbios_computer_name};
use mhs_win32::{disable_handle_inheritance, has_reparse_point_in_path};
use qrcode::{Color, EcLevel, QrCode};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::bridge_http::{
    BodyReadError, TimeoutWriteStream, chrome_origin_regex, firefox_origin_regex,
    has_control_or_line_break, is_valid_port_suffix, parse_content_length_header, parse_json_body,
    read_bounded_incoming_body, serialize_json_or_fallback, total_header_bytes, try_bind_once,
};

/// Default LAN Remote Web UI port (`0.0.0.0:8463`).
pub const DEFAULT_REMOTE_UI_PORT: u16 = 8463;
/// Maximum accepted Remote UI HTTP header size (`16 KiB`).
pub const MAX_REMOTE_HEADER_BYTES: usize = 16 * 1024;
/// Maximum accepted Remote UI JSON body size (`64 KiB`).
pub const MAX_REMOTE_JSON_BODY_BYTES: usize = 64 * 1024;
/// Maximum accepted Remote UI `.torrent` upload payload (`2 MiB`).
pub const MAX_REMOTE_TORRENT_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Maximum concurrent Remote UI connections (`32`).
pub const MAX_CONCURRENT_REMOTE_CONNECTIONS: usize = 32;
/// Maximum failed `/api/pair` attempts per IP within 60 seconds (`5`).
pub const MAX_PAIR_ATTEMPTS_PER_MINUTE: usize = 5;
/// Maximum consecutive failed `/api/pair` attempts across all IPs before invalidating the active pairing code (`20`).
pub const MAX_GLOBAL_CONSECUTIVE_PAIR_FAILURES: usize = 20;

const MAX_TRACKED_RATE_LIMIT_IPS: usize = 2048;
const MAX_STORED_REMOTE_TORRENTS: usize = 32;
const LOCAL_HOST_CACHE_TTL: Duration = Duration::from_secs(10);
const DEFAULT_REMOTE_TIMEOUT: Duration = Duration::from_secs(6);
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);

/// Configuration options for [`start_remote_ui_server_with_options`].
#[derive(Clone)]
pub struct RemoteUiServerOptions {
    pub bind_addr: SocketAddr,
    pub body_read_timeout: Duration,
    pub write_timeout: Duration,
    pub extra_allowed_hosts: Vec<String>,
    pub cancel: CancellationToken,
}

impl Default for RemoteUiServerOptions {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), DEFAULT_REMOTE_UI_PORT),
            body_read_timeout: DEFAULT_REMOTE_TIMEOUT,
            write_timeout: DEFAULT_REMOTE_TIMEOUT,
            extra_allowed_hosts: Vec::new(),
            cancel: CancellationToken::new(),
        }
    }
}

/// Handle to a running `:8463` LAN Remote Web UI server.
pub struct RemoteUiServerHandle {
    local_addr: SocketAddr,
    listener_raw_socket: isize,
    cancel: CancellationToken,
    accept_task: Mutex<Option<JoinHandle<()>>>,
}

impl RemoteUiServerHandle {
    /// Bound socket address (`0.0.0.0:<port>` or loopback test address).
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Bound TCP port.
    pub fn port(&self) -> u16 {
        self.local_addr.port()
    }

    /// Raw Win32 socket handle of the listening socket (for handle-inheritance verification).
    pub fn listener_raw_socket(&self) -> isize {
        self.listener_raw_socket
    }

    /// Returns a clone of the server shutdown [`CancellationToken`].
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// Signals graceful shutdown without awaiting the accept task.
    pub fn shutdown(&self) {
        self.cancel.cancel();
    }

    /// Signals graceful shutdown and awaits accept loop + active connection drain.
    pub async fn shutdown_wait(self) {
        self.cancel.cancel();
        let handle = self
            .accept_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(h) = handle {
            let _ = h.await;
        }
    }
}

impl Drop for RemoteUiServerHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(handle) = self
            .accept_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.abort();
        }
    }
}

struct LocalHostsCache {
    hosts: HashSet<String>,
    loaded_at: Option<Instant>,
}

struct PairRateLimiter {
    failed_by_ip: HashMap<String, Vec<Instant>>,
    global_consecutive_failures: usize,
    last_failed_code: String,
}

impl PairRateLimiter {
    fn new() -> Self {
        Self {
            failed_by_ip: HashMap::new(),
            global_consecutive_failures: 0,
            last_failed_code: String::new(),
        }
    }

    /// Atomically checks the per-IP rate limit and reserves an attempt slot BEFORE reading the
    /// request body, preventing concurrent-burst TOCTOU bypasses. Successful pairings call
    /// [`Self::release_success`] to free their slot and reset global failures.
    fn try_reserve_attempt(&mut self, ip_key: &str) -> Option<Instant> {
        let now = Instant::now();
        if self.failed_by_ip.len() > 256 {
            self.failed_by_ip.retain(|_, hits| {
                hits.retain(|&ts| now.saturating_duration_since(ts) <= RATE_LIMIT_WINDOW);
                !hits.is_empty()
            });
            if self.failed_by_ip.len() >= MAX_TRACKED_RATE_LIMIT_IPS
                && !self.failed_by_ip.contains_key(ip_key)
                && let Some(oldest_key) = self
                    .failed_by_ip
                    .iter()
                    .min_by_key(|(_, hits)| hits.last().copied().unwrap_or(now))
                    .map(|(k, _)| k.clone())
            {
                self.failed_by_ip.remove(&oldest_key);
            }
        }
        let hits = self.failed_by_ip.entry(ip_key.to_string()).or_default();
        hits.retain(|&ts| now.saturating_duration_since(ts) <= RATE_LIMIT_WINDOW);
        if hits.len() >= MAX_PAIR_ATTEMPTS_PER_MINUTE {
            return None;
        }
        hits.push(now);
        Some(now)
    }

    fn release_success(&mut self, ip_key: &str, reserved_at: Instant) {
        if let Some(hits) = self.failed_by_ip.get_mut(ip_key) {
            if let Some(pos) = hits.iter().rposition(|&ts| ts == reserved_at) {
                hits.remove(pos);
            }
            if hits.is_empty() {
                self.failed_by_ip.remove(ip_key);
            }
        }
        self.global_consecutive_failures = 0;
        self.last_failed_code.clear();
    }

    /// Increments the global consecutive failure counter for `active_code` across all IPs.
    /// Returns `true` when [`MAX_GLOBAL_CONSECUTIVE_PAIR_FAILURES`] is reached and the active
    /// pairing code must be invalidated.
    fn record_global_failure(&mut self, active_code: &str) -> bool {
        let code_trimmed = active_code.trim();
        if code_trimmed.is_empty() {
            return false;
        }
        if !constant_time_str_eq(&self.last_failed_code, code_trimmed) {
            self.last_failed_code = code_trimmed.to_string();
            self.global_consecutive_failures = 0;
        }
        self.global_consecutive_failures = self.global_consecutive_failures.saturating_add(1);
        if self.global_consecutive_failures >= MAX_GLOBAL_CONSECUTIVE_PAIR_FAILURES {
            self.global_consecutive_failures = 0;
            self.last_failed_code.clear();
            true
        } else {
            false
        }
    }
}

struct RemoteState {
    kernel: Arc<AppKernel>,
    bound_port: u16,
    body_read_timeout: Duration,
    write_timeout: Duration,
    extra_allowed_hosts: Vec<String>,
    hosts_cache: Mutex<LocalHostsCache>,
    rate_limiter: Mutex<PairRateLimiter>,
    connection_gate: Arc<Semaphore>,
}

/// Computes lowercase 64-char SHA-256 hex digest of `input`.
pub fn sha256_hex_lower(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(64);
    for &b in digest.as_slice() {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Fail-closed pairing code expiry verification: empty or unparseable expiry == expired (`false`).
pub fn is_pairing_code_valid_not_expired(cfg: &AppConfig, now_utc: DateTime<Utc>) -> bool {
    let code = cfg.remote_pairing_code.trim();
    let exp_raw = cfg.remote_pairing_expires_utc.trim();
    if code.is_empty() || exp_raw.is_empty() {
        return false;
    }
    let Ok(exp_dt) = DateTime::parse_from_rfc3339(exp_raw) else {
        return false;
    };
    now_utc <= exp_dt.with_timezone(&Utc)
}

/// Ensures `cfg` holds an active non-expired 8-digit pairing code, rotating & persisting when missing, expired, or `force_rotate`.
pub fn ensure_fresh_pairing_code(kernel: &AppKernel, force_rotate: bool) -> MhsResult<String> {
    kernel.try_modify_config(|cfg| {
        let now = Utc::now();
        if !force_rotate && is_pairing_code_valid_not_expired(cfg, now) {
            return Ok((false, cfg.remote_pairing_code.clone()));
        }
        let code = generate_random_eight_digit_code();
        cfg.remote_pairing_code = code.clone();
        cfg.remote_pairing_expires_utc = (now + ChronoDuration::minutes(10)).to_rfc3339();
        Ok((true, code))
    })
}

/// Returns the primary non-loopback up IPv4 LAN address (falling back to `"127.0.0.1"`).
pub fn get_primary_lan_ip() -> String {
    if let Ok(adapters) = Win32AdapterSource::new().list_adapters() {
        for nic in adapters {
            if nic.is_up
                && !nic.is_loopback
                && let Some(v4) = nic.ipv4_addrs.first()
            {
                return v4.to_string();
            }
        }
    }
    "127.0.0.1".to_string()
}

/// Returns the LAN Remote Web UI dashboard base URL (`http://<lan-ip>:<port>`).
pub fn get_local_lan_dashboard_url(port: u16) -> String {
    let effective = if port == 0 {
        DEFAULT_REMOTE_UI_PORT
    } else {
        port
    };
    format!("http://{}:{effective}", get_primary_lan_ip())
}

/// Encodes `text` as a square boolean QR module matrix `(width, row_major_dark_modules)`.
pub fn render_qr_matrix(text: &str) -> MhsResult<(usize, Vec<bool>)> {
    let payload = if text.trim().is_empty() {
        "http://127.0.0.1:8463"
    } else {
        text
    };
    let qr = QrCode::with_error_correction_level(payload.as_bytes(), EcLevel::L)
        .map_err(|e| MhsError::Internal(format!("QR code encode failed: {e}")))?;
    let width = qr.width();
    let modules = qr
        .to_colors()
        .into_iter()
        .map(|c| c == Color::Dark)
        .collect();
    Ok((width, modules))
}

/// Renders `text` as a Unicode half-block terminal QR code matching `ShihabQrCodeEncoder.RenderTerminalUnicode`.
pub fn render_qr_unicode(text: &str) -> MhsResult<String> {
    let (n, matrix) = render_qr_matrix(text)?;
    let border = 2usize;
    let total = n + border * 2;
    let is_dark = |x: usize, y: usize| -> bool {
        x >= border
            && x < border + n
            && y >= border
            && y < border + n
            && matrix[(y - border) * n + (x - border)]
    };

    let mut sb = String::with_capacity((total + 2) * total.div_ceil(2));
    for y in (0..total).step_by(2) {
        for x in 0..total {
            let top_dark = is_dark(x, y);
            let bot_dark = y + 1 < total && is_dark(x, y + 1);
            match (top_dark, bot_dark) {
                (false, false) => sb.push('\u{2588}'),
                (true, true) => sb.push(' '),
                (false, true) => sb.push('\u{2580}'),
                (true, false) => sb.push('\u{2584}'),
            }
        }
        sb.push('\n');
    }
    Ok(sb)
}

/// Starts the LAN Remote Web UI server at `addr` with default options.
pub async fn start_remote_ui_server(
    addr: SocketAddr,
    kernel: Arc<AppKernel>,
) -> MhsResult<RemoteUiServerHandle> {
    start_remote_ui_server_with_options(
        kernel,
        RemoteUiServerOptions {
            bind_addr: addr,
            ..Default::default()
        },
    )
    .await
}

/// Starts the LAN Remote Web UI server with explicit [`RemoteUiServerOptions`].
pub async fn start_remote_ui_server_with_options(
    kernel: Arc<AppKernel>,
    options: RemoteUiServerOptions,
) -> MhsResult<RemoteUiServerHandle> {
    let _ = ensure_fresh_pairing_code(&kernel, false);
    let (listener, local_addr, raw_socket) =
        try_bind_once(options.bind_addr).map_err(MhsError::Io)?;

    let state = Arc::new(RemoteState {
        kernel,
        bound_port: local_addr.port(),
        body_read_timeout: options.body_read_timeout,
        write_timeout: options.write_timeout,
        extra_allowed_hosts: options.extra_allowed_hosts,
        hosts_cache: Mutex::new(LocalHostsCache {
            hosts: HashSet::new(),
            loaded_at: None,
        }),
        rate_limiter: Mutex::new(PairRateLimiter::new()),
        connection_gate: Arc::new(Semaphore::new(MAX_CONCURRENT_REMOTE_CONNECTIONS)),
    });

    let cancel_loop = options.cancel.clone();
    let accept_task = tokio::spawn(async move {
        let mut active_conns = JoinSet::new();

        loop {
            while active_conns.try_join_next().is_some() {}

            tokio::select! {
                biased;
                _ = cancel_loop.cancelled() => {
                    break;
                }
                accepted = listener.accept() => {
                    let Ok((stream, peer_addr)) = accepted else {
                        if cancel_loop.is_cancelled() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        continue;
                    };
                    let Ok(permit) = state.connection_gate.clone().try_acquire_owned() else {
                        drop(stream);
                        continue;
                    };
                    let _ = disable_handle_inheritance(stream.as_raw_socket() as isize);
                    let _ = stream.set_nodelay(true);
                    let conn_state = state.clone();
                    let conn_cancel = cancel_loop.clone();
                    let remote_ip = peer_addr.ip().to_string();
                    active_conns.spawn(async move {
                        serve_remote_connection(stream, remote_ip, conn_state, conn_cancel, permit)
                            .await;
                    });
                }
            }
        }

        drop(listener);
        let _ = tokio::time::timeout(Duration::from_millis(500), async {
            while active_conns.join_next().await.is_some() {}
        })
        .await;
    });

    Ok(RemoteUiServerHandle {
        local_addr,
        listener_raw_socket: raw_socket,
        cancel: options.cancel,
        accept_task: Mutex::new(Some(accept_task)),
    })
}

async fn serve_remote_connection(
    stream: TcpStream,
    remote_ip: String,
    state: Arc<RemoteState>,
    cancel: CancellationToken,
    permit: OwnedSemaphorePermit,
) {
    let _permit = permit;
    let io = TokioIo::new(TimeoutWriteStream::new(stream, state.write_timeout));
    let svc = service_fn(move |req: Request<Incoming>| {
        let st = state.clone();
        let ip = remote_ip.clone();
        async move { Ok::<_, Infallible>(handle_remote_request(req, ip, st).await) }
    });

    let conn = server_http1::Builder::new()
        .timer(TokioTimer::new())
        .keep_alive(false)
        .header_read_timeout(DEFAULT_REMOTE_TIMEOUT)
        .max_buf_size(MAX_REMOTE_HEADER_BYTES)
        .serve_connection(io, svc);
    tokio::pin!(conn);

    tokio::select! {
        biased;
        _ = &mut conn => {}
        _ = cancel.cancelled() => {
            conn.as_mut().graceful_shutdown();
            let _ = tokio::time::timeout(Duration::from_millis(400), &mut conn).await;
        }
    }
}

async fn handle_remote_request(
    req: Request<Incoming>,
    remote_ip: String,
    state: Arc<RemoteState>,
) -> Response<axum::body::Body> {
    if total_header_bytes(&req) > MAX_REMOTE_HEADER_BYTES {
        return remote_json_response(
            StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
            r#"{"ok":false,"error":"Request headers exceed 16 KB limit."}"#,
            None,
        );
    }

    if !is_valid_remote_host_headers(req.headers(), &state) {
        return remote_json_response(
            StatusCode::FORBIDDEN,
            r#"{"ok":false,"error":"Untrusted Host header rejected."}"#,
            None,
        );
    }

    let origin_cors = match evaluate_remote_origin(req.headers(), state.bound_port) {
        RemoteOriginVerdict::SameOrigin => None,
        RemoteOriginVerdict::Extension(ext) => Some(ext),
        RemoteOriginVerdict::Rejected => {
            return remote_json_response(
                StatusCode::FORBIDDEN,
                r#"{"ok":false,"error":"Cross-origin request rejected."}"#,
                None,
            );
        }
    };
    let cors_ref = origin_cors.as_deref();

    if req.method() == Method::OPTIONS {
        return remote_empty_204_response(cors_ref);
    }

    let path = req.uri().path().to_string();
    if req.method() == Method::GET && path == "/" {
        let nonce = generate_secure_random_hex_token(16);
        let csp = format!(
            "default-src 'none'; script-src 'nonce-{nonce}'; style-src 'unsafe-inline'; connect-src 'self'; img-src 'self'; base-uri 'none'; frame-ancestors 'none'"
        );
        return remote_html_response(build_remote_web_app_html(&nonce), &csp);
    }

    if req.method() == Method::POST
        && path.starts_with("/api/")
        && !is_json_content_type(req.headers())
    {
        return remote_json_response(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            r#"{"ok":false,"error":"Content-Type: application/json is required."}"#,
            cors_ref,
        );
    }

    if path == "/api/pair" && req.method() == Method::POST {
        let reserved_at = state
            .rate_limiter
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .try_reserve_attempt(&remote_ip);
        let Some(reserved_at) = reserved_at else {
            return remote_json_response(
                StatusCode::TOO_MANY_REQUESTS,
                r#"{"ok":false,"error":"Too many failed pairing attempts. Try again in 60 seconds."}"#,
                cors_ref,
            );
        };

        let body_bytes = match read_remote_body(req, MAX_REMOTE_JSON_BODY_BYTES, &state).await {
            Ok(b) => b,
            Err(resp) => return with_cors(resp, cors_ref),
        };
        return handle_pair(&state, &remote_ip, reserved_at, &body_bytes, cors_ref);
    }

    // Validate Bearer token BEFORE allocating or reading any request body bytes.
    let Some(authed_token_hash) = authorize_bearer(req.headers(), &state.kernel) else {
        return remote_json_response(
            StatusCode::UNAUTHORIZED,
            r#"{"ok":false,"error":"Unauthorized"}"#,
            cors_ref,
        );
    };

    if req.method() == Method::GET && (path == "/api/status" || path == "/api/list") {
        return handle_status(&state, cors_ref);
    }

    let is_known_post = req.method() == Method::POST
        && matches!(
            path.as_str(),
            "/api/speedlimit"
                | "/api/add"
                | "/api/torrent"
                | "/api/action"
                | "/api/act"
                | "/api/queue"
                | "/api/forget"
        );
    if !is_known_post {
        return remote_json_response(
            StatusCode::NOT_FOUND,
            r#"{"ok":false,"error":"Not found"}"#,
            cors_ref,
        );
    }

    let max_body = if path == "/api/torrent" {
        MAX_REMOTE_TORRENT_BODY_BYTES
    } else {
        MAX_REMOTE_JSON_BODY_BYTES
    };
    let body_bytes = match read_remote_body(req, max_body, &state).await {
        Ok(b) => b,
        Err(resp) => return with_cors(resp, cors_ref),
    };

    match path.as_str() {
        "/api/speedlimit" => handle_speedlimit(&state, &body_bytes, cors_ref),
        "/api/add" | "/api/torrent" => {
            handle_add_or_torrent(&state, path == "/api/torrent", &body_bytes, cors_ref)
        }
        "/api/action" | "/api/act" => handle_action(&state, &body_bytes, cors_ref),
        "/api/queue" => handle_queue(&state, &body_bytes, cors_ref),
        "/api/forget" => handle_forget(&state, &authed_token_hash, cors_ref),
        _ => remote_json_response(
            StatusCode::NOT_FOUND,
            r#"{"ok":false,"error":"Not found"}"#,
            cors_ref,
        ),
    }
}

async fn read_remote_body(
    req: Request<Incoming>,
    max_bytes: usize,
    state: &RemoteState,
) -> Result<Bytes, Response<axum::body::Body>> {
    let declared_len = match parse_content_length_header(req.headers()) {
        Ok(len_opt) => len_opt,
        Err(()) => {
            return Err(remote_json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                r#"{"ok":false,"error":"Request body exceeds maximum allowed size."}"#,
                None,
            ));
        }
    };
    if let Some(len) = declared_len
        && len > max_bytes
    {
        return Err(remote_json_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            r#"{"ok":false,"error":"Request body exceeds maximum allowed size."}"#,
            None,
        ));
    }

    let (_parts, incoming) = req.into_parts();
    match read_bounded_incoming_body(incoming, declared_len, max_bytes, state.body_read_timeout)
        .await
    {
        Ok(b) => Ok(b),
        Err(BodyReadError::TooLarge) => Err(remote_json_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            r#"{"ok":false,"error":"Request body exceeds maximum allowed size."}"#,
            None,
        )),
        Err(BodyReadError::Truncated) => Err(remote_json_response(
            StatusCode::BAD_REQUEST,
            r#"{"ok":false,"error":"Invalid request body."}"#,
            None,
        )),
        Err(BodyReadError::TimedOut) => Err(remote_json_response(
            StatusCode::REQUEST_TIMEOUT,
            r#"{"ok":false,"error":"Request body read timed out."}"#,
            None,
        )),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairPayload {
    code: Option<String>,
    device: Option<String>,
    name: Option<String>,
}

fn handle_pair(
    state: &RemoteState,
    remote_ip: &str,
    reserved_at: Instant,
    body: &[u8],
    cors: Option<&str>,
) -> Response<axum::body::Body> {
    let payload = parse_json_body::<PairPayload>(body).unwrap_or_default();
    let submitted_code = payload.code.as_deref().unwrap_or("").trim();
    let dev_name = sanitize_remote_label(
        payload
            .device
            .as_deref()
            .or(payload.name.as_deref())
            .unwrap_or(""),
    );

    enum PairOutcome {
        Ok(String),
        Expired,
        Invalid(String),
        SaveFailed(String),
    }

    let outcome = match state.kernel.try_modify_config(|cfg| {
        let now = Utc::now();
        if !is_pairing_code_valid_not_expired(cfg, now) {
            return Ok((false, PairOutcome::Expired));
        }
        if !submitted_code.is_empty()
            && constant_time_str_eq(submitted_code, cfg.remote_pairing_code.trim())
        {
            let raw_token = generate_secure_random_hex_token(32);
            let token_hash = sha256_hex_lower(&raw_token);
            let dev_id: String = generate_secure_random_hex_token(4);
            cfg.paired_remote_devices.push(PairedRemoteDevice {
                device_id: dev_id,
                device_name: if dev_name.is_empty() {
                    "Web Remote".to_string()
                } else {
                    dev_name
                },
                token_hash,
                paired_date: Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
                last_seen_ip: remote_ip.to_string(),
                ..Default::default()
            });
            cfg.remote_pairing_code = generate_random_eight_digit_code();
            cfg.remote_pairing_expires_utc = (now + ChronoDuration::minutes(10)).to_rfc3339();
            Ok((true, PairOutcome::Ok(raw_token)))
        } else {
            Ok((false, PairOutcome::Invalid(cfg.remote_pairing_code.clone())))
        }
    }) {
        Ok(outcome) => outcome,
        Err(e) => PairOutcome::SaveFailed(e.to_string()),
    };

    match outcome {
        PairOutcome::Ok(raw_token) => {
            state
                .rate_limiter
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .release_success(remote_ip, reserved_at);
            remote_json_response(
                StatusCode::OK,
                serialize_json_or_fallback(&json!({ "ok": true, "token": raw_token })),
                cors,
            )
        }
        PairOutcome::SaveFailed(err) => remote_json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            serialize_json_or_fallback(&json!({ "ok": false, "error": err })),
            cors,
        ),
        PairOutcome::Expired => remote_json_response(
            StatusCode::FORBIDDEN,
            serialize_json_or_fallback(&json!({
                "ok": false,
                "error": "Pairing code expired. Refresh Remote Control dialog."
            })),
            cors,
        ),
        PairOutcome::Invalid(active_code) => {
            let should_invalidate = state
                .rate_limiter
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record_global_failure(&active_code);
            if should_invalidate {
                let _ = state.kernel.try_modify_config(|cfg| {
                    if constant_time_str_eq(cfg.remote_pairing_code.trim(), active_code.trim()) {
                        cfg.remote_pairing_code.clear();
                        cfg.remote_pairing_expires_utc.clear();
                        Ok((true, ()))
                    } else {
                        Ok((false, ()))
                    }
                });
            }
            remote_json_response(
                StatusCode::FORBIDDEN,
                serialize_json_or_fallback(&json!({
                    "ok": false,
                    "error": "Invalid 8-digit pairing code"
                })),
                cors,
            )
        }
    }
}

fn handle_status(state: &RemoteState, cors: Option<&str>) -> Response<axum::body::Body> {
    let cfg = state.kernel.config_snapshot();
    // Strictly hide ShihabIsPrivateIncognito items on LAN Remote status endpoints.
    let items = state.kernel.status_items(&StatusFilter {
        include_private: false,
        ..Default::default()
    });
    let rows: Vec<serde_json::Value> = items
        .into_iter()
        .map(|it| {
            json!({
                "id": it.id,
                "name": it.file_name,
                "size": format_bytes(it.total_bytes),
                "pct": it.percent,
                "status": it.status_text,
                "speed": format_speed_with_suffix(it.speed_bps, &cfg.default_speed_unit, false),
            })
        })
        .collect();
    remote_json_response(
        StatusCode::OK,
        serialize_json_or_fallback(&json!({
            "ok": true,
            "items": rows,
            "speedLimitEnabled": cfg.global_speed_limiter_enabled,
            "speedLimitKb": cfg.global_speed_limit_kb,
        })),
        cors,
    )
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpeedLimitPayload {
    enabled: Option<bool>,
    limit_kb: Option<i32>,
}

fn handle_speedlimit(
    state: &RemoteState,
    body: &[u8],
    cors: Option<&str>,
) -> Response<axum::body::Body> {
    let payload = parse_json_body::<SpeedLimitPayload>(body).unwrap_or_default();
    let res = state.kernel.modify_config(|cfg| {
        let new_enabled = payload.enabled.unwrap_or(!cfg.global_speed_limiter_enabled);
        let new_limit = match payload.limit_kb {
            Some(kb) if kb > 0 => kb.clamp(10, 1_000_000),
            _ => cfg.global_speed_limit_kb,
        };
        cfg.global_speed_limiter_enabled = new_enabled;
        cfg.global_speed_limit_kb = new_limit;
        (new_enabled, new_limit)
    });
    match res {
        Ok((new_enabled, new_limit)) => remote_json_response(
            StatusCode::OK,
            serialize_json_or_fallback(&json!({
                "ok": true,
                "speedLimitEnabled": new_enabled,
                "speedLimitKb": new_limit,
            })),
            cors,
        ),
        Err(err) => remote_json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            serialize_json_or_fallback(&json!({"ok": false, "error": err.to_string()})),
            cors,
        ),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoteAddPayload {
    url: Option<String>,
    name: Option<String>,
    file_name: Option<String>,
    torrent_base64: Option<String>,
    incognito: Option<bool>,
    private: Option<bool>,
}

fn handle_add_or_torrent(
    state: &RemoteState,
    is_torrent_route: bool,
    body: &[u8],
    cors: Option<&str>,
) -> Response<axum::body::Body> {
    let Some(payload) = parse_json_body::<RemoteAddPayload>(body) else {
        return remote_json_response(
            StatusCode::BAD_REQUEST,
            r#"{"ok":false,"error":"Invalid JSON body."}"#,
            cors,
        );
    };

    let display_name = sanitize_remote_label(
        payload
            .name
            .as_deref()
            .or(payload.file_name.as_deref())
            .unwrap_or(""),
    );
    let incognito = payload.incognito.unwrap_or(false) || payload.private.unwrap_or(false);

    let mut effective_url = payload.url.as_deref().unwrap_or("").trim().to_string();
    let mut validated_local_torrent = false;

    if is_torrent_route
        && let Some(b64) = payload
            .torrent_base64
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        match save_validated_remote_torrent(state.kernel.store().base_dir(), b64) {
            Ok(path) => {
                effective_url = path.to_string_lossy().into_owned();
                validated_local_torrent = true;
            }
            Err(_) => {
                return remote_json_response(
                    StatusCode::BAD_REQUEST,
                    r#"{"ok":false,"error":"Invalid or unsupported torrent payload."}"#,
                    cors,
                );
            }
        }
    }

    if !validated_local_torrent && !is_safe_remote_submitted_url(&effective_url) {
        return remote_json_response(
            StatusCode::BAD_REQUEST,
            r#"{"ok":false,"error":"Invalid or unsupported download URL."}"#,
            cors,
        );
    }

    let req = AddDownloadRequest {
        url: effective_url,
        file_name: (!display_name.is_empty()).then_some(display_name),
        incognito,
        start_immediately: true,
        ..Default::default()
    };

    match state.kernel.add_capture(req) {
        Ok(row) => remote_json_response(
            StatusCode::OK,
            serialize_json_or_fallback(&json!({ "ok": true, "id": row.id })),
            cors,
        ),
        Err(err) => remote_json_response(
            StatusCode::BAD_REQUEST,
            serialize_json_or_fallback(&json!({ "ok": false, "error": err.to_string() })),
            cors,
        ),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoteActionPayload {
    action: Option<String>,
    id: Option<String>,
}

fn handle_action(
    state: &RemoteState,
    body: &[u8],
    cors: Option<&str>,
) -> Response<axum::body::Body> {
    let payload = parse_json_body::<RemoteActionPayload>(body).unwrap_or_default();
    let act = payload
        .action
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let id = payload.id.as_deref().unwrap_or("").trim().to_string();

    if act.is_empty() {
        return remote_json_response(
            StatusCode::BAD_REQUEST,
            r#"{"ok":false,"error":"Missing action"}"#,
            cors,
        );
    }

    if act == "start_queue" || act == "stop_queue" {
        return match state
            .kernel
            .apply_action_scoped(&act, "all", Some(MAIN_QUEUE_NAME), false)
        {
            Ok(_) => remote_json_response(StatusCode::OK, r#"{"ok":true}"#, cors),
            Err(e) => remote_json_response(
                StatusCode::BAD_REQUEST,
                serialize_json_or_fallback(&json!({"ok": false, "error": e.to_string()})),
                cors,
            ),
        };
    }

    if id.is_empty() {
        return remote_json_response(
            StatusCode::BAD_REQUEST,
            r#"{"ok":false,"error":"Missing download id"}"#,
            cors,
        );
    }
    if act == "delete" && id.eq_ignore_ascii_case("all") {
        return remote_json_response(
            StatusCode::BAD_REQUEST,
            r#"{"ok":false,"error":"Wildcard id 'all' is disallowed for destructive 'delete'."}"#,
            cors,
        );
    }

    // Remote UI requires exact ID, "all", or unique prefix >= 8 chars.
    if !id.eq_ignore_ascii_case("all") && id.chars().count() < 8 {
        return remote_json_response(
            StatusCode::BAD_REQUEST,
            r#"{"ok":false,"error":"Download ID prefix must be at least 8 characters."}"#,
            cors,
        );
    }

    match state
        .kernel
        .apply_action_scoped(&act, &id, Some(MAIN_QUEUE_NAME), false)
    {
        Ok(_) => remote_json_response(StatusCode::OK, r#"{"ok":true}"#, cors),
        Err(e) => remote_json_response(
            StatusCode::BAD_REQUEST,
            serialize_json_or_fallback(&json!({"ok": false, "error": e.to_string()})),
            cors,
        ),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoteQueuePayload {
    mode: Option<String>,
}

fn handle_queue(
    state: &RemoteState,
    body: &[u8],
    cors: Option<&str>,
) -> Response<axum::body::Body> {
    let payload = parse_json_body::<RemoteQueuePayload>(body).unwrap_or_default();
    let act = if payload
        .mode
        .as_deref()
        .is_some_and(|m| m.trim().eq_ignore_ascii_case("stop"))
    {
        "stop_queue"
    } else {
        "start_queue"
    };
    let _ = state
        .kernel
        .apply_action_scoped(act, "all", Some(MAIN_QUEUE_NAME), false);
    remote_json_response(StatusCode::OK, r#"{"ok":true}"#, cors)
}

fn handle_forget(
    state: &RemoteState,
    authed_token_hash: &str,
    cors: Option<&str>,
) -> Response<axum::body::Body> {
    let res = state.kernel.try_modify_config(|cfg| {
        let before = cfg.paired_remote_devices.len();
        cfg.paired_remote_devices
            .retain(|d| !d.token_hash.trim().eq_ignore_ascii_case(authed_token_hash));
        let changed = cfg.paired_remote_devices.len() != before;
        Ok((changed, ()))
    });
    if let Err(err) = res {
        return remote_json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            serialize_json_or_fallback(&json!({"ok": false, "error": err.to_string()})),
            cors,
        );
    }
    remote_json_response(StatusCode::OK, r#"{"ok":true}"#, cors)
}

fn authorize_bearer(headers: &HeaderMap, kernel: &AppKernel) -> Option<String> {
    let raw = headers.get(AUTHORIZATION)?.to_str().ok()?.trim();
    if raw.is_empty() || has_control_or_line_break(raw) {
        return None;
    }
    let token = if raw
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("Bearer "))
    {
        raw[7..].trim()
    } else {
        raw
    };
    if token.is_empty() {
        return None;
    }

    let hash = sha256_hex_lower(token);
    let cfg = kernel.config_snapshot();
    let mut matched_hash: Option<String> = None;
    for dev in &cfg.paired_remote_devices {
        let stored = dev.token_hash.trim().to_ascii_lowercase();
        if stored.len() == 64 && constant_time_str_eq(&stored, &hash) {
            matched_hash = Some(stored);
        }
    }
    matched_hash
}

fn constant_time_str_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    ab.len() == bb.len() && bool::from(ab.ct_eq(bb))
}

fn is_json_content_type(headers: &HeaderMap) -> bool {
    let Some(raw) = headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let media_type = raw.split(';').next().unwrap_or("").trim();
    media_type.eq_ignore_ascii_case("application/json")
}

fn is_safe_remote_submitted_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("magnet:"))
    {
        return trimmed.to_ascii_lowercase().contains("xt=urn:btih:");
    }
    let Ok(parsed) = validate_external_uri(trimmed, true) else {
        return false;
    };
    let scheme = parsed.scheme();
    if !(scheme.eq_ignore_ascii_case("http")
        || scheme.eq_ignore_ascii_case("https")
        || scheme.eq_ignore_ascii_case("ftp")
        || scheme.eq_ignore_ascii_case("ftps"))
    {
        return false;
    }
    parsed
        .host_str()
        .is_some_and(|h| !is_disallowed_hostname(h))
}

fn sanitize_remote_label(raw: &str) -> String {
    raw.chars()
        .filter(|&ch| (ch as u32) >= 0x20 && ch as u32 != 0x7F)
        .take(128)
        .collect::<String>()
        .trim()
        .to_string()
}

fn get_allowed_local_host_names(state: &RemoteState) -> HashSet<String> {
    let mut guard = state.hosts_cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(loaded) = guard.loaded_at
        && loaded.elapsed() < LOCAL_HOST_CACHE_TTL
    {
        return guard.hosts.clone();
    }

    let mut hosts = HashSet::new();
    hosts.insert("127.0.0.1".to_string());
    hosts.insert("localhost".to_string());
    hosts.insert("::1".to_string());

    if let Ok(machine) = get_netbios_computer_name() {
        let m = machine.trim().to_ascii_lowercase();
        if !m.is_empty() {
            hosts.insert(format!("{m}.local"));
            hosts.insert(m);
        }
    }
    if let Ok(computer_env) = std::env::var("COMPUTERNAME") {
        let c = computer_env.trim().to_ascii_lowercase();
        if !c.is_empty() {
            hosts.insert(format!("{c}.local"));
            hosts.insert(c);
        }
    }
    if let Ok(adapters) = Win32AdapterSource::new().list_adapters() {
        for nic in adapters {
            if !nic.is_up {
                continue;
            }
            for v4 in nic.ipv4_addrs {
                hosts.insert(v4.to_string());
            }
            for v6 in nic.ipv6_addrs {
                hosts.insert(v6.to_string().to_ascii_lowercase());
            }
        }
    }
    for extra in &state.extra_allowed_hosts {
        let clean = extra.trim().to_ascii_lowercase();
        if !clean.is_empty() {
            hosts.insert(clean);
        }
    }

    guard.hosts = hosts.clone();
    guard.loaded_at = Some(Instant::now());
    hosts
}

fn extract_host_and_port(host_header: &str) -> Option<(String, Option<u16>)> {
    let raw = host_header.trim();
    if raw.is_empty() || has_control_or_line_break(raw) {
        return None;
    }
    if raw.starts_with('[') {
        let close_idx = raw.find(']')?;
        if close_idx <= 1 {
            return None;
        }
        let host_only = raw[1..close_idx].trim().to_string();
        let rest = &raw[close_idx + 1..];
        let port = if rest.is_empty() {
            None
        } else {
            if !is_valid_port_suffix(rest) {
                return None;
            }
            rest[1..].parse::<u16>().ok()
        };
        return (!host_only.is_empty()).then_some((host_only, port));
    }

    let first_colon = raw.find(':');
    let last_colon = raw.rfind(':');
    match (first_colon, last_colon) {
        (Some(fc), Some(lc)) if fc == lc && fc > 0 => {
            if !is_valid_port_suffix(&raw[fc..]) {
                return None;
            }
            let port = raw[fc + 1..].parse::<u16>().ok()?;
            Some((raw[..fc].trim().to_string(), Some(port)))
        }
        (Some(_), Some(_)) => {
            // Bare IPv6 literal without port (e.g., `::1`)
            raw.parse::<IpAddr>().ok().map(|_| (raw.to_string(), None))
        }
        (None, None) => Some((raw.to_string(), None)),
        _ => None,
    }
}

fn is_valid_remote_host_headers(headers: &HeaderMap, state: &RemoteState) -> bool {
    let mut iter = headers.get_all(HOST).iter();
    let Some(first) = iter.next() else {
        return false;
    };
    if iter.next().is_some() {
        return false;
    }
    let Ok(raw) = first.to_str() else {
        return false;
    };
    let Some((host_only, port_opt)) = extract_host_and_port(raw) else {
        return false;
    };
    if let Some(p) = port_opt
        && p != state.bound_port
    {
        return false;
    }
    get_allowed_local_host_names(state).contains(&host_only.to_ascii_lowercase())
}

enum RemoteOriginVerdict {
    SameOrigin,
    Extension(String),
    Rejected,
}

fn evaluate_remote_origin(headers: &HeaderMap, bound_port: u16) -> RemoteOriginVerdict {
    let mut iter = headers.get_all(ORIGIN).iter();
    let Some(first) = iter.next() else {
        return RemoteOriginVerdict::SameOrigin;
    };
    if iter.next().is_some() {
        return RemoteOriginVerdict::Rejected;
    }
    let Ok(raw) = first.to_str() else {
        return RemoteOriginVerdict::Rejected;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return RemoteOriginVerdict::SameOrigin;
    }
    if has_control_or_line_break(trimmed) {
        return RemoteOriginVerdict::Rejected;
    }

    if let Some(caps) = chrome_origin_regex().captures(trimmed) {
        return RemoteOriginVerdict::Extension(format!(
            "chrome-extension://{}",
            caps[1].to_ascii_lowercase()
        ));
    }
    if let Some(caps) = firefox_origin_regex().captures(trimmed) {
        return RemoteOriginVerdict::Extension(format!(
            "moz-extension://{}",
            caps[1].to_ascii_lowercase()
        ));
    }

    let Ok(origin_uri) = Url::parse(trimmed) else {
        return RemoteOriginVerdict::Rejected;
    };
    if !(origin_uri.scheme().eq_ignore_ascii_case("http")
        || origin_uri.scheme().eq_ignore_ascii_case("https"))
    {
        return RemoteOriginVerdict::Rejected;
    }

    let Some(host_hdr) = headers.get(HOST).and_then(|v| v.to_str().ok()) else {
        return RemoteOriginVerdict::Rejected;
    };
    let Some((req_host_only, req_port_opt)) = extract_host_and_port(host_hdr) else {
        return RemoteOriginVerdict::Rejected;
    };
    let origin_host = origin_uri.host_str().unwrap_or("").trim_matches(['[', ']']);
    if !origin_host.eq_ignore_ascii_case(&req_host_only) {
        return RemoteOriginVerdict::Rejected;
    }
    let expected_port = req_port_opt.unwrap_or(bound_port);
    if origin_uri.port_or_known_default() == Some(expected_port) {
        RemoteOriginVerdict::SameOrigin
    } else {
        RemoteOriginVerdict::Rejected
    }
}

fn save_validated_remote_torrent(base_dir: &Path, b64: &str) -> MhsResult<PathBuf> {
    let raw_bytes = STANDARD
        .decode(b64.trim())
        .map_err(|e| MhsError::Internal(format!("invalid base64 torrent: {e}")))?;
    if raw_bytes.is_empty()
        || raw_bytes.len() > MAX_REMOTE_TORRENT_BODY_BYTES
        || raw_bytes[0] != b'd'
    {
        return Err(MhsError::Internal(
            "torrent payload must start with bencode 'd' and fit within 2 MiB".into(),
        ));
    }
    validate_torrent_payload_bytes(&raw_bytes).map_err(MhsError::Internal)?;

    let tor_dir = get_and_clean_remote_torrents_dir(base_dir)?;
    let file_name = format!("mhs_remote_{}.torrent", generate_secure_random_hex_token(8));
    let dest = tor_dir.join(file_name);
    if has_reparse_point_in_path(&dest) {
        return Err(MhsError::PathUnsafe(format!(
            "unsafe reparse point at {}",
            dest.display()
        )));
    }
    let mut f = create_restricted_file(&dest)
        .map_err(|e| MhsError::Io(std::io::Error::other(e.to_string())))?;
    f.write_all(&raw_bytes)?;
    f.sync_all()?;
    Ok(dest)
}

fn get_and_clean_remote_torrents_dir(base_dir: &Path) -> MhsResult<PathBuf> {
    let dir = base_dir.join("temp").join("remote_torrents");
    if has_reparse_point_in_path(&dir) {
        return Err(MhsError::PathUnsafe(format!(
            "unsafe reparse point in {}",
            dir.display()
        )));
    }
    std::fs::create_dir_all(&dir)?;
    let _ = apply_restricted_dir_acl(&dir);

    if let Ok(entries) = std::fs::read_dir(&dir) {
        let now = SystemTime::now();
        let one_hour = Duration::from_secs(3600);
        let mut remaining: Vec<(SystemTime, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let p = entry.path();
            if !p
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("torrent"))
            {
                continue;
            }
            if let Ok(meta) = std::fs::symlink_metadata(&p)
                && !meta.file_type().is_symlink()
                && meta.is_file()
            {
                let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                if now.duration_since(mtime).unwrap_or_default() > one_hour {
                    let _ = std::fs::remove_file(&p);
                } else {
                    remaining.push((mtime, p));
                }
            }
        }
        if remaining.len() >= MAX_STORED_REMOTE_TORRENTS {
            remaining.sort_by_key(|(mtime, _)| *mtime);
            let to_remove = remaining.len() - (MAX_STORED_REMOTE_TORRENTS - 1);
            for (_, old_path) in remaining.into_iter().take(to_remove) {
                let _ = std::fs::remove_file(old_path);
            }
        }
    }

    Ok(dir)
}

// ---------------------------------------------------------------------------
// Response & Embedded Dark SPA Builders
// ---------------------------------------------------------------------------

fn remote_empty_204_response(cors_origin: Option<&str>) -> Response<axum::body::Body> {
    let mut resp = Response::new(axum::body::Body::empty());
    *resp.status_mut() = StatusCode::NO_CONTENT;
    apply_remote_headers(resp.headers_mut(), None, None, cors_origin);
    resp
}

fn remote_json_response(
    status: StatusCode,
    body: impl Into<Bytes>,
    cors_origin: Option<&str>,
) -> Response<axum::body::Body> {
    let mut resp = Response::new(axum::body::Body::from(body.into()));
    *resp.status_mut() = status;
    apply_remote_headers(
        resp.headers_mut(),
        Some("application/json; charset=utf-8"),
        None,
        cors_origin,
    );
    resp
}

fn remote_html_response(body: impl Into<Bytes>, csp: &str) -> Response<axum::body::Body> {
    let mut resp = Response::new(axum::body::Body::from(body.into()));
    *resp.status_mut() = StatusCode::OK;
    apply_remote_headers(
        resp.headers_mut(),
        Some("text/html; charset=utf-8"),
        Some(csp),
        None,
    );
    resp
}

fn with_cors(
    mut resp: Response<axum::body::Body>,
    cors_origin: Option<&str>,
) -> Response<axum::body::Body> {
    if let Some(origin) = cors_origin {
        attach_extension_cors_headers(resp.headers_mut(), origin);
    }
    resp
}

fn apply_remote_headers(
    headers: &mut HeaderMap,
    content_type: Option<&str>,
    csp: Option<&str>,
    cors_origin: Option<&str>,
) {
    if let Some(ct) = content_type
        && let Ok(val) = HeaderValue::from_str(ct)
    {
        headers.insert(CONTENT_TYPE, val);
    } else {
        headers.remove(CONTENT_TYPE);
    }
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    if let Some(csp_val) = csp
        && let Ok(val) = HeaderValue::from_str(csp_val)
    {
        headers.insert(HeaderName::from_static("content-security-policy"), val);
    }
    if let Some(origin) = cors_origin {
        attach_extension_cors_headers(headers, origin);
    }
    headers.insert(CONNECTION, HeaderValue::from_static("close"));
}

fn attach_extension_cors_headers(headers: &mut HeaderMap, origin: &str) {
    if !origin.is_empty()
        && !has_control_or_line_break(origin)
        && let Ok(origin_val) = HeaderValue::from_str(origin)
    {
        headers.insert(
            HeaderName::from_static("access-control-allow-origin"),
            origin_val,
        );
        headers.insert(VARY, HeaderValue::from_static("Origin"));
        headers.insert(
            HeaderName::from_static("access-control-allow-methods"),
            HeaderValue::from_static("GET, POST, OPTIONS"),
        );
        headers.insert(
            HeaderName::from_static("access-control-allow-headers"),
            HeaderValue::from_static("Content-Type, Authorization"),
        );
    }
}

fn build_remote_web_app_html(script_nonce: &str) -> String {
    format!(
        r#"<!DOCTYPE html>
<html><head><meta charset='utf-8'><meta name='viewport' content='width=device-width,initial-scale=1'>
<title>MHS Download Manager Remote</title>
<style>
body{{background:#0b1120;color:#e2e8f0;font-family:system-ui,sans-serif;margin:0;padding:16px}}
.card{{background:#111827;border:1px solid #1e293b;border-radius:10px;padding:14px;margin-bottom:12px}}
input,button{{padding:9px 12px;border-radius:6px;border:1px solid #334155;background:#1e293b;color:#f8fafc;font-size:14px}}
button{{background:#0284c7;border:none;cursor:pointer;font-weight:600}}
button.sec{{background:#334155}}
button.danger{{background:#be123c}}
.bar{{height:8px;background:#1e293b;border-radius:4px;overflow:hidden;margin:6px 0}}
.fill{{height:100%;background:#38bdf8}}
</style></head><body>
<h2 style='margin-top:0;color:#38bdf8'>MHS Download Manager — Remote Control</h2>
<div id='pairBox' class='card'>
  <b>Pair Device (Single-Use 8-Digit Code):</b><br><br>
  <input id='codeInp' placeholder='8-digit pairing code' style='width:180px'>
  <button id='pairBtn'>Pair</button>
</div>
<div id='mainBox' style='display:none'>
  <div class='card' style='display:flex;gap:8px;flex-wrap:wrap;align-items:center'>
    <input id='urlInp' placeholder='https://... or magnet:?xt=...' style='flex:1;min-width:200px'>
    <button id='addBtn'>+ Add URL</button>
    <input id='torInp' type='file' accept='.torrent' style='display:none'>
    <button class='sec' id='torBtn'>+ .torrent</button>
    <button class='sec' id='qStartBtn'>Start Queue</button>
    <button class='sec' id='qStopBtn'>Stop Queue</button>
    <button class='sec' id='spdBtn'>Speed Limit: Off</button>
    <button class='danger' id='forgetBtn'>Unpair</button>
  </div>
  <div id='list'></div>
</div>
<script nonce='{script_nonce}'>
var tok = localStorage.getItem('mhs_remote_token') || '';
if (location.hash.indexOf('#pair=') === 0) {{
  document.getElementById('codeInp').value = decodeURIComponent(location.hash.substring(6));
}}
document.getElementById('pairBtn').addEventListener('click', pairNow);
document.getElementById('addBtn').addEventListener('click', addUrl);
document.getElementById('torBtn').addEventListener('click', function(){{ document.getElementById('torInp').click(); }});
document.getElementById('torInp').addEventListener('change', uploadTorrentFile);
document.getElementById('qStartBtn').addEventListener('click', function(){{ qAct('start'); }});
document.getElementById('qStopBtn').addEventListener('click', function(){{ qAct('stop'); }});
document.getElementById('spdBtn').addEventListener('click', toggleSpeedLimit);
document.getElementById('forgetBtn').addEventListener('click', forgetDev);
document.getElementById('list').addEventListener('click', function(e) {{
  var btn = e.target;
  if (!btn || btn.tagName !== 'BUTTON') return;
  var a = btn.getAttribute('data-act');
  var id = btn.getAttribute('data-id');
  if (a && id) act(a, id);
}});
if (tok) {{
  document.getElementById('pairBox').style.display = 'none';
  document.getElementById('mainBox').style.display = 'block';
  refresh();
  setInterval(refresh, 2000);
}}
function pairNow() {{
  var c = document.getElementById('codeInp').value.trim();
  fetch('/api/pair', {{ method: 'POST', headers: {{ 'Content-Type': 'application/json' }}, body: JSON.stringify({{ code: c, device: navigator.platform }}) }})
    .then(function(r) {{ return r.json(); }})
    .then(function(d) {{
      if (d.ok) {{
        tok = d.token;
        localStorage.setItem('mhs_remote_token', tok);
        location.hash = '';
        location.reload();
      }} else {{
        alert(d.error || 'Failed');
      }}
    }});
}}
function addUrl() {{
  var u = document.getElementById('urlInp').value.trim();
  if (!u) return;
  fetch('/api/add', {{ method: 'POST', headers: {{ 'Content-Type': 'application/json', Authorization: 'Bearer ' + tok }}, body: JSON.stringify({{ url: u }}) }})
    .then(function() {{ document.getElementById('urlInp').value = ''; refresh(); }});
}}
function uploadTorrentFile(ev) {{
  var f = ev.target.files && ev.target.files[0];
  if (!f) return;
  var rd = new FileReader();
  rd.onload = function() {{
    var dataUrl = String(rd.result || '');
    var comma = dataUrl.indexOf(',');
    var b64 = comma >= 0 ? dataUrl.substring(comma + 1) : dataUrl;
    fetch('/api/torrent', {{ method: 'POST', headers: {{ 'Content-Type': 'application/json', Authorization: 'Bearer ' + tok }}, body: JSON.stringify({{ name: f.name, torrentBase64: b64 }}) }})
      .then(function() {{ ev.target.value = ''; refresh(); }});
  }};
  rd.readAsDataURL(f);
}}
function toggleSpeedLimit() {{
  fetch('/api/speedlimit', {{ method: 'POST', headers: {{ 'Content-Type': 'application/json', Authorization: 'Bearer ' + tok }}, body: '{{}}' }})
    .then(function() {{ refresh(); }});
}}
function act(a, id) {{
  fetch('/api/action', {{ method: 'POST', headers: {{ 'Content-Type': 'application/json', Authorization: 'Bearer ' + tok }}, body: JSON.stringify({{ action: a, id: id }}) }})
    .then(function() {{ refresh(); }});
}}
function qAct(m) {{
  fetch('/api/queue', {{ method: 'POST', headers: {{ 'Content-Type': 'application/json', Authorization: 'Bearer ' + tok }}, body: JSON.stringify({{ mode: m }}) }})
    .then(function() {{ refresh(); }});
}}
function forgetDev() {{
  fetch('/api/forget', {{ method: 'POST', headers: {{ 'Content-Type': 'application/json', Authorization: 'Bearer ' + tok }}, body: '{{}}' }})
    .then(function() {{ localStorage.removeItem('mhs_remote_token'); location.reload(); }});
}}
function makeBtn(cls, label, actName, itemId) {{
  var b = document.createElement('button');
  b.className = cls;
  b.textContent = label;
  b.setAttribute('data-act', actName);
  b.setAttribute('data-id', itemId);
  return b;
}}
function refresh() {{
  fetch('/api/status', {{ headers: {{ Authorization: 'Bearer ' + tok }} }})
    .then(function(r) {{
      if (r.status === 401) {{ localStorage.removeItem('mhs_remote_token'); location.reload(); return null; }}
      return r.json();
    }})
    .then(function(d) {{
      if (!d || !d.items) return;
      var spdBtn = document.getElementById('spdBtn');
      if (spdBtn) {{
        spdBtn.textContent = d.speedLimitEnabled ? ('Speed Limit: ' + (d.speedLimitKb || 1024) + ' KB/s') : 'Speed Limit: Off';
      }}
      var listEl = document.getElementById('list');
      listEl.textContent = '';
      if (d.items.length === 0) {{
        var empty = document.createElement('div');
        empty.className = 'card';
        empty.textContent = 'No downloads in list.';
        listEl.appendChild(empty);
        return;
      }}
      for (var i = 0; i < d.items.length; i++) {{
        var it = d.items[i];
        var pct = Math.max(0, Math.min(100, Number(it.pct) || 0));
        var card = document.createElement('div');
        card.className = 'card';
        var title = document.createElement('b');
        title.textContent = it.name || '';
        card.appendChild(title);
        card.appendChild(document.createTextNode(' '));
        var sz = document.createElement('span');
        sz.style.color = '#94a3b8';
        sz.textContent = '(' + (it.size || '') + ')';
        card.appendChild(sz);
        var bar = document.createElement('div');
        bar.className = 'bar';
        var fill = document.createElement('div');
        fill.className = 'fill';
        fill.style.width = pct + '%';
        bar.appendChild(fill);
        card.appendChild(bar);
        var row = document.createElement('div');
        row.style.display = 'flex';
        row.style.justifyContent = 'space-between';
        row.style.alignItems = 'center';
        var st = document.createElement('small');
        st.textContent = (it.status || '') + ' ' + (it.speed || '');
        row.appendChild(st);
        var btns = document.createElement('div');
        var itemId = String(it.id || '');
        btns.appendChild(makeBtn('sec', 'Start', 'resume', itemId));
        btns.appendChild(document.createTextNode(' '));
        btns.appendChild(makeBtn('sec', 'Pause', 'pause', itemId));
        btns.appendChild(document.createTextNode(' '));
        btns.appendChild(makeBtn('sec', 'Remove', 'remove', itemId));
        row.appendChild(btns);
        card.appendChild(row);
        listEl.appendChild(card);
      }}
    }});
}}
</script></body></html>"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pair_rate_limiter_reserves_before_body_releases_on_success_and_invalidates_after_20_global_failures()
     {
        let mut limiter = PairRateLimiter::new();

        // Reserve up to 5 slots for a single IP; 6th concurrent/sequential attempt is blocked immediately.
        let mut reserved = Vec::new();
        for _ in 0..MAX_PAIR_ATTEMPTS_PER_MINUTE {
            let slot = limiter
                .try_reserve_attempt("192.168.1.10")
                .expect("slot within 5/min cap");
            reserved.push(slot);
        }
        assert!(
            limiter.try_reserve_attempt("192.168.1.10").is_none(),
            "6th attempt must be rejected immediately before reading body"
        );

        // Releasing a successful attempt frees its slot and resets global consecutive failures.
        assert!(!limiter.record_global_failure("12345678"));
        limiter.release_success("192.168.1.10", reserved.pop().unwrap());
        assert!(
            limiter.try_reserve_attempt("192.168.1.10").is_some(),
            "freed slot must allow another attempt"
        );

        // 20 consecutive failures across distinct IPs against the same pairing code trigger invalidation.
        for i in 0..(MAX_GLOBAL_CONSECUTIVE_PAIR_FAILURES - 1) {
            let ip = format!("192.168.1.{}", 20 + i);
            assert!(limiter.try_reserve_attempt(&ip).is_some());
            assert!(
                !limiter.record_global_failure("87654321"),
                "should not invalidate before threshold at attempt {}",
                i + 1
            );
        }
        assert!(
            limiter.record_global_failure("87654321"),
            "20th consecutive global failure must invalidate active pairing code"
        );

        // Changing to a newly issued pairing code starts a fresh failure budget.
        for _ in 0..(MAX_GLOBAL_CONSECUTIVE_PAIR_FAILURES - 1) {
            assert!(!limiter.record_global_failure("99887766"));
        }
        // Switching code resets counter cleanly
        assert!(!limiter.record_global_failure("11223344"));
    }
}
