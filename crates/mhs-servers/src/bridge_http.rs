use std::collections::HashSet;
use std::convert::Infallible;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::windows::io::AsRawSocket;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Query, Request as AxumRequest, State};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use bytes::Bytes;
use http::header::{
    CACHE_CONTROL, CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST, ORIGIN, REFERRER_POLICY, VARY,
    X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, Uri};
use hyper::body::{Body as _, Frame, Incoming};
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use mhs_app::{
    AddDownloadRequest, AppKernel, BatchCaptureRequest, BatchLinkEntry, EngineCommand, StatusFilter,
};
use mhs_core::error::{MhsError, MhsResult};
use mhs_core::models::BridgeStatusReply;
use mhs_core::path_safety::{compute_chromium_unpacked_ext_id, strip_verbatim_prefix};
use mhs_core::serde_compat::strip_utf8_bom;
use mhs_core::ssrf::{is_disallowed_hostname, validate_external_uri};
use mhs_engine::{RelayChunkStatus, RelayJobDto};
use mhs_win32::{disable_handle_inheritance, get_long_path_no_verbatim};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use socket2::{Domain, Protocol, Socket, Type};
use subtle::ConstantTimeEq;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt as _;

/// Default loopback port for the local browser extension HTTP bridge (`127.0.0.1:45779`).
pub const DEFAULT_BRIDGE_PORT: u16 = 45779;
/// Maximum accepted HTTP request header buffer size (`64 KiB`).
pub const MAX_HTTP_HEADER_BYTES: usize = 65_536;
/// Maximum accepted JSON request payload size (`4 MiB`).
pub const MAX_JSON_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Maximum accepted binary chunk body size on `POST /shihab/relay-chunk` (`32 MiB`).
pub const MAX_RELAY_BINARY_BODY_BYTES: usize = 32 * 1024 * 1024;
/// Maximum concurrent accepted bridge TCP connections (`32`).
pub const MAX_CONCURRENT_BRIDGE_CONNECTIONS: usize = 32;
/// Default per-frame request body read timeout (`20s`) before returning `408 Request Timeout`.
pub const DEFAULT_BODY_READ_TIMEOUT: Duration = Duration::from_secs(20);
/// Default socket write-progress stall timeout (`20s`) before disconnecting a stalled reader.
pub const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(20);

const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(20);
const DEFAULT_BIND_RETRIES: usize = 25;
const DEFAULT_BIND_RETRY_DELAY: Duration = Duration::from_millis(200);
const PINNED_IDS_TTL: Duration = Duration::from_secs(60);
const PINNED_IDS_FORCE_MIN_AGE: Duration = Duration::from_secs(3);

/// Hook resolving YouTube InnerTube streams (`GET /shihab/yt-streams`), wired by Phase 5 `mhs-media`.
pub type YtStreamsResolver = Arc<
    dyn Fn(String, String, bool) -> Pin<Box<dyn Future<Output = YouTubeStreamsReply> + Send>>
        + Send
        + Sync,
>;
/// Hook probing video/playlist metadata (`POST /shihab/video-info`), wired by Phase 5 `mhs-media`.
pub type VideoInfoResolver = Arc<
    dyn Fn(String, bool) -> Pin<Box<dyn Future<Output = Result<serde_json::Value, String>> + Send>>
        + Send
        + Sync,
>;
/// Hook invoked when `POST /shihab/capture` accepts a single capture payload.
pub type CaptureHook = Arc<dyn Fn(CapturedLinkPayload) + Send + Sync>;
/// Hook invoked when `POST /shihab/capture-batch` accepts a filtered batch payload.
pub type BatchCaptureHook = Arc<dyn Fn(BatchCapturePayload) + Send + Sync>;
/// Parameterless notification hook for UI/lifecycle events (`show`, `open-updater`, `exit`, etc.).
pub type NotifyHook = Arc<dyn Fn() + Send + Sync>;

/// Resolved YouTube stream DTO matching C# `MehediYouTubeResolvedStreamDto`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct YouTubeResolvedStream {
    pub itag: i32,
    pub url: String,
    pub mime_type: String,
    pub codecs: String,
    pub ext: String,
    pub width: i32,
    pub height: i32,
    pub fps: i32,
    pub resolution: String,
    pub track_role: String,
    pub has_video: bool,
    pub has_audio: bool,
    pub size_bytes: i64,
    pub bitrate: i64,
    pub is_original_audio: bool,
    pub is_drc_audio: bool,
    pub is_hdr: bool,
    pub user_agent: String,
    pub audio_companion_url: String,
    pub audio_companion_bytes: i64,
}

impl From<mhs_app::YouTubeResolvedStream> for YouTubeResolvedStream {
    fn from(s: mhs_app::YouTubeResolvedStream) -> Self {
        Self {
            itag: s.itag,
            url: s.url,
            mime_type: s.mime_type,
            codecs: s.codecs,
            ext: s.ext,
            width: s.width,
            height: s.height,
            fps: s.fps,
            resolution: s.resolution,
            track_role: s.track_role,
            has_video: s.has_video,
            has_audio: s.has_audio,
            size_bytes: s.size_bytes,
            bitrate: s.bitrate,
            is_original_audio: s.is_original_audio,
            is_drc_audio: s.is_drc_audio,
            is_hdr: s.is_hdr,
            user_agent: s.user_agent,
            audio_companion_url: s.audio_companion_url,
            audio_companion_bytes: s.audio_companion_bytes,
        }
    }
}

/// Reply payload for `/shihab/yt-streams` matching C# `ShihabYouTubeStreamsReplyDto`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct YouTubeStreamsReply {
    pub ok: bool,
    pub video_id: String,
    pub title: String,
    pub duration_sec: i32,
    pub client_used: String,
    pub error: String,
    pub streams: Vec<YouTubeResolvedStream>,
}

impl From<mhs_app::YouTubeStreamsReply> for YouTubeStreamsReply {
    fn from(r: mhs_app::YouTubeStreamsReply) -> Self {
        Self {
            ok: r.ok,
            video_id: r.video_id,
            title: r.title,
            duration_sec: r.duration_sec,
            client_used: r.client_used,
            error: r.error,
            streams: r.streams.into_iter().map(Into::into).collect(),
        }
    }
}

/// Wire payload for `POST /shihab/capture` matching C# `ShihabCapturedLinkDto`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapturedLinkPayload {
    pub url: Option<String>,
    #[serde(alias = "referer")]
    pub referrer: Option<String>,
    pub cookies: Option<String>,
    pub user_agent: Option<String>,
    pub file_name: Option<String>,
    pub mime_type: Option<String>,
    pub file_size: Option<i64>,
    pub tab_title: Option<String>,
    pub silent_mode: Option<bool>,
    pub add_to_queue_only: Option<bool>,
    #[serde(alias = "saveDir")]
    pub save_directory: Option<String>,
    pub exit_when_done: Option<bool>,
    pub origin: Option<String>,
    pub omit_cookies: Option<bool>,
    pub audio_url: Option<String>,
    pub audio_size: Option<i64>,
    pub tab_id: Option<i32>,
    pub quality_label: Option<String>,
    pub post_body: Option<String>,
    pub expected_checksum: Option<String>,
    pub incognito: Option<bool>,
    pub kind: Option<String>,
    pub format: Option<String>,
    pub audio_only: Option<bool>,
}

/// Wire payload entry for `POST /shihab/capture-batch` matching C# `MehediBatchLinkEntryDto`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchLinkEntryPayload {
    pub url: Option<String>,
    pub text: Option<String>,
    pub file_type: Option<String>,
    #[serde(alias = "referrer")]
    pub referer: Option<String>,
}

/// Wire payload for `POST /shihab/capture-batch` matching C# `ShihabBatchCaptureDto`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchCapturePayload {
    pub page_url: Option<String>,
    pub page_title: Option<String>,
    pub cookies: Option<String>,
    pub user_agent: Option<String>,
    pub links: Option<Vec<BatchLinkEntryPayload>>,
    pub start_immediately: Option<bool>,
    #[serde(
        default,
        alias = "private",
        deserialize_with = "mhs_core::serde_compat::deserialize_null_default"
    )]
    pub incognito: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiAddPayload {
    url: Option<String>,
    file_name: Option<String>,
    checksum: Option<String>,
    kind: Option<String>,
    format: Option<String>,
    post_body: Option<String>,
    audio_only: Option<bool>,
    incognito: Option<bool>,
    private: Option<bool>,
    queue: Option<String>,
    category: Option<String>,
    #[serde(alias = "saveDirectory")]
    save_dir: Option<String>,
    #[serde(alias = "cookies")]
    cookie: Option<String>,
    #[serde(alias = "referrer")]
    referer: Option<String>,
    user_agent: Option<String>,
    deferred_rename: Option<String>,
    limit_kb: Option<i64>,
    start: Option<bool>,
    keep_seeding: Option<bool>,
    sequential: Option<bool>,
    create_subfolder: Option<bool>,
    selected_files: Option<Vec<i32>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiActionPayload {
    action: Option<String>,
    id: Option<String>,
    queue: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VideoInfoPayload {
    url: Option<String>,
    is_playlist: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RelayJobsReply {
    ok: bool,
    jobs: Vec<RelayJobDto>,
}

/// Optional UI, media-provider, and lifecycle callbacks wired into the `:45779` Bridge server.
#[derive(Clone, Default)]
pub struct BridgeHooks {
    pub yt_streams_resolver: Option<YtStreamsResolver>,
    pub video_info_resolver: Option<VideoInfoResolver>,
    pub on_capture: Option<CaptureHook>,
    pub on_batch_capture: Option<BatchCaptureHook>,
    pub on_show: Option<NotifyHook>,
    pub on_open_updater: Option<NotifyHook>,
    pub on_start_queue: Option<NotifyHook>,
    pub on_clean_shutdown: Option<NotifyHook>,
    pub on_exit: Option<NotifyHook>,
}

/// Configuration options for [`start_bridge_server_with_options`].
#[derive(Clone)]
pub struct BridgeServerOptions {
    pub bind_addr: SocketAddr,
    pub max_bind_retries: usize,
    pub bind_retry_delay: Duration,
    pub body_read_timeout: Duration,
    pub write_timeout: Duration,
    pub use_ambient_app_paths: bool,
    pub extra_pinned_extension_ids: Vec<String>,
    pub extra_extension_dirs: Vec<PathBuf>,
    pub extra_manifest_paths: Vec<PathBuf>,
    pub hooks: BridgeHooks,
    pub cancel: CancellationToken,
}

impl Default for BridgeServerOptions {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), DEFAULT_BRIDGE_PORT),
            max_bind_retries: DEFAULT_BIND_RETRIES,
            bind_retry_delay: DEFAULT_BIND_RETRY_DELAY,
            body_read_timeout: DEFAULT_BODY_READ_TIMEOUT,
            write_timeout: DEFAULT_WRITE_TIMEOUT,
            use_ambient_app_paths: true,
            extra_pinned_extension_ids: Vec::new(),
            extra_extension_dirs: Vec::new(),
            extra_manifest_paths: Vec::new(),
            hooks: BridgeHooks::default(),
            cancel: CancellationToken::new(),
        }
    }
}

/// Handle to a running `:45779` Local Bridge HTTP server.
pub struct BridgeServerHandle {
    local_addr: SocketAddr,
    listener_raw_socket: isize,
    cancel: CancellationToken,
    accept_task: Mutex<Option<JoinHandle<()>>>,
}

impl BridgeServerHandle {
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

    /// Signals graceful shutdown and awaits the accept loop and active connection drain.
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

impl Drop for BridgeServerHandle {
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

struct PinnedOriginsCache {
    ids: HashSet<String>,
    loaded_at: Option<Instant>,
}

struct BridgeState {
    kernel: Arc<AppKernel>,
    hooks: BridgeHooks,
    body_read_timeout: Duration,
    write_timeout: Duration,
    use_ambient_app_paths: bool,
    extra_pinned_extension_ids: Vec<String>,
    extra_extension_dirs: Vec<PathBuf>,
    extra_manifest_paths: Vec<PathBuf>,
    pinned_cache: Mutex<PinnedOriginsCache>,
    cancel: CancellationToken,
    connection_gate: Arc<Semaphore>,
}

/// Starts the wire-compatible `:45779` Local Bridge HTTP server at `addr` with default options.
pub async fn start_bridge_server(
    addr: SocketAddr,
    kernel: Arc<AppKernel>,
) -> MhsResult<BridgeServerHandle> {
    start_bridge_server_with_options(
        kernel,
        BridgeServerOptions {
            bind_addr: addr,
            ..Default::default()
        },
    )
    .await
}

/// Starts the wire-compatible Local Bridge HTTP server with explicit [`BridgeServerOptions`].
pub async fn start_bridge_server_with_options(
    kernel: Arc<AppKernel>,
    options: BridgeServerOptions,
) -> MhsResult<BridgeServerHandle> {
    if !options.bind_addr.ip().is_loopback() {
        return Err(MhsError::SsrfBlocked(format!(
            "local bridge must bind strictly to loopback, got {}",
            options.bind_addr
        )));
    }

    let (listener, local_addr, raw_socket) = bind_non_inheritable_listener(&options).await?;

    let state = Arc::new(BridgeState {
        kernel,
        hooks: options.hooks,
        body_read_timeout: options.body_read_timeout,
        write_timeout: options.write_timeout,
        use_ambient_app_paths: options.use_ambient_app_paths,
        extra_pinned_extension_ids: options.extra_pinned_extension_ids,
        extra_extension_dirs: options.extra_extension_dirs,
        extra_manifest_paths: options.extra_manifest_paths,
        pinned_cache: Mutex::new(PinnedOriginsCache {
            ids: HashSet::new(),
            loaded_at: None,
        }),
        cancel: options.cancel.clone(),
        connection_gate: Arc::new(Semaphore::new(MAX_CONCURRENT_BRIDGE_CONNECTIONS)),
    });

    let router = build_bridge_router(state.clone());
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
                    let conn_router = router.clone();
                    let conn_cancel = cancel_loop.clone();
                    active_conns.spawn(async move {
                        serve_bridge_connection(stream, conn_state, conn_router, conn_cancel, permit).await;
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

    Ok(BridgeServerHandle {
        local_addr,
        listener_raw_socket: raw_socket,
        cancel: options.cancel,
        accept_task: Mutex::new(Some(accept_task)),
    })
}

async fn bind_non_inheritable_listener(
    options: &BridgeServerOptions,
) -> MhsResult<(TcpListener, SocketAddr, isize)> {
    let attempts = options.max_bind_retries.max(1);
    let mut last_err: Option<std::io::Error> = None;

    for attempt in 0..attempts {
        match try_bind_once(options.bind_addr) {
            Ok(bound) => return Ok(bound),
            Err(err) => {
                last_err = Some(err);
                if attempt + 1 < attempts {
                    tokio::select! {
                        biased;
                        _ = options.cancel.cancelled() => return Err(MhsError::Cancelled),
                        _ = tokio::time::sleep(options.bind_retry_delay) => {}
                    }
                }
            }
        }
    }

    Err(MhsError::Io(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            format!("unable to bind local bridge on {}", options.bind_addr),
        )
    })))
}

pub(crate) fn try_bind_once(addr: SocketAddr) -> std::io::Result<(TcpListener, SocketAddr, isize)> {
    let sock = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    sock.set_no_inherit(true)?;
    let _ = disable_handle_inheritance(sock.as_raw_socket() as isize);
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())?;
    sock.listen(128)?;

    let std_listener: std::net::TcpListener = sock.into();
    let local_addr = std_listener.local_addr()?;
    let listener = TcpListener::from_std(std_listener)?;
    let raw_socket = listener.as_raw_socket() as isize;
    disable_handle_inheritance(raw_socket).map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok((listener, local_addr, raw_socket))
}

pub(crate) struct TimeoutWriteStream<S> {
    inner: S,
    write_timeout: Duration,
    write_timer: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<S> TimeoutWriteStream<S> {
    pub(crate) fn new(inner: S, write_timeout: Duration) -> Self {
        Self {
            inner,
            write_timeout,
            write_timer: None,
        }
    }

    /// Arms a deadline only when an `AsyncWrite` operation stalls in `Poll::Pending`, clearing it on progress.
    fn poll_write_op<T>(
        timer: &mut Option<Pin<Box<tokio::time::Sleep>>>,
        write_timeout: Duration,
        cx: &mut Context<'_>,
        res: Poll<std::io::Result<T>>,
    ) -> Poll<std::io::Result<T>> {
        match res {
            Poll::Ready(out) => {
                *timer = None;
                Poll::Ready(out)
            }
            Poll::Pending => {
                let sleep =
                    timer.get_or_insert_with(|| Box::pin(tokio::time::sleep(write_timeout)));
                if sleep.as_mut().poll(cx).is_ready() {
                    *timer = None;
                    return Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "bridge socket write progress timed out",
                    )));
                }
                Poll::Pending
            }
        }
    }
}

impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for TimeoutWriteStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for TimeoutWriteStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = &mut *self;
        let timeout = this.write_timeout;
        let res = Pin::new(&mut this.inner).poll_write(cx, buf);
        Self::poll_write_op(&mut this.write_timer, timeout, cx, res)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        let this = &mut *self;
        let timeout = this.write_timeout;
        let res = Pin::new(&mut this.inner).poll_write_vectored(cx, bufs);
        Self::poll_write_op(&mut this.write_timer, timeout, cx, res)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        let timeout = this.write_timeout;
        let res = Pin::new(&mut this.inner).poll_flush(cx);
        Self::poll_write_op(&mut this.write_timer, timeout, cx, res)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        let timeout = this.write_timeout;
        let res = Pin::new(&mut this.inner).poll_shutdown(cx);
        Self::poll_write_op(&mut this.write_timer, timeout, cx, res)
    }
}

async fn serve_bridge_connection(
    stream: TcpStream,
    state: Arc<BridgeState>,
    router: Router,
    cancel: CancellationToken,
    permit: OwnedSemaphorePermit,
) {
    let _permit = permit;
    let io = TokioIo::new(TimeoutWriteStream::new(stream, state.write_timeout));
    let svc = service_fn(move |req: Request<Incoming>| {
        let st = state.clone();
        let rt = router.clone();
        async move { Ok::<_, Infallible>(handle_bridge_request(req, st, rt).await) }
    });

    let conn = server_http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_READ_TIMEOUT)
        .max_buf_size(MAX_HTTP_HEADER_BYTES)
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

fn build_bridge_router(state: Arc<BridgeState>) -> Router {
    Router::new()
        .route("/", get(route_ping))
        .route("/shihab/ping", get(route_ping))
        .route("/shihab/capture", post(route_capture))
        .route("/shihab/capture-batch", post(route_capture_batch))
        .route("/shihab/show", post(route_show))
        .route("/shihab/open-updater", post(route_open_updater))
        .route("/shihab/exit", post(route_exit))
        .route("/shihab/toggle", post(route_toggle))
        .route("/shihab/start-queue", post(route_start_queue))
        .route("/shihab/relay-jobs", get(route_relay_jobs))
        .route("/shihab/relay-chunk", post(route_relay_chunk))
        .route("/shihab/relay-done", post(route_relay_done))
        .route("/shihab/yt-streams", get(route_yt_streams))
        .route("/shihab/video-info", post(route_video_info))
        .route("/shihab/api/status", get(route_api_status))
        .route("/shihab/api/add", post(route_api_add))
        .route("/shihab/api/action", post(route_api_action))
        .fallback(route_unknown)
        .method_not_allowed_fallback(route_unknown)
        .with_state(state)
}

async fn handle_bridge_request(
    req: Request<Incoming>,
    state: Arc<BridgeState>,
    router: Router,
) -> Response<axum::body::Body> {
    if total_header_bytes(&req) > MAX_HTTP_HEADER_BYTES {
        return finalized_json_response(
            StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
            r#"{"ok":false,"message":"Request headers exceed 64 KiB bridge limit"}"#,
            None,
            true,
        );
    }

    if !is_valid_loopback_host_headers(req.headers()) {
        return finalized_json_response(
            StatusCode::FORBIDDEN,
            r#"{"ok":false,"message":"Untrusted Host rejected"}"#,
            None,
            true,
        );
    }

    let provided_token = extract_bridge_token(req.headers());
    let is_authorized = is_valid_bridge_token(&state.kernel, provided_token.as_deref());

    let origin_check = evaluate_extension_origin(req.headers(), &state, is_authorized);
    let allowed_cors_origin = match origin_check {
        OriginVerdict::NoOrigin => None,
        OriginVerdict::Allowed(norm) => Some(norm),
        OriginVerdict::Rejected => {
            return finalized_json_response(
                StatusCode::FORBIDDEN,
                r#"{"ok":false,"message":"Untrusted Origin rejected"}"#,
                None,
                true,
            );
        }
    };

    if req.method() == Method::OPTIONS {
        return finalized_empty_204_response(allowed_cors_origin.as_deref());
    }

    let clean_path = req.uri().path().to_ascii_lowercase();
    if req.method() == Method::GET && (clean_path == "/" || clean_path == "/shihab/ping") {
        let reply = state
            .kernel
            .build_bridge_status_reply("MHS Download Manager Bridge Ready");
        let body = serialize_json_or_fallback(&reply);
        return finalized_json_response(
            StatusCode::OK,
            body,
            allowed_cors_origin.as_deref(),
            false,
        );
    }

    if !is_authorized {
        let reply = state.kernel.build_bridge_error_reply(
            "Unauthorized bridge request: valid X-MHS-Bridge-Token required",
        );
        let body = serialize_json_or_fallback(&reply);
        return finalized_json_response(
            StatusCode::UNAUTHORIZED,
            body,
            allowed_cors_origin.as_deref(),
            false,
        );
    }

    let is_binary_relay = clean_path == "/shihab/relay-chunk" && req.method() == Method::POST;
    let max_body_allowed = if is_binary_relay {
        MAX_RELAY_BINARY_BODY_BYTES
    } else {
        MAX_JSON_BODY_BYTES
    };

    let declared_len = match parse_content_length_header(req.headers()) {
        Ok(len_opt) => len_opt,
        Err(()) => {
            return finalized_json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                r#"{"ok":false,"message":"Payload exceeds bridge limit"}"#,
                allowed_cors_origin.as_deref(),
                true,
            );
        }
    };

    if let Some(len) = declared_len
        && len > max_body_allowed
    {
        return finalized_json_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            r#"{"ok":false,"message":"Payload exceeds bridge limit"}"#,
            allowed_cors_origin.as_deref(),
            true,
        );
    }

    let (mut parts, incoming_body) = req.into_parts();
    let body_bytes = match read_bounded_incoming_body(
        incoming_body,
        declared_len,
        max_body_allowed,
        state.body_read_timeout,
    )
    .await
    {
        Ok(b) => b,
        Err(BodyReadError::TooLarge) => {
            return finalized_json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                r#"{"ok":false,"message":"Payload exceeds bridge limit"}"#,
                allowed_cors_origin.as_deref(),
                true,
            );
        }
        Err(BodyReadError::Truncated) => {
            return finalized_json_response(
                StatusCode::BAD_REQUEST,
                r#"{"ok":false,"message":"Truncated request body"}"#,
                allowed_cors_origin.as_deref(),
                true,
            );
        }
        Err(BodyReadError::TimedOut) => {
            return finalized_json_response(
                StatusCode::REQUEST_TIMEOUT,
                r#"{"ok":false,"message":"Request body read timed out"}"#,
                allowed_cors_origin.as_deref(),
                true,
            );
        }
    };

    if let Some(new_uri) = normalize_uri_path_lowercase(&parts.uri, &clean_path) {
        parts.uri = new_uri;
    }

    let axum_req = AxumRequest::from_parts(parts, axum::body::Body::from(body_bytes));
    let mut resp = match router.oneshot(axum_req).await {
        Ok(r) => r,
        Err(never) => match never {},
    };

    let include_json_ct = resp.status() != StatusCode::NO_CONTENT;
    apply_mandatory_headers(
        resp.headers_mut(),
        include_json_ct,
        allowed_cors_origin.as_deref(),
        false,
    );
    resp
}

pub(crate) fn total_header_bytes(req: &Request<Incoming>) -> usize {
    let mut total = req.method().as_str().len() + req.uri().to_string().len() + 14;
    for (name, val) in req.headers() {
        total = total.saturating_add(name.as_str().len() + val.as_bytes().len() + 4);
    }
    total
}

pub(crate) fn has_control_or_line_break(value: &str) -> bool {
    value
        .chars()
        .any(|ch| (ch as u32) < 0x20 || ch as u32 == 0x7F)
}

pub(crate) fn is_valid_loopback_host_headers(headers: &HeaderMap) -> bool {
    let mut iter = headers.get_all(HOST).iter();
    let Some(first) = iter.next() else {
        return false;
    };
    if iter.next().is_some() {
        return false;
    }
    let Ok(raw_str) = first.to_str() else {
        return false;
    };
    is_loopback_host_header(raw_str)
}

fn is_loopback_host_header(host_header: &str) -> bool {
    let raw = host_header.trim();
    if raw.is_empty() || has_control_or_line_break(raw) {
        return false;
    }

    let host_only = if raw.starts_with('[') {
        let Some(close_idx) = raw.find(']') else {
            return false;
        };
        if close_idx <= 1 {
            return false;
        }
        let rest = &raw[close_idx + 1..];
        if !rest.is_empty() && !is_valid_port_suffix(rest) {
            return false;
        }
        &raw[..=close_idx]
    } else if raw.eq_ignore_ascii_case("::1") {
        "::1"
    } else {
        let first_colon = raw.find(':');
        let last_colon = raw.rfind(':');
        match (first_colon, last_colon) {
            (Some(fc), Some(lc)) if fc == lc && fc > 0 => {
                if !is_valid_port_suffix(&raw[fc..]) {
                    return false;
                }
                &raw[..fc]
            }
            (Some(_), _) => return false,
            (None, _) => raw,
        }
    };

    host_only.eq_ignore_ascii_case("127.0.0.1")
        || host_only.eq_ignore_ascii_case("localhost")
        || host_only.eq_ignore_ascii_case("[::1]")
        || host_only.eq_ignore_ascii_case("::1")
}

pub(crate) fn is_valid_port_suffix(suffix: &str) -> bool {
    let Some(port_str) = suffix.strip_prefix(':') else {
        return false;
    };
    !port_str.is_empty()
        && port_str.bytes().all(|b| b.is_ascii_digit())
        && port_str.parse::<u16>().is_ok_and(|p| p > 0)
}

enum OriginVerdict {
    NoOrigin,
    Allowed(String),
    Rejected,
}

pub(crate) fn chrome_origin_regex() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| {
        Regex::new(r"(?i)^chrome-extension://([a-p]{32})$").expect("valid chrome origin regex")
    })
}

pub(crate) fn firefox_origin_regex() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| {
        Regex::new(
            r"(?i)^moz-extension://([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})$",
        )
        .expect("valid firefox origin regex")
    })
}

fn is_chromium_ext_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| matches!(b, b'a'..=b'p'))
}

fn evaluate_extension_origin(
    headers: &HeaderMap,
    state: &BridgeState,
    is_authorized: bool,
) -> OriginVerdict {
    let mut iter = headers.get_all(ORIGIN).iter();
    let Some(first) = iter.next() else {
        return OriginVerdict::NoOrigin;
    };
    if iter.next().is_some() {
        return OriginVerdict::Rejected;
    }
    let Ok(origin_str) = first.to_str() else {
        return OriginVerdict::Rejected;
    };
    let trimmed = origin_str.trim();
    if trimmed.is_empty() || has_control_or_line_break(trimmed) {
        return OriginVerdict::Rejected;
    }

    if let Some(caps) = chrome_origin_regex().captures(trimmed) {
        let ext_id = caps[1].to_ascii_lowercase();
        let normalized = format!("chrome-extension://{ext_id}");
        if is_authorized {
            return OriginVerdict::Allowed(normalized);
        }

        let mut pinned = get_pinned_chromium_ids(state, false);
        let mut is_pinned = pinned.contains(&ext_id);
        if !is_pinned && !pinned.is_empty() {
            pinned = get_pinned_chromium_ids(state, true);
            is_pinned = pinned.contains(&ext_id);
        }
        if is_pinned || pinned.is_empty() {
            return OriginVerdict::Allowed(normalized);
        }
        return OriginVerdict::Rejected;
    }

    if let Some(caps) = firefox_origin_regex().captures(trimmed) {
        let uuid = caps[1].to_ascii_lowercase();
        return OriginVerdict::Allowed(format!("moz-extension://{uuid}"));
    }

    OriginVerdict::Rejected
}

fn get_pinned_chromium_ids(state: &BridgeState, force_refresh: bool) -> HashSet<String> {
    let mut cache = state.pinned_cache.lock().unwrap_or_else(|e| e.into_inner());
    let min_age = if force_refresh {
        PINNED_IDS_FORCE_MIN_AGE
    } else {
        PINNED_IDS_TTL
    };
    if let Some(loaded_at) = cache.loaded_at
        && loaded_at.elapsed() < min_age
    {
        return cache.ids.clone();
    }

    let mut ids = HashSet::new();
    for extra_id in &state.extra_pinned_extension_ids {
        let lower = extra_id.trim().to_ascii_lowercase();
        if is_chromium_ext_id(&lower) {
            ids.insert(lower);
        }
    }

    for ext_dir in &state.extra_extension_dirs {
        try_add_extension_dir_id(ext_dir, &mut ids);
    }
    for manifest_path in &state.extra_manifest_paths {
        try_collect_allowed_origins_from_manifest(manifest_path, &mut ids);
    }

    if let Ok(exe_path) = std::env::current_exe()
        && let Some(exe_dir) = exe_path.parent()
    {
        try_add_extension_dir_id(&exe_dir.join("extension"), &mut ids);
        try_collect_allowed_origins_from_manifest(
            &exe_dir.join("com.shihab.mehedi.idm.json"),
            &mut ids,
        );
        if let Some(parent_dir) = exe_dir.parent() {
            try_add_extension_dir_id(&parent_dir.join("extension"), &mut ids);
        }
    }

    if state.use_ambient_app_paths
        && let Ok(local_app_data) = mhs_win32::acl::get_local_app_data_dir()
    {
        try_collect_allowed_origins_from_manifest(
            &local_app_data
                .join("ShihabMehediIDM")
                .join("com.shihab.mehedi.idm.json"),
            &mut ids,
        );
    }

    try_collect_allowed_origins_from_manifest(
        &state
            .kernel
            .store()
            .base_dir()
            .join("com.shihab.mehedi.idm.json"),
        &mut ids,
    );

    cache.ids = ids.clone();
    cache.loaded_at = Some(Instant::now());
    ids
}

fn try_add_extension_dir_id(dir: &Path, target: &mut HashSet<String>) {
    if !dir.is_dir() {
        return;
    }
    let resolved = get_long_path_no_verbatim(dir).unwrap_or_else(|_| dir.to_path_buf());
    if let Some(raw_str) = resolved.to_str() {
        let clean = strip_verbatim_prefix(raw_str);
        let id = compute_chromium_unpacked_ext_id(clean);
        if is_chromium_ext_id(&id) {
            target.insert(id);
        }
    }
}

fn try_collect_allowed_origins_from_manifest(manifest_path: &Path, target: &mut HashSet<String>) {
    let Ok(raw_bytes) = std::fs::read(manifest_path) else {
        return;
    };
    let trimmed_bytes = strip_utf8_bom(&raw_bytes);
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(trimmed_bytes) else {
        return;
    };
    let Some(arr) = val.get("allowed_origins").and_then(|v| v.as_array()) else {
        return;
    };
    for entry in arr {
        let Some(raw) = entry.as_str() else {
            continue;
        };
        let clean = raw.trim().trim_end_matches('/');
        if let Some(caps) = chrome_origin_regex().captures(clean) {
            target.insert(caps[1].to_ascii_lowercase());
        }
    }
}

fn extract_bridge_token(headers: &HeaderMap) -> Option<String> {
    if let Some(val) = headers.get("x-mhs-bridge-token")
        && let Ok(s) = val.to_str()
    {
        let trimmed = s.trim();
        if !trimmed.is_empty() && !has_control_or_line_break(trimmed) {
            return Some(trimmed.to_string());
        }
    }
    if let Some(val) = headers.get(http::header::AUTHORIZATION)
        && let Ok(s) = val.to_str()
    {
        let trimmed = s.trim();
        if !trimmed.is_empty() && !has_control_or_line_break(trimmed) {
            return Some(trimmed.to_string());
        }
    }
    None
}

fn is_valid_bridge_token(kernel: &AppKernel, provided: Option<&str>) -> bool {
    let Some(raw) = provided else {
        return false;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || has_control_or_line_break(trimmed) {
        return false;
    }
    let candidate = if trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("Bearer "))
    {
        trimmed[7..].trim()
    } else {
        trimmed
    };
    if candidate.is_empty() {
        return false;
    }
    if let Some(cached) = kernel.store().cached_bridge_token() {
        let cached = cached.trim();
        if !cached.is_empty()
            && candidate.len() == cached.len()
            && bool::from(candidate.as_bytes().ct_eq(cached.as_bytes()))
        {
            return true;
        }
    }
    let Ok(expected) = kernel.store().load_or_create_bridge_token() else {
        return false;
    };
    let expected = expected.trim();
    if expected.is_empty() {
        return false;
    }
    candidate.len() == expected.len() && bool::from(candidate.as_bytes().ct_eq(expected.as_bytes()))
}

pub(crate) fn parse_content_length_header(headers: &HeaderMap) -> Result<Option<usize>, ()> {
    let mut parsed_len: Option<usize> = None;
    for val in headers.get_all(CONTENT_LENGTH) {
        let s = val.to_str().map_err(|_| ())?.trim();
        let n = s.parse::<usize>().map_err(|_| ())?;
        if let Some(prev) = parsed_len {
            if prev != n {
                return Err(());
            }
        } else {
            parsed_len = Some(n);
        }
    }
    Ok(parsed_len)
}

pub(crate) enum BodyReadError {
    TooLarge,
    Truncated,
    TimedOut,
}

pub(crate) async fn read_bounded_incoming_body(
    mut body: Incoming,
    declared_len: Option<usize>,
    max_bytes: usize,
    body_read_timeout: Duration,
) -> Result<Bytes, BodyReadError> {
    let initial_cap = declared_len.unwrap_or(0).min(64 * 1024);
    let mut buf = Vec::with_capacity(initial_cap);
    let deadline = tokio::time::Instant::now() + body_read_timeout;

    loop {
        let frame_opt =
            match tokio::time::timeout_at(deadline, futures_util_poll_frame(&mut body)).await {
                Ok(opt) => opt,
                Err(_) => return Err(BodyReadError::TimedOut),
            };
        let Some(frame_res) = frame_opt else {
            break;
        };
        let frame = frame_res.map_err(|_| BodyReadError::Truncated)?;
        if let Ok(data) = frame.into_data() {
            if buf.len().saturating_add(data.len()) > max_bytes {
                return Err(BodyReadError::TooLarge);
            }
            buf.extend_from_slice(&data);
        }
    }

    if let Some(expected) = declared_len
        && buf.len() != expected
    {
        return Err(BodyReadError::Truncated);
    }

    Ok(Bytes::from(buf))
}

pub(crate) async fn futures_util_poll_frame(
    body: &mut Incoming,
) -> Option<Result<Frame<Bytes>, hyper::Error>> {
    std::future::poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)).await
}

fn normalize_uri_path_lowercase(uri: &Uri, clean_lower_path: &str) -> Option<Uri> {
    if uri.path() == clean_lower_path {
        return None;
    }
    let path_and_query = match uri.query() {
        Some(q) => format!("{clean_lower_path}?{q}"),
        None => clean_lower_path.to_string(),
    };
    path_and_query.parse::<Uri>().ok()
}

fn finalized_empty_204_response(allowed_cors_origin: Option<&str>) -> Response<axum::body::Body> {
    let mut resp = Response::new(axum::body::Body::empty());
    *resp.status_mut() = StatusCode::NO_CONTENT;
    apply_mandatory_headers(resp.headers_mut(), false, allowed_cors_origin, false);
    resp
}

fn finalized_json_response(
    status: StatusCode,
    body: impl Into<Bytes>,
    allowed_cors_origin: Option<&str>,
    close_connection: bool,
) -> Response<axum::body::Body> {
    let mut resp = Response::new(axum::body::Body::from(body.into()));
    *resp.status_mut() = status;
    apply_mandatory_headers(
        resp.headers_mut(),
        true,
        allowed_cors_origin,
        close_connection,
    );
    resp
}

fn apply_mandatory_headers(
    headers: &mut HeaderMap,
    include_json_content_type: bool,
    allowed_cors_origin: Option<&str>,
    close_connection: bool,
) {
    if include_json_content_type {
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
    } else {
        headers.remove(CONTENT_TYPE);
    }
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));

    if let Some(origin) = allowed_cors_origin
        && !origin.is_empty()
        && !has_control_or_line_break(origin)
        && let Ok(origin_val) = HeaderValue::from_str(origin)
    {
        headers.insert(
            HeaderName::from_static("access-control-allow-origin"),
            origin_val,
        );
        headers.insert(VARY, HeaderValue::from_static("Origin"));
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
            HeaderValue::from_static(
                "Content-Type, X-Shihab-Client, X-MHS-Bridge-Token, Authorization",
            ),
        );
    }

    if close_connection {
        headers.insert(CONNECTION, HeaderValue::from_static("close"));
    }
}

pub(crate) fn serialize_json_or_fallback<T: Serialize>(value: &T) -> Bytes {
    match serde_json::to_vec(value) {
        Ok(bytes) => Bytes::from(bytes),
        Err(_) => Bytes::from_static(br#"{"ok":false,"message":"Serialization failure"}"#),
    }
}

fn json_status_reply(status: StatusCode, reply: &BridgeStatusReply) -> axum::response::Response {
    (status, serialize_json_or_fallback(reply)).into_response()
}

fn json_value_reply(status: StatusCode, value: &serde_json::Value) -> axum::response::Response {
    (status, serialize_json_or_fallback(value)).into_response()
}

pub(crate) fn parse_json_body<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Option<T> {
    let trimmed = strip_utf8_bom(bytes);
    let text = std::str::from_utf8(trimmed).ok()?.trim();
    if text.is_empty() {
        return None;
    }
    serde_json::from_str::<T>(text).ok()
}

fn query_param_ci(uri: &Uri, name: &str) -> String {
    let Some(q) = uri.query() else {
        return String::new();
    };
    for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
        if k.eq_ignore_ascii_case(name) {
            return v.into_owned();
        }
    }
    String::new()
}

// ---------------------------------------------------------------------------
// Route Handlers
// ---------------------------------------------------------------------------

async fn route_ping(State(state): State<Arc<BridgeState>>) -> impl IntoResponse {
    let reply = state
        .kernel
        .build_bridge_status_reply("MHS Download Manager Bridge Ready");
    json_status_reply(StatusCode::OK, &reply)
}

async fn route_show(State(state): State<Arc<BridgeState>>) -> impl IntoResponse {
    if let Some(ref cb) = state.hooks.on_show {
        cb();
    }
    let _ = state.kernel.dispatch(EngineCommand::ShowMainWindow);
    let reply = state
        .kernel
        .build_bridge_status_reply("Main window activated");
    json_status_reply(StatusCode::OK, &reply)
}

async fn route_open_updater(State(state): State<Arc<BridgeState>>) -> impl IntoResponse {
    if let Some(ref cb) = state.hooks.on_open_updater {
        cb();
    } else if let Some(ref show_cb) = state.hooks.on_show {
        show_cb();
    }
    let _ = state.kernel.dispatch(EngineCommand::OpenUpdater);
    let reply = state
        .kernel
        .build_bridge_status_reply("Updater dialog requested");
    json_status_reply(StatusCode::OK, &reply)
}

async fn route_exit(State(state): State<Arc<BridgeState>>) -> impl IntoResponse {
    let _ = state.kernel.flush_downloads_now();
    if let Some(ref cb) = state.hooks.on_clean_shutdown {
        cb();
    }
    let kernel = state.kernel.clone();
    let on_exit = state.hooks.on_exit.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = kernel.shutdown_cleanly_async().await;
        if let Some(cb) = on_exit {
            cb();
        }
    });
    json_value_reply(
        StatusCode::OK,
        &json!({"ok": true, "message": "Shutting down cleanly"}),
    )
}

async fn route_toggle(State(state): State<Arc<BridgeState>>) -> impl IntoResponse {
    match state.kernel.dispatch(EngineCommand::ToggleIntegration) {
        Ok(_) => {
            let reply = state
                .kernel
                .build_bridge_status_reply("Toggled integration");
            json_status_reply(StatusCode::OK, &reply)
        }
        Err(err) => {
            let reply = state
                .kernel
                .build_bridge_error_reply(&format!("Toggle failed: {err}"));
            json_status_reply(StatusCode::INTERNAL_SERVER_ERROR, &reply)
        }
    }
}

async fn route_start_queue(State(state): State<Arc<BridgeState>>) -> impl IntoResponse {
    if let Some(ref cb) = state.hooks.on_start_queue {
        cb();
    } else {
        let _ = state.kernel.dispatch(EngineCommand::StartQueue {
            queue_name: "Main Download Queue".to_string(),
        });
    }
    let reply = state
        .kernel
        .build_bridge_status_reply("Main Download Queue started");
    json_status_reply(StatusCode::OK, &reply)
}

/// Converts a sanitized `/shihab/capture` wire payload into an [`AddDownloadRequest`].
pub fn captured_link_to_add_request(dto: &CapturedLinkPayload) -> AddDownloadRequest {
    AddDownloadRequest {
        url: dto.url.as_deref().unwrap_or("").trim().to_string(),
        file_name: dto.file_name.clone(),
        save_directory: dto.save_directory.clone(),
        referer: dto.referrer.clone(),
        cookies: dto.cookies.clone(),
        user_agent: dto.user_agent.clone(),
        origin: dto.origin.clone(),
        omit_cookies: dto.omit_cookies.unwrap_or(false),
        mime_type: dto.mime_type.clone(),
        file_size: dto.file_size,
        tab_title: dto.tab_title.clone(),
        audio_url: dto.audio_url.clone(),
        audio_size: dto.audio_size,
        tab_id: dto.tab_id.unwrap_or(-1),
        quality_label: dto.quality_label.clone(),
        post_body: dto.post_body.clone(),
        expected_checksum: dto.expected_checksum.clone(),
        incognito: dto.incognito.unwrap_or(false),
        kind: dto.kind.clone(),
        format_selector: dto.format.clone(),
        audio_only: dto.audio_only.unwrap_or(false),
        start_immediately: !dto.add_to_queue_only.unwrap_or(false),
        silent_mode: dto.silent_mode.unwrap_or(false),
        exit_when_done: dto.exit_when_done.unwrap_or(false),
        ..Default::default()
    }
}

/// Converts a `/shihab/capture-batch` wire payload into a [`BatchCaptureRequest`].
pub fn batch_capture_to_request(dto: &BatchCapturePayload) -> BatchCaptureRequest {
    BatchCaptureRequest {
        page_url: dto.page_url.clone().unwrap_or_default(),
        page_title: dto.page_title.clone().unwrap_or_default(),
        cookies: dto.cookies.clone().unwrap_or_default(),
        user_agent: dto.user_agent.clone().unwrap_or_default(),
        links: dto
            .links
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .filter_map(|l| {
                let url = l.url.as_deref().unwrap_or("").trim();
                if url.is_empty() {
                    return None;
                }
                Some(BatchLinkEntry {
                    url: url.to_string(),
                    text: l.text.clone().unwrap_or_default(),
                    file_type: l.file_type.clone().unwrap_or_default(),
                    referer: l.referer.clone().unwrap_or_default(),
                })
            })
            .collect(),
        start_immediately: dto.start_immediately.unwrap_or(false),
        incognito: dto.incognito,
        save_directory: None,
    }
}

async fn route_capture(State(state): State<Arc<BridgeState>>, body: Bytes) -> impl IntoResponse {
    let Some(dto) = parse_json_body::<CapturedLinkPayload>(&body) else {
        let reply = state
            .kernel
            .build_bridge_error_reply("Missing or unsupported URL");
        return json_status_reply(StatusCode::BAD_REQUEST, &reply);
    };

    let raw_url = dto.url.as_deref().unwrap_or("").trim().to_string();
    let local_torrent = mhs_app::try_validate_local_torrent_file_path(&raw_url);
    let url_ok = local_torrent.is_some() || is_allowed_download_uri(&raw_url);

    if !url_ok {
        let reply = state
            .kernel
            .build_bridge_error_reply("Missing or unsupported URL");
        return json_status_reply(StatusCode::BAD_REQUEST, &reply);
    }

    let normalized_url = local_torrent.unwrap_or(raw_url);
    let sanitized_save_dir = dto.save_directory.as_deref().and_then(|d| {
        mhs_app::normalize_safe_capture_save_directory(d, state.kernel.store().base_dir())
    });

    let mut sanitized_dto = dto;
    sanitized_dto.url = Some(normalized_url);
    sanitized_dto.save_directory = sanitized_save_dir;

    if let Some(ref cb) = state.hooks.on_capture {
        cb(sanitized_dto);
    } else {
        let req = captured_link_to_add_request(&sanitized_dto);
        if state.kernel.add_capture(req).is_err() {
            let reply = state
                .kernel
                .build_bridge_error_reply("Missing or unsupported URL");
            return json_status_reply(StatusCode::BAD_REQUEST, &reply);
        }
    }

    let reply = state
        .kernel
        .build_bridge_status_reply("Download transferred to MHS Download Manager");
    json_status_reply(StatusCode::OK, &reply)
}

async fn route_capture_batch(
    State(state): State<Arc<BridgeState>>,
    body: Bytes,
) -> impl IntoResponse {
    let Some(mut dto) = parse_json_body::<BatchCapturePayload>(&body) else {
        let reply = state
            .kernel
            .build_bridge_error_reply("No valid links supplied");
        return json_status_reply(StatusCode::BAD_REQUEST, &reply);
    };

    let filtered_links: Vec<BatchLinkEntryPayload> = dto
        .links
        .take()
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| {
            entry
                .url
                .as_deref()
                .map(str::trim)
                .is_some_and(is_allowed_download_uri)
        })
        .collect();

    if filtered_links.is_empty() {
        let reply = state
            .kernel
            .build_bridge_error_reply("No valid links supplied");
        return json_status_reply(StatusCode::BAD_REQUEST, &reply);
    }

    let count = filtered_links.len();
    dto.links = Some(filtered_links);

    if let Some(ref cb) = state.hooks.on_batch_capture {
        cb(dto);
    } else {
        let batch_req = batch_capture_to_request(&dto);
        if state.kernel.add_batch(batch_req).is_err() {
            let reply = state
                .kernel
                .build_bridge_error_reply("No valid links supplied");
            return json_status_reply(StatusCode::BAD_REQUEST, &reply);
        }
    }

    let reply = state.kernel.build_bridge_status_reply(&format!(
        "Transferred {count} links to MHS Download Manager"
    ));
    json_status_reply(StatusCode::OK, &reply)
}

async fn route_relay_jobs(
    State(state): State<Arc<BridgeState>>,
    Query(params): Query<std::collections::HashMap<String, String>>,
    req: AxumRequest,
) -> impl IntoResponse {
    let wait_raw = params
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("wait"))
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    let wait_ms = if wait_raw.is_empty() {
        query_param_ci(req.uri(), "wait")
            .parse::<i64>()
            .unwrap_or(0)
    } else {
        wait_raw.parse::<i64>().unwrap_or(0)
    }
    .clamp(0, 25_000) as u64;

    let jobs = if wait_ms > 0 {
        state
            .kernel
            .relay_hub()
            .wait_for_jobs(Duration::from_millis(wait_ms), &state.cancel)
            .await
    } else {
        state.kernel.relay_hub().claim_pending_jobs()
    };

    let reply = RelayJobsReply { ok: true, jobs };
    (StatusCode::OK, serialize_json_or_fallback(&reply)).into_response()
}

async fn route_relay_chunk(
    State(state): State<Arc<BridgeState>>,
    req: AxumRequest,
) -> impl IntoResponse {
    let uri = req.uri().clone();
    let job_id = query_param_ci(&uri, "jobId");
    let offset = query_param_ci(&uri, "offset").parse::<i64>().unwrap_or(-1);
    let total = query_param_ci(&uri, "total").parse::<i64>().unwrap_or(-1);
    let body = match axum::body::to_bytes(req.into_body(), MAX_RELAY_BINARY_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => {
            return json_value_reply(
                StatusCode::PAYLOAD_TOO_LARGE,
                &json!({"ok": false, "message": "Payload exceeds bridge limit"}),
            );
        }
    };

    match state
        .kernel
        .relay_hub()
        .push_chunk(&job_id, offset, total, body)
        .await
    {
        RelayChunkStatus::Ok => json_value_reply(StatusCode::OK, &json!({"ok": true})),
        RelayChunkStatus::Cancelled => json_value_reply(
            StatusCode::GONE,
            &json!({"ok": false, "message": "cancelled"}),
        ),
        RelayChunkStatus::BadRequest => json_value_reply(
            StatusCode::BAD_REQUEST,
            &json!({"ok": false, "message": "Invalid relay chunk parameters"}),
        ),
    }
}

async fn route_relay_done(
    State(state): State<Arc<BridgeState>>,
    req: AxumRequest,
) -> impl IntoResponse {
    let uri = req.uri();
    let job_id = query_param_ci(uri, "jobId");
    let ok_param = query_param_ci(uri, "ok");
    let err_param = query_param_ci(uri, "error");
    let success = ok_param == "1" || ok_param.eq_ignore_ascii_case("true");
    let err_opt = (!err_param.is_empty()).then_some(err_param.as_str());
    state
        .kernel
        .relay_hub()
        .complete_job(&job_id, success, err_opt);
    json_value_reply(StatusCode::OK, &json!({"ok": true}))
}

async fn route_yt_streams(
    State(state): State<Arc<BridgeState>>,
    req: AxumRequest,
) -> impl IntoResponse {
    let uri = req.uri();
    let video_id = query_param_ci(uri, "videoId");
    let visitor_data = query_param_ci(uri, "visitorData");
    let force_param = query_param_ci(uri, "force");
    let force = force_param == "1" || force_param.eq_ignore_ascii_case("true");

    if !is_valid_youtube_video_id(&video_id) {
        let reply = YouTubeStreamsReply {
            ok: false,
            video_id,
            error: "Invalid YouTube videoId.".to_string(),
            ..Default::default()
        };
        return (StatusCode::BAD_REQUEST, serialize_json_or_fallback(&reply)).into_response();
    }

    if let Some(ref resolver) = state.hooks.yt_streams_resolver {
        let reply = resolver(video_id, visitor_data, force).await;
        let status = if reply.ok {
            StatusCode::OK
        } else {
            StatusCode::BAD_REQUEST
        };
        return (status, serialize_json_or_fallback(&reply)).into_response();
    }

    let reply: YouTubeStreamsReply = state
        .kernel
        .resolve_youtube_streams(&video_id, &visitor_data, force)
        .await
        .into();
    let status = if reply.ok {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    (status, serialize_json_or_fallback(&reply)).into_response()
}

async fn route_video_info(State(state): State<Arc<BridgeState>>, body: Bytes) -> impl IntoResponse {
    let payload = parse_json_body::<VideoInfoPayload>(&body).unwrap_or_default();
    let raw_url = payload.url.as_deref().unwrap_or("").trim();
    let is_playlist = payload.is_playlist.unwrap_or(false);

    let Some(parsed) = validate_external_http_url(raw_url) else {
        return json_value_reply(
            StatusCode::BAD_REQUEST,
            &json!({"ok": false, "error": "Valid external http/https url is required"}),
        );
    };

    if let Some(ref resolver) = state.hooks.video_info_resolver {
        match resolver(parsed.to_string(), is_playlist).await {
            Ok(summary) => return json_value_reply(StatusCode::OK, &summary),
            Err(err) => {
                let msg = if err.trim().is_empty() {
                    "Unable to probe video metadata".to_string()
                } else {
                    err
                };
                return json_value_reply(
                    StatusCode::BAD_REQUEST,
                    &json!({"ok": false, "error": msg}),
                );
            }
        }
    }

    match state
        .kernel
        .query_video_or_playlist_info(parsed.as_str(), is_playlist)
        .await
    {
        Ok(summary) => json_value_reply(StatusCode::OK, &summary),
        Err(err) => {
            let msg = err.to_string();
            let effective = if msg.trim().is_empty() {
                "Unable to probe video metadata".to_string()
            } else {
                msg
            };
            json_value_reply(
                StatusCode::BAD_REQUEST,
                &json!({"ok": false, "error": effective}),
            )
        }
    }
}

fn automation_api_disabled_response() -> axum::response::Response {
    json_value_reply(
        StatusCode::FORBIDDEN,
        &json!({
            "ok": false,
            "error": "Local Automation API is disabled. Run 'mdm --cli api on' to re-enable."
        }),
    )
}

async fn route_api_status(
    State(state): State<Arc<BridgeState>>,
    req: AxumRequest,
) -> impl IntoResponse {
    if !state.kernel.config_snapshot().automation_api_enabled {
        return automation_api_disabled_response();
    }
    let uri = req.uri();
    let opt = |name: &str| {
        let v = query_param_ci(uri, name).trim().to_string();
        (!v.is_empty()).then_some(v)
    };
    let limit = query_param_ci(uri, "limit")
        .trim()
        .parse::<usize>()
        .ok()
        .filter(|&n| n > 0);
    let filter = StatusFilter {
        id: opt("id"),
        status: opt("status"),
        search: opt("search"),
        category: opt("category"),
        queue: opt("queue"),
        limit,
        include_private: true,
    };
    let items = state.kernel.status_items(&filter);
    (StatusCode::OK, serialize_json_or_fallback(&items)).into_response()
}

async fn route_api_add(State(state): State<Arc<BridgeState>>, body: Bytes) -> impl IntoResponse {
    if !state.kernel.config_snapshot().automation_api_enabled {
        return automation_api_disabled_response();
    }
    let Some(payload) = parse_json_body::<ApiAddPayload>(&body) else {
        return json_value_reply(
            StatusCode::BAD_REQUEST,
            &json!({"ok": false, "error": "Invalid JSON body"}),
        );
    };

    let raw_url = payload.url.as_deref().unwrap_or("").trim();
    let local_torrent = mhs_app::try_validate_local_torrent_file_path(raw_url);
    let validated_url = if let Some(tor) = local_torrent {
        tor
    } else {
        match validate_external_uri(raw_url, true) {
            Ok(parsed)
                if parsed.scheme().eq_ignore_ascii_case("http")
                    || parsed.scheme().eq_ignore_ascii_case("https")
                    || parsed.scheme().eq_ignore_ascii_case("ftp")
                    || parsed.scheme().eq_ignore_ascii_case("ftps")
                    || parsed.scheme().eq_ignore_ascii_case("magnet") =>
            {
                raw_url.to_string()
            }
            _ => {
                return json_value_reply(
                    StatusCode::BAD_REQUEST,
                    &json!({"ok": false, "error": "Valid http/https/ftp/magnet url or local .torrent file is required"}),
                );
            }
        }
    };

    let req = AddDownloadRequest {
        url: validated_url,
        file_name: payload.file_name,
        save_directory: payload.save_dir,
        category: payload.category,
        queue: payload.queue,
        referer: payload.referer,
        cookies: payload.cookie,
        user_agent: payload.user_agent,
        expected_checksum: payload.checksum,
        deferred_rename: payload.deferred_rename,
        post_body: payload.post_body,
        incognito: payload.incognito.unwrap_or(false) || payload.private.unwrap_or(false),
        kind: payload.kind,
        format_selector: payload.format,
        audio_only: payload.audio_only.unwrap_or(false),
        limit_kb: payload.limit_kb.and_then(|v| i32::try_from(v).ok()),
        start_immediately: payload.start.unwrap_or(true),
        keep_seeding: payload.keep_seeding,
        sequential: payload.sequential,
        create_subfolder: payload.create_subfolder,
        selected_torrent_files: payload.selected_files.unwrap_or_default(),
        ..Default::default()
    };

    match state.kernel.add_capture(req) {
        Ok(row) => json_value_reply(
            StatusCode::OK,
            &json!({"ok": true, "id": row.id, "fileName": row.file_name}),
        ),
        Err(err) => json_value_reply(
            StatusCode::BAD_REQUEST,
            &json!({"ok": false, "error": err.to_string()}),
        ),
    }
}

async fn route_api_action(State(state): State<Arc<BridgeState>>, body: Bytes) -> impl IntoResponse {
    if !state.kernel.config_snapshot().automation_api_enabled {
        return automation_api_disabled_response();
    }
    let Some(payload) = parse_json_body::<ApiActionPayload>(&body) else {
        return json_value_reply(
            StatusCode::BAD_REQUEST,
            &json!({"ok": false, "error": "Invalid JSON body"}),
        );
    };

    let act = payload
        .action
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let target_id = payload.id.as_deref().unwrap_or("").trim().to_string();
    let target_queue = payload
        .queue
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if act == "delete" && target_id.eq_ignore_ascii_case("all") {
        return json_value_reply(
            StatusCode::BAD_REQUEST,
            &json!({
                "ok": false,
                "error": "Explicit download IDs are required for destructive disk deletion; wildcard id 'all' is disallowed for action 'delete'."
            }),
        );
    }

    match state
        .kernel
        .apply_action(&act, &target_id, target_queue.as_deref())
    {
        Ok(_) => json_value_reply(StatusCode::OK, &json!({"ok": true})),
        Err(err) => json_value_reply(
            StatusCode::BAD_REQUEST,
            &json!({"ok": false, "error": err.to_string()}),
        ),
    }
}

async fn route_unknown(State(state): State<Arc<BridgeState>>) -> impl IntoResponse {
    let reply = state
        .kernel
        .build_bridge_error_reply("Unknown Shihab endpoint");
    json_status_reply(StatusCode::NOT_FOUND, &reply)
}

pub(crate) fn validate_external_http_url(raw: &str) -> Option<url::Url> {
    let parsed = validate_external_uri(raw.trim(), false).ok()?;
    let scheme = parsed.scheme();
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
        return None;
    }
    let host = parsed.host_str()?;
    if is_disallowed_hostname(host) {
        return None;
    }
    Some(parsed)
}

fn is_allowed_download_uri(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Ok(parsed) = validate_external_uri(trimmed, true) else {
        return false;
    };
    let scheme = parsed.scheme();
    scheme.eq_ignore_ascii_case("http")
        || scheme.eq_ignore_ascii_case("https")
        || scheme.eq_ignore_ascii_case("ftp")
        || scheme.eq_ignore_ascii_case("ftps")
        || scheme.eq_ignore_ascii_case("magnet")
}

fn is_valid_youtube_video_id(id: &str) -> bool {
    let trimmed = id.trim();
    trimmed.len() == 11
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
