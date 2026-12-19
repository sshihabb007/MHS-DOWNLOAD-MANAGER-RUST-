//! Layer 3 wire-compatible :45779 Bridge, Native Messaging Host, :9666 CNL2, :8463 LAN Remote Web UI, 16-tool MCP and CLI executor.

pub mod bridge_http;
pub mod cli_exec;
pub mod cnl2;
pub mod mcp_stdio;
pub mod native_host;
pub mod remote_ui;

pub use mhs_engine::MAIN_QUEUE_NAME;

pub use bridge_http::{
    BatchCaptureHook, BatchCapturePayload, BatchLinkEntryPayload, BridgeHooks, BridgeServerHandle,
    BridgeServerOptions, CaptureHook, CapturedLinkPayload, DEFAULT_BRIDGE_PORT,
    MAX_CONCURRENT_BRIDGE_CONNECTIONS, MAX_HTTP_HEADER_BYTES, MAX_JSON_BODY_BYTES,
    MAX_RELAY_BINARY_BODY_BYTES, NotifyHook, VideoInfoResolver, YouTubeResolvedStream,
    YouTubeStreamsReply, YtStreamsResolver, batch_capture_to_request, captured_link_to_add_request,
    start_bridge_server, start_bridge_server_with_options,
};
pub use cli_exec::{
    CliExecOptions, CliInstallHelperFn, CliTorrentCreateFn, forward_cli_to_running_instance,
    run_cli_subcommand, run_cli_subcommand_with_io,
};
pub use cnl2::{
    CNL2_MAX_TRACKED_ORIGINS, CNL2_RATE_LIMIT_GLOBAL, CNL2_RATE_LIMIT_PER_ORIGIN, Cnl2LinksHook,
    Cnl2ServerHandle, Cnl2ServerOptions, DEFAULT_CNL2_PORT, MAX_CNL2_BODY_BYTES,
    MAX_CNL2_HEADER_BYTES, MAX_CNL2_LINKS_PER_REQUEST, MAX_CONCURRENT_CNL2_CONNECTIONS,
    decrypt_cnl2_payload, filter_safe_cnl2_urls, start_cnl2_server, start_cnl2_server_with_options,
};
pub use mcp_stdio::{
    COMPATIBLE_YTDLP_FORMAT, MAX_MCP_LINE_CHARS, MCP_PROTOCOL_VERSION, MCP_SERVER_NAME,
    McpCheckUpdatesFn, McpProbeUrlFn, McpServerOptions, McpTorrentInfoFn, McpVideoInfoFn,
    handle_mcp_line, mcp_tools_catalog, run_mcp_stdio_server, run_mcp_stdio_server_with_io,
};
pub use native_host::{
    INSTALLER_UPDATING_MESSAGE, MAX_NATIVE_MESSAGE_BYTES, NativeBoolProbeFn, NativeHostOptions,
    NativeHostRegistrationReport, NativeInstanceProbeFn, NativeLauncherFn, NativeYtStreamsFn,
    compute_chromium_unpacked_extension_id,
    ensure_current_user_native_messaging_host_registered_if_needed, handle_native_frame,
    register_native_messaging_host_for_current_user, run_native_messaging_loop,
    run_native_messaging_loop_with_io, run_native_messaging_loop_with_options,
};
pub use remote_ui::{
    DEFAULT_REMOTE_UI_PORT, MAX_CONCURRENT_REMOTE_CONNECTIONS,
    MAX_GLOBAL_CONSECUTIVE_PAIR_FAILURES, MAX_PAIR_ATTEMPTS_PER_MINUTE, MAX_REMOTE_HEADER_BYTES,
    MAX_REMOTE_JSON_BODY_BYTES, MAX_REMOTE_TORRENT_BODY_BYTES, RemoteUiServerHandle,
    RemoteUiServerOptions, ensure_fresh_pairing_code, get_local_lan_dashboard_url,
    get_primary_lan_ip, is_pairing_code_valid_not_expired, render_qr_matrix, render_qr_unicode,
    sha256_hex_lower, start_remote_ui_server, start_remote_ui_server_with_options,
};
