#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
#[cfg(feature = "gui")]
use std::os::windows::process::CommandExt;
use std::path::Path;
#[cfg(feature = "gui")]
use std::path::PathBuf;
#[cfg(feature = "gui")]
use std::process::Command;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mhs_app::{
    AddDownloadRequest, AppKernel, BatchCaptureRequest, BatchLinkEntry, LaunchMode, ParsedCliArgs,
    UiEvent, resolve_youtube_streams_blocking,
};
use mhs_core::error::{MhsError, MhsResult};
use mhs_media::tidy_old_update_artifacts;
use mhs_servers::{
    BridgeHooks, BridgeServerHandle, BridgeServerOptions, Cnl2LinksHook, Cnl2ServerHandle,
    Cnl2ServerOptions, DEFAULT_BRIDGE_PORT, DEFAULT_CNL2_PORT, DEFAULT_REMOTE_UI_PORT,
    MAIN_QUEUE_NAME, NativeHostOptions, RemoteUiServerHandle, RemoteUiServerOptions,
    batch_capture_to_request, captured_link_to_add_request,
    ensure_current_user_native_messaging_host_registered_if_needed,
    forward_cli_to_running_instance, run_cli_subcommand, run_mcp_stdio_server,
    run_native_messaging_loop_with_options, start_bridge_server_with_options,
    start_cnl2_server_with_options, start_remote_ui_server_with_options,
};
use mhs_storage::{SecretsVault, StateStore};
#[cfg(feature = "gui")]
use mhs_win32::has_reparse_point_in_path;
use mhs_win32::{
    HeartbeatMapping, InstanceMutex, attach_parent_console_if_not_redirected, execute_power_action,
    hang_up_dialup, run_crash_watchdog,
};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::task::JoinHandle;

#[cfg(feature = "gui")]
use mhs_ui::windows::{
    DesktopGuiOptions, query_performance_counter, query_performance_frequency,
    run_bench_first_paint, run_desktop_gui,
};

#[cfg(feature = "gui")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(feature = "gui")]
struct SessionRunningGuard {
    path: PathBuf,
}

#[cfg(feature = "gui")]
impl SessionRunningGuard {
    fn create(data_dir: &Path) -> Option<Self> {
        if has_reparse_point_in_path(data_dir) {
            return None;
        }
        let crash_dir = data_dir.join("crashes");
        if has_reparse_point_in_path(&crash_dir) || std::fs::create_dir_all(&crash_dir).is_err() {
            return None;
        }
        if has_reparse_point_in_path(&crash_dir) {
            return None;
        }
        let session_path = crash_dir.join("session.running");
        if has_reparse_point_in_path(&session_path) {
            return None;
        }
        if std::fs::write(&session_path, std::process::id().to_string()).is_ok() {
            Some(Self { path: session_path })
        } else {
            None
        }
    }
}

#[cfg(feature = "gui")]
impl Drop for SessionRunningGuard {
    fn drop(&mut self) {
        if !has_reparse_point_in_path(&self.path) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn main() -> ExitCode {
    #[cfg(feature = "gui")]
    let (start_qpc, qpc_freq) = (query_performance_counter(), query_performance_frequency());
    #[cfg(not(feature = "gui"))]
    let (start_qpc, qpc_freq) = (0i64, 1i64);

    match run_entry(start_qpc, qpc_freq) {
        Ok(code) => ExitCode::from(u8::try_from(code.clamp(0, 255)).unwrap_or(1)),
        Err(err) => {
            eprintln!("mdm error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_entry(start_qpc: i64, qpc_freq: i64) -> MhsResult<i32> {
    let parsed = ParsedCliArgs::parse_from_env();
    let custom_dir = parsed.custom_config_dir.as_deref();

    // 1. Out-of-process crash watchdog (runs strictly pre-Tokio, < 2.5 MB RAM).
    if let LaunchMode::CrashMonitor {
        parent_pid,
        ref data_dir,
    } = parsed.launch_mode
    {
        return Ok(run_crash_watchdog(parent_pid, data_dir));
    }

    // 2. Native Messaging Host (runs strictly pre-Tokio, < 10 ms; never attach parent console).
    if matches!(parsed.launch_mode, LaunchMode::NativeMessagingHost) {
        let port = resolve_configured_bridge_port(custom_dir).unwrap_or(DEFAULT_BRIDGE_PORT);
        let mut opts = NativeHostOptions::new(port, custom_dir.map(Path::to_path_buf));
        let cfg_dir_owned = parsed.custom_config_dir.clone();
        opts.yt_streams_fallback = Some(Arc::new(move |video_id, visitor_data| {
            let cfg = StateStore::new(cfg_dir_owned.as_deref())
                .and_then(|s| s.load_config())
                .unwrap_or_default();
            resolve_youtube_streams_blocking(&cfg, video_id, visitor_data).into()
        }));
        return run_native_messaging_loop_with_options(&opts);
    }

    // 3. MCP JSON-RPC 2.0 stdio server (runs strictly pre-Tokio; never attach parent console).
    if matches!(parsed.launch_mode, LaunchMode::McpStdio) {
        return run_mcp_stdio_server(custom_dir);
    }

    // 4. Vault purge (`--forget-sign-ins`, runs strictly pre-Tokio).
    if matches!(parsed.launch_mode, LaunchMode::ForgetSignIns) {
        attach_parent_console_if_not_redirected();
        let store = StateStore::new(custom_dir)?;
        let mut cfg = store.load_config()?;
        let mut items = store.load_downloads()?;
        SecretsVault::forget_all_sign_ins(&store, &mut cfg, &mut items)?;
        println!("Purged saved credentials and API tokens from vault.");
        return Ok(0);
    }

    // 5. Headless CLI subcommands (31 subcommands, pre-Tokio live bridge / offline fallback).
    if let LaunchMode::CliSubcommand(ref cmd) = parsed.launch_mode {
        attach_parent_console_if_not_redirected();
        return run_cli_subcommand(cmd, custom_dir);
    }

    // 6. `--bench-first-paint` cold Win32 + Direct2D first-paint QPC probe (exits immediately after Present).
    if parsed.bench_first_paint {
        attach_parent_console_if_not_redirected();
        return run_bench_probe(start_qpc, qpc_freq, custom_dir);
    }

    // 7. Single-instance mutex check (`Local\ShihabMehediIDM_Instance_<port>`).
    let bridge_port = resolve_configured_bridge_port(custom_dir)?;
    let wait_ms = if parsed.updated_from_version.is_some() {
        20_000
    } else {
        0
    };
    let Some(instance_guard) = InstanceMutex::try_acquire(bridge_port, wait_ms)
        .map_err(|e| MhsError::Io(std::io::Error::other(e.to_string())))?
    else {
        let _ = forward_cli_to_running_instance(&parsed, custom_dir, bridge_port);
        return Ok(0);
    };

    let worker_threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 6);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .max_blocking_threads(16)
        .thread_name("mhs-rt")
        .enable_all()
        .build()?;

    // 8. Headless Daemon Mode (`--headless`).
    let exit_res = if matches!(parsed.launch_mode, LaunchMode::HeadlessDaemon) {
        rt.block_on(run_headless_daemon(&parsed, bridge_port))
    } else {
        // 9. Default Desktop GUI Mode: native Win32 + Direct2D main window on STA thread + Tokio services.
        run_full_desktop_gui(&rt, &parsed, bridge_port)
    };
    drop(rt);
    drop(instance_guard);
    exit_res
}

#[cfg(feature = "gui")]
fn run_bench_probe(start_qpc: i64, qpc_freq: i64, custom_dir: Option<&Path>) -> MhsResult<i32> {
    let store = StateStore::new(custom_dir)?;
    let cfg = store.load_config()?;
    let metrics = run_bench_first_paint(start_qpc, qpc_freq, &cfg, Some(store.base_dir()))?;
    println!("FIRST_PAINT_MS={:.3}", metrics.first_paint_ms);
    println!("WORKING_SET_MIB={:.2}", metrics.working_set_mib);
    Ok(0)
}

#[cfg(not(feature = "gui"))]
fn run_bench_probe(_start_qpc: i64, _qpc_freq: i64, _custom_dir: Option<&Path>) -> MhsResult<i32> {
    Err(MhsError::Internal(
        "mdm was built without the 'gui' feature".into(),
    ))
}

#[cfg(feature = "gui")]
fn run_full_desktop_gui(
    rt: &tokio::runtime::Runtime,
    parsed: &ParsedCliArgs,
    bridge_port: u16,
) -> MhsResult<i32> {
    let enable_heartbeat = parsed.auto_close_ms == 0;
    let services = rt.block_on(RunningServices::start(
        parsed,
        bridge_port,
        false,
        enable_heartbeat,
        true,
    ))?;
    let cfg = services.kernel.config_snapshot();

    let session_guard = if cfg.crash_monitor_enabled && parsed.auto_close_ms == 0 {
        let data_dir = services.kernel.store().base_dir().to_path_buf();
        let guard = SessionRunningGuard::create(&data_dir);
        if let Ok(exe) = std::env::current_exe() {
            let pid_str = std::process::id().to_string();
            let _ = Command::new(exe)
                .args([
                    "--crash-monitor".to_string(),
                    pid_str,
                    data_dir.to_string_lossy().into_owned(),
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
        }
        guard
    } else {
        None
    };

    let _rt_guard = rt.enter();
    let gui_options =
        build_desktop_gui_options(parsed, services.kernel.store().base_dir().to_path_buf());
    let gui_res = run_desktop_gui(services.kernel.clone(), gui_options);

    services.request_shutdown();
    rt.block_on(services.shutdown());
    drop(session_guard);
    gui_res
}

#[cfg(feature = "gui")]
pub(crate) fn build_desktop_gui_options(
    parsed: &ParsedCliArgs,
    base_dir: std::path::PathBuf,
) -> DesktopGuiOptions {
    let interactive_add = !parsed.silent_no_prompt && !parsed.direct_url.trim().is_empty();
    DesktopGuiOptions {
        start_minimized: parsed.start_minimized,
        from_host_stealth: parsed.from_host_stealth,
        prefer_warp: false,
        auto_close_ms: parsed.auto_close_ms,
        initial_url: interactive_add.then(|| parsed.direct_url.trim().to_string()),
        initial_save_dir: (interactive_add && !parsed.local_save_path.trim().is_empty())
            .then(|| parsed.local_save_path.trim().to_string()),
        initial_file_name: (interactive_add && !parsed.local_file_name.trim().is_empty())
            .then(|| parsed.local_file_name.trim().to_string()),
        base_dir: Some(base_dir),
    }
}

#[cfg(not(feature = "gui"))]
fn run_full_desktop_gui(
    _rt: &tokio::runtime::Runtime,
    _parsed: &ParsedCliArgs,
    _bridge_port: u16,
) -> MhsResult<i32> {
    attach_parent_console_if_not_redirected();
    println!(
        "MHS Download Manager v{} built without GUI feature; use --headless, --cli, or --mcp.",
        env!("CARGO_PKG_VERSION")
    );
    Ok(0)
}

fn resolve_configured_bridge_port(custom_dir: Option<&Path>) -> MhsResult<u16> {
    let store = StateStore::new(custom_dir)?;
    let cfg = store.load_config()?;
    Ok(u16::try_from(cfg.local_bridge_port)
        .ok()
        .filter(|&p| p > 0)
        .unwrap_or(DEFAULT_BRIDGE_PORT))
}

struct LiveServerHandles {
    bridge_handle: Option<BridgeServerHandle>,
    bridge_port: u16,
    bridge_hooks: BridgeHooks,
    remote_handle: Option<RemoteUiServerHandle>,
    remote_port: Option<u16>,
    cnl2_handle: Option<Cnl2ServerHandle>,
    cnl2_port: Option<u16>,
    cnl2_links_hook: Option<Cnl2LinksHook>,
}

impl LiveServerHandles {
    async fn sync_with_config(&mut self, kernel: &Arc<AppKernel>) {
        let cfg = kernel.config_snapshot();

        // 1. Remote LAN Web UI live toggle / port rebind
        let want_remote_port = if cfg.remote_web_enabled {
            Some(
                u16::try_from(cfg.remote_web_port)
                    .ok()
                    .filter(|&p| p > 0)
                    .unwrap_or(DEFAULT_REMOTE_UI_PORT),
            )
        } else {
            None
        };
        if want_remote_port != self.remote_port {
            if let Some(prev) = self.remote_handle.take() {
                prev.shutdown_wait().await;
            }
            self.remote_port = None;
            if let Some(port) = want_remote_port {
                let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port);
                match start_remote_ui_server_with_options(
                    kernel.clone(),
                    RemoteUiServerOptions {
                        bind_addr: addr,
                        ..Default::default()
                    },
                )
                .await
                {
                    Ok(handle) => {
                        self.remote_handle = Some(handle);
                        self.remote_port = Some(port);
                    }
                    Err(err) => {
                        eprintln!(
                            "mdm warning: optional LAN Remote UI server failed to bind {addr}: {err}"
                        );
                    }
                }
            }
        }

        // 2. Click'n'Load 2 live toggle / port rebind
        let want_cnl_port = if cfg.enable_click_n_load {
            Some(
                u16::try_from(cfg.click_n_load_port)
                    .ok()
                    .filter(|&p| p > 0)
                    .unwrap_or(DEFAULT_CNL2_PORT),
            )
        } else {
            None
        };
        if want_cnl_port != self.cnl2_port {
            if let Some(prev) = self.cnl2_handle.take() {
                prev.shutdown_wait().await;
            }
            self.cnl2_port = None;
            if let Some(port) = want_cnl_port {
                let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
                match start_cnl2_server_with_options(
                    kernel.clone(),
                    Cnl2ServerOptions {
                        bind_addr: addr,
                        on_links_received: self.cnl2_links_hook.clone(),
                        ..Default::default()
                    },
                )
                .await
                {
                    Ok(handle) => {
                        self.cnl2_handle = Some(handle);
                        self.cnl2_port = Some(port);
                    }
                    Err(err) => {
                        eprintln!(
                            "mdm warning: optional Click'n'Load v2 server failed to bind {addr}: {err}"
                        );
                    }
                }
            }
        }

        // 3. Bridge port change rebind
        let want_bridge_port = u16::try_from(cfg.local_bridge_port)
            .ok()
            .filter(|&p| p > 0)
            .unwrap_or(DEFAULT_BRIDGE_PORT);
        if want_bridge_port != self.bridge_port {
            let _ = self.restart_bridge(kernel, want_bridge_port).await;
        }
    }

    async fn restart_bridge(&mut self, kernel: &Arc<AppKernel>, port: u16) -> (bool, u16, String) {
        if let Some(prev) = self.bridge_handle.take() {
            prev.shutdown_wait().await;
        }
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
        match start_bridge_server_with_options(
            kernel.clone(),
            BridgeServerOptions {
                bind_addr: addr,
                hooks: self.bridge_hooks.clone(),
                ..Default::default()
            },
        )
        .await
        {
            Ok(handle) => {
                self.bridge_handle = Some(handle);
                self.bridge_port = port;
                (
                    true,
                    port,
                    format!("Browser bridge restarted on 127.0.0.1:{port}."),
                )
            }
            Err(err) => (
                false,
                port,
                format!("Failed to restart browser bridge on 127.0.0.1:{port}: {err}"),
            ),
        }
    }

    async fn shutdown_all(&mut self) {
        if let Some(cnl) = self.cnl2_handle.take() {
            cnl.shutdown_wait().await;
        }
        self.cnl2_port = None;
        if let Some(remote) = self.remote_handle.take() {
            remote.shutdown_wait().await;
        }
        self.remote_port = None;
        if let Some(bridge) = self.bridge_handle.take() {
            bridge.shutdown_wait().await;
        }
    }
}

struct RunningServices {
    kernel: Arc<AppKernel>,
    exit_requested: Arc<AtomicBool>,
    exit_notify: Arc<Notify>,
    _heartbeat: Option<Arc<HeartbeatMapping>>,
    servers: Arc<AsyncMutex<LiveServerHandles>>,
    loop_task: Option<JoinHandle<()>>,
}

impl RunningServices {
    async fn start(
        parsed: &ParsedCliArgs,
        bridge_port: u16,
        handle_auto_close_in_loop: bool,
        enable_heartbeat: bool,
        gui_mode: bool,
    ) -> MhsResult<Self> {
        let kernel = AppKernel::open(parsed.custom_config_dir.as_deref())?;
        let _ = kernel.store().load_or_create_bridge_token()?;
        if let Ok(exe) = std::env::current_exe() {
            let data_dir = kernel.store().base_dir();
            let _ = tidy_old_update_artifacts(&exe, data_dir);
            kernel.hydrate_update_status_from_disk(Some(&exe));
            let _ = ensure_current_user_native_messaging_host_registered_if_needed(&exe, data_dir);
        } else {
            kernel.hydrate_update_status_from_disk(None);
        }
        let cfg = kernel.config_snapshot();

        let heartbeat = if enable_heartbeat && cfg.crash_monitor_enabled {
            match HeartbeatMapping::create(std::process::id()) {
                Ok(hb) => {
                    let _ = hb.write_now();
                    Some(Arc::new(hb))
                }
                Err(err) => {
                    eprintln!("mdm warning: failed creating crash heartbeat mapping: {err}");
                    None
                }
            }
        } else {
            None
        };

        let exit_requested = Arc::new(AtomicBool::new(false));
        let exit_notify = Arc::new(Notify::new());
        let exit_hook_flag = exit_requested.clone();
        let exit_hook_notify = exit_notify.clone();

        let mut bridge_hooks = BridgeHooks {
            on_exit: Some(Arc::new(move || {
                exit_hook_flag.store(true, Ordering::Release);
                exit_hook_notify.notify_one();
            })),
            ..Default::default()
        };
        let mut cnl2_links_hook: Option<Cnl2LinksHook> = None;

        if gui_mode {
            let cap_kernel = kernel.clone();
            bridge_hooks.on_capture = Some(Arc::new(move |dto| {
                let req = captured_link_to_add_request(&dto);
                let _ = cap_kernel.request_browser_capture(req);
            }));

            let batch_kernel = kernel.clone();
            bridge_hooks.on_batch_capture = Some(Arc::new(move |dto| {
                let req = batch_capture_to_request(&dto);
                batch_kernel.request_browser_batch_capture(req);
            }));

            let cnl_kernel = kernel.clone();
            cnl2_links_hook = Some(Arc::new(move |urls, safe_source, _passwords| {
                if urls.is_empty() {
                    return;
                }
                let referer = (!safe_source.is_empty()).then_some(safe_source.clone());

                // Never auto-start downloads or auto-extract with untrusted CNL2 passwords (MED-06).
                if urls.len() == 1 {
                    if let Some(url) = urls.into_iter().next() {
                        let _ = cnl_kernel.request_browser_capture(AddDownloadRequest {
                            url,
                            referer,
                            auto_extract: Some(false),
                            start_immediately: false,
                            ..Default::default()
                        });
                    }
                } else {
                    let links = urls
                        .into_iter()
                        .map(|url| BatchLinkEntry {
                            url,
                            referer: referer.clone().unwrap_or_default(),
                            ..Default::default()
                        })
                        .collect();
                    cnl_kernel.request_browser_batch_capture(BatchCaptureRequest {
                        page_url: safe_source,
                        page_title: "Click'n'Load 2".to_string(),
                        links,
                        start_immediately: false,
                        ..Default::default()
                    });
                }
            }));
        }

        let bridge_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), bridge_port);
        let bridge_handle = start_bridge_server_with_options(
            kernel.clone(),
            BridgeServerOptions {
                bind_addr: bridge_addr,
                hooks: bridge_hooks.clone(),
                ..Default::default()
            },
        )
        .await?;

        let (remote_handle, remote_port) = if cfg.remote_web_enabled {
            let rp = u16::try_from(cfg.remote_web_port)
                .ok()
                .filter(|&p| p > 0)
                .unwrap_or(DEFAULT_REMOTE_UI_PORT);
            let remote_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), rp);
            match start_remote_ui_server_with_options(
                kernel.clone(),
                RemoteUiServerOptions {
                    bind_addr: remote_addr,
                    ..Default::default()
                },
            )
            .await
            {
                Ok(handle) => (Some(handle), Some(rp)),
                Err(err) => {
                    eprintln!(
                        "mdm warning: optional LAN Remote UI server failed to bind {remote_addr}: {err}"
                    );
                    (None, None)
                }
            }
        } else {
            (None, None)
        };

        let (cnl2_handle, cnl2_port) = if cfg.enable_click_n_load {
            let cp = u16::try_from(cfg.click_n_load_port)
                .ok()
                .filter(|&p| p > 0)
                .unwrap_or(DEFAULT_CNL2_PORT);
            let cnl_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), cp);
            match start_cnl2_server_with_options(
                kernel.clone(),
                Cnl2ServerOptions {
                    bind_addr: cnl_addr,
                    on_links_received: cnl2_links_hook.clone(),
                    ..Default::default()
                },
            )
            .await
            {
                Ok(handle) => (Some(handle), Some(cp)),
                Err(err) => {
                    eprintln!(
                        "mdm warning: optional Click'n'Load v2 server failed to bind {cnl_addr}: {err}"
                    );
                    (None, None)
                }
            }
        } else {
            (None, None)
        };

        let servers = Arc::new(AsyncMutex::new(LiveServerHandles {
            bridge_handle: Some(bridge_handle),
            bridge_port,
            bridge_hooks,
            remote_handle,
            remote_port,
            cnl2_handle,
            cnl2_port,
            cnl2_links_hook,
        }));

        for q in &cfg.queues {
            if q.start_on_startup {
                let _ = kernel.start_queue(&q.queue_name);
            }
        }

        if parsed.has_actionable_command {
            if !parsed.direct_url.trim().is_empty()
                && (handle_auto_close_in_loop || parsed.silent_no_prompt)
            {
                let _ = kernel.add_capture(AddDownloadRequest {
                    url: parsed.direct_url.trim().to_string(),
                    file_name: (!parsed.local_file_name.trim().is_empty())
                        .then(|| parsed.local_file_name.clone()),
                    save_directory: (!parsed.local_save_path.trim().is_empty())
                        .then(|| parsed.local_save_path.clone()),
                    silent_mode: parsed.silent_no_prompt,
                    exit_when_done: parsed.exit_on_done,
                    start_immediately: !parsed.add_to_queue_only,
                    ..Default::default()
                });
            }
            if parsed.start_main_queue {
                let _ = kernel.start_queue(MAIN_QUEUE_NAME);
            }
        }

        let auto_close_ms = if handle_auto_close_in_loop {
            parsed.auto_close_ms
        } else {
            0
        };
        let loop_kernel = kernel.clone();
        let loop_exit_flag = exit_requested.clone();
        let loop_exit_notify = exit_notify.clone();
        let loop_hb = heartbeat.clone();
        let loop_servers = servers.clone();
        let loop_task = tokio::spawn(async move {
            run_background_service_loop(
                loop_kernel,
                loop_exit_flag,
                loop_exit_notify,
                auto_close_ms,
                loop_hb,
                loop_servers,
                gui_mode,
            )
            .await;
        });

        Ok(Self {
            kernel,
            exit_requested,
            exit_notify,
            _heartbeat: heartbeat,
            servers,
            loop_task: Some(loop_task),
        })
    }

    #[cfg(feature = "gui")]
    fn request_shutdown(&self) {
        self.exit_requested.store(true, Ordering::Release);
        self.exit_notify.notify_one();
    }

    async fn shutdown(mut self) {
        self.exit_requested.store(true, Ordering::Release);
        self.exit_notify.notify_one();
        if let Some(mut handle) = self.loop_task.take()
            && tokio::time::timeout(Duration::from_millis(500), &mut handle)
                .await
                .is_err()
        {
            handle.abort();
        }
        self.servers.lock().await.shutdown_all().await;
        let _ = self.kernel.shutdown_cleanly_async().await;
    }
}

async fn run_headless_daemon(parsed: &ParsedCliArgs, bridge_port: u16) -> MhsResult<i32> {
    let mut services = RunningServices::start(parsed, bridge_port, true, false, false).await?;
    if let Some(handle) = services.loop_task.take() {
        let _ = handle.await;
    }
    services.shutdown().await;
    Ok(0)
}

struct AtomicFlagGuard(Arc<AtomicBool>);

impl Drop for AtomicFlagGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

async fn run_background_service_loop(
    kernel: Arc<AppKernel>,
    exit_requested: Arc<AtomicBool>,
    exit_notify: Arc<Notify>,
    auto_close_ms: u32,
    heartbeat: Option<Arc<HeartbeatMapping>>,
    servers: Arc<AsyncMutex<LiveServerHandles>>,
    gui_mode: bool,
) {
    let mut events_rx = kernel.subscribe_events();
    let mut scheduler_tick = tokio::time::interval(Duration::from_secs(5));
    scheduler_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut rss_tick_counter: u32 = 0;
    let rss_polling = Arc::new(AtomicBool::new(false));
    let mut update_tick_counter: u32 = if auto_close_ms == 0 { 4317 } else { 0 };
    let update_polling = Arc::new(AtomicBool::new(false));
    let mut pending_exit_on_idle = false;

    let auto_close_sleep = (auto_close_ms > 0)
        .then(|| tokio::time::sleep(Duration::from_millis(u64::from(auto_close_ms))));
    tokio::pin!(auto_close_sleep);

    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);

    loop {
        if exit_requested.load(Ordering::Acquire) {
            break;
        }
        tokio::select! {
            biased;
            _ = &mut ctrl_c => {
                kernel.request_ui_shutdown();
                break;
            }
            _ = exit_notify.notified() => {
                if exit_requested.load(Ordering::Acquire) {
                    break;
                }
            }
            _ = async {
                if let Some(s) = auto_close_sleep.as_mut().as_pin_mut() {
                    s.await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                kernel.request_ui_shutdown();
                break;
            }
            _ = scheduler_tick.tick() => {
                if let Some(ref hb) = heartbeat {
                    let _ = hb.write_now();
                }
                kernel.tick_scheduler();
                if pending_exit_on_idle && kernel.snapshot().active_count == 0 {
                    kernel.request_ui_shutdown();
                    break;
                }

                rss_tick_counter = rss_tick_counter.saturating_add(1);
                if rss_tick_counter >= 12
                    && !kernel.config_snapshot().rss_feeds.is_empty()
                    && rss_polling
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    rss_tick_counter = 0;
                    let k = kernel.clone();
                    let guard = AtomicFlagGuard(rss_polling.clone());
                    tokio::spawn(async move {
                        let _guard = guard;
                        let _ = k.poll_rss_feeds_once().await;
                    });
                }

                update_tick_counter = update_tick_counter.saturating_add(1);
                if update_tick_counter >= 4320
                    && kernel.config_snapshot().auto_check_updates
                    && update_polling
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    update_tick_counter = 0;
                    let k = kernel.clone();
                    let guard = AtomicFlagGuard(update_polling.clone());
                    tokio::spawn(async move {
                        let _guard = guard;
                        let _ = k.check_for_updates(false).await;
                    });
                }
            }
            ev = events_rx.recv() => {
                match ev {
                    Ok(UiEvent::ShutdownRequested) => break,
                    Ok(UiEvent::DownloadCompleted {
                        exit_app_on_complete,
                        ..
                    }) => {
                        if exit_app_on_complete {
                            pending_exit_on_idle = true;
                        }
                        if pending_exit_on_idle && kernel.snapshot().active_count == 0 {
                            kernel.request_ui_shutdown();
                            break;
                        }
                    }
                    Ok(UiEvent::DownloadFailed { .. }) => {
                        if pending_exit_on_idle && kernel.snapshot().active_count == 0 {
                            kernel.request_ui_shutdown();
                            break;
                        }
                    }
                    Ok(UiEvent::UpdateCheckRequested) => {
                        if update_polling
                            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                            .is_ok()
                        {
                            let k = kernel.clone();
                            let guard = AtomicFlagGuard(update_polling.clone());
                            tokio::spawn(async move {
                                let _guard = guard;
                                let _ = k.check_for_updates(true).await;
                            });
                        }
                    }
                    Ok(UiEvent::ConfigServicesSyncRequested) => {
                        servers.lock().await.sync_with_config(&kernel).await;
                    }
                    Ok(UiEvent::BridgeRestartRequested) => {
                        let cfg = kernel.config_snapshot();
                        let port = u16::try_from(cfg.local_bridge_port)
                            .ok()
                            .filter(|&p| p > 0)
                            .unwrap_or(DEFAULT_BRIDGE_PORT);
                        let (success, bound_port, message) =
                            servers.lock().await.restart_bridge(&kernel, port).await;
                        kernel.emit_ui_event(UiEvent::BridgeRestarted {
                            success,
                            port: bound_port,
                            message,
                        });
                    }
                    Ok(UiEvent::QueueCompletionConfirmed(actions)) => {
                        if actions.hang_up_when_done {
                            let _ = hang_up_dialup();
                        }
                        let _ = execute_power_action(&actions.system_power_action_when_done);
                        if actions.exit_app_when_done {
                            kernel.request_ui_shutdown();
                            break;
                        }
                    }
                    Ok(UiEvent::QueueCompleted(actions)) => {
                        if !gui_mode {
                            if actions.hang_up_when_done {
                                let _ = hang_up_dialup();
                            }
                            let _ = execute_power_action(&actions.system_power_action_when_done);
                            if actions.exit_app_when_done {
                                kernel.request_ui_shutdown();
                                break;
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        eprintln!("mdm warning: background event loop lagged by {skipped} event(s)");
                        if exit_requested.load(Ordering::Acquire) || kernel.snapshot().shutting_down
                        {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    _ => {}
                }
            }
        }
    }
}

#[cfg(all(test, feature = "gui"))]
mod tests {
    use super::*;

    #[test]
    fn desktop_gui_options_respect_silent_no_prompt_and_forward_path_filename() {
        let base_dir = std::path::PathBuf::from(r"C:\Users\Test\AppData\Local\ShihabMehediIDM");

        let silent_args = ParsedCliArgs {
            direct_url: "https://cdn.example.com/archive.zip".to_string(),
            local_save_path: r"C:\Users\Test\CustomOut".to_string(),
            local_file_name: "renamed.zip".to_string(),
            silent_no_prompt: true,
            ..Default::default()
        };
        let silent_opts = build_desktop_gui_options(&silent_args, base_dir.clone());
        assert_eq!(silent_opts.initial_url, None);
        assert_eq!(silent_opts.initial_save_dir, None);
        assert_eq!(silent_opts.initial_file_name, None);

        let interactive_args = ParsedCliArgs {
            direct_url: "  https://cdn.example.com/archive.zip  ".to_string(),
            local_save_path: r"  C:\Users\Test\CustomOut  ".to_string(),
            local_file_name: "  renamed.zip  ".to_string(),
            silent_no_prompt: false,
            ..Default::default()
        };
        let interactive_opts = build_desktop_gui_options(&interactive_args, base_dir);
        assert_eq!(
            interactive_opts.initial_url.as_deref(),
            Some("https://cdn.example.com/archive.zip")
        );
        assert_eq!(
            interactive_opts.initial_save_dir.as_deref(),
            Some(r"C:\Users\Test\CustomOut")
        );
        assert_eq!(
            interactive_opts.initial_file_name.as_deref(),
            Some("renamed.zip")
        );
    }
}
