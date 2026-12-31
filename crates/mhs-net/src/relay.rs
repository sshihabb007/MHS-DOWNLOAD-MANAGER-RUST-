use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::windows::io::AsRawSocket;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Uri};
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use mhs_core::error::{MhsError, MhsResult};
use rand::RngCore;
use rand::rngs::OsRng;
use socket2::{Domain, Protocol, Socket, Type};
use subtle::ConstantTimeEq;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use zeroize::Zeroizing;

use crate::pac::sanitize_host_token;

const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_RECORDED_DIAL_ERRORS: usize = 64;

pub(crate) const HEADER_MHS_ERROR: &str = "x-mhs-error";
pub(crate) const ERR_TAG_KILL_SWITCH: &str = "vpn-kill-switch";
pub(crate) const ERR_TAG_SSRF: &str = "ssrf-blocked";

pub(crate) enum ProxyBody {
    Empty,
    Full(Option<Bytes>),
    Incoming(Incoming),
}

impl Body for ProxyBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match &mut *self {
            Self::Empty => Poll::Ready(None),
            Self::Full(opt) => match opt.take() {
                Some(b) if !b.is_empty() => Poll::Ready(Some(Ok(Frame::data(b)))),
                _ => Poll::Ready(None),
            },
            Self::Incoming(inc) => Pin::new(inc).poll_frame(cx),
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::Full(opt) => opt.as_ref().is_none_or(Bytes::is_empty),
            Self::Incoming(inc) => inc.is_end_stream(),
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Self::Empty => SizeHint::with_exact(0),
            Self::Full(opt) => SizeHint::with_exact(opt.as_ref().map_or(0, Bytes::len) as u64),
            Self::Incoming(inc) => inc.size_hint(),
        }
    }
}

pub(crate) struct UpstreamConnection {
    pub stream: TcpStream,
    pub is_upstream_http_proxy: bool,
    pub upstream_proxy_auth: Option<Zeroizing<String>>,
    pub tunnel_leftover: Vec<u8>,
}

pub(crate) trait UpstreamDialer: Send + Sync + 'static {
    fn dial<'a>(
        &'a self,
        target_host: &'a str,
        target_port: u16,
        full_url: &'a str,
        is_connect_tunnel: bool,
    ) -> Pin<Box<dyn Future<Output = MhsResult<UpstreamConnection>> + Send + 'a>>;
}

enum RecordedError {
    VpnKillSwitch(String),
    SsrfBlocked(String),
}

struct RelayState {
    dialer: Arc<dyn UpstreamDialer>,
    username: String,
    password: Zeroizing<String>,
    expected_auth_header: Zeroizing<String>,
    semaphore: Arc<Semaphore>,
    recent_errors: Mutex<HashMap<String, (Instant, RecordedError)>>,
}

impl RelayState {
    fn record_error(&self, key: &str, err: &MhsError) {
        let recorded = match err {
            MhsError::VpnKillSwitch(m) => RecordedError::VpnKillSwitch(m.clone()),
            MhsError::SsrfBlocked(m) => RecordedError::SsrfBlocked(m.clone()),
            _ => return,
        };
        let now = Instant::now();
        let mut map = self.recent_errors.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_RECORDED_DIAL_ERRORS {
            map.retain(|_, (ts, _)| now.duration_since(*ts) < Duration::from_secs(10));
            if map.len() >= MAX_RECORDED_DIAL_ERRORS {
                map.clear();
            }
        }
        map.insert(key.to_ascii_lowercase(), (now, recorded));
    }

    fn take_error(&self, host: &str, port: u16) -> Option<MhsError> {
        let key = format!("{host}:{port}").to_ascii_lowercase();
        let mut map = self.recent_errors.lock().unwrap_or_else(|e| e.into_inner());
        let (ts, err) = map.remove(&key)?;
        if ts.elapsed() > Duration::from_secs(15) {
            return None;
        }
        Some(match err {
            RecordedError::VpnKillSwitch(m) => MhsError::VpnKillSwitch(m),
            RecordedError::SsrfBlocked(m) => MhsError::SsrfBlocked(m),
        })
    }
}

/// Shared ephemeral `127.0.0.1:0` authenticated HTTP/`CONNECT` loopback relay (`WSA_FLAG_NO_HANDLE_INHERIT`).
pub(crate) struct LoopbackRelay {
    state: Arc<RelayState>,
    listen_addr: SocketAddr,
    listener_raw_socket: isize,
    shutdown_tx: watch::Sender<bool>,
    accept_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl LoopbackRelay {
    pub(crate) async fn start(
        dialer: Arc<dyn UpstreamDialer>,
        max_connections: usize,
    ) -> MhsResult<Self> {
        let rt = tokio::runtime::Handle::current();
        Self::start_with_handle(dialer, max_connections, &rt)
    }

    pub(crate) fn start_with_handle(
        dialer: Arc<dyn UpstreamDialer>,
        max_connections: usize,
        rt: &tokio::runtime::Handle,
    ) -> MhsResult<Self> {
        let sock = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
        sock.set_no_inherit(true)?;
        let raw_socket = sock.as_raw_socket() as isize;
        let _ = mhs_win32::disable_handle_inheritance(raw_socket);
        sock.set_nonblocking(true)?;

        let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        sock.bind(&bind_addr.into())?;
        sock.listen(128)?;

        let std_listener: std::net::TcpListener = sock.into();
        let listen_addr = std_listener.local_addr()?;
        let _guard = rt.enter();
        let listener = TcpListener::from_std(std_listener)?;

        let username = format!("mhs_{}", random_hex(8));
        let password = Zeroizing::new(random_hex(16));
        let raw_pair = Zeroizing::new(format!("{username}:{}", password.as_str()));
        let expected_auth_header =
            Zeroizing::new(format!("Basic {}", STANDARD.encode(raw_pair.as_bytes())));

        let state = Arc::new(RelayState {
            dialer,
            username,
            password,
            expected_auth_header,
            semaphore: Arc::new(Semaphore::new(max_connections.max(1))),
            recent_errors: Mutex::new(HashMap::new()),
        });

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let loop_state = state.clone();
        let accept_handle = rt.spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else {
                            continue;
                        };
                        let Ok(permit) = loop_state.semaphore.clone().try_acquire_owned() else {
                            drop(stream);
                            continue;
                        };
                        let conn_state = loop_state.clone();
                        tokio::spawn(async move {
                            handle_connection(stream, conn_state, permit).await;
                        });
                    }
                }
            }
        });

        Ok(Self {
            state,
            listen_addr,
            listener_raw_socket: raw_socket,
            shutdown_tx,
            accept_task: Mutex::new(Some(accept_handle)),
        })
    }

    pub(crate) fn listen_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    pub(crate) fn listener_raw_socket(&self) -> isize {
        self.listener_raw_socket
    }

    pub(crate) fn username(&self) -> &str {
        &self.state.username
    }

    pub(crate) fn password(&self) -> &str {
        self.state.password.as_str()
    }

    pub(crate) fn proxy_url(&self) -> Zeroizing<String> {
        Zeroizing::new(format!(
            "http://{}:{}@127.0.0.1:{}",
            self.state.username,
            self.state.password.as_str(),
            self.listen_addr.port()
        ))
    }

    pub(crate) fn available_permits(&self) -> usize {
        self.state.semaphore.available_permits()
    }

    pub(crate) fn take_error_for_host(&self, host: &str, port: u16) -> Option<MhsError> {
        self.state.take_error(host, port)
    }

    pub(crate) fn stop(&self) {
        let _ = self.shutdown_tx.send(true);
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

impl Drop for LoopbackRelay {
    fn drop(&mut self) {
        self.stop();
    }
}

fn random_hex(byte_count: usize) -> String {
    let mut buf = Zeroizing::new(vec![0u8; byte_count]);
    OsRng.fill_bytes(&mut buf);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(byte_count * 2);
    for &b in buf.iter() {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

fn verify_proxy_auth(headers: &HeaderMap, expected: &str) -> bool {
    for val in headers.get_all(http::header::PROXY_AUTHORIZATION) {
        let Ok(raw) = val.to_str() else {
            continue;
        };
        let trimmed = raw.trim();
        let expected_token = expected.strip_prefix("Basic ").unwrap_or(expected);
        if trimmed.len() == expected.len()
            && trimmed
                .get(..6)
                .is_some_and(|p| p.eq_ignore_ascii_case("Basic "))
            && bool::from(trimmed.as_bytes()[6..].ct_eq(expected_token.as_bytes()))
        {
            return true;
        }
    }
    false
}

fn response_with_status(status: StatusCode, msg: &str) -> Response<ProxyBody> {
    let body = if msg.is_empty() {
        ProxyBody::Empty
    } else {
        ProxyBody::Full(Some(Bytes::copy_from_slice(msg.as_bytes())))
    };
    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    resp
}

fn response_from_dial_error(err: MhsError) -> Response<ProxyBody> {
    match err {
        MhsError::SsrfBlocked(msg) => {
            let mut resp =
                response_with_status(StatusCode::FORBIDDEN, &format!("SSRF blocked: {msg}"));
            resp.headers_mut()
                .insert(HEADER_MHS_ERROR, HeaderValue::from_static(ERR_TAG_SSRF));
            resp
        }
        MhsError::VpnKillSwitch(msg) => {
            let mut resp = response_with_status(StatusCode::SERVICE_UNAVAILABLE, &msg);
            resp.headers_mut().insert(
                HEADER_MHS_ERROR,
                HeaderValue::from_static(ERR_TAG_KILL_SWITCH),
            );
            resp
        }
        other => response_with_status(
            StatusCode::BAD_GATEWAY,
            &format!("MHS Proxy Error: {other}"),
        ),
    }
}

fn response_407() -> Response<ProxyBody> {
    let mut resp = response_with_status(StatusCode::PROXY_AUTHENTICATION_REQUIRED, "");
    resp.headers_mut().insert(
        http::header::PROXY_AUTHENTICATE,
        HeaderValue::from_static("Basic realm=\"MHS\""),
    );
    resp
}

async fn handle_connection(
    stream: TcpStream,
    state: Arc<RelayState>,
    permit: OwnedSemaphorePermit,
) {
    let _ = stream.set_nodelay(true);
    let io = TokioIo::new(stream);
    let permit_slot = Arc::new(Mutex::new(Some(permit)));
    let svc_permit = permit_slot.clone();
    let svc = service_fn(move |req: Request<Incoming>| {
        let st = state.clone();
        let p_slot = svc_permit.clone();
        async move { Ok::<_, Infallible>(handle_proxy_request(req, st, p_slot).await) }
    });

    let _ = server_http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_READ_TIMEOUT)
        .preserve_header_case(true)
        .title_case_headers(true)
        .serve_connection(io, svc)
        .with_upgrades()
        .await;

    // Explicitly keep `permit_slot` alive through `serve_connection` unless moved into a `CONNECT` task.
    drop(permit_slot);
}

async fn handle_proxy_request(
    mut req: Request<Incoming>,
    state: Arc<RelayState>,
    permit_slot: Arc<Mutex<Option<OwnedSemaphorePermit>>>,
) -> Response<ProxyBody> {
    if !verify_proxy_auth(req.headers(), state.expected_auth_header.as_str()) {
        return response_407();
    }

    if req.method() == Method::CONNECT {
        let Some((target_host, target_port)) = parse_connect_authority(req.uri()) else {
            return response_with_status(StatusCode::BAD_REQUEST, "invalid CONNECT authority");
        };
        let full_url = format!("https://{target_host}:{target_port}/");
        let err_key = format!("{target_host}:{target_port}");

        let upstream = match state
            .dialer
            .dial(&target_host, target_port, &full_url, true)
            .await
        {
            Ok(up) => up,
            Err(e) => {
                state.record_error(&err_key, &e);
                return response_from_dial_error(e);
            }
        };

        let held_permit = permit_slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        let leftover = upstream.tunnel_leftover;
        let on_upgrade = hyper::upgrade::on(&mut req);
        tokio::spawn(async move {
            // Keep the semaphore permit acquired for the entire lifetime of the CONNECT tunnel.
            let _permit = held_permit;
            if let Ok(upgraded) = on_upgrade.await {
                let mut client_io = TokioIo::new(upgraded);
                if !leftover.is_empty() && client_io.write_all(&leftover).await.is_err() {
                    return;
                }
                let mut upstream_io = upstream.stream;
                let _ = tokio::io::copy_bidirectional_with_sizes(
                    &mut client_io,
                    &mut upstream_io,
                    128 * 1024,
                    128 * 1024,
                )
                .await;
            }
        });

        return response_with_status(StatusCode::OK, "");
    }

    let uri = req.uri().clone();
    let Some(scheme) = uri.scheme_str() else {
        return response_with_status(StatusCode::BAD_REQUEST, "proxy URI missing scheme");
    };
    if !scheme.eq_ignore_ascii_case("http") {
        return response_with_status(
            StatusCode::BAD_REQUEST,
            "plain HTTP forwarding requires http:// URI",
        );
    }
    let Some(raw_host) = uri.host() else {
        return response_with_status(StatusCode::BAD_REQUEST, "proxy URI missing host");
    };
    let Some(target_host) = sanitize_host_token(raw_host) else {
        return response_with_status(StatusCode::BAD_REQUEST, "invalid target host");
    };
    let target_port = uri.port_u16().unwrap_or(80);
    let full_url = uri.to_string();
    let err_key = format!("{target_host}:{target_port}");

    let upstream = match state
        .dialer
        .dial(&target_host, target_port, &full_url, false)
        .await
    {
        Ok(up) => up,
        Err(e) => {
            state.record_error(&err_key, &e);
            return response_from_dial_error(e);
        }
    };

    let (parts, body) = req.into_parts();
    let forward_uri: Uri = if upstream.is_upstream_http_proxy {
        parts.uri
    } else {
        let pq = parts
            .uri
            .path_and_query()
            .map(|p| p.as_str())
            .unwrap_or("/");
        match pq.parse::<Uri>() {
            Ok(u) => u,
            Err(_) => {
                return response_with_status(StatusCode::BAD_REQUEST, "invalid target path");
            }
        }
    };

    let mut out_req = match Request::builder()
        .method(parts.method)
        .uri(forward_uri)
        .version(http::Version::HTTP_11)
        .body(ProxyBody::Incoming(body))
    {
        Ok(req) => req,
        Err(_) => {
            return response_with_status(StatusCode::BAD_REQUEST, "invalid forwarded HTTP request");
        }
    };

    for (name, val) in &parts.headers {
        let lower = name.as_str().to_ascii_lowercase();
        if lower == "proxy-authorization" || lower == "proxy-connection" {
            continue;
        }
        out_req.headers_mut().append(name, val.clone());
    }
    if let Some(auth_val) = upstream.upstream_proxy_auth
        && let Ok(hv) = HeaderValue::from_str(auth_val.as_str())
    {
        out_req
            .headers_mut()
            .insert(http::header::PROXY_AUTHORIZATION, hv);
    }

    let up_io = TokioIo::new(upstream.stream);
    let (mut sender, conn) = match hyper::client::conn::http1::handshake(up_io).await {
        Ok(pair) => pair,
        Err(e) => {
            return response_with_status(
                StatusCode::BAD_GATEWAY,
                &format!("upstream HTTP handshake failed: {e}"),
            );
        }
    };
    tokio::spawn(async move {
        let _ = conn.await;
    });

    match sender.send_request(out_req).await {
        Ok(resp) => resp.map(ProxyBody::Incoming),
        Err(e) => response_with_status(
            StatusCode::BAD_GATEWAY,
            &format!("upstream HTTP request failed: {e}"),
        ),
    }
}

fn parse_connect_authority(uri: &Uri) -> Option<(String, u16)> {
    let auth = uri.authority()?.as_str();
    if let Some(rest) = auth.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = sanitize_host_token(&rest[..end])?;
        let port_part = rest[end + 1..].trim();
        let port = if let Some(p) = port_part.strip_prefix(':') {
            p.parse::<u16>().ok().filter(|&v| v > 0)?
        } else {
            443
        };
        return Some((host, port));
    }
    if let Some((h, p)) = auth.rsplit_once(':') {
        let host = sanitize_host_token(h)?;
        let port = p.parse::<u16>().ok().filter(|&v| v > 0)?;
        Some((host, port))
    } else {
        let host = sanitize_host_token(auth)?;
        Some((host, 443))
    }
}
