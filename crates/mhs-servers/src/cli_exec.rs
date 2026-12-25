use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{Duration as ChronoDuration, Utc};
use mhs_app::{
    CliCommand, CliSubcommand, ParsedCliArgs, ReleaseCatalogResult, UpdateCleanupReport,
    VersionSwitchDirection, check_for_updates_blocking, clean_update_staging_blocking,
    create_torrent_blocking, download_verify_and_apply_update_blocking,
    inspect_torrent_target_blocking, install_media_helper_blocking, list_releases_blocking,
    load_version_history, measure_update_staging_bytes, previous_switch_version,
    probe_video_info_blocking, switch_to_version_blocking,
};
use mhs_core::error::MhsResult;
use mhs_core::format::format_bytes;
use mhs_engine::MAIN_QUEUE_NAME;
use mhs_storage::{StateStore, generate_random_eight_digit_code};
use serde_json::{Value, json};

use crate::bridge_http::validate_external_http_url;
use crate::mcp_stdio::{
    ActionDispatchResult, COMPATIBLE_YTDLP_FORMAT, DispatchAddInput, McpCheckUpdatesFn,
    McpTorrentInfoFn, McpVideoInfoFn, VIDEO_INFO_LIVE_BRIDGE_TIMEOUT, apply_action_live_or_offline,
    build_offline_status_rows_json, build_status_query_string, extract_error_or_fallback,
    filter_offline_items, is_allowed_target_for_kind, is_magnet_or_torrent_input,
    queue_or_dispatch_item, resolve_effective_bridge_port, try_call_live_bridge,
    try_call_live_bridge_with_timeout,
};
use crate::remote_ui::{get_primary_lan_ip, is_pairing_code_valid_not_expired, render_qr_unicode};

/// Optional Phase 5 / test hook for CLI `torrent-create <src> [out]`.
pub type CliTorrentCreateFn = Arc<dyn Fn(&str, &str) -> Result<String, String> + Send + Sync>;
/// Optional Phase 5 / test hook for CLI `install-{ytdlp,ffmpeg,deno,gallery-dl}`.
pub type CliInstallHelperFn = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;
/// Optional test hook for CLI `versions`.
pub type CliListReleasesFn =
    Arc<dyn Fn(Option<bool>) -> Result<ReleaseCatalogResult, String> + Send + Sync>;
/// Optional test hook for CLI `switch-version <tag> [--verify-only]`.
pub type CliSwitchVersionFn = Arc<dyn Fn(&str, bool, bool) -> Result<String, String> + Send + Sync>;
/// Optional test hook for CLI `clean-updates`.
pub type CliCleanUpdatesFn =
    Arc<dyn Fn() -> Result<(UpdateCleanupReport, u64), String> + Send + Sync>;

/// Configuration and optional hooks for [`run_cli_subcommand_with_io`].
#[derive(Clone, Default)]
pub struct CliExecOptions {
    pub custom_config_dir: Option<PathBuf>,
    pub store: Option<Arc<StateStore>>,
    pub bridge_port_override: Option<u16>,
    pub video_info_hook: Option<McpVideoInfoFn>,
    pub torrent_info_hook: Option<McpTorrentInfoFn>,
    pub check_updates_hook: Option<McpCheckUpdatesFn>,
    pub torrent_create_hook: Option<CliTorrentCreateFn>,
    pub install_helper_hook: Option<CliInstallHelperFn>,
    pub list_releases_hook: Option<CliListReleasesFn>,
    pub switch_version_hook: Option<CliSwitchVersionFn>,
    pub clean_updates_hook: Option<CliCleanUpdatesFn>,
}

impl CliExecOptions {
    /// Creates default CLI execution options for an optional `--shihab-config-dir`.
    pub fn new(custom_config_dir: Option<&Path>) -> Self {
        Self {
            custom_config_dir: custom_config_dir.map(Path::to_path_buf),
            ..Default::default()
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
}

/// Executes any of the 34 parsed CLI subcommands against stdout/stderr using `custom_config_dir`.
pub fn run_cli_subcommand(cmd: &CliCommand, custom_config_dir: Option<&Path>) -> MhsResult<i32> {
    let stdout = std::io::stdout();
    let stderr = std::io::stderr();
    let opts = CliExecOptions::new(custom_config_dir);
    run_cli_subcommand_with_io(cmd, &opts, stdout.lock(), stderr.lock())
}

/// Executes any of the 34 parsed CLI subcommands over explicit `Write` streams.
pub fn run_cli_subcommand_with_io<W1: Write, W2: Write>(
    cmd: &CliCommand,
    options: &CliExecOptions,
    mut out: W1,
    mut err_out: W2,
) -> MhsResult<i32> {
    if cmd.subcommand == CliSubcommand::Help {
        print_cli_help(&mut out)?;
        return Ok(0);
    }

    let store = options.resolve_store()?;
    let mut cfg = store.load_config()?;
    let bridge_port = resolve_effective_bridge_port(&cfg, options.bridge_port_override);

    match cmd.subcommand {
        CliSubcommand::Help => {
            print_cli_help(&mut out)?;
            Ok(0)
        }
        CliSubcommand::Status | CliSubcommand::List => {
            run_status_or_list(cmd, &store, &cfg, bridge_port, &mut out, &mut err_out)
        }
        CliSubcommand::Pair => run_pair(cmd, &store, &mut cfg, &mut out),
        CliSubcommand::Api => run_api(cmd, &store, &mut cfg, bridge_port, &mut out),
        CliSubcommand::StartQueue | CliSubcommand::StopQueue => {
            let is_stop = cmd.subcommand == CliSubcommand::StopQueue;
            let q_name = cmd
                .args
                .first()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .unwrap_or(MAIN_QUEUE_NAME);
            let act = if is_stop { "stop_queue" } else { "start_queue" };
            let cli_name = if is_stop { "stop-queue" } else { "start-queue" };
            match apply_action_live_or_offline(&store, &cfg, bridge_port, act, "all", Some(q_name))
            {
                Ok(ActionDispatchResult::Live) => {
                    writeln!(
                        out,
                        "Completed live command '{cli_name}' for queue '{q_name}'."
                    )?;
                    Ok(0)
                }
                Ok(ActionDispatchResult::Offline(_)) => {
                    writeln!(out, "Completed command '{cli_name}' for queue '{q_name}'.")?;
                    Ok(0)
                }
                Err(e) => {
                    writeln!(err_out, "{e}")?;
                    Ok(1)
                }
            }
        }
        CliSubcommand::Get
        | CliSubcommand::Add
        | CliSubcommand::VideoGet
        | CliSubcommand::PlaylistGet
        | CliSubcommand::GalleryGet
        | CliSubcommand::TorrentGet => {
            run_add_like(cmd, &store, &cfg, bridge_port, &mut out, &mut err_out)
        }
        CliSubcommand::Pause
        | CliSubcommand::Start
        | CliSubcommand::Resume
        | CliSubcommand::Remove
        | CliSubcommand::Delete => {
            let Some(target_id) = cmd.args.first().map(|s| s.trim()).filter(|s| !s.is_empty())
            else {
                writeln!(
                    err_out,
                    "Missing target download ID for '{}'.",
                    cmd.raw_name
                )?;
                return Ok(1);
            };
            let act = match cmd.subcommand {
                CliSubcommand::Pause => "pause",
                CliSubcommand::Start => "start",
                CliSubcommand::Resume => "resume",
                CliSubcommand::Remove => "remove",
                CliSubcommand::Delete => "delete",
                _ => unreachable!(),
            };
            if act == "delete" && target_id.eq_ignore_ascii_case("all") {
                writeln!(
                    err_out,
                    "Explicit download IDs are required for destructive 'delete'; wildcard 'all' is disallowed."
                )?;
                return Ok(1);
            }
            match apply_action_live_or_offline(&store, &cfg, bridge_port, act, target_id, None) {
                Ok(ActionDispatchResult::Live) => {
                    writeln!(out, "Completed live command '{act}' on '{target_id}'.")?;
                    Ok(0)
                }
                Ok(ActionDispatchResult::Offline(_)) => {
                    writeln!(out, "Completed command '{act}' on '{target_id}'.")?;
                    Ok(0)
                }
                Err(e) => {
                    writeln!(err_out, "{e}")?;
                    Ok(1)
                }
            }
        }
        CliSubcommand::VideoInfo | CliSubcommand::PlaylistInfo => {
            let Some(target_url) = cmd.args.first().map(|s| s.trim()).filter(|s| !s.is_empty())
            else {
                writeln!(err_out, "Missing URL for '{}'.", cmd.raw_name)?;
                return Ok(1);
            };
            let Some(safe_url) = validate_external_http_url(target_url) else {
                writeln!(
                    err_out,
                    "Invalid or disallowed external HTTP/HTTPS URL for '{}'.",
                    cmd.raw_name
                )?;
                return Ok(1);
            };
            let is_playlist = cmd.subcommand == CliSubcommand::PlaylistInfo;
            if let Some(ref hook) = options.video_info_hook {
                match hook(safe_url.as_str(), is_playlist) {
                    Ok(info) => {
                        writeln!(out, "{info}")?;
                        return Ok(0);
                    }
                    Err(e) => {
                        writeln!(err_out, "{e}")?;
                        return Ok(1);
                    }
                }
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
                Ok((code, body)) if (200..300).contains(&code) => {
                    writeln!(out, "{body}")?;
                    return Ok(0);
                }
                Ok((code, body)) => {
                    let fallback = format!("Live Bridge rejected {} (HTTP {code}).", cmd.raw_name);
                    writeln!(err_out, "{}", extract_error_or_fallback(&body, &fallback))?;
                    return Ok(1);
                }
                Err(_) => {}
            }
            match probe_video_info_blocking(&store, &cfg, safe_url.as_str(), is_playlist) {
                Ok(val) => {
                    writeln!(out, "{val}")?;
                    Ok(0)
                }
                Err(e) => {
                    writeln!(err_out, "{e}")?;
                    Ok(1)
                }
            }
        }
        CliSubcommand::TorrentInfo => {
            let Some(target) = cmd.args.first().map(|s| s.trim()).filter(|s| !s.is_empty()) else {
                writeln!(err_out, "Missing .torrent file or magnet URI.")?;
                return Ok(1);
            };
            if let Some(ref hook) = options.torrent_info_hook {
                match hook(target) {
                    Ok(text) => {
                        writeln!(out, "{text}")?;
                        return Ok(0);
                    }
                    Err(e) => {
                        if cmd.output_json {
                            writeln!(out, "{}", json!({"ok": false, "error": e}))?;
                        } else {
                            writeln!(err_out, "Error: {e}")?;
                        }
                        return Ok(1);
                    }
                }
            }
            match inspect_torrent_target_blocking(&cfg, target) {
                Ok(meta) => {
                    if cmd.output_json {
                        writeln!(
                            out,
                            "{}",
                            json!({
                                "name": meta.name,
                                "infoHash": meta.info_hash_hex,
                                "totalBytes": meta.total_bytes,
                                "fileCount": meta.files.len(),
                                "isPrivate": meta.is_private,
                                "trackerCount": meta.tracker_count,
                            })
                        )?;
                    } else {
                        writeln!(out, "Name      : {}", meta.name)?;
                        writeln!(out, "InfoHash  : {}", meta.info_hash_hex)?;
                        writeln!(out, "TotalSize : {}", format_bytes(meta.total_bytes))?;
                        writeln!(
                            out,
                            "Private   : {}",
                            if meta.is_private {
                                "Yes (BEP-27)"
                            } else {
                                "No"
                            }
                        )?;
                        writeln!(out, "Trackers  : {}", meta.tracker_count)?;
                        writeln!(out, "Files     : {}", meta.files.len())?;
                        for f in &meta.files {
                            writeln!(
                                out,
                                "  [{}] {} ({})",
                                f.index,
                                f.relative_path,
                                format_bytes(f.size_bytes)
                            )?;
                        }
                    }
                    Ok(0)
                }
                Err(err) => {
                    if cmd.output_json {
                        writeln!(out, "{}", json!({"ok": false, "error": err}))?;
                    } else {
                        writeln!(err_out, "Error: {err}")?;
                    }
                    Ok(1)
                }
            }
        }
        CliSubcommand::TorrentCreate => {
            let Some(src) = cmd.args.first().map(|s| s.trim()).filter(|s| !s.is_empty()) else {
                writeln!(err_out, "Missing source path for torrent-create.")?;
                return Ok(1);
            };
            let out_file = cmd
                .args
                .get(1)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("{}.torrent", src.trim_end_matches(['\\', '/'])));
            if let Some(ref hook) = options.torrent_create_hook {
                match hook(src, &out_file) {
                    Ok(created) => {
                        writeln!(out, "Created torrent: {created}")?;
                        return Ok(0);
                    }
                    Err(e) => {
                        writeln!(err_out, "Failed to create torrent: {e}")?;
                        return Ok(1);
                    }
                }
            }
            match create_torrent_blocking(src, &out_file, &cfg) {
                Ok(created) => {
                    if cmd.output_json {
                        writeln!(out, "{}", json!({"ok": true, "outputPath": created}))?;
                    } else {
                        writeln!(out, "Created torrent: {created}")?;
                    }
                    Ok(0)
                }
                Err(e) => {
                    writeln!(err_out, "Failed to create torrent: {e}")?;
                    Ok(1)
                }
            }
        }
        CliSubcommand::InstallYtdlp
        | CliSubcommand::InstallFfmpeg
        | CliSubcommand::InstallDeno
        | CliSubcommand::InstallGalleryDl => {
            let tool = match cmd.subcommand {
                CliSubcommand::InstallYtdlp => "ytdlp",
                CliSubcommand::InstallFfmpeg => "ffmpeg",
                CliSubcommand::InstallDeno => "deno",
                CliSubcommand::InstallGalleryDl => "gallery-dl",
                _ => unreachable!(),
            };
            if let Some(ref hook) = options.install_helper_hook {
                match hook(tool) {
                    Ok(msg) => {
                        if !msg.is_empty() {
                            writeln!(out, "{msg}")?;
                        }
                        return Ok(0);
                    }
                    Err(e) => {
                        writeln!(err_out, "{e}")?;
                        return Ok(1);
                    }
                }
            }
            match install_media_helper_blocking(&store, &cfg, tool) {
                Ok(msg) => {
                    if !msg.is_empty() {
                        writeln!(out, "{msg}")?;
                    }
                    Ok(0)
                }
                Err(e) => {
                    writeln!(err_out, "{e}")?;
                    Ok(1)
                }
            }
        }
        CliSubcommand::CheckUpdate | CliSubcommand::CheckUpdates => {
            if let Some(ref hook) = options.check_updates_hook {
                match hook() {
                    Ok(msg) => {
                        if cmd.output_json {
                            writeln!(
                                out,
                                "{}",
                                json!({
                                    "ok": true,
                                    "currentVersion": env!("CARGO_PKG_VERSION"),
                                    "message": msg,
                                })
                            )?;
                        } else {
                            writeln!(out, "{msg}")?;
                        }
                        return Ok(0);
                    }
                    Err(e) => {
                        if cmd.output_json {
                            writeln!(out, "{}", json!({"ok": false, "error": e}))?;
                        } else {
                            writeln!(err_out, "Update check failed: {e}")?;
                        }
                        return Ok(1);
                    }
                }
            }
            match check_for_updates_blocking(&cfg, true) {
                Ok(res) => {
                    cfg.last_update_check_utc = Utc::now().to_rfc3339();
                    let _ = store.save_config(&cfg);
                    if !res.ok {
                        if cmd.output_json {
                            writeln!(out, "{}", json!({"ok": false, "error": res.error_message}))?;
                        } else {
                            writeln!(err_out, "Update check failed: {}", res.error_message)?;
                        }
                        return Ok(1);
                    }
                    if cmd.output_json {
                        let asset_name = res
                            .primary_asset
                            .as_ref()
                            .map(|a| a.name.clone())
                            .unwrap_or_default();
                        let asset_url = res
                            .primary_asset
                            .as_ref()
                            .map(|a| a.browser_download_url.clone())
                            .unwrap_or_default();
                        writeln!(
                            out,
                            "{}",
                            json!({
                                "ok": true,
                                "updateAvailable": res.update_available,
                                "currentVersion": res.current_version,
                                "latestVersion": res.latest_version,
                                "installKind": format!("{:?}", res.install_mode),
                                "assetName": asset_name,
                                "assetUrl": asset_url,
                            })
                        )?;
                    } else if res.update_available {
                        let asset_name = res
                            .primary_asset
                            .as_ref()
                            .map(|a| a.name.as_str())
                            .unwrap_or("N/A");
                        let asset_size = res.primary_asset.as_ref().map_or(0, |a| a.size);
                        writeln!(
                            out,
                            "Update Available : v{} (installed: v{})",
                            res.latest_version, res.current_version
                        )?;
                        writeln!(out, "Install Mode     : {:?}", res.install_mode)?;
                        writeln!(
                            out,
                            "Package Asset    : {} ({})",
                            asset_name,
                            format_bytes(asset_size)
                        )?;
                        writeln!(out, "Release Page     : {}", res.html_url)?;
                    } else {
                        writeln!(
                            out,
                            "MHS Download Manager v{} is up to date.",
                            res.current_version
                        )?;
                    }
                    Ok(0)
                }
                Err(e) => {
                    if cmd.output_json {
                        writeln!(out, "{}", json!({"ok": false, "error": e}))?;
                    } else {
                        writeln!(err_out, "Update check failed: {e}")?;
                    }
                    Ok(1)
                }
            }
        }
        CliSubcommand::Update => {
            if let Some(ref hook) = options.check_updates_hook {
                match hook() {
                    Ok(msg) => {
                        writeln!(out, "{msg}")?;
                        return Ok(0);
                    }
                    Err(e) => {
                        writeln!(err_out, "Update failed: {e}")?;
                        return Ok(1);
                    }
                }
            }
            let verify_only = cmd
                .args
                .iter()
                .any(|a| a.eq_ignore_ascii_case("--verify-only"));
            match download_verify_and_apply_update_blocking(&store, &cfg, verify_only) {
                Ok(msg) => {
                    if cmd.output_json {
                        writeln!(out, "{}", json!({"ok": true, "message": msg}))?;
                    } else {
                        writeln!(out, "{msg}")?;
                    }
                    Ok(0)
                }
                Err(e) => {
                    if cmd.output_json {
                        writeln!(out, "{}", json!({"ok": false, "error": e}))?;
                    } else {
                        writeln!(err_out, "Update failed: {e}")?;
                    }
                    Ok(1)
                }
            }
        }
        CliSubcommand::Versions => {
            let include_prereleases = if cmd.args.iter().any(|a| {
                a.eq_ignore_ascii_case("--include-prereleases")
                    || a.eq_ignore_ascii_case("--prereleases")
            }) {
                Some(true)
            } else {
                None
            };
            let catalog_res = if let Some(ref hook) = options.list_releases_hook {
                hook(include_prereleases)
            } else {
                list_releases_blocking(&cfg, include_prereleases)
            };
            match catalog_res {
                Ok(cat) => {
                    if !cat.ok {
                        if cmd.output_json {
                            writeln!(out, "{}", json!({"ok": false, "error": cat.error_message}))?;
                        } else {
                            writeln!(err_out, "Failed to list versions: {}", cat.error_message)?;
                        }
                        return Ok(1);
                    }
                    let exe_path = std::env::current_exe()
                        .unwrap_or_else(|_| store.base_dir().join("mdm.exe"));
                    let staging_bytes = measure_update_staging_bytes(&exe_path, store.base_dir());
                    let history = load_version_history(store.base_dir());
                    let previous_ver = previous_switch_version(&history, &cat.current_version);
                    if cmd.output_json {
                        let releases_json: Vec<Value> = cat
                            .releases
                            .iter()
                            .map(|r| {
                                let dir_str = match r.direction {
                                    Some(VersionSwitchDirection::Upgrade) => "upgrade",
                                    Some(VersionSwitchDirection::Rollback) => "rollback",
                                    Some(VersionSwitchDirection::Reinstall) => "current",
                                    None => "unknown",
                                };
                                json!({
                                    "tagName": r.tag_name,
                                    "version": r.version,
                                    "title": r.release_title,
                                    "publishedAt": r.published_at,
                                    "htmlUrl": r.html_url,
                                    "isPrerelease": r.is_prerelease,
                                    "isCurrent": r.is_current,
                                    "isLatest": r.is_latest,
                                    "direction": dir_str,
                                    "assetName": r.primary_asset.as_ref().map(|a| a.name.as_str()).unwrap_or(""),
                                    "assetSize": r.primary_asset.as_ref().map_or(0, |a| a.size),
                                    "hasSha256": r.has_verified_checksum_source(),
                                })
                            })
                            .collect();
                        writeln!(
                            out,
                            "{}",
                            json!({
                                "ok": true,
                                "currentVersion": cat.current_version,
                                "installMode": format!("{:?}", cat.install_mode),
                                "stagingBytes": staging_bytes,
                                "rolledBackMode": history.rolled_back_mode,
                                "previousVersion": previous_ver,
                                "releases": releases_json,
                            })
                        )?;
                    } else {
                        writeln!(
                            out,
                            "Installed: v{} ({:?}) | Staging: {}",
                            cat.current_version,
                            cat.install_mode,
                            format_bytes(i64::try_from(staging_bytes).unwrap_or(i64::MAX))
                        )?;
                        writeln!(
                            out,
                            "Tag          | Direction | Published  | Size       | SHA-256 | Asset"
                        )?;
                        writeln!(
                            out,
                            "-------------+-----------+------------+------------+---------+------------------------------"
                        )?;
                        for r in &cat.releases {
                            let dir_lbl = match r.direction {
                                Some(VersionSwitchDirection::Upgrade) => "upgrade",
                                Some(VersionSwitchDirection::Rollback) => "rollback",
                                Some(VersionSwitchDirection::Reinstall) => "current",
                                None => "unknown",
                            };
                            let pub_date: String = r.published_at.chars().take(10).collect();
                            let asset_name = r
                                .primary_asset
                                .as_ref()
                                .map(|a| a.name.as_str())
                                .unwrap_or("N/A");
                            let asset_size = r.primary_asset.as_ref().map_or(0, |a| a.size);
                            let sha_lbl = if r.has_verified_checksum_source() {
                                "OK"
                            } else {
                                "MISSING"
                            };
                            writeln!(
                                out,
                                "{:<12} | {:<9} | {:<10} | {:<10} | {:<7} | {asset_name}",
                                r.tag_name,
                                dir_lbl,
                                pub_date,
                                format_bytes(asset_size),
                                sha_lbl
                            )?;
                        }
                    }
                    Ok(0)
                }
                Err(e) => {
                    if cmd.output_json {
                        writeln!(out, "{}", json!({"ok": false, "error": e}))?;
                    } else {
                        writeln!(err_out, "Failed to list versions: {e}")?;
                    }
                    Ok(1)
                }
            }
        }
        CliSubcommand::SwitchVersion => {
            let verify_only = cmd
                .args
                .iter()
                .any(|a| a.eq_ignore_ascii_case("--verify-only"));
            let Some(target_tag) = cmd
                .args
                .iter()
                .map(|s| s.trim())
                .find(|s| !s.is_empty() && !s.starts_with('-'))
            else {
                let msg = "Missing target release tag for 'switch-version' (e.g. v2.1.0).";
                if cmd.output_json {
                    writeln!(out, "{}", json!({"ok": false, "error": msg}))?;
                } else {
                    writeln!(err_out, "{msg}")?;
                }
                return Ok(1);
            };
            let res = if let Some(ref hook) = options.switch_version_hook {
                hook(target_tag, true, verify_only)
            } else {
                switch_to_version_blocking(&store, &cfg, target_tag, true, verify_only)
            };
            match res {
                Ok(msg) => {
                    if cmd.output_json {
                        writeln!(
                            out,
                            "{}",
                            json!({
                                "ok": true,
                                "tag": target_tag,
                                "verifyOnly": verify_only,
                                "message": msg,
                            })
                        )?;
                    } else {
                        writeln!(out, "{msg}")?;
                    }
                    Ok(0)
                }
                Err(e) => {
                    if cmd.output_json {
                        writeln!(
                            out,
                            "{}",
                            json!({
                                "ok": false,
                                "tag": target_tag,
                                "verifyOnly": verify_only,
                                "error": e,
                            })
                        )?;
                    } else {
                        writeln!(err_out, "Version switch failed: {e}")?;
                    }
                    Ok(1)
                }
            }
        }
        CliSubcommand::CleanUpdates => {
            let res = if let Some(ref hook) = options.clean_updates_hook {
                hook()
            } else {
                clean_update_staging_blocking(&store)
            };
            match res {
                Ok((report, remaining_bytes)) => {
                    if cmd.output_json {
                        writeln!(
                            out,
                            "{}",
                            json!({
                                "ok": true,
                                "filesRemoved": report.files_removed,
                                "dirsRemoved": report.dirs_removed,
                                "bytesReclaimed": report.bytes_reclaimed,
                                "remainingStagingBytes": remaining_bytes,
                                "errors": report.errors,
                            })
                        )?;
                    } else {
                        writeln!(
                            out,
                            "Cleaned update staging: removed {} file(s), {} dir(s), reclaimed {} (remaining: {}).",
                            report.files_removed,
                            report.dirs_removed,
                            format_bytes(i64::try_from(report.bytes_reclaimed).unwrap_or(i64::MAX)),
                            format_bytes(i64::try_from(remaining_bytes).unwrap_or(i64::MAX)),
                        )?;
                    }
                    Ok(0)
                }
                Err(e) => {
                    if cmd.output_json {
                        writeln!(out, "{}", json!({"ok": false, "error": e}))?;
                    } else {
                        writeln!(err_out, "Clean updates failed: {e}")?;
                    }
                    Ok(1)
                }
            }
        }
    }
}

/// Forwards actionable startup arguments (`/d`, URL, `/s`) or `/shihab/show` to a running instance on `bridge_port`.
pub fn forward_cli_to_running_instance(
    parsed: &ParsedCliArgs,
    custom_config_dir: Option<&Path>,
    bridge_port: u16,
) -> bool {
    let Ok(store) = StateStore::new(custom_config_dir) else {
        return false;
    };
    let mut ok = true;
    if parsed.has_actionable_command {
        if !parsed.direct_url.trim().is_empty() {
            let payload = json!({
                "url": parsed.direct_url.trim(),
                "fileName": parsed.local_file_name,
                "saveDirectory": parsed.local_save_path,
                "silentMode": parsed.silent_no_prompt,
                "addToQueueOnly": parsed.add_to_queue_only,
                "exitWhenDone": parsed.exit_on_done,
            })
            .to_string();
            ok &= try_call_live_bridge(
                &store,
                bridge_port,
                "POST",
                "/shihab/capture",
                Some(&payload),
            )
            .is_ok_and(|(code, _)| (200..300).contains(&code));
        }
        if parsed.start_main_queue {
            ok &= try_call_live_bridge(
                &store,
                bridge_port,
                "POST",
                "/shihab/start-queue",
                Some("{}"),
            )
            .is_ok_and(|(code, _)| (200..300).contains(&code));
        }
        return ok;
    }

    try_call_live_bridge(&store, bridge_port, "POST", "/shihab/show", Some("{}"))
        .is_ok_and(|(code, _)| (200..300).contains(&code))
}

fn run_status_or_list<W1: Write, W2: Write>(
    cmd: &CliCommand,
    store: &StateStore,
    cfg: &mhs_core::models::AppConfig,
    bridge_port: u16,
    out: &mut W1,
    err_out: &mut W2,
) -> MhsResult<i32> {
    let mut f_id: Option<String> = None;
    let mut f_status: Option<String> = None;
    let mut f_search: Option<String> = None;
    let mut f_cat: Option<String> = None;
    let mut f_queue: Option<String> = None;
    let mut f_limit: Option<usize> = None;

    let mut i = 0usize;
    while i < cmd.args.len() {
        let tok = cmd.args[i].to_ascii_lowercase();
        if tok == "--id" && i + 1 < cmd.args.len() {
            i += 1;
            f_id = Some(cmd.args[i].clone());
        } else if tok == "--status" && i + 1 < cmd.args.len() {
            i += 1;
            f_status = Some(cmd.args[i].clone());
        } else if tok == "--search" && i + 1 < cmd.args.len() {
            i += 1;
            f_search = Some(cmd.args[i].clone());
        } else if (tok == "--category" || tok == "-c") && i + 1 < cmd.args.len() {
            i += 1;
            f_cat = Some(cmd.args[i].clone());
        } else if (tok == "--queue" || tok == "-q") && i + 1 < cmd.args.len() {
            i += 1;
            f_queue = Some(cmd.args[i].clone());
        } else if (tok == "--limit" || tok == "-n") && i + 1 < cmd.args.len() {
            i += 1;
            f_limit = cmd.args[i].trim().parse::<usize>().ok().filter(|&n| n > 0);
        }
        i += 1;
    }

    let query_path = build_status_query_string(
        f_id.as_deref(),
        f_status.as_deref(),
        f_search.as_deref(),
        f_cat.as_deref(),
        f_queue.as_deref(),
        f_limit,
    );

    match try_call_live_bridge(store, bridge_port, "GET", &query_path, None) {
        Ok((code, live_resp)) if (200..300).contains(&code) => {
            if cmd.output_json {
                let text = if live_resp.trim().is_empty() {
                    "[]"
                } else {
                    live_resp.trim()
                };
                writeln!(out, "{text}")?;
                return Ok(0);
            }
            if let Ok(Value::Array(rows)) = serde_json::from_str::<Value>(&live_resp) {
                print_status_table(out, &rows)?;
                return Ok(0);
            }
            writeln!(
                err_out,
                "Invalid JSON payload from live Bridge status endpoint."
            )?;
            return Ok(1);
        }
        Ok((code, body)) => {
            let fallback = format!("Live Bridge rejected status (HTTP {code}).");
            writeln!(err_out, "{}", extract_error_or_fallback(&body, &fallback))?;
            return Ok(1);
        }
        Err(_) => {}
    }

    let items = store.load_downloads().unwrap_or_default();
    let filtered = filter_offline_items(
        &items,
        f_id.as_deref(),
        f_status.as_deref(),
        f_search.as_deref(),
        f_cat.as_deref(),
        f_queue.as_deref(),
        f_limit,
    );
    let rows = build_offline_status_rows_json(store, cfg, &filtered);
    if cmd.output_json {
        writeln!(
            out,
            "{}",
            serde_json::to_string(&rows).unwrap_or_else(|_| "[]".to_string())
        )?;
        return Ok(0);
    }

    print_status_table(out, &rows)?;
    Ok(0)
}

fn print_status_table<W: Write>(out: &mut W, rows: &[Value]) -> MhsResult<()> {
    writeln!(
        out,
        "ID        | Status       | Progress | Size       | File Name"
    )?;
    writeln!(
        out,
        "----------+--------------+----------+------------+------------------------------"
    )?;
    for row in rows {
        let id_str = row.get("id").and_then(Value::as_str).unwrap_or("");
        let short_id: String = id_str.chars().take(8).collect();
        let st_str = row.get("status").and_then(Value::as_str).unwrap_or("");
        let short_st: String = st_str.chars().take(12).collect();
        let pct = row.get("percent").and_then(Value::as_f64).unwrap_or(0.0);
        let total = row.get("totalBytes").and_then(Value::as_i64).unwrap_or(-1);
        let fn_str = row.get("fileName").and_then(Value::as_str).unwrap_or("");
        writeln!(
            out,
            "{short_id:<9} | {short_st:<12} | {pct:6.1}%  | {:<10} | {fn_str}",
            format_bytes(total)
        )?;
    }
    Ok(())
}

fn run_pair<W: Write>(
    cmd: &CliCommand,
    store: &StateStore,
    cfg: &mut mhs_core::models::AppConfig,
    out: &mut W,
) -> MhsResult<i32> {
    let now = Utc::now();
    if !is_pairing_code_valid_not_expired(cfg, now) {
        cfg.remote_pairing_code = generate_random_eight_digit_code();
        cfg.remote_pairing_expires_utc = (now + ChronoDuration::minutes(10)).to_rfc3339();
        store.save_config(cfg)?;
    }

    let code = cfg.remote_pairing_code.clone();
    let lan_ip = get_primary_lan_ip();
    let port = if cfg.remote_web_port > 0 {
        cfg.remote_web_port
    } else {
        8463
    };
    let full_url = format!("http://{lan_ip}:{port}/#pair={code}");

    if cmd.output_json {
        writeln!(
            out,
            "{}",
            json!({
                "url": full_url,
                "code": code,
                "expiresUtc": cfg.remote_pairing_expires_utc,
            })
        )?;
        return Ok(0);
    }

    writeln!(out, "Remote Web UI URL : {full_url}")?;
    writeln!(
        out,
        "8-Digit Pair Code : {code} (single-use, expires in 10 min)"
    )?;
    writeln!(out)?;
    let qr = render_qr_unicode(&full_url)?;
    writeln!(out, "{qr}")?;
    Ok(0)
}

fn run_api<W: Write>(
    cmd: &CliCommand,
    store: &StateStore,
    cfg: &mut mhs_core::models::AppConfig,
    bridge_port: u16,
    out: &mut W,
) -> MhsResult<i32> {
    if let Some(arg) = cmd.args.first() {
        let mode = arg.trim().to_ascii_lowercase();
        cfg.automation_api_enabled = mode == "on" || mode == "true" || mode == "1";
        store.save_config(cfg)?;
    }
    if cmd.output_json {
        writeln!(
            out,
            "{}",
            json!({
                "automationApiEnabled": cfg.automation_api_enabled,
                "port": bridge_port,
            })
        )?;
    } else {
        writeln!(
            out,
            "Local Automation API: {}",
            if cfg.automation_api_enabled {
                "ON"
            } else {
                "OFF"
            }
        )?;
    }
    Ok(0)
}

fn run_add_like<W1: Write, W2: Write>(
    cmd: &CliCommand,
    store: &StateStore,
    cfg: &mhs_core::models::AppConfig,
    bridge_port: u16,
    out: &mut W1,
    err_out: &mut W2,
) -> MhsResult<i32> {
    let mut target_url = String::new();
    let mut out_dir = String::new();
    let mut out_file_name = String::new();
    let mut category_name = String::new();
    let mut queue_name = String::new();
    let mut checksum = String::new();
    let mut cookie = String::new();
    let mut referer = String::new();
    let mut user_agent = String::new();
    let mut yt_quality = String::new();
    let mut deferred_rename = String::new();
    let mut limit_kb = 0i32;
    let mut is_private = false;
    let mut audio_only = false;
    let mut start_now = true;

    let is_yt_cmd = matches!(
        cmd.subcommand,
        CliSubcommand::VideoGet | CliSubcommand::PlaylistGet
    );

    let mut i = 0usize;
    while i < cmd.args.len() {
        let tok = &cmd.args[i];
        let low = tok.to_ascii_lowercase();
        if (low == "-o" || low == "--output") && i + 1 < cmd.args.len() {
            i += 1;
            out_dir = cmd.args[i].clone();
        } else if (low == "-f" || low == "--filename") && i + 1 < cmd.args.len() {
            i += 1;
            out_file_name = cmd.args[i].clone();
        } else if (low == "-c" || low == "--category") && i + 1 < cmd.args.len() {
            i += 1;
            category_name = cmd.args[i].clone();
        } else if (low == "-q" || low == "--queue") && i + 1 < cmd.args.len() {
            i += 1;
            if is_yt_cmd {
                yt_quality = cmd.args[i].clone();
            } else {
                queue_name = cmd.args[i].clone();
            }
        } else if low == "--quality" && i + 1 < cmd.args.len() {
            i += 1;
            yt_quality = cmd.args[i].clone();
        } else if (low == "-l" || low == "--limit") && i + 1 < cmd.args.len() {
            i += 1;
            limit_kb = cmd.args[i].trim().parse::<i32>().unwrap_or(0);
        } else if low == "--checksum" && i + 1 < cmd.args.len() {
            i += 1;
            checksum = cmd.args[i].clone();
        } else if low == "--cookie" && i + 1 < cmd.args.len() {
            i += 1;
            cookie = cmd.args[i].clone();
        } else if low == "--referer" && i + 1 < cmd.args.len() {
            i += 1;
            referer = cmd.args[i].clone();
        } else if low == "--user-agent" && i + 1 < cmd.args.len() {
            i += 1;
            user_agent = cmd.args[i].clone();
        } else if low == "--deferred-rename" && i + 1 < cmd.args.len() {
            i += 1;
            deferred_rename = cmd.args[i].clone();
        } else if low == "--private" || low == "--incognito" {
            is_private = true;
        } else if low == "--audio-only" {
            audio_only = true;
        } else if low == "-s" || low == "--start" {
            start_now = true;
        } else if low == "--no-start" || low == "--queue-only" {
            start_now = false;
        } else if target_url.is_empty() && !tok.starts_with('-') {
            target_url = tok.trim().to_string();
        }
        i += 1;
    }

    let kind = if is_yt_cmd {
        "ytdlp"
    } else if cmd.subcommand == CliSubcommand::GalleryGet {
        "gallery"
    } else if cmd.subcommand == CliSubcommand::TorrentGet || is_magnet_or_torrent_input(&target_url)
    {
        "torrent"
    } else {
        "http"
    };

    if !is_allowed_target_for_kind(&target_url, kind, true) {
        writeln!(
            err_out,
            "Invalid or unsupported download target for {}.",
            cmd.raw_name
        )?;
        return Ok(1);
    }

    if yt_quality.eq_ignore_ascii_case("compatible") {
        yt_quality = COMPATIBLE_YTDLP_FORMAT.to_string();
    }

    let input = DispatchAddInput {
        url: target_url.clone(),
        file_name: out_file_name,
        checksum,
        kind: kind.to_string(),
        format_selector: yt_quality,
        audio_only,
        is_private,
        queue: queue_name,
        category: category_name,
        save_dir: out_dir,
        cookie,
        referer,
        user_agent,
        deferred_rename,
        limit_kb,
        start_now,
    };

    if let Err(e) = queue_or_dispatch_item(store, cfg, bridge_port, &input) {
        writeln!(err_out, "Error: {e}")?;
        return Ok(1);
    }

    if cmd.output_json {
        writeln!(
            out,
            "{}",
            json!({ "ok": true, "kind": kind, "url": target_url })
        )?;
    } else {
        writeln!(out, "Queued ({kind}): {target_url}")?;
    }
    Ok(0)
}

fn print_cli_help<W: Write>(out: &mut W) -> MhsResult<()> {
    writeln!(out, "MHS Download Manager CLI & Automation Commands:")?;
    writeln!(
        out,
        "  mdm.exe --cli status [--json] [--id X] [--status S] [--search Q] [--category C] [--queue Q] [--limit N]"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli add <URL> [-o dir] [-f name] [-c cat] [-q queue] [-l kbps] [--private] [--checksum spec] [--cookie c] [--referer r] [--user-agent ua] [--no-start]"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli get <URL> [options...]          Alias for 'add'"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli pause <id|all>                  Pause download(s)"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli start <id|all>                  Resume/start download(s)"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli start-queue [name]              Start a queue (default: Main Download Queue)"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli stop-queue [name|all]           Stop a queue (default: Main Download Queue)"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli remove <id|all>                 Remove download(s) from list"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli delete <id|all>                 Remove download(s) and delete local file"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli check-update [--json]           Check GitHub Releases for new version"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli update [--verify-only]          Download, SHA-256 verify, and apply update"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli versions [--json]               List available GitHub releases and staging footprint"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli switch-version <tag> [--verify-only] [--json]  Upgrade, rollback, or reinstall release"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli clean-updates [--json]          Purge leftover update staging files and *.old artifacts"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli pair [--json]                   Print LAN Remote Web UI URL, code & QR"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli api <on|off>                    Enable or disable local automation API"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli video-info <URL>                Query video formats via yt-dlp"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli playlist-info <URL>             Query playlist entries via yt-dlp"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli video-get <URL> [-q compatible|fmt] [--audio-only]"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli gallery-get <URL>               Download image gallery via gallery-dl"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli torrent-get <file|magnet|url>   Download a .torrent file or magnet link"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli torrent-info <file|magnet|url>  Inspect .torrent or magnet metadata"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli torrent-create <src> [out]      Create a .torrent file from file or folder"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli install-ytdlp                   Install/update yt-dlp helper (SHA-256 verified)"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli install-ffmpeg                  Install/update ffmpeg helper (SHA-256 verified)"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli install-deno                    Install/update Deno JS runtime (SHA-256 verified)"
    )?;
    writeln!(
        out,
        "  mdm.exe --cli install-gallery-dl              Install/update gallery-dl helper (SHA-256 verified)"
    )?;
    writeln!(
        out,
        "  mdm.exe --mcp                                 Run Model Context Protocol stdio server (16 tools)"
    )?;
    writeln!(
        out,
        "  mdm.exe --headless                            Run background download daemon without GUI"
    )?;
    writeln!(
        out,
        "  mdm.exe --forget-sign-ins                     Wipe all saved credentials & tokens"
    )?;
    Ok(())
}
