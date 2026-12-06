use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use mhs_app::{
    check_for_updates_blocking, delete_item_files_safely, inspect_torrent_target_blocking,
    probe_video_info_blocking, try_validate_local_torrent_file_path,
};
use mhs_core::error::MhsResult;
use mhs_core::format::format_bytes;
use mhs_core::models::{AppConfig, CategoryRule, DownloadItem, DownloadStatus};
use mhs_core::path_safety::sanitize_file_name;
use mhs_core::secret::SecretString;
use mhs_core::ssrf::validate_external_uri;
use mhs_engine::MAIN_QUEUE_NAME;
use mhs_net::{NetworkPolicyManager, extract_filename_from_url};
use mhs_storage::StateStore;
use mhs_win32::get_available_disk_bytes;
use serde_json::{Value, json};

use crate::bridge_http::validate_external_http_url;
use crate::native_host::http_loopback_request;

/// Maximum accepted JSON-RPC line length in characters (`2,097,152`).
pub const MAX_MCP_LINE_CHARS: usize = 2_097_152;
/// MCP protocol version advertised in `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
/// MCP server name advertised in `initialize.serverInfo.name`.
pub const MCP_SERVER_NAME: &str = "mhs-download-manager-mcp";
/// Compatible H.264 + AAC yt-dlp format selector (`format="compatible"`).
pub const COMPATIBLE_YTDLP_FORMAT: &str = "bv*[vcodec^=avc]+ba[acodec^=mp4a]/b[ext=mp4]/b";

const LIVE_BRIDGE_TIMEOUT: Duration = Duration::from_millis(2500);
pub(crate) const VIDEO_INFO_LIVE_BRIDGE_TIMEOUT: Duration = Duration::from_secs(35);

/// Optional Phase 5 hook for probing video or playlist metadata (`url`, `is_playlist`).
pub type McpVideoInfoFn = Arc<dyn Fn(&str, bool) -> Result<String, String> + Send + Sync>;
/// Optional Phase 5 hook for inspecting `.torrent` files or `magnet:` URIs.
pub type McpTorrentInfoFn = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;
/// Optional Phase 5 hook for checking GitHub Releases updates.
pub type McpCheckUpdatesFn = Arc<dyn Fn() -> Result<String, String> + Send + Sync>;
/// Optional test/runtime override hook for `probe_url`.
pub type McpProbeUrlFn = Arc<dyn Fn(&str, &AppConfig) -> Result<String, String> + Send + Sync>;

/// Configuration and optional Phase 5 / test hooks for [`run_mcp_stdio_server_with_io`].
#[derive(Clone, Default)]
pub struct McpServerOptions {
    pub custom_config_dir: Option<PathBuf>,
    pub store: Option<Arc<StateStore>>,
    pub bridge_port_override: Option<u16>,
    pub video_info_hook: Option<McpVideoInfoFn>,
    pub torrent_info_hook: Option<McpTorrentInfoFn>,
    pub check_updates_hook: Option<McpCheckUpdatesFn>,
    pub probe_url_hook: Option<McpProbeUrlFn>,
}

impl McpServerOptions {
    /// Creates default production options for an optional `--shihab-config-dir`.
    pub fn new(custom_config_dir: Option<&Path>) -> Self {
        Self {
            custom_config_dir: custom_config_dir.map(Path::to_path_buf),
            ..Default::default()
        }
    }

    pub(crate) fn resolve_store(&self) -> MhsResult<Arc<StateStore>> {
        if let Some(ref s) = self.store {
            return Ok(s.clone());
        }
        Ok(Arc::new(StateStore::new(
            self.custom_config_dir.as_deref(),
        )?))
    }
}

/// Returns the JSON-RPC `tools/list` result object containing all 16 MCP tools.
pub fn mcp_tools_catalog() -> Value {
    json!({
        "tools": [
            {
                "name": "list_downloads",
                "description": "List downloads in MHS Download Manager with live status, size, progress, checksum, category, queue, and free disk space. Supports optional filtering.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "string"},
                        "status": {"type": "string"},
                        "search": {"type": "string"},
                        "category": {"type": "string"},
                        "queue": {"type": "string"},
                        "limit": {"type": "integer"}
                    }
                }
            },
            {
                "name": "add_download",
                "description": "Add a new URL, Magnet link, or local .torrent file to MHS Download Manager.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "url": {"type": "string"},
                        "fileName": {"type": "string"},
                        "checksum": {"type": "string"},
                        "saveDir": {"type": "string"},
                        "category": {"type": "string"},
                        "queue": {"type": "string"},
                        "private": {"type": "boolean"},
                        "cookie": {"type": "string"},
                        "referer": {"type": "string"},
                        "userAgent": {"type": "string"},
                        "limitKb": {"type": "integer"},
                        "start": {"type": "boolean"},
                        "deferredRename": {"type": "string"}
                    },
                    "required": ["url"]
                }
            },
            {
                "name": "pause_downloads",
                "description": "Pause a specific download by id or 'all'.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "id": {"type": "string"} }
                }
            },
            {
                "name": "resume_downloads",
                "description": "Resume/start a specific download by id or 'all'.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "id": {"type": "string"} }
                }
            },
            {
                "name": "remove_downloads",
                "description": "Remove a download by id (optionally deleteFile=true, which requires the exact full download ID).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "string"},
                        "deleteFile": {"type": "boolean"}
                    },
                    "required": ["id"]
                }
            },
            {
                "name": "start_queue",
                "description": "Start a download queue by name (defaults to Main Download Queue).",
                "inputSchema": {
                    "type": "object",
                    "properties": { "queue": {"type": "string"} }
                }
            },
            {
                "name": "stop_queue",
                "description": "Stop a running download queue by name (defaults to Main Download Queue, or 'all').",
                "inputSchema": {
                    "type": "object",
                    "properties": { "queue": {"type": "string"} }
                }
            },
            {
                "name": "probe_url",
                "description": "Probe a URL for final redirect target, Content-Length, filename, and HTTP Range support.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "url": {"type": "string"} },
                    "required": ["url"]
                }
            },
            {
                "name": "video_info",
                "description": "Inspect media formats and title for a video URL via yt-dlp.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "url": {"type": "string"} },
                    "required": ["url"]
                }
            },
            {
                "name": "playlist_info",
                "description": "Inspect playlist items for a media playlist URL via yt-dlp.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "url": {"type": "string"} },
                    "required": ["url"]
                }
            },
            {
                "name": "torrent_info",
                "description": "Inspect a .torrent file, HTTP torrent URL, or magnet URI.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "target": {"type": "string"} },
                    "required": ["target"]
                }
            },
            {
                "name": "start_video",
                "description": "Queue a media/video download job via yt-dlp (format='compatible' selects H.264+AAC).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "url": {"type": "string"},
                        "format": {"type": "string"},
                        "audioOnly": {"type": "boolean"}
                    },
                    "required": ["url"]
                }
            },
            {
                "name": "start_playlist",
                "description": "Queue a playlist download job via yt-dlp.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "url": {"type": "string"} },
                    "required": ["url"]
                }
            },
            {
                "name": "start_gallery",
                "description": "Queue an image gallery download job via gallery-dl.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "url": {"type": "string"} },
                    "required": ["url"]
                }
            },
            {
                "name": "start_torrent",
                "description": "Queue a BitTorrent .torrent or magnet download job.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "target": {"type": "string"} },
                    "required": ["target"]
                }
            },
            {
                "name": "check_updates",
                "description": "Check GitHub Releases for a newer version of MHS Download Manager.",
                "inputSchema": {
                    "type": "object",
                    "properties": {}
                }
            }
        ]
    })
}

/// Runs the newline-delimited MCP JSON-RPC 2.0 server over process `stdin`/`stdout`.
///
/// Never writes any diagnostic text to `stdout`.
pub fn run_mcp_stdio_server(custom_config_dir: Option<&Path>) -> MhsResult<i32> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let opts = McpServerOptions::new(custom_config_dir);
    run_mcp_stdio_server_with_io(stdin.lock(), stdout.lock(), &opts)
}

/// Runs the MCP JSON-RPC 2.0 stdio loop with bounded line reads (`MAX_MCP_LINE_CHARS` OOM guard).
pub fn run_mcp_stdio_server_with_io<R: BufRead, W: Write>(
    mut reader: R,
    mut writer: W,
    options: &McpServerOptions,
) -> MhsResult<i32> {
    loop {
        let line = match read_bounded_utf8_line(&mut reader, MAX_MCP_LINE_CHARS)? {
            BoundedLine::Eof => break,
            BoundedLine::TooLong => {
                let err = build_json_rpc_error(
                    &Value::Null,
                    -32600,
                    "JSON-RPC request exceeded maximum safe size.",
                );
                writeln!(writer, "{err}")?;
                writer.flush()?;
                continue;
            }
            BoundedLine::Line(s) => s,
        };

        if let Some(reply) = handle_mcp_line(&line, options) {
            writeln!(writer, "{reply}")?;
            writer.flush()?;
        }
    }
    Ok(0)
}

enum BoundedLine {
    Eof,
    TooLong,
    Line(String),
}

fn read_bounded_utf8_line<R: BufRead>(
    reader: &mut R,
    max_chars: usize,
) -> std::io::Result<BoundedLine> {
    // At most 4 UTF-8 bytes per char; cap internal accumulation at 4*max_chars + 4 bytes so
    // an adversarial peer sending gigabytes without '\n' cannot OOM.
    let hard_byte_cap = max_chars.saturating_mul(4).saturating_add(4);
    let mut raw = Vec::new();
    let mut overflow = false;

    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            break;
        }
        let nl_pos = buf.iter().position(|&b| b == b'\n');
        let take = nl_pos.map_or(buf.len(), |p| p + 1);
        if !overflow {
            if raw.len().saturating_add(take) > hard_byte_cap {
                overflow = true;
                raw.clear();
                raw.shrink_to_fit();
            } else {
                raw.extend_from_slice(&buf[..take]);
            }
        }
        reader.consume(take);
        if nl_pos.is_some() {
            break;
        }
    }

    if overflow {
        return Ok(BoundedLine::TooLong);
    }
    if raw.is_empty() {
        return Ok(BoundedLine::Eof);
    }

    while raw.last().is_some_and(|&b| b == b'\n' || b == b'\r') {
        raw.pop();
    }
    let text = String::from_utf8_lossy(&raw).into_owned();
    if text.chars().count() > max_chars {
        return Ok(BoundedLine::TooLong);
    }
    Ok(BoundedLine::Line(text))
}

/// Handles a single JSON-RPC 2.0 line for MCP, returning `None` for blank lines or notifications.
pub fn handle_mcp_line(line: &str, options: &McpServerOptions) -> Option<String> {
    let trimmed = line.trim_start_matches('\u{FEFF}').trim();
    if trimmed.is_empty() {
        return None;
    }
    if line.chars().count() > MAX_MCP_LINE_CHARS {
        return Some(build_json_rpc_error(
            &Value::Null,
            -32600,
            "JSON-RPC request exceeded maximum safe size.",
        ));
    }

    let Ok(Value::Object(req_obj)) = serde_json::from_str::<Value>(trimmed) else {
        return Some(build_json_rpc_error(
            &Value::Null,
            -32700,
            "Parse error: invalid JSON object.",
        ));
    };

    let method = req_obj.get("method").and_then(Value::as_str).unwrap_or("");
    let id_opt = req_obj.get("id");

    if method == "notifications/initialized" || id_opt.is_none() {
        return None;
    }
    let id_val = id_opt.expect("checked is_some above");

    match method {
        "initialize" => Some(build_json_rpc_result(
            id_val,
            &json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": MCP_SERVER_NAME,
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
        )),
        "tools/list" => Some(build_json_rpc_result(id_val, &mcp_tools_catalog())),
        "tools/call" => {
            let params = req_obj.get("params").and_then(Value::as_object);
            let tool_name = params
                .and_then(|p| p.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let args_map = params
                .and_then(|p| p.get("arguments"))
                .and_then(Value::as_object)
                .or(params)
                .cloned()
                .unwrap_or_default();
            let tool_text = execute_mcp_tool_call(options, tool_name, &args_map);
            Some(build_json_rpc_result(
                id_val,
                &json!({
                    "content": [{
                        "type": "text",
                        "text": tool_text,
                    }]
                }),
            ))
        }
        _ => Some(build_json_rpc_result(id_val, &json!({}))),
    }
}

fn execute_mcp_tool_call(
    options: &McpServerOptions,
    tool_name: &str,
    args: &serde_json::Map<String, Value>,
) -> String {
    let store = match options.resolve_store() {
        Ok(s) => s,
        Err(e) => return format!("Error: failed to open state store: {e}"),
    };
    let cfg = match store.load_config() {
        Ok(c) => c,
        Err(e) => return format!("Error: failed to load configuration: {e}"),
    };
    let bridge_port = resolve_effective_bridge_port(&cfg, options.bridge_port_override);

    match tool_name {
        "list_downloads" => {
            let id = json_str(args, "id");
            let status = json_str(args, "status");
            let search = json_str(args, "search");
            let category = json_str(args, "category");
            let queue = json_str(args, "queue");
            let limit = json_usize(args, "limit");
            let path = build_status_query_string(id, status, search, category, queue, limit);

            match try_call_live_bridge(&store, bridge_port, "GET", &path, None) {
                Ok((code, body)) if (200..300).contains(&code) => {
                    return if body.trim().is_empty() {
                        "[]".to_string()
                    } else {
                        body
                    };
                }
                Ok((code, body)) => {
                    let fallback = format!("Live Bridge rejected request (HTTP {code}).");
                    return format!("Error: {}", extract_error_or_fallback(&body, &fallback));
                }
                Err(_) => {}
            }

            let items = store.load_downloads().unwrap_or_default();
            let filtered = filter_offline_items(&items, id, status, search, category, queue, limit);
            let rows = build_offline_status_rows_json(&store, &cfg, &filtered);
            serde_json::to_string(&rows).unwrap_or_else(|_| "[]".to_string())
        }
        "add_download" | "start_video" | "start_playlist" | "start_gallery" | "start_torrent" => {
            let mut url = json_str(args, "url").unwrap_or("").trim().to_string();
            if url.is_empty() {
                url = json_str(args, "target").unwrap_or("").trim().to_string();
            }
            if url.is_empty() {
                return "Error: url/target is required.".to_string();
            }

            let mut kind = match tool_name {
                "start_video" | "start_playlist" => "ytdlp",
                "start_gallery" => "gallery",
                "start_torrent" => "torrent",
                _ => "http",
            };
            if kind == "http" && is_magnet_or_torrent_input(&url) {
                kind = "torrent";
            }
            if !is_allowed_target_for_kind(&url, kind, true) {
                return format!("Error: invalid or unsupported target URL for {tool_name}.");
            }

            let mut fmt = json_str(args, "format").unwrap_or("").trim().to_string();
            if fmt.eq_ignore_ascii_case("compatible") {
                fmt = COMPATIBLE_YTDLP_FORMAT.to_string();
            }

            let req = DispatchAddInput {
                url: url.clone(),
                file_name: json_str(args, "fileName").unwrap_or("").to_string(),
                checksum: json_str(args, "checksum").unwrap_or("").to_string(),
                kind: kind.to_string(),
                format_selector: fmt,
                audio_only: json_bool(args, "audioOnly", false),
                is_private: json_bool(args, "private", false)
                    || json_bool(args, "incognito", false),
                queue: json_str(args, "queue").unwrap_or("").to_string(),
                category: json_str(args, "category").unwrap_or("").to_string(),
                save_dir: json_str(args, "saveDir").unwrap_or("").to_string(),
                cookie: json_str(args, "cookie").unwrap_or("").to_string(),
                referer: json_str(args, "referer").unwrap_or("").to_string(),
                user_agent: json_str(args, "userAgent").unwrap_or("").to_string(),
                deferred_rename: json_str(args, "deferredRename").unwrap_or("").to_string(),
                limit_kb: json_i32(args, "limitKb", 0),
                start_now: json_bool(args, "start", true),
            };
            if let Err(e) = queue_or_dispatch_item(&store, &cfg, bridge_port, &req) {
                return format!("Error: {e}");
            }
            format!("Queued ({kind}): {url}")
        }
        "pause_downloads" => {
            let id = non_empty_or(json_str(args, "id"), "all");
            match apply_action_live_or_offline(&store, &cfg, bridge_port, "pause", id, None) {
                Ok(ActionDispatchResult::Live) => {
                    format!("Paused download(s) via live engine: {id}")
                }
                Ok(ActionDispatchResult::Offline(n)) => format!("Paused {n} download(s)."),
                Err(e) => format!("Error: {e}"),
            }
        }
        "resume_downloads" => {
            let id = non_empty_or(json_str(args, "id"), "all");
            match apply_action_live_or_offline(&store, &cfg, bridge_port, "resume", id, None) {
                Ok(ActionDispatchResult::Live) => {
                    format!("Started/resumed via live engine: {id}")
                }
                Ok(ActionDispatchResult::Offline(n)) => {
                    format!("Queued {n} download(s) for resumption.")
                }
                Err(e) => format!("Error: {e}"),
            }
        }
        "start_queue" | "stop_queue" => {
            let queue_name = non_empty_or(json_str(args, "queue"), MAIN_QUEUE_NAME);
            let act = if tool_name == "stop_queue" {
                "stop_queue"
            } else {
                "start_queue"
            };
            match apply_action_live_or_offline(
                &store,
                &cfg,
                bridge_port,
                act,
                "all",
                Some(queue_name),
            ) {
                Ok(ActionDispatchResult::Live) => {
                    if tool_name == "stop_queue" {
                        format!("Stopped queue via live engine: {queue_name}")
                    } else {
                        format!("Started/resumed via live engine: {queue_name}")
                    }
                }
                Ok(ActionDispatchResult::Offline(n)) => {
                    if tool_name == "stop_queue" {
                        format!("Stopped queue '{queue_name}' ({n} item(s)).")
                    } else {
                        format!("Queued {n} download(s) for resumption.")
                    }
                }
                Err(e) => format!("Error: {e}"),
            }
        }
        "remove_downloads" => {
            let id = json_str(args, "id").unwrap_or("").trim();
            let del_file = json_bool(args, "deleteFile", false);
            if id.is_empty() {
                return "Error: id is required.".to_string();
            }
            if del_file && id.eq_ignore_ascii_case("all") {
                return "Error: explicit download IDs are required for destructive disk deletion; wildcard 'all' is disallowed when deleteFile=true.".to_string();
            }
            if del_file && let Err(e) = verify_exact_download_id_for_delete(&store, bridge_port, id)
            {
                return format!("Error: {e}");
            }
            let act = if del_file { "delete" } else { "remove" };
            match apply_action_live_or_offline(&store, &cfg, bridge_port, act, id, None) {
                Ok(ActionDispatchResult::Live) => {
                    format!(
                        "{} {id} via live engine.",
                        if del_file { "Deleted" } else { "Removed" }
                    )
                }
                Ok(ActionDispatchResult::Offline(n)) => format!("Removed {n} download(s)."),
                Err(e) => format!("Error: {e}"),
            }
        }
        "probe_url" => {
            let url = json_str(args, "url").unwrap_or("").trim();
            if url.is_empty() {
                return "Error: url is required.".to_string();
            }
            if let Some(ref hook) = options.probe_url_hook {
                return match hook(url, &cfg) {
                    Ok(summary) => summary,
                    Err(e) => format!("Probe error: {e}"),
                };
            }
            probe_single_url_summary(url, &cfg)
        }
        "video_info" | "playlist_info" => {
            let url = json_str(args, "url").unwrap_or("").trim();
            if url.is_empty() {
                return "Error: url is required.".to_string();
            }
            let Some(safe_url) = validate_external_http_url(url) else {
                return "Error: valid external HTTP/HTTPS URL is required.".to_string();
            };
            let is_playlist = tool_name == "playlist_info";
            if let Some(ref hook) = options.video_info_hook {
                return match hook(safe_url.as_str(), is_playlist) {
                    Ok(json_text) => json_text,
                    Err(e) => format!("Error: {e}"),
                };
            }
            let payload =
                json!({ "url": safe_url.as_str(), "isPlaylist": is_playlist }).to_string();
            match try_call_live_bridge_with_timeout(
                &store,
                bridge_port,
                "POST",
                "/shihab/video-info",
                Some(&payload),
                VIDEO_INFO_LIVE_BRIDGE_TIMEOUT,
            ) {
                Ok((code, body)) if (200..300).contains(&code) => return body,
                Ok((code, body)) => {
                    let fallback = format!("Live Bridge rejected {tool_name} (HTTP {code}).");
                    return format!("Error: {}", extract_error_or_fallback(&body, &fallback));
                }
                Err(_) => {}
            }
            match probe_video_info_blocking(&store, &cfg, safe_url.as_str(), is_playlist) {
                Ok(val) => val.to_string(),
                Err(err) => format!("Error: {err}"),
            }
        }
        "torrent_info" => {
            let target = json_str(args, "target")
                .or_else(|| json_str(args, "url"))
                .unwrap_or("")
                .trim();
            if target.is_empty() {
                return "Error: target is required.".to_string();
            }
            if let Some(ref hook) = options.torrent_info_hook {
                return match hook(target) {
                    Ok(summary) => summary,
                    Err(e) => format!("Error: {e}"),
                };
            }
            match inspect_torrent_target_blocking(&cfg, target) {
                Ok(meta) => format!(
                    "Name: {}\nInfoHash: {}\nTotalSize: {}\nFiles: {}",
                    meta.name,
                    meta.info_hash_hex,
                    format_bytes(meta.total_bytes),
                    meta.files.len()
                ),
                Err(err) => format!("Error: {err}"),
            }
        }
        "check_updates" => {
            if let Some(ref hook) = options.check_updates_hook {
                return match hook() {
                    Ok(msg) => msg,
                    Err(e) => format!("Update check failed: {e}"),
                };
            }
            match check_for_updates_blocking(&cfg, false) {
                Ok(res) if !res.ok => format!("Update check failed: {}", res.error_message),
                Ok(res) if res.update_available => format!(
                    "Update available: v{} (installed: v{}) — {}",
                    res.latest_version, res.current_version, res.html_url
                ),
                Ok(res) => format!("Up to date (v{}).", res.current_version),
                Err(err) => format!("Update check failed: {err}"),
            }
        }
        _ => format!("Unknown tool: {tool_name}"),
    }
}

fn probe_single_url_summary(url: &str, cfg: &AppConfig) -> String {
    let Ok(parsed) = validate_external_uri(url.trim(), false) else {
        return "Probe error: only HTTP and HTTPS URLs are permitted.".to_string();
    };
    if !(parsed.scheme().eq_ignore_ascii_case("http")
        || parsed.scheme().eq_ignore_ascii_case("https"))
    {
        return "Probe error: only HTTP and HTTPS URLs are permitted.".to_string();
    }

    let cfg_owned = cfg.clone();
    let target_url = parsed.to_string();
    let run_probe = move || -> Result<String, String> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        rt.block_on(async move {
            let policy = NetworkPolicyManager::new(cfg_owned);
            let client = policy.http_client().map_err(|e| e.to_string())?;
            let meta = client
                .probe_url(&target_url, None)
                .await
                .map_err(|e| e.to_string())?;
            if !meta.success {
                return Err(meta
                    .error_message
                    .unwrap_or_else(|| format!("HTTP {}", meta.status_code)));
            }
            let ct = if meta.content_type.is_empty() {
                "unknown"
            } else {
                meta.content_type.as_str()
            };
            Ok(format!(
                "FinalURL: {}\nFileName: {}\nSize: {} ({} bytes)\nResumable: {}\nContentType: {}",
                meta.final_url,
                meta.suggested_file_name,
                format_bytes(meta.content_length),
                meta.content_length,
                if meta.accepts_ranges { "True" } else { "False" },
                ct
            ))
        })
    };

    let res = if tokio::runtime::Handle::try_current().is_ok() {
        match std::thread::spawn(run_probe).join() {
            Ok(inner) => inner,
            Err(_) => Err("probe worker thread panicked".to_string()),
        }
    } else {
        run_probe()
    };

    match res {
        Ok(summary) => summary,
        Err(e) => format!("Probe error: {e}"),
    }
}

// ---------------------------------------------------------------------------
// Shared Live Bridge + Offline StateStore Helpers (reused by cli_exec.rs)
// ---------------------------------------------------------------------------

pub(crate) fn resolve_effective_bridge_port(cfg: &AppConfig, port_override: Option<u16>) -> u16 {
    if let Some(p) = port_override
        && p > 0
    {
        return p;
    }
    u16::try_from(cfg.local_bridge_port)
        .ok()
        .filter(|&p| p > 0)
        .unwrap_or(crate::bridge_http::DEFAULT_BRIDGE_PORT)
}

pub(crate) fn try_call_live_bridge(
    store: &StateStore,
    port: u16,
    method: &str,
    path_and_query: &str,
    json_body: Option<&str>,
) -> Result<(u16, String), String> {
    try_call_live_bridge_with_timeout(
        store,
        port,
        method,
        path_and_query,
        json_body,
        LIVE_BRIDGE_TIMEOUT,
    )
}

pub(crate) fn try_call_live_bridge_with_timeout(
    store: &StateStore,
    port: u16,
    method: &str,
    path_and_query: &str,
    json_body: Option<&str>,
    timeout: Duration,
) -> Result<(u16, String), String> {
    if port == 0
        || !path_and_query.starts_with('/')
        || path_and_query.contains('\r')
        || path_and_query.contains('\n')
    {
        return Err("invalid bridge target".to_string());
    }
    let token = store.load_or_create_bridge_token().ok();
    http_loopback_request(
        port,
        method,
        path_and_query,
        token.as_deref(),
        json_body.map(str::as_bytes),
        timeout,
    )
}

pub(crate) fn build_status_query_string(
    id: Option<&str>,
    status: Option<&str>,
    search: Option<&str>,
    category: Option<&str>,
    queue: Option<&str>,
    limit: Option<usize>,
) -> String {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    let mut any = false;
    for (key, val_opt) in [
        ("id", id),
        ("status", status),
        ("search", search),
        ("category", category),
        ("queue", queue),
    ] {
        if let Some(v) = val_opt.map(str::trim).filter(|s| !s.is_empty()) {
            ser.append_pair(key, v);
            any = true;
        }
    }
    if let Some(lim) = limit.filter(|&n| n > 0) {
        ser.append_pair("limit", &lim.to_string());
        any = true;
    }
    if any {
        format!("/shihab/api/status?{}", ser.finish())
    } else {
        "/shihab/api/status".to_string()
    }
}

pub(crate) fn filter_offline_items(
    items: &[DownloadItem],
    id: Option<&str>,
    status: Option<&str>,
    search: Option<&str>,
    category: Option<&str>,
    queue: Option<&str>,
    limit: Option<usize>,
) -> Vec<DownloadItem> {
    let f_id = id.map(str::trim).unwrap_or("");
    let f_status = status.map(str::trim).unwrap_or("");
    let f_search = search.map(str::trim).unwrap_or("");
    let f_cat = category.map(str::trim).unwrap_or("");
    let f_queue = queue.map(str::trim).unwrap_or("");
    let max_items = limit.filter(|&n| n > 0);

    let mut out = Vec::new();
    for it in items {
        if !f_id.is_empty() && !starts_with_ascii_ci(&it.id, f_id) {
            continue;
        }
        if !f_status.is_empty() && !contains_ascii_ci(&it.status_text, f_status) {
            continue;
        }
        if !f_cat.is_empty() && !it.category_name.trim().eq_ignore_ascii_case(f_cat) {
            continue;
        }
        if !f_queue.is_empty() && !it.queue_name.trim().eq_ignore_ascii_case(f_queue) {
            continue;
        }
        if !f_search.is_empty()
            && !contains_ascii_ci(&it.file_name, f_search)
            && !contains_ascii_ci(&it.url, f_search)
        {
            continue;
        }
        out.push(it.clone());
        if let Some(m) = max_items
            && out.len() >= m
        {
            break;
        }
    }
    out
}

pub(crate) fn build_offline_status_rows_json(
    store: &StateStore,
    cfg: &AppConfig,
    items: &[DownloadItem],
) -> Vec<Value> {
    let fallback_folder = cfg
        .categories
        .first()
        .map(|c| c.default_folder.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| default_downloads_root(store.base_dir()));
    let fallback_free = free_bytes_safe(&fallback_folder);

    items
        .iter()
        .map(|it| {
            let item_free = if !it.save_directory.trim().is_empty() {
                let fb = free_bytes_safe(Path::new(it.save_directory.trim()));
                if fb >= 0 { fb } else { fallback_free }
            } else {
                fallback_free
            };
            json!({
                "id": it.id,
                "fileName": it.file_name,
                "status": it.status_text,
                "percent": (it.percent() * 10.0).round() / 10.0,
                "totalBytes": it.total_bytes,
                "downloadedBytes": it.downloaded_bytes,
                "category": it.category_name,
                "queue": it.queue_name,
                "url": it.url,
                "private": it.is_private_incognito,
                "freeSpaceBytes": item_free,
            })
        })
        .collect()
}

pub(crate) struct DispatchAddInput {
    pub(crate) url: String,
    pub(crate) file_name: String,
    pub(crate) checksum: String,
    pub(crate) kind: String,
    pub(crate) format_selector: String,
    pub(crate) audio_only: bool,
    pub(crate) is_private: bool,
    pub(crate) queue: String,
    pub(crate) category: String,
    pub(crate) save_dir: String,
    pub(crate) cookie: String,
    pub(crate) referer: String,
    pub(crate) user_agent: String,
    pub(crate) deferred_rename: String,
    pub(crate) limit_kb: i32,
    pub(crate) start_now: bool,
}

pub(crate) fn is_magnet_or_torrent_input(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("magnet:?") || lower.ends_with(".torrent") {
        return true;
    }
    if let Ok(u) = url::Url::parse(trimmed) {
        return u.path().to_ascii_lowercase().ends_with(".torrent");
    }
    false
}

pub(crate) fn is_allowed_target_for_kind(
    target: &str,
    kind: &str,
    allow_local_torrent_file: bool,
) -> bool {
    let s = target.trim();
    if s.is_empty() {
        return false;
    }
    if kind == "ytdlp" || kind == "gallery" {
        return validate_external_http_url(s).is_some();
    }
    if kind == "torrent"
        && allow_local_torrent_file
        && try_validate_local_torrent_file_path(s).is_some()
    {
        return true;
    }
    if s.get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("magnet:"))
    {
        return s.to_ascii_lowercase().contains("xt=urn:btih:");
    }
    let Ok(parsed) = validate_external_uri(s, true) else {
        return false;
    };
    let scheme = parsed.scheme();
    if kind == "torrent" {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    } else {
        scheme.eq_ignore_ascii_case("http")
            || scheme.eq_ignore_ascii_case("https")
            || scheme.eq_ignore_ascii_case("ftp")
            || scheme.eq_ignore_ascii_case("ftps")
    }
}

pub(crate) fn queue_or_dispatch_item(
    store: &StateStore,
    cfg: &AppConfig,
    bridge_port: u16,
    input: &DispatchAddInput,
) -> Result<(), String> {
    let mut payload = json!({
        "url": input.url,
        "fileName": input.file_name,
        "checksum": input.checksum,
        "kind": input.kind,
        "format": input.format_selector,
        "audioOnly": input.audio_only,
        "private": input.is_private,
        "incognito": input.is_private,
        "start": input.start_now,
    });
    if let Some(obj) = payload.as_object_mut() {
        for (k, v) in [
            ("queue", input.queue.trim()),
            ("category", input.category.trim()),
            ("saveDir", input.save_dir.trim()),
            ("cookie", input.cookie.as_str()),
            ("referer", input.referer.as_str()),
            ("userAgent", input.user_agent.as_str()),
            ("deferredRename", input.deferred_rename.trim()),
        ] {
            if !v.is_empty() {
                obj.insert(k.to_string(), Value::String(v.to_string()));
            }
        }
        if input.limit_kb > 0 {
            obj.insert("limitKb".to_string(), json!(input.limit_kb));
        }
    }

    match try_call_live_bridge(
        store,
        bridge_port,
        "POST",
        "/shihab/api/add",
        Some(&payload.to_string()),
    ) {
        Ok((code, _)) if (200..300).contains(&code) => return Ok(()),
        Ok((code, body)) => {
            let fallback = format!("Bridge rejected add (HTTP {code})");
            return Err(extract_error_or_fallback(&body, &fallback));
        }
        Err(_) => {}
    }

    let mut items = store.load_downloads().map_err(|e| e.to_string())?;
    let mut item = DownloadItem {
        url: input.url.clone(),
        expected_checksum: input.checksum.clone(),
        is_private_incognito: input.is_private,
        ..Default::default()
    };
    item.file_name = if !input.file_name.trim().is_empty() {
        sanitize_file_name(input.file_name.trim())
    } else if let Some(local_tor) = try_validate_local_torrent_file_path(&input.url) {
        Path::new(&local_tor)
            .file_name()
            .and_then(|s| s.to_str())
            .map(sanitize_file_name)
            .unwrap_or_else(|| "download.torrent".to_string())
    } else if input
        .url
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("magnet:"))
    {
        "magnet_download.torrent".to_string()
    } else {
        extract_filename_from_url(&input.url)
    };
    if !input.cookie.is_empty() {
        item.cookies = SecretString::new_plain(input.cookie.clone());
    }
    if !input.referer.is_empty() {
        item.referer = input.referer.clone();
    }
    if !input.user_agent.trim().is_empty() {
        item.user_agent = input.user_agent.clone();
    }
    if !input.deferred_rename.trim().is_empty() {
        item.deferred_rename_target = input.deferred_rename.trim().to_string();
    }
    if input.limit_kb > 0 {
        item.use_item_speed_limit = true;
        item.item_speed_limit_kb = input.limit_kb.min(1_000_000);
    }

    match input.kind.as_str() {
        "ytdlp" => {
            item.is_ytdlp_job = true;
            item.ytdlp_format_selector = input.format_selector.clone();
            if input.audio_only {
                item.extra
                    .insert("ShihabAudioOnlyExtract".to_string(), Value::Bool(true));
            }
        }
        "gallery" => {
            item.is_gallery_job = true;
        }
        "torrent" => {
            item.is_torrent = true;
            item.torrent_magnet_or_path = input.url.clone();
        }
        _ => {}
    }

    let cat = resolve_offline_category(cfg, &item.file_name, store.base_dir());
    item.category_name = if !input.category.trim().is_empty() {
        input.category.trim().to_string()
    } else {
        cat.name.clone()
    };
    let safe_dir = if !input.save_dir.trim().is_empty() {
        mhs_app::normalize_safe_capture_save_directory(input.save_dir.trim(), store.base_dir())
    } else {
        None
    };
    item.save_directory = safe_dir.unwrap_or_else(|| {
        if !cat.default_folder.trim().is_empty() {
            cat.default_folder
        } else {
            default_downloads_root(store.base_dir())
                .to_string_lossy()
                .into_owned()
        }
    });
    item.queue_name = if !input.queue.trim().is_empty() {
        input.queue.trim().to_string()
    } else {
        MAIN_QUEUE_NAME.to_string()
    };
    item.set_status(DownloadStatus::Queued, "Queued");
    let _ = store.vault().seal_download_in_place(&mut item);

    items.insert(0, item);
    store
        .save_downloads(&items, cfg.keep_private_downloads)
        .map_err(|e| e.to_string())
}

pub(crate) enum ActionDispatchResult {
    Live,
    Offline(usize),
}

pub(crate) fn apply_action_live_or_offline(
    store: &StateStore,
    cfg: &AppConfig,
    bridge_port: u16,
    action: &str,
    id: &str,
    queue: Option<&str>,
) -> Result<ActionDispatchResult, String> {
    if action == "delete" && id.trim().eq_ignore_ascii_case("all") {
        return Err("Explicit download IDs are required for destructive disk deletion; wildcard id 'all' is disallowed for action 'delete'.".to_string());
    }

    let mut payload = json!({
        "action": action,
        "id": id,
    });
    if let Some(q) = queue
        && !q.trim().is_empty()
        && let Some(obj) = payload.as_object_mut()
    {
        obj.insert("queue".to_string(), Value::String(q.trim().to_string()));
    }

    match try_call_live_bridge(
        store,
        bridge_port,
        "POST",
        "/shihab/api/action",
        Some(&payload.to_string()),
    ) {
        Ok((code, _)) if (200..300).contains(&code) => return Ok(ActionDispatchResult::Live),
        Ok((code, body)) => {
            let fallback = format!("Bridge rejected action (HTTP {code})");
            return Err(extract_error_or_fallback(&body, &fallback));
        }
        Err(_) => {}
    }

    let mut items = store.load_downloads().map_err(|e| e.to_string())?;
    let mut affected = 0usize;

    match action {
        "start_queue" | "stop_queue" => {
            let q_name = queue
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(MAIN_QUEUE_NAME);
            let is_all_queues = q_name.eq_ignore_ascii_case("all");
            for it in &mut items {
                if it.status() == DownloadStatus::Completed {
                    continue;
                }
                if is_all_queues || it.queue_name.trim().eq_ignore_ascii_case(q_name) {
                    if action == "stop_queue" {
                        it.set_status(DownloadStatus::Paused, "Paused");
                    } else {
                        it.set_status(DownloadStatus::Queued, "Queued");
                    }
                    affected += 1;
                }
            }
        }
        "pause" => {
            for it in &mut items {
                if matches_download_id_strict(&it.id, id, true, true) {
                    if it.status() != DownloadStatus::Completed {
                        let label = format!("Paused ({:.1}%)", it.percent());
                        it.set_status(DownloadStatus::Paused, &label);
                    }
                    affected += 1;
                }
            }
        }
        "start" | "resume" => {
            for it in &mut items {
                if matches_download_id_strict(&it.id, id, true, true)
                    && it.status() != DownloadStatus::Completed
                {
                    it.set_status(DownloadStatus::Queued, "Queued");
                    affected += 1;
                }
            }
        }
        "remove" | "delete" => {
            let delete_file = action == "delete";
            let mut idx = items.len();
            while idx > 0 {
                idx -= 1;
                if matches_download_id_strict(&items[idx].id, id, !delete_file, !delete_file) {
                    if delete_file {
                        delete_item_files_safely(&items[idx]);
                    }
                    items.remove(idx);
                    affected += 1;
                }
            }
        }
        _ => return Err(format!("Unsupported action: {action}")),
    }

    store
        .save_downloads(&items, cfg.keep_private_downloads)
        .map_err(|e| e.to_string())?;
    Ok(ActionDispatchResult::Offline(affected))
}

fn verify_exact_download_id_for_delete(
    store: &StateStore,
    bridge_port: u16,
    id: &str,
) -> Result<(), String> {
    let trimmed = id.trim();
    let status_path = build_status_query_string(Some(trimmed), None, None, None, None, None);
    match try_call_live_bridge(store, bridge_port, "GET", &status_path, None) {
        Ok((code, body)) if (200..300).contains(&code) => {
            let exact_match = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v.as_array().cloned())
                .is_some_and(|rows| {
                    rows.iter().any(|row| {
                        row.get("id")
                            .and_then(Value::as_str)
                            .is_some_and(|full_id| full_id.eq_ignore_ascii_case(trimmed))
                    })
                });
            if exact_match {
                return Ok(());
            }
            return Err(
                "exact full download ID is required when deleteFile=true; short ID prefixes are disallowed."
                    .to_string(),
            );
        }
        Ok((code, body)) => {
            let fallback = format!("Live Bridge rejected request (HTTP {code}).");
            return Err(extract_error_or_fallback(&body, &fallback));
        }
        Err(_) => {}
    }

    let items = store.load_downloads().map_err(|e| e.to_string())?;
    if items.iter().any(|it| it.id.eq_ignore_ascii_case(trimmed)) {
        Ok(())
    } else {
        Err(
            "exact full download ID is required when deleteFile=true; short ID prefixes are disallowed."
                .to_string(),
        )
    }
}

fn matches_download_id_strict(
    candidate_id: &str,
    requested_id: &str,
    allow_all_wildcard: bool,
    allow_prefix: bool,
) -> bool {
    let trimmed = requested_id.trim();
    if candidate_id.is_empty() || trimmed.is_empty() {
        return false;
    }
    if allow_all_wildcard && trimmed.eq_ignore_ascii_case("all") {
        return true;
    }
    if candidate_id.eq_ignore_ascii_case(trimmed) {
        return true;
    }
    allow_prefix && trimmed.chars().count() >= 6 && starts_with_ascii_ci(candidate_id, trimmed)
}

fn resolve_offline_category(cfg: &AppConfig, file_name: &str, base_dir: &Path) -> CategoryRule {
    let ext = Path::new(file_name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    for cat in &cfg.categories {
        if cat.matches_extension(ext) {
            return cat.clone();
        }
    }
    for cat in &cfg.categories {
        if cat.name.eq_ignore_ascii_case("General") {
            return cat.clone();
        }
    }
    CategoryRule {
        name: "General".to_string(),
        extensions_space_separated: String::new(),
        default_folder: default_downloads_root(base_dir)
            .to_string_lossy()
            .into_owned(),
        remember_last_save_path: true,
        ..Default::default()
    }
}

pub(crate) fn default_downloads_root(fallback_base: &Path) -> PathBuf {
    if let Some(profile) = std::env::var_os("USERPROFILE")
        && !profile.is_empty()
    {
        return PathBuf::from(profile).join("Downloads");
    }
    fallback_base.join("Downloads")
}

fn free_bytes_safe(dir: &Path) -> i64 {
    match get_available_disk_bytes(dir) {
        Ok(b) => i64::try_from(b).unwrap_or(i64::MAX),
        Err(_) => -1,
    }
}

pub(crate) fn extract_error_or_fallback(json_body: &str, fallback: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(json_body)
        && let Some(msg) = v
            .get("error")
            .or_else(|| v.get("message"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return msg.to_string();
    }
    fallback.to_string()
}

fn json_str<'a>(map: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key).and_then(Value::as_str)
}

fn json_bool(map: &serde_json::Map<String, Value>, key: &str, default_val: bool) -> bool {
    map.get(key).and_then(Value::as_bool).unwrap_or(default_val)
}

fn json_i32(map: &serde_json::Map<String, Value>, key: &str, default_val: i32) -> i32 {
    map.get(key)
        .and_then(Value::as_i64)
        .and_then(|v| i32::try_from(v).ok())
        .unwrap_or(default_val)
}

fn json_usize(map: &serde_json::Map<String, Value>, key: &str) -> Option<usize> {
    map.get(key)
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .filter(|&n| n > 0)
}

fn non_empty_or<'a>(opt: Option<&'a str>, fallback: &'a str) -> &'a str {
    opt.map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
}

fn starts_with_ascii_ci(haystack: &str, prefix: &str) -> bool {
    haystack
        .get(..prefix.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
}

fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

fn build_json_rpc_result(id: &Value, result: &Value) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
    .to_string()
}

fn build_json_rpc_error(id: &Value, code: i32, message: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
    .to_string()
}
