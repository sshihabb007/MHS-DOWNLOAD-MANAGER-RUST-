use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::windows::io::AsRawSocket;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use aes::Aes128;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use cbc::cipher::block_padding::NoPadding;
use cbc::cipher::{BlockDecryptMut, KeyIvInit};
use http::header::{
    CACHE_CONTROL, CONNECTION, CONTENT_TYPE, ORIGIN, REFERRER_POLICY, VARY, X_CONTENT_TYPE_OPTIONS,
    X_FRAME_OPTIONS,
};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use mhs_app::{AddDownloadRequest, AppKernel};
use mhs_core::error::{MhsError, MhsResult};
use mhs_engine::MAIN_QUEUE_NAME;
use mhs_win32::disable_handle_inheritance;
use regex::Regex;
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use crate::bridge_http::{
    BodyReadError, TimeoutWriteStream, futures_util_poll_frame, has_control_or_line_break,
    is_valid_loopback_host_headers, parse_content_length_header, read_bounded_incoming_body,
    total_header_bytes, try_bind_once, validate_external_http_url,
};

/// Default loopback port for the local Click'n'Load 2 HTTP listener (`127.0.0.1:9666`).
pub const DEFAULT_CNL2_PORT: u16 = 9666;
/// Maximum accepted Click'n'Load 2 HTTP header size (`32 KiB`).
pub const MAX_CNL2_HEADER_BYTES: usize = 32 * 1024;
/// Maximum accepted Click'n'Load 2 request body size (`256 KiB`).
pub const MAX_CNL2_BODY_BYTES: usize = 256 * 1024;
/// Maximum number of links accepted from a single CNL2 payload (`500`).
pub const MAX_CNL2_LINKS_PER_REQUEST: usize = 500;
/// Sliding 60s per-origin CNL2 request cap (`10`).
pub const CNL2_RATE_LIMIT_PER_ORIGIN: usize = 10;
/// Sliding 60s global CNL2 request cap (`20`).
pub const CNL2_RATE_LIMIT_GLOBAL: usize = 20;
/// Maximum number of distinct origin buckets retained in the sliding limiter (`256`).
pub const CNL2_MAX_TRACKED_ORIGINS: usize = 256;
/// Maximum concurrent accepted CNL2 TCP connections (`32`).
pub const MAX_CONCURRENT_CNL2_CONNECTIONS: usize = 32;

const DEFAULT_CNL2_TIMEOUT: Duration = Duration::from_secs(10);
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);

/// Optional hook invoked when CNL2 receives validated links (`urls`, `safe_source`, `passwords`).
pub type Cnl2LinksHook = Arc<dyn Fn(Vec<String>, String, String) + Send + Sync>;

fn jk_quoted_hex_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| Regex::new(r#"['"]([0-9a-fA-F]{32})['"]"#).expect("valid quoted hex regex"))
}

fn jk_raw_hex_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| Regex::new(r"\b([0-9a-fA-F]{32})\b").expect("valid raw hex regex"))
}

/// Configuration options for [`start_cnl2_server_with_options`].
#[derive(Clone)]
pub struct Cnl2ServerOptions {
    pub bind_addr: SocketAddr,
    pub body_read_timeout: Duration,
    pub write_timeout: Duration,
    pub on_links_received: Option<Cnl2LinksHook>,
    pub cancel: CancellationToken,
}

impl Default for Cnl2ServerOptions {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), DEFAULT_CNL2_PORT),
            body_read_timeout: DEFAULT_CNL2_TIMEOUT,
            write_timeout: DEFAULT_CNL2_TIMEOUT,
            on_links_received: None,
            cancel: CancellationToken::new(),
        }
    }
}

/// Handle to a running `:9666` Click'n'Load 2 loopback server.
pub struct Cnl2ServerHandle {
    local_addr: SocketAddr,
    listener_raw_socket: isize,
    cancel: CancellationToken,
    accept_task: Mutex<Option<JoinHandle<()>>>,
}

impl Cnl2ServerHandle {
    /// Bound local socket address (`127.0.0.1:<port>`).
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Bound local TCP port.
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

impl Drop for Cnl2ServerHandle {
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

struct Cnl2RateLimiter {
    global_hits: Vec<Instant>,
    origin_hits: HashMap<String, Vec<Instant>>,
}

impl Cnl2RateLimiter {
    fn new() -> Self {
        Self {
            global_hits: Vec::new(),
            origin_hits: HashMap::new(),
        }
    }

    fn try_consume(&mut self, origin_header: Option<&str>) -> bool {
        let key = origin_header
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase)
            .unwrap_or_else(|| "anonymous".to_string());

        let now = Instant::now();
        self.global_hits
            .retain(|&ts| now.saturating_duration_since(ts) <= RATE_LIMIT_WINDOW);
        if self.global_hits.len() >= CNL2_RATE_LIMIT_GLOBAL {
            return false;
        }

        if self.origin_hits.len() >= CNL2_MAX_TRACKED_ORIGINS
            && !self.origin_hits.contains_key(&key)
        {
            self.origin_hits.retain(|_, hits| {
                hits.retain(|&ts| now.saturating_duration_since(ts) <= RATE_LIMIT_WINDOW);
                !hits.is_empty()
            });
            if self.origin_hits.len() >= CNL2_MAX_TRACKED_ORIGINS
                && let Some(oldest_key) = self
                    .origin_hits
                    .iter()
                    .min_by_key(|(_, hits)| hits.last().copied().unwrap_or(now))
                    .map(|(k, _)| k.clone())
            {
                self.origin_hits.remove(&oldest_key);
            }
        }

        let hits = self.origin_hits.entry(key).or_default();
        hits.retain(|&ts| now.saturating_duration_since(ts) <= RATE_LIMIT_WINDOW);
        if hits.len() >= CNL2_RATE_LIMIT_PER_ORIGIN {
            return false;
        }

        hits.push(now);
        self.global_hits.push(now);
        true
    }
}

struct Cnl2State {
    kernel: Arc<AppKernel>,
    on_links_received: Option<Cnl2LinksHook>,
    body_read_timeout: Duration,
    write_timeout: Duration,
    rate_limiter: Mutex<Cnl2RateLimiter>,
    connection_gate: Arc<Semaphore>,
}

/// Starts the Click'n'Load 2 server on `addr` with default options.
pub async fn start_cnl2_server(
    addr: SocketAddr,
    kernel: Arc<AppKernel>,
) -> MhsResult<Cnl2ServerHandle> {
    start_cnl2_server_with_options(
        kernel,
        Cnl2ServerOptions {
            bind_addr: addr,
            ..Default::default()
        },
    )
    .await
}

/// Starts the Click'n'Load 2 server with explicit [`Cnl2ServerOptions`].
pub async fn start_cnl2_server_with_options(
    kernel: Arc<AppKernel>,
    options: Cnl2ServerOptions,
) -> MhsResult<Cnl2ServerHandle> {
    if !options.bind_addr.ip().is_loopback() {
        return Err(MhsError::SsrfBlocked(format!(
            "Click'n'Load 2 server must bind strictly to loopback, got {}",
            options.bind_addr
        )));
    }

    let (listener, local_addr, raw_socket) =
        try_bind_once(options.bind_addr).map_err(MhsError::Io)?;

    let state = Arc::new(Cnl2State {
        kernel,
        on_links_received: options.on_links_received,
        body_read_timeout: options.body_read_timeout,
        write_timeout: options.write_timeout,
        rate_limiter: Mutex::new(Cnl2RateLimiter::new()),
        connection_gate: Arc::new(Semaphore::new(MAX_CONCURRENT_CNL2_CONNECTIONS)),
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
                    let Ok((stream, _peer)) = accepted else {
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
                    active_conns.spawn(async move {
                        serve_cnl2_connection(stream, conn_state, conn_cancel, permit).await;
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

    Ok(Cnl2ServerHandle {
        local_addr,
        listener_raw_socket: raw_socket,
        cancel: options.cancel,
        accept_task: Mutex::new(Some(accept_task)),
    })
}

async fn serve_cnl2_connection(
    stream: TcpStream,
    state: Arc<Cnl2State>,
    cancel: CancellationToken,
    permit: OwnedSemaphorePermit,
) {
    let _permit = permit;
    let io = TokioIo::new(TimeoutWriteStream::new(stream, state.write_timeout));
    let svc = service_fn(move |req: Request<Incoming>| {
        let st = state.clone();
        async move { Ok::<_, Infallible>(handle_cnl2_request(req, st).await) }
    });

    let conn = server_http1::Builder::new()
        .timer(TokioTimer::new())
        .keep_alive(false)
        .header_read_timeout(DEFAULT_CNL2_TIMEOUT)
        .max_buf_size(MAX_CNL2_HEADER_BYTES)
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

async fn handle_cnl2_request(
    req: Request<Incoming>,
    state: Arc<Cnl2State>,
) -> Response<axum::body::Body> {
    let safe_cors = extract_safe_cors_origin(req.headers());

    if total_header_bytes(&req) > MAX_CNL2_HEADER_BYTES {
        return cnl2_text_response(
            StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
            "text/plain; charset=utf-8",
            "Request headers exceed 32 KB limit.",
            &safe_cors,
        );
    }

    if !is_valid_loopback_host_headers(req.headers()) {
        return cnl2_text_response(
            StatusCode::FORBIDDEN,
            "text/plain; charset=utf-8",
            "Forbidden Host",
            &safe_cors,
        );
    }

    if req.method() == Method::OPTIONS {
        return cnl2_empty_204_response(&safe_cors);
    }

    let clean_path = req.uri().path().to_ascii_lowercase();
    if req.method() == Method::GET && clean_path == "/jdcheck.js" {
        let body = format!(
            "jdownloader=true;\nvar version='{}';\n",
            env!("CARGO_PKG_VERSION")
        );
        return cnl2_text_response(
            StatusCode::OK,
            "application/javascript; charset=utf-8",
            body,
            &safe_cors,
        );
    }

    if req.method() == Method::POST
        && (clean_path == "/flash/add" || clean_path == "/flash/addcrypted2")
    {
        let origin_header = req
            .headers()
            .get(ORIGIN)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);

        let declared_len = match parse_content_length_header(req.headers()) {
            Ok(len_opt) => len_opt,
            Err(()) => {
                return cnl2_text_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "text/plain; charset=utf-8",
                    "Click'n'Load body exceeds 256 KB limit.",
                    &safe_cors,
                );
            }
        };

        let allowed = state
            .rate_limiter
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .try_consume(origin_header.as_deref());

        let (_parts, incoming) = req.into_parts();
        if !allowed {
            // Drain up to 256 KiB before half-closing on 429 so HTTP clients never hit TCP RST.
            drain_up_to_limit(incoming, MAX_CNL2_BODY_BYTES, state.body_read_timeout).await;
            return cnl2_text_response(
                StatusCode::TOO_MANY_REQUESTS,
                "text/plain; charset=utf-8",
                "Rate limit exceeded (max 10 requests/minute).",
                &safe_cors,
            );
        }

        if let Some(len) = declared_len
            && len > MAX_CNL2_BODY_BYTES
        {
            return cnl2_text_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                "text/plain; charset=utf-8",
                "Click'n'Load body exceeds 256 KB limit.",
                &safe_cors,
            );
        }

        let body_bytes = match read_bounded_incoming_body(
            incoming,
            declared_len,
            MAX_CNL2_BODY_BYTES,
            state.body_read_timeout,
        )
        .await
        {
            Ok(b) => b,
            Err(BodyReadError::TooLarge) => {
                return cnl2_text_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "text/plain; charset=utf-8",
                    "Click'n'Load body exceeds 256 KB limit.",
                    &safe_cors,
                );
            }
            Err(BodyReadError::Truncated) => {
                return cnl2_text_response(
                    StatusCode::BAD_REQUEST,
                    "text/plain; charset=utf-8",
                    "Truncated request body.",
                    &safe_cors,
                );
            }
            Err(BodyReadError::TimedOut) => {
                return cnl2_text_response(
                    StatusCode::REQUEST_TIMEOUT,
                    "text/plain; charset=utf-8",
                    "Request body read timed out.",
                    &safe_cors,
                );
            }
        };

        let fields = parse_form_fields_ci(&body_bytes);
        let source_url = fields.get("source").map(String::as_str).unwrap_or("");
        let passwords = fields.get("passwords").map(String::as_str).unwrap_or("");

        let raw_urls_block = if clean_path == "/flash/add" {
            fields.get("urls").cloned().unwrap_or_default()
        } else {
            let jk = fields.get("jk").map(String::as_str).unwrap_or("");
            let crypted = fields.get("crypted").map(String::as_str).unwrap_or("");
            match decrypt_cnl2_payload(jk, crypted) {
                Ok(plain) => plain,
                Err(_) => {
                    return cnl2_text_response(
                        StatusCode::BAD_REQUEST,
                        "text/plain; charset=utf-8",
                        "Failed to decrypt Click'n'Load2 payload.",
                        &safe_cors,
                    );
                }
            }
        };

        let accepted_urls = filter_safe_cnl2_urls(&raw_urls_block);
        if accepted_urls.is_empty() {
            return cnl2_text_response(
                StatusCode::BAD_REQUEST,
                "text/plain; charset=utf-8",
                "No valid external HTTP/HTTPS URLs found.",
                &safe_cors,
            );
        }

        let safe_source = filter_safe_http_url(source_url).unwrap_or_default();
        dispatch_accepted_links(&state, accepted_urls, safe_source, passwords);
        return cnl2_text_response(
            StatusCode::OK,
            "text/plain; charset=utf-8",
            "success\r\n",
            &safe_cors,
        );
    }

    cnl2_text_response(
        StatusCode::NOT_FOUND,
        "text/plain; charset=utf-8",
        "Not found",
        &safe_cors,
    )
}

async fn drain_up_to_limit(mut body: Incoming, max_bytes: usize, timeout: Duration) {
    let mut drained = 0usize;
    let deadline = tokio::time::Instant::now() + timeout;
    while drained < max_bytes {
        let Ok(Some(Ok(frame))) =
            tokio::time::timeout_at(deadline, futures_util_poll_frame(&mut body)).await
        else {
            break;
        };
        if let Ok(data) = frame.into_data() {
            drained = drained.saturating_add(data.len());
        }
    }
}

fn dispatch_accepted_links(
    state: &Cnl2State,
    urls: Vec<String>,
    safe_source: String,
    passwords: &str,
) {
    if urls.is_empty() {
        return;
    }
    if let Some(ref hook) = state.on_links_received {
        hook(urls, safe_source, passwords.to_string());
        return;
    }

    let first_password = passwords
        .split(['\r', '\n', ','])
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(str::to_string);

    let referer = (!safe_source.is_empty()).then_some(safe_source);

    for url in urls {
        let req = AddDownloadRequest {
            url,
            referer: referer.clone(),
            archive_password: first_password.clone(),
            queue: Some(MAIN_QUEUE_NAME.to_string()),
            start_immediately: false,
            ..Default::default()
        };
        let _ = state.kernel.add_capture(req);
    }
}

/// Decrypts a Click'n'Load 2 `addcrypted2` payload without evaluating JavaScript.
///
/// Extracts the 32-hex AES-128 key from `jk_script` via regex, normalizes spaces to `+` and `=`
/// padding on `crypted_base64`, decrypts AES-128-CBC (`IV = Key`) with `NoPadding`, strips trailing
/// `0x00` bytes first, then strips valid PKCS#7 padding (`1..=16`), and validates UTF-8.
pub fn decrypt_cnl2_payload(jk_script: &str, crypted_base64: &str) -> MhsResult<String> {
    if jk_script.trim().is_empty() || crypted_base64.trim().is_empty() {
        return Err(MhsError::Internal(
            "CNL2 jk or crypted payload is empty".into(),
        ));
    }

    let hex_key = jk_quoted_hex_rx()
        .captures(jk_script)
        .or_else(|| jk_raw_hex_rx().captures(jk_script))
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str())
        .ok_or_else(|| MhsError::Internal("CNL2 jk missing 32-hex AES key".into()))?;

    let key = decode_16_hex_bytes(hex_key)?;

    let mut norm_b64: String = crypted_base64
        .trim()
        .chars()
        .filter(|&c| c != '\r' && c != '\n')
        .map(|c| if c == ' ' { '+' } else { c })
        .collect();
    let rem = norm_b64.len() % 4;
    if rem != 0 {
        norm_b64.push_str(&"===="[..4 - rem]);
    }

    let mut buf = STANDARD
        .decode(&norm_b64)
        .map_err(|e| MhsError::Internal(format!("CNL2 invalid base64: {e}")))?;

    if buf.is_empty() || buf.len() % 16 != 0 {
        return Err(MhsError::Internal(
            "CNL2 ciphertext must be non-empty and 16-byte aligned".into(),
        ));
    }

    let plain = cbc::Decryptor::<Aes128>::new_from_slices(&key, &key)
        .map_err(|e| MhsError::Internal(format!("CNL2 AES init failed: {e}")))?
        .decrypt_padded_mut::<NoPadding>(&mut buf)
        .map_err(|e| MhsError::Internal(format!("CNL2 AES decrypt failed: {e}")))?;

    let mut len = plain.len();
    // Strip trailing 0x00 zero-padding FIRST, then valid PKCS#7 padding (1..=16).
    while len > 0 && plain[len - 1] == 0 {
        len -= 1;
    }
    if len > 0 {
        let last_pad = plain[len - 1] as usize;
        if (1..=16).contains(&last_pad)
            && last_pad <= len
            && plain[len - last_pad..len]
                .iter()
                .all(|&b| b as usize == last_pad)
        {
            len -= last_pad;
        }
    }

    let text = std::str::from_utf8(&plain[..len])
        .map_err(|e| MhsError::Internal(format!("CNL2 decrypted text is not UTF-8: {e}")))?
        .trim_end_matches('\0');
    if text.trim().is_empty() {
        return Err(MhsError::Internal("CNL2 decrypted payload is empty".into()));
    }
    Ok(text.to_string())
}

/// Filters newline-delimited CNL2 URLs strictly to external HTTP/HTTPS URLs (max 500, deduplicated CI).
pub fn filter_safe_cnl2_urls(raw_text: &str) -> Vec<String> {
    if raw_text.trim().is_empty() {
        return Vec::new();
    }
    let mut results = Vec::new();
    let mut seen = HashSet::new();
    for line in raw_text.split(['\r', '\n']) {
        if results.len() >= MAX_CNL2_LINKS_PER_REQUEST {
            break;
        }
        let Some(safe) = filter_safe_http_url(line) else {
            continue;
        };
        if seen.insert(safe.to_ascii_lowercase()) {
            results.push(safe);
        }
    }
    results
}

fn filter_safe_http_url(raw: &str) -> Option<String> {
    validate_external_http_url(raw).map(|u| u.to_string())
}

fn decode_16_hex_bytes(hex: &str) -> MhsResult<[u8; 16]> {
    if hex.len() != 32 {
        return Err(MhsError::Internal("CNL2 hex key must be 32 chars".into()));
    }
    let mut out = [0u8; 16];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
            .map_err(|_| MhsError::Internal("CNL2 invalid hex key byte".into()))?;
    }
    Ok(out)
}

fn parse_form_fields_ci(body: &[u8]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for (k, v) in url::form_urlencoded::parse(body) {
        map.insert(k.to_ascii_lowercase(), v.into_owned());
    }
    map
}

fn extract_safe_cors_origin(headers: &HeaderMap) -> String {
    let mut iter = headers.get_all(ORIGIN).iter();
    let Some(first) = iter.next() else {
        return "*".to_string();
    };
    if iter.next().is_some() {
        return "*".to_string();
    }
    let Ok(raw) = first.to_str() else {
        return "*".to_string();
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || has_control_or_line_break(trimmed) {
        "*".to_string()
    } else {
        trimmed.to_string()
    }
}

fn cnl2_empty_204_response(cors_origin: &str) -> Response<axum::body::Body> {
    let mut resp = Response::new(axum::body::Body::empty());
    *resp.status_mut() = StatusCode::NO_CONTENT;
    apply_cnl2_headers(resp.headers_mut(), None, cors_origin);
    resp
}

fn cnl2_text_response(
    status: StatusCode,
    content_type: &str,
    body: impl Into<Bytes>,
    cors_origin: &str,
) -> Response<axum::body::Body> {
    let mut resp = Response::new(axum::body::Body::from(body.into()));
    *resp.status_mut() = status;
    apply_cnl2_headers(resp.headers_mut(), Some(content_type), cors_origin);
    resp
}

fn apply_cnl2_headers(headers: &mut HeaderMap, content_type: Option<&str>, cors_origin: &str) {
    if let Some(ct) = content_type
        && let Ok(val) = HeaderValue::from_str(ct)
    {
        headers.insert(CONTENT_TYPE, val);
    } else {
        headers.remove(CONTENT_TYPE);
    }
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    if let Ok(origin_val) = HeaderValue::from_str(cors_origin) {
        headers.insert(
            HeaderName::from_static("access-control-allow-origin"),
            origin_val,
        );
        headers.insert(VARY, HeaderValue::from_static("Origin"));
    }
    headers.insert(
        HeaderName::from_static("access-control-allow-private-network"),
        HeaderValue::from_static("true"),
    );
    headers.insert(
        HeaderName::from_static("access-control-allow-methods"),
        HeaderValue::from_static("GET, POST, OPTIONS"),
    );
    headers.insert(
        HeaderName::from_static("access-control-allow-headers"),
        HeaderValue::from_static("Content-Type, X-Requested-With"),
    );
    headers.insert(CONNECTION, HeaderValue::from_static("close"));
}
