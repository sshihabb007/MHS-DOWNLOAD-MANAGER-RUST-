use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mhs_app::cli_args::{CliSubcommand, LaunchMode, ParsedCliArgs};
use mhs_app::kernel::{
    AddDownloadRequest, AppKernel, BatchCaptureRequest, BatchLinkEntry, StatusFilter,
    normalize_safe_capture_save_directory,
};
use mhs_app::snapshot::{CommandOutcome, EngineCommand, SnapshotBus, UiEvent, UiSnapshot};
use mhs_core::checksum::{ChecksumAlgo, compute_reader_checksum};
use mhs_core::error::MhsError;
use mhs_core::models::{AppConfig, DownloadItem, DownloadStatus};
use mhs_core::secret::SecretString;
use mhs_net::LoopbackPolicy;
use mhs_storage::{SecretsVault, StateStore};
use std::sync::atomic::{AtomicU64, Ordering};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn make_test_store(tmp: &TempDir) -> Arc<StateStore> {
    let data_dir = tmp.path().join("appdata");
    let vault_key = tmp.path().join("vault.key");
    let vault = SecretsVault::with_test_identity("TESTUSER", "TESTPC", &data_dir, &vault_key)
        .with_dpapi_disabled();
    Arc::new(StateStore::with_vault(Some(&data_dir), vault).expect("test state store"))
}

// ---------------------------------------------------------------------------
// Golden Suite E.3 — Legacy & Modern CLI Argv Matrix (Trap 10)
// ---------------------------------------------------------------------------

#[test]
fn golden_e3_legacy_idm_switches_and_positional_targets() {
    // Full IDM legacy flags with slash and hyphen prefixes
    let parsed = ParsedCliArgs::parse([
        "/d",
        "https://cdn.example.com/archive.zip",
        "/p",
        r"D:\Downloads\Custom",
        "/f",
        "custom_name.zip",
        "/n",
        "/q",
        "/a",
        "/s",
        "/fromhost",
        "--shihab-config-dir",
        r"C:\Temp\MhsProfile",
        "--shihab-auto-close-ms",
        "1500",
        "--shihab-updated-from",
        "1.2.4",
    ]);

    assert_eq!(parsed.launch_mode, LaunchMode::DesktopGui);
    assert_eq!(parsed.direct_url, "https://cdn.example.com/archive.zip");
    assert_eq!(parsed.local_save_path, r"D:\Downloads\Custom");
    assert_eq!(parsed.local_file_name, "custom_name.zip");
    assert!(parsed.silent_no_prompt);
    assert!(parsed.exit_on_done);
    assert!(parsed.add_to_queue_only);
    assert!(parsed.start_main_queue);
    assert!(parsed.from_host_stealth);
    assert!(parsed.start_minimized);
    assert_eq!(
        parsed.custom_config_dir.as_deref(),
        Some(Path::new(r"C:\Temp\MhsProfile"))
    );
    assert_eq!(parsed.auto_close_ms, 1500);
    assert_eq!(parsed.updated_from_version.as_deref(), Some("1.2.4"));
    assert!(parsed.has_actionable_command);

    // Hyphen variants + --shihab-minimized + --from-host
    let hyphen = ParsedCliArgs::parse([
        "-d",
        "ftp://ftp.example.com/pub/file.bin",
        "-p",
        r"D:\FTP",
        "-f",
        "file.bin",
        "-n",
        "-q",
        "-a",
        "-s",
        "--from-host",
    ]);
    assert_eq!(hyphen.launch_mode, LaunchMode::DesktopGui);
    assert_eq!(hyphen.direct_url, "ftp://ftp.example.com/pub/file.bin");
    assert_eq!(hyphen.local_save_path, r"D:\FTP");
    assert_eq!(hyphen.local_file_name, "file.bin");
    assert!(hyphen.silent_no_prompt);
    assert!(hyphen.exit_on_done);
    assert!(hyphen.add_to_queue_only);
    assert!(hyphen.start_main_queue);
    assert!(hyphen.from_host_stealth);
    assert!(hyphen.start_minimized);
    assert!(hyphen.has_actionable_command);

    // Bare positional URLs: http, https, ftp, ftps, magnet:?, *.torrent
    for target in [
        "http://example.com/a.exe",
        "https://example.com/b.iso",
        "ftp://example.com/c.tar.gz",
        "ftps://example.com/d.zip",
        "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
        r"C:\Users\Test\Downloads\ubuntu.torrent",
    ] {
        let p = ParsedCliArgs::parse([target]);
        assert_eq!(p.launch_mode, LaunchMode::DesktopGui);
        assert_eq!(p.direct_url, target);
        assert!(
            p.has_actionable_command,
            "target {target} must be actionable"
        );
    }

    // --shihab-minimized alone & --bench-first-paint
    let min_only = ParsedCliArgs::parse(["--shihab-minimized"]);
    assert_eq!(min_only.launch_mode, LaunchMode::DesktopGui);
    assert!(min_only.start_minimized);
    assert!(!min_only.from_host_stealth);
    assert!(!min_only.has_actionable_command);

    let bench = ParsedCliArgs::parse(["--bench-first-paint"]);
    assert_eq!(bench.launch_mode, LaunchMode::DesktopGui);
    assert!(bench.bench_first_paint);
}

#[test]
fn golden_e3_startup_mode_priority_and_native_host_triggers() {
    // Priority 1: --crash-monitor beats everything else
    let crash = ParsedCliArgs::parse([
        "chrome-extension://abcdefghijklmnopabcdefghijklmnop/",
        "--mcp",
        "--forget-sign-ins",
        "--cli",
        "--headless",
        "--crash-monitor",
        "4242",
        r"C:\Temp\CrashDir",
    ]);
    assert_eq!(
        crash.launch_mode,
        LaunchMode::CrashMonitor {
            parent_pid: 4242,
            data_dir: PathBuf::from(r"C:\Temp\CrashDir"),
        }
    );

    // Priority 2: Native Messaging Host triggers
    let chrome_nh = ParsedCliArgs::parse(["chrome-extension://abcdefghijklmnopabcdefghijklmnop/"]);
    assert_eq!(chrome_nh.launch_mode, LaunchMode::NativeMessagingHost);

    // chrome-extension:// at index > 0 alone must NOT trigger NativeMessagingHost
    let non_first_ext = ParsedCliArgs::parse([
        "--shihab-minimized",
        "chrome-extension://abcdefghijklmnopabcdefghijklmnop/",
    ]);
    assert_ne!(non_first_ext.launch_mode, LaunchMode::NativeMessagingHost);

    // Firefox passes manifest path first and extension ID anywhere
    let firefox_nh = ParsedCliArgs::parse([
        r"C:\Users\Test\AppData\Local\ShihabMehediIDM\com.shihab.mehedi.idm.json",
        "idm@shihab.mehedi",
    ]);
    assert_eq!(firefox_nh.launch_mode, LaunchMode::NativeMessagingHost);

    let flag_nh = ParsedCliArgs::parse(["--shihab-native-messaging-host", "--mcp", "--cli"]);
    assert_eq!(flag_nh.launch_mode, LaunchMode::NativeMessagingHost);

    // Priority 3: MCP stdio beats --forget-sign-ins, --cli, and --headless
    let mcp_flag = ParsedCliArgs::parse(["--cli", "status", "--mcp", "--headless"]);
    assert_eq!(mcp_flag.launch_mode, LaunchMode::McpStdio);

    let mcp_bare = ParsedCliArgs::parse(["mcp"]);
    assert_eq!(mcp_bare.launch_mode, LaunchMode::McpStdio);

    // Value arg "mcp" to --shihab-config-dir must NOT trigger MCP mode
    let cfg_dir_mcp = ParsedCliArgs::parse(["--shihab-config-dir", "mcp"]);
    assert_eq!(cfg_dir_mcp.launch_mode, LaunchMode::DesktopGui);

    // Priority 4: --forget-sign-ins beats --cli and --headless
    let forget = ParsedCliArgs::parse(["--cli", "--headless", "--forget-sign-ins"]);
    assert_eq!(forget.launch_mode, LaunchMode::ForgetSignIns);

    // Priority 5: --cli beats --headless
    let cli_vs_headless = ParsedCliArgs::parse(["--headless", "--cli", "status", "--json"]);
    match &cli_vs_headless.launch_mode {
        LaunchMode::CliSubcommand(cmd) => {
            assert_eq!(cmd.subcommand, CliSubcommand::Status);
            assert!(cmd.output_json);
        }
        other => panic!("expected CliSubcommand, got {other:?}"),
    }

    // Priority 6: --headless
    let headless = ParsedCliArgs::parse(["--headless"]);
    assert_eq!(headless.launch_mode, LaunchMode::HeadlessDaemon);

    // Priority 7: empty argv -> DesktopGui
    let empty = ParsedCliArgs::parse(Vec::<String>::new());
    assert_eq!(empty.launch_mode, LaunchMode::DesktopGui);
}

#[test]
fn golden_e3_all_34_cli_subcommands_dispatch() {
    let expected: [(&str, CliSubcommand); 34] = [
        ("status", CliSubcommand::Status),
        ("list", CliSubcommand::List),
        ("get", CliSubcommand::Get),
        ("add", CliSubcommand::Add),
        ("pause", CliSubcommand::Pause),
        ("start", CliSubcommand::Start),
        ("resume", CliSubcommand::Resume),
        ("start-queue", CliSubcommand::StartQueue),
        ("stop-queue", CliSubcommand::StopQueue),
        ("remove", CliSubcommand::Remove),
        ("delete", CliSubcommand::Delete),
        ("pair", CliSubcommand::Pair),
        ("api", CliSubcommand::Api),
        ("check-update", CliSubcommand::CheckUpdate),
        ("check-updates", CliSubcommand::CheckUpdates),
        ("update", CliSubcommand::Update),
        ("versions", CliSubcommand::Versions),
        ("switch-version", CliSubcommand::SwitchVersion),
        ("clean-updates", CliSubcommand::CleanUpdates),
        ("video-info", CliSubcommand::VideoInfo),
        ("playlist-info", CliSubcommand::PlaylistInfo),
        ("video-get", CliSubcommand::VideoGet),
        ("playlist-get", CliSubcommand::PlaylistGet),
        ("gallery-get", CliSubcommand::GalleryGet),
        ("torrent-info", CliSubcommand::TorrentInfo),
        ("torrent-get", CliSubcommand::TorrentGet),
        ("torrent-create", CliSubcommand::TorrentCreate),
        ("install-ytdlp", CliSubcommand::InstallYtdlp),
        ("install-ffmpeg", CliSubcommand::InstallFfmpeg),
        ("install-deno", CliSubcommand::InstallDeno),
        ("install-gallery-dl", CliSubcommand::InstallGalleryDl),
        ("help", CliSubcommand::Help),
        ("--help", CliSubcommand::Help),
        ("-h", CliSubcommand::Help),
    ];

    for (raw, expected_sub) in expected {
        // Direct args[0] invocation
        let p_direct = ParsedCliArgs::parse([raw, "--json"]);
        match p_direct.launch_mode {
            LaunchMode::CliSubcommand(cmd) => {
                assert_eq!(cmd.subcommand, expected_sub, "mismatch for direct `{raw}`");
                assert!(cmd.output_json);
            }
            other => panic!("direct `{raw}` parsed as {other:?}"),
        }

        // Explicit --cli invocation with config dir stripped cleanly
        let p_prefixed =
            ParsedCliArgs::parse(["--cli", "--shihab-config-dir", r"C:\Cfg", raw, "arg1"]);
        match p_prefixed.launch_mode {
            LaunchMode::CliSubcommand(cmd) => {
                assert_eq!(cmd.subcommand, expected_sub, "mismatch for `--cli {raw}`");
                assert_eq!(cmd.args, vec!["arg1".to_string()]);
            }
            other => panic!("`--cli {raw}` parsed as {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// AppKernel State, Prefix Matching, Filtering, Snapshot Bus & Persistence
// ---------------------------------------------------------------------------

#[tokio::test]
async fn kernel_command_dispatch_prefix_matching_delete_all_guard_and_filtering() {
    let tmp = TempDir::new().expect("temp dir");
    let store = make_test_store(&tmp);
    let kernel = AppKernel::with_store(store.clone(), LoopbackPolicy::AllowLoopbackLiteral)
        .expect("kernel init");

    let mut ev_rx = kernel.subscribe_events();
    let wake_rx = kernel.subscribe_ui_wakeup();

    // Add 3 items queued (not started immediately)
    let save_dir = tmp.path().join("dl");
    std::fs::create_dir_all(&save_dir).expect("mkdir dl");

    let item1 = kernel
        .add_capture(AddDownloadRequest {
            url: "https://example.com/alpha_archive.zip".into(),
            save_directory: Some(save_dir.to_string_lossy().into_owned()),
            start_immediately: false,
            ..Default::default()
        })
        .expect("add item1");

    let item2 = kernel
        .add_capture(AddDownloadRequest {
            url: "https://example.com/beta_report.pdf".into(),
            save_directory: Some(save_dir.to_string_lossy().into_owned()),
            queue: Some("Main Download Queue".into()),
            incognito: true,
            start_immediately: false,
            ..Default::default()
        })
        .expect("add item2");

    let item3 = kernel
        .add_capture(AddDownloadRequest {
            url: "https://example.com/gamma_video.mp4".into(),
            save_directory: Some(save_dir.to_string_lossy().into_owned()),
            start_immediately: false,
            ..Default::default()
        })
        .expect("add item3");

    assert_ne!(item1.id, item2.id);
    assert_eq!(item1.category_name, "Compressed");
    assert_eq!(item2.category_name, "Documents");
    assert_eq!(item3.category_name, "Video");

    // Verify ArcSwap<UiSnapshot> and wakeup watch updated immediately
    let snap = kernel.snapshot();
    assert_eq!(snap.total_count, 3);
    assert!(snap.generation >= 3);
    assert!(wake_rx.has_changed().unwrap_or(false));
    let _ = ev_rx.try_recv();

    // Fail-closed rejection of `delete` + `all` (via both apply_action and remove/dispatch)
    assert!(
        kernel.apply_action("delete", "all", None).is_err(),
        "delete + all must be rejected fail-closed"
    );
    assert!(
        kernel.remove("ALL", true).is_err(),
        "remove(ALL, delete_file=true) must be rejected fail-closed"
    );
    assert!(
        kernel
            .dispatch(EngineCommand::Remove {
                id: "all".into(),
                delete_file: true,
            })
            .is_err()
    );
    assert_eq!(kernel.snapshot().total_count, 3);

    // Prefix < 6 chars MUST be rejected for mutations
    let short_prefix = &item1.id[..5];
    assert!(kernel.resolve_item_ids(short_prefix, true).is_err());
    assert!(kernel.pause(short_prefix).is_err());

    // Unique prefix >= 6 chars succeeds
    let unique_prefix = &item1.id[..6];
    let resolved = kernel
        .resolve_item_ids(unique_prefix, true)
        .expect("unique >= 6 char prefix resolves");
    assert_eq!(resolved, vec![item1.id.clone()]);

    // Pause via unique 6-char prefix
    assert_eq!(kernel.pause(unique_prefix).expect("pause via prefix"), 1);
    let paused_rows = kernel.status_items(&StatusFilter {
        id: Some(unique_prefix.to_string()),
        ..Default::default()
    });
    assert_eq!(paused_rows.len(), 1);
    assert_eq!(paused_rows[0].status, DownloadStatus::Paused);

    // status_items filtering (search, category, queue, status, include_private, limit)
    let search_hits = kernel.status_items(&StatusFilter {
        search: Some("beta_report".into()),
        include_private: true,
        ..Default::default()
    });
    assert_eq!(search_hits.len(), 1);
    assert_eq!(search_hits[0].file_name, "beta_report.pdf");

    let no_private_hits = kernel.status_items(&StatusFilter {
        include_private: false,
        ..Default::default()
    });
    assert_eq!(no_private_hits.len(), 2);

    let limited = kernel.status_items(&StatusFilter {
        limit: Some(1),
        ..Default::default()
    });
    assert_eq!(limited.len(), 1);

    // Explicit single-ID delete removes disk file safely
    let dummy_target = save_dir.join("alpha_archive.zip");
    std::fs::write(&dummy_target, b"dummy").expect("write dummy file");
    assert!(dummy_target.exists());
    assert_eq!(
        kernel
            .apply_action("delete", unique_prefix, None)
            .expect("delete single item")
            .affected,
        1
    );
    assert!(!dummy_target.exists(), "deleted file must be unlinked");
    assert_eq!(kernel.snapshot().total_count, 2);

    // Toggle integration, speed limit, and BridgeStatusReply 22-key parity
    let new_enabled = kernel.toggle_integration().expect("toggle integration");
    assert!(!new_enabled);
    kernel
        .dispatch(EngineCommand::SetGlobalSpeedLimit {
            enabled: true,
            limit_kbps: 2048,
        })
        .expect("set global speed limit");
    let snap2 = kernel.snapshot();
    assert!(!snap2.browser_integration_enabled);
    assert!(snap2.speed_limit_enabled);
    assert_eq!(snap2.speed_limit_kbps, 2048);

    // Check 22 camelCase keys vs tests/fixtures/v1_2_4_compat/wire/bridge_ping_golden.json
    let golden_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/v1_2_4_compat/wire/bridge_ping_golden.json");
    let golden_raw = std::fs::read_to_string(&golden_path).expect("read bridge_ping_golden.json");
    let golden_obj: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&golden_raw).expect("parse golden");
    let golden_keys: BTreeSet<String> = golden_obj.keys().cloned().collect();

    let reply = kernel.build_bridge_status_reply("MHS Download Manager Bridge Ready");
    let reply_val = serde_json::to_value(&reply).expect("serialize BridgeStatusReply");
    let reply_keys: BTreeSet<String> = reply_val
        .as_object()
        .expect("JSON object")
        .keys()
        .cloned()
        .collect();
    assert_eq!(
        reply_keys, golden_keys,
        "BridgeStatusReply must match all 22 camelCase keys"
    );
    assert!(!reply.integration_enabled);

    // Blocked saveDir (e.g. Windows\System32 & UNC) sanitized to category default folder
    let blocked_item = kernel
        .add_capture(AddDownloadRequest {
            url: "https://example.com/safe.zip".into(),
            save_directory: Some(r"C:\Windows\System32".into()),
            start_immediately: false,
            ..Default::default()
        })
        .expect("add with blocked saveDir falls back safely");
    assert!(
        !blocked_item
            .save_directory
            .to_ascii_lowercase()
            .contains("system32")
    );

    // Batch capture filters invalid schemes while adding valid links
    let batch = kernel
        .add_batch(BatchCaptureRequest {
            page_url: "https://example.com/page".into(),
            page_title: "Test".into(),
            cookies: "a=b".into(),
            user_agent: "TestUA".into(),
            links: vec![
                BatchLinkEntry {
                    url: "https://example.com/one.zip".into(),
                    text: "One".into(),
                    file_type: "zip".into(),
                    referer: "https://example.com".into(),
                },
                BatchLinkEntry {
                    url: "javascript:alert(1)".into(),
                    text: "Evil".into(),
                    file_type: "".into(),
                    referer: "".into(),
                },
            ],
            start_immediately: false,
            incognito: false,
            save_directory: None,
        })
        .expect("add_batch");
    assert_eq!(batch.len(), 1);

    // Debounced persistence + immediate flush on shutdown_cleanly
    kernel
        .shutdown_cleanly_async()
        .await
        .expect("shutdown cleanly");
    assert!(kernel.snapshot().shutting_down);

    let reloaded = store.load_downloads().expect("reload persisted downloads");
    // Item 2 was incognito (keep_private_downloads == false by default), so omitted from disk!
    // Remaining persisted items: item3 (gamma_video.mp4), blocked_item (safe.zip), batch (one.zip)
    assert_eq!(reloaded.len(), 3);
}

#[tokio::test]
async fn kernel_rejects_ambiguous_prefix_and_persists_queue_and_debounce() {
    let tmp = TempDir::new().expect("temp dir");
    let store = make_test_store(&tmp);
    let save_dir = tmp.path().join("dl");
    std::fs::create_dir_all(&save_dir).expect("mkdir dl");

    let item_a = DownloadItem {
        id: "aabbccdd111111111111111111111111".into(),
        url: "https://example.com/a.bin".into(),
        file_name: "a.bin".into(),
        save_directory: save_dir.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let item_b = DownloadItem {
        id: "aabbccdd222222222222222222222222".into(),
        url: "https://example.com/b.bin".into(),
        file_name: "b.bin".into(),
        save_directory: save_dir.to_string_lossy().into_owned(),
        ..Default::default()
    };
    store
        .save_downloads(&[item_a, item_b], false)
        .expect("seed downloads");

    let kernel = AppKernel::with_store(store.clone(), LoopbackPolicy::AllowLoopbackLiteral)
        .expect("kernel init");

    // Ambiguous 8-char prefix matching 2 items must fail closed
    assert!(
        kernel.resolve_item_ids("aabbccdd", true).is_err(),
        "ambiguous 8-char prefix matching 2 items must fail closed"
    );
    assert!(
        kernel.pause("aabbccdd").is_err(),
        "pause with ambiguous prefix must fail closed"
    );

    // 9-char disambiguated prefix succeeds
    let resolved_unique = kernel
        .resolve_item_ids("aabbccdd1", false)
        .expect("disambiguated 9-char prefix");
    assert_eq!(
        resolved_unique,
        vec!["aabbccdd111111111111111111111111".to_string()]
    );

    // Queue start/stop updates snapshot queue summary
    kernel
        .start_queue("Main Download Queue")
        .expect("start queue");
    kernel
        .stop_queue("Main Download Queue")
        .expect("stop queue");
    let snap = kernel.snapshot();
    assert!(
        snap.queues
            .iter()
            .any(|q| q.queue_name == "Main Download Queue" && !q.is_running)
    );

    // Add item and verify debounced save writes to disk within ~600ms without explicit shutdown
    let _added = kernel
        .add_capture(AddDownloadRequest {
            url: "https://example.com/debounced.zip".into(),
            save_directory: Some(save_dir.to_string_lossy().into_owned()),
            start_immediately: false,
            ..Default::default()
        })
        .expect("add debounced");

    tokio::time::sleep(Duration::from_millis(650)).await;
    let reloaded = store.load_downloads().expect("debounced load");
    assert_eq!(reloaded.len(), 3);

    kernel.shutdown_cleanly().expect("sync shutdown cleanly");
}

#[tokio::test]
async fn kernel_snapshot_bus_coalesces_at_max_60hz_and_live_http_transfer_completes() {
    let tmp = TempDir::new().expect("temp dir");
    let store = make_test_store(&tmp);
    let kernel = AppKernel::with_store(store.clone(), LoopbackPolicy::AllowLoopbackLiteral)
        .expect("kernel init");

    // 1. Verify 60 Hz coalescing (>= 16 ms interval)
    let start_gen = kernel.snapshot().generation;
    let burst_start = Instant::now();
    for _ in 0..50 {
        kernel.publish_snapshot_coalesced();
    }
    let gen_after_burst = kernel.snapshot().generation;
    // In a sub-16ms burst, at most 1 leading publish occurs immediately
    assert!(
        gen_after_burst - start_gen <= 2,
        "burst published too many snapshots immediately: {}",
        gen_after_burst - start_gen
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    let gen_after_trailing = kernel.snapshot().generation;
    assert!(gen_after_trailing >= gen_after_burst);
    let _ = burst_start;

    // 2. Verify live HTTP download task wired through DynamicSegmentEngine + PostProcessor + QueueScheduler
    let payload: Vec<u8> = (0..131_072u32).map(|i| (i % 251) as u8).collect();
    let payload_arc = Arc::new(payload.clone());

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock http");
    let addr = listener.local_addr().expect("local addr");
    let srv_handle = tokio::spawn(async move {
        for _ in 0..8 {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let data = payload_arc.clone();
            tokio::spawn(async move {
                let mut req_buf = [0u8; 4096];
                let n = sock.read(&mut req_buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req_str = String::from_utf8_lossy(&req_buf[..n]);
                let is_head = req_str.starts_with("HEAD ");
                let resp_hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: none\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                    data.len()
                );
                let _ = sock.write_all(resp_hdr.as_bytes()).await;
                if !is_head {
                    let _ = sock.write_all(&data).await;
                }
                let _ = sock.shutdown().await;
            });
        }
    });

    let dl_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&dl_dir).expect("mkdir downloads");

    let mut ev_rx = kernel.subscribe_events();
    let added = kernel
        .add_capture(AddDownloadRequest {
            url: format!("http://127.0.0.1:{}/test_payload.bin", addr.port()),
            save_directory: Some(dl_dir.to_string_lossy().into_owned()),
            file_name: Some("test_payload.bin".into()),
            start_immediately: true,
            ..Default::default()
        })
        .expect("start live download");

    let mut completed = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(200), ev_rx.recv()).await {
            match ev {
                UiEvent::DownloadCompleted { id, .. } if id == added.id => {
                    completed = true;
                    break;
                }
                UiEvent::DownloadFailed { id, error, .. } if id == added.id => {
                    panic!("live download failed unexpectedly: {error}");
                }
                _ => {}
            }
        }
    }
    assert!(completed, "live download did not emit DownloadCompleted");

    let final_path = dl_dir.join("test_payload.bin");
    let got_bytes = std::fs::read(&final_path).expect("read downloaded file");
    assert_eq!(got_bytes, payload);

    let snap = kernel.snapshot();
    assert_eq!(snap.active_count, 0);
    assert_eq!(snap.completed_count, 1);

    srv_handle.abort();
    kernel.shutdown_cleanly_async().await.expect("shutdown");
}

#[tokio::test]
async fn kernel_security_savedir_status_wire_schema_config_theme_and_forget_sign_ins() {
    let tmp = TempDir::new().expect("temp dir");
    let store = make_test_store(&tmp);
    let kernel = AppKernel::with_store(store.clone(), LoopbackPolicy::AllowLoopbackLiteral)
        .expect("kernel init");

    // Verify wakeup hook receives monotonically increasing snapshot generations
    let last_hook_gen = Arc::new(AtomicU64::new(0));
    let hook_clone = last_hook_gen.clone();
    kernel.set_snapshot_wakeup_hook(Some(Arc::new(move |gen_id| {
        hook_clone.store(gen_id, Ordering::Release);
    })));

    // Safe saveDir sanitization (SEC-04): rejects C:\PROGRA~1, System32, UNC, drive root, AppData
    assert_eq!(
        normalize_safe_capture_save_directory(r"C:\PROGRA~1\Test", store.base_dir()),
        None
    );
    assert_eq!(
        normalize_safe_capture_save_directory(r"C:\Windows\System32", store.base_dir()),
        None
    );
    assert_eq!(
        normalize_safe_capture_save_directory(r"\\attacker-nas\share\drop", store.base_dir()),
        None
    );
    assert_eq!(
        normalize_safe_capture_save_directory(r"C:\", store.base_dir()),
        None
    );
    assert_eq!(
        normalize_safe_capture_save_directory(
            &store.base_dir().to_string_lossy(),
            store.base_dir()
        ),
        None
    );
    let custom_dl = tmp.path().join("custom_dl");
    std::fs::create_dir_all(&custom_dl).expect("mkdir custom_dl");
    assert!(
        normalize_safe_capture_save_directory(&custom_dl.to_string_lossy(), store.base_dir())
            .is_some()
    );

    // Add item with cookies + auth password (verifies SecretString sealing & reload)
    let out = kernel
        .dispatch(EngineCommand::add_download(AddDownloadRequest {
            url: "https://example.com/secret_file.zip".into(),
            save_directory: Some(custom_dl.to_string_lossy().into_owned()),
            cookies: Some("session=abc123".into()),
            auth_user: Some("alice".into()),
            auth_password: Some("hunter2".into()),
            start_immediately: false,
            ..Default::default()
        }))
        .expect("dispatch AddDownload");
    assert!(matches!(out, CommandOutcome::Added(_)));
    assert!(last_hook_gen.load(Ordering::Acquire) > 0);

    // Verify StatusItemView JSON keys & string `status` field match Bridge /shihab/api/status
    let status_rows = kernel.status_items(&StatusFilter::default());
    assert_eq!(status_rows.len(), 1);
    let row_json = serde_json::to_value(&status_rows[0]).expect("serialize StatusItemView");
    let obj = row_json.as_object().expect("status JSON object");
    for expected_key in [
        "id",
        "fileName",
        "status",
        "percent",
        "totalBytes",
        "downloadedBytes",
        "speedBps",
        "checksumStatus",
        "url",
        "uploadedBytes",
        "uploadSpeedBps",
        "activePeers",
        "listenPort",
        "category",
        "queue",
        "saveDir",
        "private",
        "freeSpaceBytes",
    ] {
        assert!(obj.contains_key(expected_key), "missing key {expected_key}");
    }
    assert_eq!(obj["status"].as_str(), Some("Queued"));

    // UpdateConfig switches active_theme & persists
    let mut updated_cfg: AppConfig = (*kernel.config_snapshot()).clone();
    updated_cfg.theme_name = "Midnight Nord".to_string();
    updated_cfg.ui_scale_percent = 125;
    updated_cfg.proxy_user = "proxyuser".to_string();
    updated_cfg.proxy_password = SecretString::new_plain("proxypass".to_string());
    updated_cfg.remote_pairing_code = "12345678".to_string();
    updated_cfg.remote_pairing_expires_utc = "2026-12-31T23:59:59Z".to_string();
    kernel
        .dispatch(EngineCommand::update_config(updated_cfg))
        .expect("update_config");
    assert_eq!(kernel.snapshot().active_theme_name, "Midnight Nord");
    assert_eq!(kernel.snapshot().ui_scale_percent, 125);
    assert_eq!(kernel.active_theme().name, "Midnight Nord");

    // ShowMainWindow / OpenUpdater / TriggerUpdateCheck emit expected UiEvents
    let mut ev_rx = kernel.subscribe_events();
    kernel
        .dispatch(EngineCommand::ShowMainWindow)
        .expect("ShowMainWindow");
    kernel
        .dispatch(EngineCommand::OpenUpdater)
        .expect("OpenUpdater");
    kernel
        .dispatch(EngineCommand::TriggerUpdateCheck)
        .expect("TriggerUpdateCheck");
    let mut seen_show = false;
    let mut seen_upd = false;
    let mut seen_check = false;
    while let Ok(ev) = ev_rx.try_recv() {
        match ev {
            UiEvent::ShowMainWindowRequested => seen_show = true,
            UiEvent::OpenUpdaterRequested => seen_upd = true,
            UiEvent::UpdateCheckRequested => seen_check = true,
            _ => {}
        }
    }
    assert!(seen_show && seen_upd && seen_check);

    // Verify 60 Hz coalescing rate over a 100ms continuous burst (strictly <= 8 publishes)
    let before_burst = kernel.snapshot().generation;
    let end_at = Instant::now() + Duration::from_millis(100);
    while Instant::now() < end_at {
        kernel.publish_snapshot_coalesced();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    tokio::time::sleep(Duration::from_millis(25)).await;
    let after_burst = kernel.snapshot().generation;
    let emitted = after_burst - before_burst;
    assert!(
        emitted <= 8,
        "coalesced 60 Hz burst emitted too frequently in 100ms: {emitted}"
    );

    // forget_all_sign_ins purges credentials and rotates bridge.token
    let old_token = store
        .load_or_create_bridge_token()
        .expect("old bridge token");
    kernel.forget_all_sign_ins().expect("forget_all_sign_ins");
    let new_token = store
        .load_or_create_bridge_token()
        .expect("new bridge token");
    assert_ne!(old_token, new_token);

    let live_cleared_cfg = kernel.config_snapshot();
    assert!(live_cleared_cfg.remote_pairing_code.is_empty());
    assert!(live_cleared_cfg.remote_pairing_expires_utc.is_empty());
    let raw_cfg_json: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(store.config_path()).expect("read persisted shihab_config.json"),
    )
    .expect("parse shihab_config.json");
    assert_eq!(raw_cfg_json["ShihabRemotePairingCode"], "");
    assert_eq!(raw_cfg_json["ShihabRemotePairingExpiresUtc"], "");

    let reloaded_cfg = store.load_config().expect("reload cfg");
    assert!(reloaded_cfg.proxy_user.is_empty());
    assert!(reloaded_cfg.proxy_password.is_empty());
    assert_ne!(reloaded_cfg.remote_pairing_code, "12345678");
    assert_ne!(
        reloaded_cfg.remote_pairing_expires_utc,
        "2026-12-31T23:59:59Z"
    );

    let reloaded_items = store.load_downloads().expect("reload items");
    assert_eq!(reloaded_items.len(), 1);
    assert!(reloaded_items[0].cookies.is_empty());
    assert!(reloaded_items[0].auth_password.is_empty());

    kernel
        .dispatch(EngineCommand::Shutdown)
        .expect("dispatch Shutdown");
    assert!(kernel.snapshot().shutting_down);
}

#[tokio::test]
async fn round1_remove_delete_file_confines_part_path_and_blocks_reparse_and_unc() {
    let tmp = TempDir::new().expect("temp dir");
    let store = make_test_store(&tmp);
    let dl_dir = tmp.path().join("dl");
    let sibling_dir = tmp.path().join("dl_evil");
    let junc_target = tmp.path().join("junc_target");
    std::fs::create_dir_all(dl_dir.join("sub")).expect("mkdir dl/sub");
    std::fs::create_dir_all(&sibling_dir).expect("mkdir dl_evil");
    std::fs::create_dir_all(&junc_target).expect("mkdir junc_target");

    let outside_abs = tmp.path().join("outside_secret.txt");
    let outside_trav = tmp.path().join("outside_traversal.txt");
    let sibling_file = sibling_dir.join("sibling.part");
    let junc_victim = junc_target.join("victim.part");
    let unc_victim_guard = tmp.path().join("unc_unrelated.txt");
    std::fs::write(&outside_abs, b"keep-abs").expect("write outside_abs");
    std::fs::write(&outside_trav, b"keep-trav").expect("write outside_trav");
    std::fs::write(&sibling_file, b"keep-sibling").expect("write sibling");
    std::fs::write(&junc_victim, b"keep-junc").expect("write junc_victim");
    std::fs::write(&unc_victim_guard, b"keep-unc").expect("write unc_victim_guard");

    // Create directory junction `dl/junc -> junc_target` if NTFS permits.
    let junc_path = dl_dir.join("junc");
    let mklink_ok = std::process::Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &junc_path.to_string_lossy(),
            &junc_target.to_string_lossy(),
        ])
        .output()
        .is_ok_and(|o| o.status.success());

    let legit_final = dl_dir.join("legit.bin");
    let legit_part_abs = dl_dir.join("legit.bin.mhs.part");
    let legit_part_rel = dl_dir.join("sub").join("rel_legit.mhs.part");
    std::fs::write(&legit_final, b"delete-final").expect("write legit_final");
    std::fs::write(&legit_part_abs, b"delete-part-abs").expect("write legit_part_abs");
    std::fs::write(&legit_part_rel, b"delete-part-rel").expect("write legit_part_rel");

    let items = vec![
        DownloadItem {
            id: "11111111111111111111111111111111".into(),
            url: "https://example.com/1.bin".into(),
            file_name: "nope1.bin".into(),
            save_directory: dl_dir.to_string_lossy().into_owned(),
            part_file_path: outside_abs.to_string_lossy().into_owned(),
            ..Default::default()
        },
        DownloadItem {
            id: "22222222222222222222222222222222".into(),
            url: "https://example.com/2.bin".into(),
            file_name: "nope2.bin".into(),
            save_directory: dl_dir.to_string_lossy().into_owned(),
            part_file_path: r"..\outside_traversal.txt".into(),
            ..Default::default()
        },
        DownloadItem {
            id: "33333333333333333333333333333333".into(),
            url: "https://example.com/3.bin".into(),
            file_name: "nope3.bin".into(),
            save_directory: dl_dir.to_string_lossy().into_owned(),
            part_file_path: sibling_file.to_string_lossy().into_owned(),
            ..Default::default()
        },
        DownloadItem {
            id: "44444444444444444444444444444444".into(),
            url: "https://example.com/4.bin".into(),
            file_name: "nope4.bin".into(),
            save_directory: dl_dir.to_string_lossy().into_owned(),
            part_file_path: r"\\127.0.0.1\c$\outside.part".into(),
            ..Default::default()
        },
        DownloadItem {
            id: "55555555555555555555555555555555".into(),
            url: "https://example.com/5.bin".into(),
            file_name: "nope5.bin".into(),
            save_directory: r"\\127.0.0.1\c$\dl".into(),
            part_file_path: r"\\127.0.0.1\c$\dl\file.part".into(),
            ..Default::default()
        },
        DownloadItem {
            id: "66666666666666666666666666666666".into(),
            url: "https://example.com/6.bin".into(),
            file_name: "nope6.bin".into(),
            save_directory: dl_dir.to_string_lossy().into_owned(),
            part_file_path: junc_path.join("victim.part").to_string_lossy().into_owned(),
            ..Default::default()
        },
        DownloadItem {
            id: "77777777777777777777777777777777".into(),
            url: "https://example.com/7.bin".into(),
            file_name: "legit.bin".into(),
            save_directory: dl_dir.to_string_lossy().into_owned(),
            part_file_path: legit_part_abs.to_string_lossy().into_owned(),
            ..Default::default()
        },
        DownloadItem {
            id: "88888888888888888888888888888888".into(),
            url: "https://example.com/8.bin".into(),
            file_name: "missing_rel.bin".into(),
            save_directory: dl_dir.to_string_lossy().into_owned(),
            part_file_path: r"sub\rel_legit.mhs.part".into(),
            ..Default::default()
        },
    ];
    store.save_downloads(&items, false).expect("seed items");

    let kernel =
        AppKernel::with_store(store, LoopbackPolicy::AllowLoopbackLiteral).expect("kernel init");

    for id in [
        "11111111111111111111111111111111",
        "22222222222222222222222222222222",
        "33333333333333333333333333333333",
        "44444444444444444444444444444444",
        "55555555555555555555555555555555",
        "66666666666666666666666666666666",
        "77777777777777777777777777777777",
        "88888888888888888888888888888888",
    ] {
        assert_eq!(kernel.remove(id, true).expect("remove item"), 1);
    }

    assert!(
        outside_abs.exists(),
        "outside absolute part_file_path deleted"
    );
    assert!(outside_trav.exists(), "traversal part_file_path deleted");
    assert!(sibling_file.exists(), "sibling-prefix path deleted");
    assert!(unc_victim_guard.exists());
    if mklink_ok {
        assert!(
            junc_victim.exists(),
            "junction target victim.part must NOT be deleted"
        );
    }
    assert!(!legit_final.exists(), "in-dir final file should be deleted");
    assert!(
        !legit_part_abs.exists(),
        "in-dir abs part should be deleted"
    );
    assert!(
        !legit_part_rel.exists(),
        "in-dir rel part should be deleted"
    );

    kernel.shutdown_cleanly_async().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn round1_concurrent_resume_snapshot_scheduler_and_shutdown_no_deadlock() {
    let tmp = TempDir::new().expect("temp dir");
    let store = make_test_store(&tmp);
    let dl_dir = tmp.path().join("dl");
    std::fs::create_dir_all(&dl_dir).expect("mkdir dl");

    let mut seeded = Vec::new();
    for idx in 0..8usize {
        let mut it = DownloadItem {
            id: format!("{idx:032x}"),
            url: format!("http://127.0.0.1:1/unreachable_{idx}.bin"),
            file_name: format!("file_{idx}.bin"),
            save_directory: dl_dir.to_string_lossy().into_owned(),
            queue_name: "Main Download Queue".into(),
            ..Default::default()
        };
        it.set_status(DownloadStatus::Paused, "Paused");
        seeded.push(it);
    }
    store.save_downloads(&seeded, false).expect("seed");

    let kernel =
        AppKernel::with_store(store, LoopbackPolicy::AllowLoopbackLiteral).expect("kernel init");

    let k1 = Arc::clone(&kernel);
    let t_resume = std::thread::spawn(move || {
        for round in 0..25usize {
            let id = format!("{:032x}", round % 8);
            let _ = k1.resume(&id);
            let _ = k1.pause(&id);
        }
    });

    let k2 = Arc::clone(&kernel);
    let t_snap = std::thread::spawn(move || {
        for _ in 0..40 {
            let _ = k2.publish_snapshot_immediate();
            let _ = k2.status_items(&StatusFilter::default());
        }
    });

    let k3 = Arc::clone(&kernel);
    let t_sched = std::thread::spawn(move || {
        for _ in 0..25 {
            k3.tick_scheduler();
            let _ = k3.start_queue("Main Download Queue");
            let _ = k3.stop_queue("Main Download Queue");
        }
    });

    let join_fut = tokio::task::spawn_blocking(move || {
        t_resume.join().expect("t_resume panicked");
        t_snap.join().expect("t_snap panicked");
        t_sched.join().expect("t_sched panicked");
    });

    tokio::time::timeout(Duration::from_secs(5), join_fut)
        .await
        .expect("timed out — potential lock-order deadlock")
        .expect("join blocking");

    tokio::time::timeout(Duration::from_secs(5), kernel.shutdown_cleanly_async())
        .await
        .expect("shutdown timed out")
        .expect("shutdown cleanly");
    assert!(kernel.snapshot().shutting_down);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn round1_concurrent_config_rmw_preserves_all_mutations_in_memory_and_disk() {
    for round in 0..10i32 {
        let tmp = TempDir::new().expect("temp dir");
        let store = make_test_store(&tmp);
        let kernel = AppKernel::with_store(store.clone(), LoopbackPolicy::AllowLoopbackLiteral)
            .expect("kernel init");

        let expected_limit = 4000 + round;
        let barrier = Arc::new(std::sync::Barrier::new(2));

        let k_a = Arc::clone(&kernel);
        let b_a = Arc::clone(&barrier);
        let t_a = std::thread::spawn(move || {
            b_a.wait();
            k_a.toggle_integration().expect("toggle_integration")
        });

        let k_b = Arc::clone(&kernel);
        let b_b = Arc::clone(&barrier);
        let t_b = std::thread::spawn(move || {
            b_b.wait();
            k_b.set_global_speed_limit(true, expected_limit)
                .expect("set_global_speed_limit");
        });

        let new_enabled = t_a.join().expect("t_a");
        t_b.join().expect("t_b");
        assert!(!new_enabled);

        let mem_cfg = kernel.config_snapshot();
        assert!(
            !mem_cfg.browser_integration_enabled,
            "round {round}: integration toggle lost in memory"
        );
        assert!(
            mem_cfg.global_speed_limiter_enabled,
            "round {round}: speed limiter flag lost in memory"
        );
        assert_eq!(
            mem_cfg.global_speed_limit_kb, expected_limit,
            "round {round}: speed limit lost in memory"
        );

        let disk_cfg = store.load_config().expect("reload config");
        assert_eq!(
            disk_cfg.browser_integration_enabled, mem_cfg.browser_integration_enabled,
            "round {round}: disk integration state drifted from memory"
        );
        assert_eq!(
            disk_cfg.global_speed_limiter_enabled, mem_cfg.global_speed_limiter_enabled,
            "round {round}: disk limiter flag drifted from memory"
        );
        assert_eq!(
            disk_cfg.global_speed_limit_kb, mem_cfg.global_speed_limit_kb,
            "round {round}: disk speed limit drifted from memory"
        );

        kernel.shutdown_cleanly_async().await.expect("shutdown");
    }
}

#[test]
fn round1_snapshot_bus_epoch_guard_rejects_out_of_order_commits() {
    let bus = SnapshotBus::new(UiSnapshot::default());
    let epoch1 = bus.advance_state_epoch();
    let epoch2 = bus.advance_state_epoch();
    assert_eq!(epoch1, 1);
    assert_eq!(epoch2, 2);

    let stale_snap = UiSnapshot {
        active_theme_name: "StaleEpoch1".into(),
        paused_count: 99,
        ..Default::default()
    };
    let newer_snap = UiSnapshot {
        active_theme_name: "FreshEpoch2".into(),
        completed_count: 7,
        ..Default::default()
    };

    let hook_gens = Arc::new(std::sync::Mutex::new(Vec::new()));
    let hook_clone = Arc::clone(&hook_gens);
    bus.set_wakeup_hook(Some(Arc::new(move |gen_id| {
        hook_clone.lock().unwrap().push(gen_id);
    })));

    let gen2 = bus
        .publish_at_epoch(newer_snap, epoch2)
        .expect("newer epoch commits");
    assert_eq!(bus.committed_state_epoch(), epoch2);

    // Out-of-order commit from earlier epoch MUST be rejected without mutating ArcSwap or firing hooks.
    assert_eq!(bus.publish_at_epoch(stale_snap, epoch1), None);

    let current = bus.load();
    assert_eq!(current.generation, gen2);
    assert_eq!(current.active_theme_name, "FreshEpoch2");
    assert_eq!(current.completed_count, 7);
    assert_eq!(current.paused_count, 0);
    assert_eq!(bus.committed_state_epoch(), epoch2);
    assert_eq!(*hook_gens.lock().unwrap(), vec![gen2]);
}

#[tokio::test]
async fn round1_superseded_cancelled_transfer_cannot_overwrite_resumed_run() {
    let tmp = TempDir::new().expect("temp dir");
    let store = make_test_store(&tmp);
    let kernel =
        AppKernel::with_store(store, LoopbackPolicy::AllowLoopbackLiteral).expect("kernel init");

    let payload: Vec<u8> = (0..65_536u32).map(|i| (i % 199) as u8).collect();
    let payload_arc = Arc::new(payload.clone());
    let conn_counter = Arc::new(AtomicU64::new(0));

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock http");
    let addr = listener.local_addr().expect("local addr");
    let srv = tokio::spawn({
        let payload_arc = Arc::clone(&payload_arc);
        let conn_counter = Arc::clone(&conn_counter);
        async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let conn_no = conn_counter.fetch_add(1, Ordering::AcqRel) + 1;
                let data = Arc::clone(&payload_arc);
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 4096];
                    let n = sock.read(&mut req_buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req_str = String::from_utf8_lossy(&req_buf[..n]);
                    let is_head = req_str.starts_with("HEAD ");
                    if conn_no == 1 {
                        // Delay first run slightly so pause/resume supersedes it mid-flight.
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: none\r\nConnection: close\r\n\r\n",
                        data.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    if !is_head {
                        let _ = sock.write_all(&data).await;
                    }
                    let _ = sock.shutdown().await;
                });
            }
        }
    });

    let dl_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&dl_dir).expect("mkdir downloads");

    let mut ev_rx = kernel.subscribe_events();
    let added = kernel
        .add_capture(AddDownloadRequest {
            url: format!("http://127.0.0.1:{}/supersede.bin", addr.port()),
            save_directory: Some(dl_dir.to_string_lossy().into_owned()),
            file_name: Some("supersede.bin".into()),
            start_immediately: true,
            ..Default::default()
        })
        .expect("add capture");

    tokio::time::sleep(Duration::from_millis(40)).await;
    kernel.pause(&added.id).expect("pause initial run");
    kernel.resume(&added.id).expect("resume newer run");

    let mut completed = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(Ok(UiEvent::DownloadCompleted { id, .. })) =
            tokio::time::timeout(Duration::from_millis(200), ev_rx.recv()).await
            && id == added.id
        {
            completed = true;
            break;
        }
    }
    assert!(completed, "resumed run must complete");

    // Wait beyond the delayed cancelled connection so any stale teardown would have fired.
    tokio::time::sleep(Duration::from_millis(350)).await;

    let item = kernel
        .items_snapshot()
        .into_iter()
        .find(|i| i.id == added.id)
        .expect("item present");
    assert_eq!(item.status(), DownloadStatus::Completed);
    assert_eq!(
        std::fs::read(dl_dir.join("supersede.bin")).expect("read completed file"),
        payload
    );

    srv.abort();
    kernel.shutdown_cleanly_async().await.expect("shutdown");
}

#[tokio::test]
async fn phase5_kernel_rss_polling_torrent_facades_and_ytdlp_wiring() {
    use mhs_app::{create_torrent_blocking, inspect_torrent_target_blocking};
    use mhs_core::models::RssFeedConfig;

    let tmp = TempDir::new().expect("temp dir");
    let store = make_test_store(&tmp);

    // 1. Seed a local RSS mock HTTP feed that transitions from backlog -> 1 new episode.
    let rss_xml_initial = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel><title>Test Feed</title>
<item><title>Alpha S01E01</title><guid>ep1</guid><link>https://rss.example.invalid/alpha_s01e01.zip</link></item>
</channel></rss>"#;
    let rss_xml_updated = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel><title>Test Feed</title>
<item><title>Alpha S01E01</title><guid>ep1</guid><link>https://rss.example.invalid/alpha_s01e01.zip</link></item>
<item><title>Alpha S01E02</title><guid>ep2</guid><link>https://rss.example.invalid/alpha_s01e02.zip</link></item>
</channel></rss>"#;

    let body_state = Arc::new(std::sync::Mutex::new(rss_xml_initial.to_string()));
    let body_srv = body_state.clone();
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind rss mock");
    let port = listener.local_addr().expect("rss addr").port();
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let xml = body_srv.lock().unwrap().clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    xml.len(),
                    xml
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });

    let dl_dir = tmp.path().join("rss_dl");
    std::fs::create_dir_all(&dl_dir).expect("mkdir rss_dl");

    let mut cfg = store.load_config().expect("load cfg");
    cfg.rss_feeds.push(RssFeedConfig {
        feed_id: "feed-phase5".to_string(),
        title: "RSS Feed".to_string(),
        feed_url: format!("http://127.0.0.1:{port}/rss.xml"),
        filter_pattern: "*Alpha*".to_string(),
        save_directory: dl_dir.to_string_lossy().into_owned(),
        category_name: "General".to_string(),
        auto_download: true,
        check_interval_minutes: 5,
        ..Default::default()
    });
    store.save_config(&cfg).expect("save rss cfg");

    let kernel =
        AppKernel::with_store(store.clone(), LoopbackPolicy::AllowLoopbackLiteral).expect("kernel");

    // First poll seeds backlog cleanly without downloading historical items.
    assert_eq!(kernel.poll_rss_feeds_once().await.expect("poll 1"), 0);
    assert!(kernel.config_snapshot().rss_feeds[0].initial_backlog_seeded);

    // Clear last_checked and serve new episode -> second poll enqueues `ep2` cleanly.
    *body_state.lock().unwrap() = rss_xml_updated.to_string();
    kernel
        .modify_config(|c| {
            c.rss_feeds[0].last_checked.clear();
        })
        .expect("reset last_checked");
    assert_eq!(kernel.poll_rss_feeds_once().await.expect("poll 2"), 1);
    let items = kernel.items_snapshot();
    assert_eq!(items.len(), 1);
    assert!(items[0].url.contains("alpha_s01e02.zip"));

    // 2. Real InnerTube input validation wired on AppKernel.
    let bad_yt = kernel.resolve_youtube_streams("short", "", false).await;
    assert!(!bad_yt.ok);
    assert!(bad_yt.error.contains("Invalid"));

    // 3. Real mhs-torrent creator + inspector facades (including magnet:? URIs).
    let tor_src = tmp.path().join("pkg");
    std::fs::create_dir_all(&tor_src).expect("mkdir pkg");
    std::fs::write(tor_src.join("sample.dat"), b"phase5-torrent-payload").expect("write sample");
    let tor_out = tmp.path().join("pkg.torrent");
    let created = create_torrent_blocking(
        tor_src.to_str().unwrap(),
        tor_out.to_str().unwrap(),
        &kernel.config_snapshot(),
    )
    .expect("create torrent");
    assert_eq!(PathBuf::from(&created), tor_out);

    let inspected = inspect_torrent_target_blocking(&kernel.config_snapshot(), &created)
        .expect("inspect local .torrent");
    assert_eq!(inspected.name, "pkg");
    assert_eq!(inspected.files.len(), 1);

    let mag_info = inspect_torrent_target_blocking(
        &kernel.config_snapshot(),
        "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Fedora",
    )
    .expect("inspect magnet");
    assert_eq!(mag_info.name, "Fedora");
    assert_eq!(
        mag_info.info_hash_hex,
        "0123456789abcdef0123456789abcdef01234567"
    );

    // 4. Queuing a ytdlp job without yt-dlp.exe installed fails via real MediaHelpersManager (not Phase 4 stub).
    let mut ev_rx = kernel.subscribe_events();
    let yt_row = kernel
        .add_capture(AddDownloadRequest {
            url: "https://example.com/watch?v=dQw4w9WgXcQ".into(),
            save_directory: Some(dl_dir.to_string_lossy().into_owned()),
            kind: Some("ytdlp".into()),
            start_immediately: true,
            ..Default::default()
        })
        .expect("queue ytdlp job");

    let mut saw_real_helper_err = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(Ok(UiEvent::DownloadFailed { id, error, .. })) =
            tokio::time::timeout(Duration::from_millis(200), ev_rx.recv()).await
            && id == yt_row.id
        {
            assert!(
                !error.contains("unavailable in this build phase"),
                "unexpected Phase 4 stub: {error}"
            );
            saw_real_helper_err = true;
            break;
        }
    }
    assert!(
        saw_real_helper_err,
        "ytdlp job should run MediaHelpersManager and report missing yt-dlp.exe"
    );

    srv.abort();
    kernel.shutdown_cleanly_async().await.expect("shutdown");
}

#[tokio::test]
async fn updater_launch_args_custom_dir_check_for_updates_status_and_safe_delete_parity() {
    use mhs_app::{
        InstallMode, UpdateInstallState, build_verified_update_launch_args_for_dir,
        build_verified_update_launch_args_with_stage, delete_item_files_safely,
    };

    // 1. Custom install-dir launch args parity for InstalledSetup (with/without stage) vs Portable
    let custom_dir = PathBuf::from(r"\\?\D:\Apps\My MHS");
    let stage_dir =
        PathBuf::from(r"\\?\C:\Users\Test\AppData\Local\ShihabMehediIDM\updates\stage_1234");
    let setup_args = build_verified_update_launch_args_for_dir(
        InstallMode::InstalledSetup,
        Some(&custom_dir),
        "2.0.0",
        4242,
    );
    assert!(setup_args.contains("/VERYSILENT"));
    assert!(setup_args.contains("/SUPPRESSMSGBOXES"));
    assert!(setup_args.contains("--shihab-updated-from 2.0.0"));
    assert!(setup_args.contains("--shihab-wait-pid 4242"));
    assert!(
        setup_args.contains("--shihab-install-dir \"D:\\Apps\\My MHS\""),
        "expected quoted stripped install-dir flag, got: {setup_args}"
    );
    assert!(!setup_args.contains("--shihab-cleanup-stage"));

    let setup_stage_args = build_verified_update_launch_args_with_stage(
        InstallMode::InstalledSetup,
        Some(&custom_dir),
        "2.2.0",
        4242,
        Some(&stage_dir),
    );
    assert!(
        setup_stage_args.contains(
            "--shihab-cleanup-stage C:\\Users\\Test\\AppData\\Local\\ShihabMehediIDM\\updates\\stage_1234"
        ),
        "expected stripped --shihab-cleanup-stage flag, got: {setup_stage_args}"
    );

    assert_eq!(
        build_verified_update_launch_args_for_dir(
            InstallMode::Portable,
            Some(&custom_dir),
            "2.0.0",
            4242,
        ),
        "--shihab-updated-from 2.0.0"
    );

    // 2. delete_item_files_safely deletes target & sibling .part under save_dir, blocks escapes
    let tmp = TempDir::new().expect("temp dir");
    let dl_dir = tmp.path().join("dl_safe");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let target_file = dl_dir.join("clip.bin");
    let part_file = dl_dir.join("clip.bin.mhs.part");
    let outside_part = tmp.path().join("outside_keep.part");
    std::fs::write(&target_file, b"payload").unwrap();
    std::fs::write(&part_file, b"part-data").unwrap();
    std::fs::write(&outside_part, b"keep-me").unwrap();

    let item = DownloadItem {
        file_name: "clip.bin".to_string(),
        save_directory: dl_dir.to_string_lossy().into_owned(),
        part_file_path: "clip.bin.mhs.part".to_string(),
        ..Default::default()
    };
    delete_item_files_safely(&item);
    assert!(!target_file.exists());
    assert!(!part_file.exists());

    let escape_item = DownloadItem {
        file_name: "clip.bin".to_string(),
        save_directory: dl_dir.to_string_lossy().into_owned(),
        part_file_path: outside_part.to_string_lossy().into_owned(),
        ..Default::default()
    };
    delete_item_files_safely(&escape_item);
    assert!(
        outside_part.exists(),
        "outside part_file_path must NEVER be deleted"
    );

    // 3. check_for_updates populates latest_update_result + UiSnapshot.update_status without touching external DNS
    let store = make_test_store(&tmp);
    let mut cfg = store.load_config().unwrap();
    // Fail fast locally without external network/DNS in both debug and release builds.
    cfg.update_api_override_url = "http://127.0.0.1:1/releases/latest".to_string();
    cfg.update_repo_slug = "invalid slug!".to_string();
    cfg.use_http_proxy = true;
    cfg.proxy_address = "127.0.0.1".to_string();
    cfg.proxy_port = 1;
    store.save_config(&cfg).unwrap();

    let kernel =
        AppKernel::with_store(store, LoopbackPolicy::AllowLoopbackLiteral).expect("kernel init");
    assert!(kernel.latest_update_result().is_none());
    let res = kernel
        .check_for_updates(true)
        .await
        .expect("check_for_updates completes");
    assert!(!res.ok);
    assert!(kernel.latest_update_result().is_some());
    let snap = kernel.snapshot();
    assert!(!snap.update_status.checking);
    assert!(snap.update_status.latest_result.is_some());
    assert!(
        snap.update_status.last_error.is_some()
            || matches!(
                snap.update_status.install_state,
                UpdateInstallState::Failed(_)
            )
    );
    kernel.shutdown_cleanly_async().await.expect("shutdown");
}

#[tokio::test]
async fn kernel_browser_capture_flow_dedup_progress_popup_and_url_probe() {
    let tmp = TempDir::new().expect("temp dir");
    let store = make_test_store(&tmp);
    let mut cfg = store.load_config().unwrap();
    cfg.show_start_download_dialog = true;
    cfg.show_download_progress_dialog = true;
    store.save_config(&cfg).unwrap();

    let kernel =
        AppKernel::with_store(store.clone(), LoopbackPolicy::AllowLoopbackLiteral).expect("kernel");
    let mut ev_rx = kernel.subscribe_events();

    // 1. Interactive browser capture emits CaptureDialogRequested WITHOUT adding/starting item
    let interactive_req = AddDownloadRequest {
        url: "https://cdn.example.com/videoplayback?itag=137&id=1".to_string(),
        file_name: Some("lecture.mp4".to_string()),
        referer: Some("https://www.youtube.com/watch?v=abc".to_string()),
        cookies: Some("SID=secret123".to_string()),
        user_agent: Some("ChromeTest/1.0".to_string()),
        origin: Some("https://www.youtube.com".to_string()),
        audio_url: Some("https://cdn.example.com/audioplayback?itag=140".to_string()),
        audio_size: Some(256_000),
        file_size: Some(2_048_000),
        quality_label: Some("1080p".to_string()),
        tab_title: Some("Rust Con Talk".to_string()),
        tab_id: 42,
        start_immediately: true,
        silent_mode: false,
        ..Default::default()
    };
    let res1 = kernel
        .request_browser_capture(interactive_req.clone())
        .expect("interactive request ok");
    assert_eq!(
        res1, None,
        "interactive dialog request must not start immediately"
    );
    assert!(kernel.snapshot().items.is_empty());

    let mut saw_capture_dialog = false;
    while let Ok(ev) = ev_rx.try_recv() {
        if let UiEvent::CaptureDialogRequested(captured) = ev {
            assert_eq!(captured.url, interactive_req.url);
            assert_eq!(captured.audio_url, interactive_req.audio_url);
            assert_eq!(captured.audio_size, Some(256_000));
            assert_eq!(captured.quality_label.as_deref(), Some("1080p"));
            assert_eq!(captured.origin.as_deref(), Some("https://www.youtube.com"));
            assert_eq!(captured.cookies.as_deref(), Some("SID=secret123"));
            saw_capture_dialog = true;
        }
    }
    assert!(
        saw_capture_dialog,
        "must emit UiEvent::CaptureDialogRequested"
    );

    // 2. Identical normalized URL inside 4.0s dedup window must be suppressed cleanly
    let dup = kernel
        .request_browser_capture(interactive_req)
        .expect("dedup request returns Ok(None)");
    assert_eq!(dup, None);
    while let Ok(ev) = ev_rx.try_recv() {
        assert!(
            !matches!(ev, UiEvent::CaptureDialogRequested(_)),
            "duplicate capture inside 4s window must not emit a second dialog"
        );
    }

    // 3. addToQueueOnly (!start_immediately) assigns Main Download Queue with no popup
    let queued_id = kernel
        .request_browser_capture(AddDownloadRequest {
            url: "https://cdn.example.com/queued_archive.zip".to_string(),
            start_immediately: false,
            silent_mode: false,
            ..Default::default()
        })
        .expect("queue-only capture ok")
        .expect("queue-only returns item id");
    let queued_row = kernel
        .snapshot()
        .items
        .iter()
        .find(|r| r.id == queued_id)
        .cloned()
        .expect("queued row present");
    assert_eq!(queued_row.queue_name, "Main Download Queue");
    assert_ne!(queued_row.status, DownloadStatus::Downloading);
    while let Ok(ev) = ev_rx.try_recv() {
        assert!(!matches!(
            ev,
            UiEvent::CaptureDialogRequested(_) | UiEvent::ProgressPopupRequested { .. }
        ));
    }

    // 4. Headless / API default add_capture (open_progress_popup=false) emits NO ProgressPopupRequested
    let api_row = kernel
        .add_capture(AddDownloadRequest {
            url: "https://cdn.example.com/headless.zip".to_string(),
            start_immediately: false,
            open_progress_popup: false,
            ..Default::default()
        })
        .expect("headless add_capture");
    while let Ok(ev) = ev_rx.try_recv() {
        assert!(!matches!(ev, UiEvent::ProgressPopupRequested { ref id } if id == &api_row.id));
    }

    // 5. Interactive confirm (open_progress_popup=true, !silent_mode) emits ProgressPopupRequested
    let popup_row = kernel
        .add_capture(AddDownloadRequest {
            url: "https://cdn.example.com/interactive_confirm.zip".to_string(),
            start_immediately: false,
            silent_mode: false,
            open_progress_popup: true,
            ..Default::default()
        })
        .expect("interactive confirm add_capture");
    let mut saw_progress_req = false;
    while let Ok(ev) = ev_rx.try_recv() {
        if let UiEvent::ProgressPopupRequested { id } = ev
            && id == popup_row.id
        {
            saw_progress_req = true;
        }
    }
    assert!(
        saw_progress_req,
        "open_progress_popup=true must emit ProgressPopupRequested"
    );

    // 6. When show_start_download_dialog == false and !silent_mode, request_browser_capture opens progress popup directly
    let mut cfg2 = cfg.clone();
    cfg2.show_start_download_dialog = false;
    kernel
        .dispatch(EngineCommand::update_config(cfg2))
        .expect("disable start dialog");
    let _direct_id = kernel
        .request_browser_capture(AddDownloadRequest {
            url: "https://cdn.example.com/no_prompt.iso".to_string(),
            start_immediately: true,
            silent_mode: false,
            ..Default::default()
        })
        .expect("direct capture ok")
        .expect("returns created item id");
    let mut saw_direct_progress = false;
    while let Ok(ev) = ev_rx.try_recv() {
        if matches!(ev, UiEvent::ProgressPopupRequested { .. }) {
            saw_direct_progress = true;
        }
    }
    assert!(saw_direct_progress);

    // 7. RequestShowProgressPopup + request_browser_batch_capture events
    kernel
        .dispatch(EngineCommand::RequestShowProgressPopup {
            id: api_row.id.clone(),
        })
        .expect("RequestShowProgressPopup");
    kernel.request_browser_batch_capture(BatchCaptureRequest {
        page_url: "https://example.com/gallery".into(),
        page_title: "Gallery".into(),
        cookies: String::new(),
        user_agent: String::new(),
        links: vec![BatchLinkEntry {
            url: "https://example.com/file1.zip".into(),
            text: "File 1".into(),
            file_type: "zip".into(),
            referer: String::new(),
        }],
        start_immediately: false,
        incognito: false,
        save_directory: None,
    });
    let mut saw_manual_prog = false;
    let mut saw_batch_req = false;
    while let Ok(ev) = ev_rx.try_recv() {
        match ev {
            UiEvent::ProgressPopupRequested { id } if id == api_row.id => saw_manual_prog = true,
            UiEvent::BatchCaptureDialogRequested(b) => {
                assert_eq!(b.links.len(), 1);
                saw_batch_req = true;
            }
            _ => {}
        }
    }
    assert!(saw_manual_prog);
    assert!(saw_batch_req);

    // 8. EngineCommand::ProbeCaptureUrl against real loopback HTTP server verifies Range/Accept-Ranges/Content-Disposition & omit_cookies
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind probe mock");
    let addr = listener.local_addr().expect("local addr");
    let captured_headers = Arc::new(std::sync::Mutex::new(String::new()));
    let cap_clone = Arc::clone(&captured_headers);
    let srv = tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            *cap_clone.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).into_owned();
            let resp = "HTTP/1.1 206 Partial Content\r\n\
Content-Length: 1\r\n\
Content-Range: bytes 0-0/1048576\r\n\
Accept-Ranges: bytes\r\n\
Content-Disposition: attachment; filename=\"sample_1080p.mp4\"\r\n\
Connection: close\r\n\r\nX";
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });

    kernel
        .dispatch(EngineCommand::ProbeCaptureUrl {
            request_id: 77,
            url: format!("http://127.0.0.1:{}/videoplayback", addr.port()),
            referer: "https://example.org/watch".to_string(),
            cookies: "SECRET=should_be_omitted".to_string(),
            user_agent: "ProbeUA/2.0".to_string(),
            origin: "https://example.org".to_string(),
            omit_cookies: true,
        })
        .expect("dispatch ProbeCaptureUrl");

    let mut probe_res = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(Ok(UiEvent::ProbeUrlResult {
            request_id,
            total_bytes,
            resume_supported,
            suggested_file_name,
            error,
        })) = tokio::time::timeout(Duration::from_millis(150), ev_rx.recv()).await
            && request_id == 77
        {
            probe_res = Some((total_bytes, resume_supported, suggested_file_name, error));
            break;
        }
    }
    let (total_bytes, resume_supported, suggested, err) =
        probe_res.expect("ProbeUrlResult event received");
    assert_eq!(err, None);
    assert_eq!(total_bytes, 1_048_576);
    assert!(resume_supported);
    assert_eq!(suggested.as_deref(), Some("sample_1080p.mp4"));

    let req_wire = captured_headers.lock().unwrap().to_ascii_lowercase();
    assert!(req_wire.contains("range: bytes=0-0"));
    assert!(req_wire.contains("referer: https://example.org/watch"));
    assert!(req_wire.contains("user-agent: probeua/2.0"));
    assert!(
        !req_wire.contains("secret=should_be_omitted"),
        "omit_cookies=true must suppress Cookie header in ProbeCaptureUrl: {req_wire}"
    );

    let _ = srv.await;
    kernel.shutdown_cleanly_async().await.expect("shutdown");
}

#[tokio::test]
async fn kernel_live_telemetry_resume_supported_1_based_segments_and_rebuilding_snapshot() {
    let tmp = TempDir::new().expect("tempdir");
    let store = make_test_store(&tmp);
    let save_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&save_dir).expect("downloads dir");

    let kernel =
        AppKernel::with_store(store, LoopbackPolicy::AllowLoopbackLiteral).expect("kernel init");

    // 1. AddDownloadRequest.resume_supported propagates to initial DownloadRowView before start
    let queued_row = kernel
        .add_capture(AddDownloadRequest {
            url: "https://cdn.example.com/queued.bin".to_string(),
            file_name: Some("queued.bin".to_string()),
            save_directory: Some(save_dir.to_string_lossy().into_owned()),
            file_size: Some(1_048_576),
            resume_supported: Some(true),
            start_immediately: false,
            silent_mode: true,
            ..Default::default()
        })
        .expect("queued add_capture");
    assert!(queued_row.resume_supported);
    assert!(queued_row.torrent_pieces.is_empty());

    // 2. Live multi-segment transfer populates 1-based segments, Downloading label,
    //    and Rebuilding ("Finalizing..." / "Verifying checksum...") snapshot with speed_bps == 0.0
    let payload: Arc<Vec<u8>> = Arc::new(vec![0x5Au8; 600 * 1024]);
    let expected_sha = compute_reader_checksum(
        std::io::Cursor::new(payload.as_slice()),
        ChecksumAlgo::Sha256,
    )
    .expect("sha256");

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind live telemetry server");
    let port = listener.local_addr().expect("local addr").port();
    let srv_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let srv_stop_flag = Arc::clone(&srv_stop);
    let srv_payload = Arc::clone(&payload);
    let srv = tokio::spawn(async move {
        while !srv_stop_flag.load(Ordering::Relaxed) {
            let Ok(Ok((mut sock, _))) =
                tokio::time::timeout(Duration::from_millis(100), listener.accept()).await
            else {
                continue;
            };
            let data = Arc::clone(&srv_payload);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req_str = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                let total = data.len();
                let parsed_range = req_str
                    .lines()
                    .find_map(|line| line.strip_prefix("range: bytes="))
                    .and_then(|spec| {
                        let (s, e) = spec.trim().split_once('-')?;
                        let start: usize = s.trim().parse().ok()?;
                        if start >= total {
                            return None;
                        }
                        let end = if e.trim().is_empty() {
                            total - 1
                        } else {
                            e.trim().parse::<usize>().ok()?.min(total - 1)
                        };
                        (end >= start).then_some((start, end))
                    });

                let (status_line, extra_hdr, body_slice) = if let Some((s, e)) = parsed_range {
                    (
                        "HTTP/1.1 206 Partial Content",
                        format!("Content-Range: bytes {s}-{e}/{total}\r\n"),
                        &data[s..=e],
                    )
                } else {
                    ("HTTP/1.1 200 OK", String::new(), data.as_slice())
                };
                let head = format!(
                    "{status_line}\r\nAccept-Ranges: bytes\r\n{extra_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body_slice.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                // Write in 64 KiB paced slices so the 250ms coordinator snapshot is observed
                for chunk in body_slice.chunks(65_536) {
                    if sock.write_all(chunk).await.is_err() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(80)).await;
                }
                let _ = sock.shutdown().await;
            });
        }
    });

    let recorded = Arc::new(std::sync::Mutex::new(Vec::<UiSnapshot>::new()));
    let rec_hook = Arc::clone(&recorded);
    let snap_bus_clone = Arc::clone(&kernel);
    kernel.set_snapshot_wakeup_hook(Some(Arc::new(move |_gen| {
        let snap = snap_bus_clone.snapshot();
        rec_hook.lock().unwrap().push((*snap).clone());
    })));

    let mut ev_rx = kernel.subscribe_events();
    let live_row = kernel
        .add_capture(AddDownloadRequest {
            url: format!("http://127.0.0.1:{port}/video_600k.bin"),
            file_name: Some("video_600k.bin".to_string()),
            save_directory: Some(save_dir.to_string_lossy().into_owned()),
            expected_checksum: Some(format!("sha256:{expected_sha}")),
            max_connections: Some(2),
            start_immediately: true,
            silent_mode: true,
            ..Default::default()
        })
        .expect("live add_capture");

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut completed = false;
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), ev_rx.recv()).await {
            Ok(Ok(UiEvent::DownloadCompleted { id, .. })) if id == live_row.id => {
                completed = true;
                break;
            }
            Ok(Ok(UiEvent::DownloadFailed { id, error, .. })) if id == live_row.id => {
                panic!("live telemetry test failed: {error}");
            }
            _ => {}
        }
    }
    assert!(completed, "kernel multi-segment download must complete");
    srv_stop.store(true, Ordering::Relaxed);
    let _ = srv.await;

    let snaps = recorded.lock().unwrap().clone();
    let row_history: Vec<_> = snaps
        .into_iter()
        .filter_map(|s| s.items.into_iter().find(|r| r.id == live_row.id))
        .collect();

    assert!(
        row_history
            .iter()
            .any(|r| r.status == DownloadStatus::Downloading
                && r.status_text == "Downloading"
                && r.resume_supported
                && r.segments.len() >= 2
                && r.segments[0].segment_index == 1
                && r.segments[1].segment_index == 2),
        "expected Downloading row with resume_supported=true and 1-based segments: {:?}",
        row_history
            .iter()
            .map(|r| (
                r.status,
                r.status_text.as_str(),
                r.resume_supported,
                r.segments.len()
            ))
            .collect::<Vec<_>>()
    );
    assert!(
        row_history
            .iter()
            .any(|r| r.status == DownloadStatus::Rebuilding
                && (r.status_text == "Finalizing..." || r.status_text == "Verifying checksum...")
                && r.speed_bps == 0.0
                && r.downloaded_bytes == payload.len() as i64
                && r.total_bytes == payload.len() as i64),
        "expected Rebuilding row preserving byte totals and zeroing speed"
    );

    let final_snap = kernel.snapshot();
    let done_row = final_snap
        .items
        .iter()
        .find(|r| r.id == live_row.id)
        .expect("final row in snapshot");
    assert_eq!(done_row.status, DownloadStatus::Completed);
    assert_eq!(done_row.downloaded_bytes, payload.len() as i64);
    assert_eq!(done_row.sha256_hex, expected_sha);

    kernel.shutdown_cleanly_async().await.expect("shutdown");
}

#[tokio::test]
async fn batch_cookie_scoping_incognito_and_audio_url_validation() {
    let tmp = TempDir::new().expect("temp dir");
    let store = make_test_store(&tmp);
    let kernel = AppKernel::with_store(store.clone(), LoopbackPolicy::Deny).expect("kernel init");

    // 1. Batch capture must scope cookies strictly to same-origin / same-site HTTPS without downgrade,
    //    and propagate `incognito: true` without persisting private items to disk.
    let added = kernel
        .add_batch(BatchCaptureRequest {
            page_url: "https://www.example.com/gallery".into(),
            page_title: "Private Batch".into(),
            cookies: "sid=secret_session_cookie".into(),
            user_agent: "TestUA".into(),
            links: vec![
                BatchLinkEntry {
                    url: "https://www.example.com/same_origin.zip".into(),
                    text: "SameOrigin".into(),
                    file_type: "zip".into(),
                    referer: String::new(),
                },
                BatchLinkEntry {
                    url: "https://cdn.example.com/same_site_https.zip".into(),
                    text: "SameSiteHttps".into(),
                    file_type: "zip".into(),
                    referer: String::new(),
                },
                BatchLinkEntry {
                    url: "http://www.example.com/downgrade.zip".into(),
                    text: "Downgrade".into(),
                    file_type: "zip".into(),
                    referer: String::new(),
                },
                BatchLinkEntry {
                    url: "https://evil.thirdparty.test/leak.zip".into(),
                    text: "ThirdParty".into(),
                    file_type: "zip".into(),
                    referer: String::new(),
                },
            ],
            start_immediately: false,
            incognito: true,
            save_directory: None,
        })
        .expect("add_batch");
    assert_eq!(added.len(), 4);

    let items = kernel.items_snapshot();
    let by_url = |needle: &str| {
        items
            .iter()
            .find(|it| it.url.contains(needle))
            .expect("item present")
    };
    assert!(by_url("same_origin.zip").is_private_incognito);
    assert!(by_url("same_site_https.zip").is_private_incognito);
    assert!(by_url("downgrade.zip").is_private_incognito);
    assert!(by_url("leak.zip").is_private_incognito);

    assert!(
        !by_url("same_origin.zip").cookies.is_empty(),
        "same-origin link should keep page cookies"
    );
    assert!(
        !by_url("same_site_https.zip").cookies.is_empty(),
        "same-site HTTPS link should keep page cookies"
    );
    assert!(
        by_url("downgrade.zip").cookies.is_empty(),
        "HTTPS -> HTTP downgrade must strip page cookies"
    );
    assert!(
        by_url("leak.zip").cookies.is_empty(),
        "cross-site third-party link must strip page cookies"
    );

    // Multi-tenant suffix (`github.io`) must NOT share cookies across distinct tenant subdomains.
    let tenant_added = kernel
        .add_batch(BatchCaptureRequest {
            page_url: "https://alice.github.io/index.html".into(),
            page_title: "Tenant".into(),
            cookies: "tok=alice_only".into(),
            user_agent: String::new(),
            links: vec![BatchLinkEntry {
                url: "https://bob.github.io/payload.zip".into(),
                text: "Bob".into(),
                file_type: "zip".into(),
                referer: String::new(),
            }],
            start_immediately: false,
            incognito: false,
            save_directory: None,
        })
        .expect("tenant batch");
    assert_eq!(tenant_added.len(), 1);
    let bob_item = kernel
        .items_snapshot()
        .into_iter()
        .find(|it| it.id == tenant_added[0].id)
        .expect("bob item");
    assert!(
        bob_item.cookies.is_empty(),
        "multi-tenant suffix subdomains must not receive page cookies"
    );

    // Flushing downloads must NOT persist incognito batch items to disk.
    kernel.flush_downloads_now().expect("flush");
    let persisted = store.load_downloads().expect("reload downloads");
    assert!(
        persisted.iter().all(|it| !it.is_private_incognito),
        "private incognito batch items must never persist when keep_private_downloads == false"
    );
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0].id, tenant_added[0].id);

    // 2. `add_capture` must validate `audio_url` via `validate_external_uri(..., false)` & HTTP(S) scheme.
    for bad_audio in [
        "javascript:alert(1)",
        "file:///C:/Windows/win.ini",
        "ftp://example.com/track.m4a",
        "mailto:attacker@example.com",
        "https://cdn.example.com/bad\r\nheader.m4a",
    ] {
        let err = kernel.add_capture(AddDownloadRequest {
            url: "https://cdn.example.com/video.mp4".into(),
            audio_url: Some(bad_audio.into()),
            start_immediately: false,
            ..Default::default()
        });
        assert!(
            err.is_err(),
            "add_capture must reject unsafe audio_url {bad_audio:?}"
        );
    }

    let ok_audio = kernel
        .add_capture(AddDownloadRequest {
            url: "https://cdn.example.com/video.mp4".into(),
            audio_url: Some("https://cdn.example.com/audio.m4a".into()),
            start_immediately: false,
            ..Default::default()
        })
        .expect("valid HTTPS audio_url accepted");
    assert!(!ok_audio.id.is_empty());

    kernel.shutdown_cleanly_async().await.expect("shutdown");
}

#[tokio::test]
async fn apply_action_scoped_hides_private_items_and_item_store_tracks_tallies() {
    let tmp = TempDir::new().expect("temp dir");
    let store = make_test_store(&tmp);
    let kernel = AppKernel::with_store(store, LoopbackPolicy::Deny).expect("kernel init");

    let pub_row = kernel
        .add_capture(AddDownloadRequest {
            url: "https://example.com/public.bin".into(),
            queue: Some("Main Download Queue".into()),
            start_immediately: false,
            incognito: false,
            ..Default::default()
        })
        .expect("add public");
    let priv_row = kernel
        .add_capture(AddDownloadRequest {
            url: "https://example.com/secret.bin".into(),
            queue: Some("Main Download Queue".into()),
            start_immediately: false,
            incognito: true,
            ..Default::default()
        })
        .expect("add private");

    // Verify single-pass snapshot queue tallies reflect both queued items.
    let snap = kernel.snapshot();
    let main_q = snap
        .queues
        .iter()
        .find(|q| q.queue_name == "Main Download Queue")
        .expect("Main Download Queue summary");
    assert_eq!(main_q.total_items, 2);
    assert_eq!(main_q.queued_items, 2);

    // Scoped (`include_private = false`) exact ID and prefix actions MUST NOT find or mutate private item.
    assert!(
        kernel
            .apply_action_scoped("pause", &priv_row.id, None, false)
            .is_err(),
        "scoped action must not resolve private item by exact ID"
    );
    let priv_prefix = &priv_row.id[..8];
    assert!(
        kernel
            .apply_action_scoped("remove", priv_prefix, None, false)
            .is_err(),
        "scoped action must not resolve private item by prefix"
    );

    // Scoped `pause all` must pause ONLY the public item, leaving private item Queued.
    let paused = kernel
        .apply_action_scoped("pause", "all", None, false)
        .expect("scoped pause all");
    assert_eq!(paused.matched_ids, vec![pub_row.id.clone()]);
    assert_eq!(paused.affected, 1);

    let snap_after_pause = kernel.snapshot();
    let priv_after = snap_after_pause
        .items
        .iter()
        .find(|r| r.id == priv_row.id)
        .expect("private row");
    assert_eq!(priv_after.status, DownloadStatus::Queued);

    // Scoped `remove all` must remove ONLY the public item and leave the private item intact.
    let removed = kernel
        .apply_action_scoped("remove", "all", None, false)
        .expect("scoped remove all");
    assert_eq!(removed.matched_ids, vec![pub_row.id.clone()]);
    assert_eq!(removed.affected, 1);
    assert_eq!(kernel.items_snapshot().len(), 1);
    assert_eq!(kernel.items_snapshot()[0].id, priv_row.id);

    // Scoped `start_queue` must not start the remaining private item.
    let started_scoped = kernel
        .apply_action_scoped("start_queue", "", Some("Main Download Queue"), false)
        .expect("scoped start_queue");
    assert!(
        started_scoped.matched_ids.is_empty(),
        "scoped start_queue must skip private items"
    );

    // Unscoped `apply_action` still finds and pauses the private item cleanly (ItemStore index intact).
    let full_pause = kernel
        .apply_action("pause", &priv_row.id, None)
        .expect("full-scope pause private");
    assert_eq!(full_pause.affected, 1);
    assert_eq!(full_pause.matched_ids, vec![priv_row.id.clone()]);

    let final_snap = kernel.snapshot();
    let final_q = final_snap
        .queues
        .iter()
        .find(|q| q.queue_name == "Main Download Queue")
        .expect("Main Download Queue summary");
    assert_eq!(final_q.total_items, 1);
    assert_eq!(final_q.paused_items, 1);
    assert_eq!(final_q.queued_items, 0);

    kernel.shutdown_cleanly_async().await.expect("shutdown");
}

#[tokio::test]
async fn two_tier_network_policy_allows_routable_lan_for_downloads_only_and_tracks_config() {
    let tmp = TempDir::new().expect("temp dir");
    let store = make_test_store(&tmp);
    let kernel = AppKernel::with_store(store, LoopbackPolicy::Deny).expect("kernel init");

    // Both policy tiers share the exact same NicBindingManager so VPN kill-switch & reconnect events stay synchronized.
    assert!(
        Arc::ptr_eq(
            kernel.policy().nic_manager(),
            kernel.download_policy().nic_manager()
        ),
        "strict policy and download_policy must share the same Arc<NicBindingManager>"
    );

    // Default AppConfig enables routable private LAN / ISP-FTP downloads for user transfer engines only.
    assert!(kernel.config_snapshot().allow_private_network_downloads);
    assert!(
        kernel
            .download_policy()
            .resolver()
            .allows_routable_private_lan(),
        "download_policy must allow routable private LAN when allow_private_network_downloads is true"
    );
    assert!(
        !kernel.policy().resolver().allows_routable_private_lan(),
        "strict policy must ALWAYS deny routable private LAN even when allow_private_network_downloads is true"
    );

    // RFC 1918 ISP/LAN target succeeds on download_policy when enabled, while strict policy blocks it;
    // loopback and cloud metadata remain unconditionally blocked on both policies.
    assert!(
        kernel
            .download_policy()
            .resolver()
            .validate_target_host("172.16.172.166")
            .is_ok(),
        "download_policy must accept RFC 1918 LAN/ISP target when enabled"
    );
    assert!(
        matches!(
            kernel
                .policy()
                .resolver()
                .validate_target_host("172.16.172.166"),
            Err(MhsError::SsrfBlocked(_))
        ),
        "strict policy must reject RFC 1918 host even when download setting is enabled"
    );
    assert!(
        matches!(
            kernel
                .download_policy()
                .resolver()
                .validate_target_host("127.0.0.1"),
            Err(MhsError::SsrfBlocked(_))
        ),
        "download_policy must always block loopback"
    );
    assert!(
        matches!(
            kernel
                .download_policy()
                .resolver()
                .validate_target_host("169.254.169.254"),
            Err(MhsError::SsrfBlocked(_))
        ),
        "download_policy must always block cloud metadata / link-local"
    );

    // Disabling allow_private_network_downloads propagates immediately to download_policy.
    kernel
        .modify_config(|c| c.allow_private_network_downloads = false)
        .expect("disable private network downloads");
    assert!(
        !kernel
            .download_policy()
            .resolver()
            .allows_routable_private_lan(),
        "download_policy must flip immediately to false after disabling allow_private_network_downloads"
    );
    assert!(
        !kernel.policy().resolver().allows_routable_private_lan(),
        "strict policy remains false after disabling"
    );
    assert!(
        matches!(
            kernel
                .download_policy()
                .resolver()
                .validate_target_host("172.16.172.166"),
            Err(MhsError::SsrfBlocked(_))
        ),
        "download_policy must block RFC 1918 target with SsrfBlocked once disabled"
    );
    assert!(
        matches!(
            kernel
                .download_policy()
                .resolver()
                .validate_target_host("127.0.0.1"),
            Err(MhsError::SsrfBlocked(_))
        ),
        "download_policy must still block loopback when disabled"
    );
    assert!(
        matches!(
            kernel
                .download_policy()
                .resolver()
                .validate_target_host("169.254.169.254"),
            Err(MhsError::SsrfBlocked(_))
        ),
        "download_policy must still block cloud metadata when disabled"
    );

    // Re-enabling restores download_policy LAN access while strict policy stays locked down.
    kernel
        .modify_config(|c| c.allow_private_network_downloads = true)
        .expect("re-enable private network downloads");
    assert!(
        kernel
            .download_policy()
            .resolver()
            .allows_routable_private_lan()
    );
    assert!(!kernel.policy().resolver().allows_routable_private_lan());
    assert!(
        kernel
            .download_policy()
            .resolver()
            .validate_target_host("172.16.172.166")
            .is_ok()
    );

    kernel.shutdown_cleanly_async().await.expect("shutdown");
}

#[tokio::test]
async fn wave1_backend_parity_commands_and_fail_closed_debrid_work() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(StateStore::new(Some(dir.path())).expect("store"));
    let kernel = AppKernel::with_store(store.clone(), LoopbackPolicy::Deny).expect("kernel");

    assert!(mhs_core::models::DEFAULT_BROWSERS_CSV.contains("Helium Browser"));
    assert!(mhs_core::models::DEFAULT_BROWSERS_CSV.contains("Thorium Browser"));
    assert!(mhs_core::models::DEFAULT_BROWSERS_CSV.contains("Arc Browser"));

    let save_tmp = tempfile::tempdir().expect("save tempdir");
    let save_dir = save_tmp.path().join("dl");
    std::fs::create_dir_all(&save_dir).expect("mkdir");
    let existing = save_dir.join("dup.bin");
    std::fs::write(&existing, b"hello").expect("write existing");

    let r1 = kernel
        .add_capture(AddDownloadRequest {
            url: "https://example.com/dup.bin".into(),
            file_name: Some("dup.bin".into()),
            save_directory: Some(save_dir.to_string_lossy().into_owned()),
            description: Some("Initial desc".into()),
            bypass_debrid: true,
            subtitle_languages: Some("en,bn".into()),
            embed_subtitles: true,
            embed_chapters: true,
            audio_extract_format: Some("mp3".into()),
            start_immediately: false,
            ..Default::default()
        })
        .expect("add r1");
    assert_ne!(r1.file_name, "dup.bin", "mode 0 should auto-rename");
    assert_eq!(r1.description, "Initial desc");
    assert!(r1.bypass_debrid);

    kernel
        .modify_config(|c| c.duplicate_file_mode = 1)
        .expect("set dup mode 1");
    let r2 = kernel
        .add_capture(AddDownloadRequest {
            url: "https://example.com/dup.bin".into(),
            file_name: Some("dup.bin".into()),
            save_directory: Some(save_dir.to_string_lossy().into_owned()),
            start_immediately: false,
            ..Default::default()
        })
        .expect("add r2");
    assert_eq!(
        r2.file_name, "dup.bin",
        "mode 1 should preserve filename for overwrite"
    );

    kernel
        .dispatch(EngineCommand::UpdateDownloadProperties {
            id: r1.id.clone(),
            url: None,
            file_name: None,
            save_directory: None,
            category_name: Some("Programs".into()),
            queue_name: Some("Main Download Queue".into()),
            referer: Some("https://ref.example.com".into()),
            description: Some("Updated desc".into()),
            auth_user: Some("alice".into()),
            auth_password: Some("s3cr3t".into()),
            archive_password: None,
            expected_checksum: None,
            deferred_rename_target: Some("renamed.bin".into()),
            max_connections: Some(16),
            auto_extract: Some(true),
            bypass_debrid: Some(false),
            open_when_complete: Some(true),
            exit_app_on_complete: Some(false),
        })
        .expect("UpdateDownloadProperties");
    kernel
        .dispatch(EngineCommand::SetItemSpeedLimit {
            id: r1.id.clone(),
            enabled: true,
            limit_kbps: 256,
        })
        .expect("SetItemSpeedLimit");
    kernel
        .dispatch(EngineCommand::AssignQueue {
            id: r2.id.clone(),
            queue_name: "Main Download Queue".into(),
        })
        .expect("AssignQueue");
    kernel
        .dispatch(EngineCommand::MoveQueueItemOrder {
            id: r1.id.clone(),
            delta: -1,
        })
        .expect("MoveQueueItemOrder");

    let snap = kernel.snapshot();
    let updated_r1 = snap
        .items
        .iter()
        .find(|it| it.id == r1.id)
        .expect("r1 in snap");
    assert_eq!(updated_r1.description, "Updated desc");
    assert_eq!(updated_r1.referer, "https://ref.example.com");
    assert_eq!(updated_r1.auth_user, "alice");
    assert_eq!(updated_r1.deferred_rename_target, "renamed.bin");
    assert_eq!(updated_r1.speed_limit_kbps, 256);
    assert!(updated_r1.open_when_complete);

    kernel
        .modify_config(|c| c.skipped_update_version = "9.9.9".into())
        .expect("set skipped");
    kernel
        .dispatch(EngineCommand::ResetSkippedVersion)
        .expect("ResetSkippedVersion");
    assert!(kernel.config_snapshot().skipped_update_version.is_empty());

    let mut ev_rx = kernel.subscribe_events();
    let tor_row = kernel
        .add_capture(AddDownloadRequest {
            url: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=test".into(),
            save_directory: Some(save_dir.to_string_lossy().into_owned()),
            use_debrid_for_torrent: true,
            bypass_debrid: false,
            start_immediately: true,
            ..Default::default()
        })
        .expect("add debrid torrent");
    let mut saw_privacy_fail = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Ok(UiEvent::DownloadFailed { id, error, .. })) =
            tokio::time::timeout(Duration::from_millis(200), ev_rx.recv()).await
            && id == tor_row.id
        {
            assert!(
                error.contains("refusing silent fallback to direct P2P"),
                "expected fail-closed privacy error, got: {error}"
            );
            saw_privacy_fail = true;
            break;
        }
    }
    assert!(
        saw_privacy_fail,
        "Debrid torrent unlock failure must fail closed"
    );

    kernel.shutdown_cleanly_async().await.expect("shutdown");
}

#[tokio::test]
async fn version_manager_notification_cadence_catalog_preservation_and_staging_cleanup() {
    use chrono::{Duration as ChronoDuration, TimeZone, Utc};
    use mhs_app::{
        UpdateInstallState, VersionSwitchDirection, load_version_history, record_version_switch,
    };
    use std::sync::Mutex as StdMutex;

    let tmp = TempDir::new().expect("tempdir");
    let store = make_test_store(&tmp);

    // Local mock GitHub Releases server whose response body can be swapped dynamically per phase.
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock releases server");
    let port = listener.local_addr().expect("local addr").port();

    let make_release_json = |tag: &str, ver: &str| {
        format!(
            r#"{{
  "tag_name": "{tag}",
  "name": "MHS Download Manager {tag}",
  "body": "Release notes for {tag}",
  "html_url": "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/tag/{tag}",
  "published_at": "2026-12-20T12:00:00Z",
  "prerelease": false,
  "draft": false,
  "assets": [
    {{
      "name": "MHS-Download-Manager-Portable-{ver}-x64.exe",
      "size": 4096000,
      "browser_download_url": "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/download/{tag}/MHS-Download-Manager-Portable-{ver}-x64.exe",
      "content_type": "application/octet-stream"
    }},
    {{
      "name": "SHA256SUMS.txt",
      "size": 256,
      "browser_download_url": "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/download/{tag}/SHA256SUMS.txt",
      "content_type": "text/plain"
    }}
  ]
}}"#
        )
    };

    let catalog_json = format!(
        "[{}, {}, {}]",
        make_release_json("v2.3.0", "2.3.0"),
        make_release_json("v2.2.0", "2.2.0"),
        make_release_json("v2.0.1", "2.0.1")
    );
    let response_body = Arc::new(StdMutex::new(catalog_json));
    let response_body_srv = Arc::clone(&response_body);
    let srv_handle = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let body = response_body_srv.lock().unwrap().clone();
            tokio::spawn(async move {
                let mut req_buf = [0u8; 4096];
                let _ = sock.read(&mut req_buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });

    let origin = format!("http://127.0.0.1:{port}");
    let manifest_url = format!("{origin}/releases");
    let cfg = store.load_config().unwrap();
    let nic = Arc::new(mhs_net::NicBindingManager::new(
        cfg.bound_network_adapter.clone(),
    ));
    let test_policy = mhs_net::NetworkPolicyManager::with_components(
        cfg.clone(),
        nic,
        LoopbackPolicy::AllowLoopbackLiteral,
    );
    let test_updater = Arc::new(mhs_media::AutoUpdater::with_test_config(
        test_policy,
        manifest_url,
        origin,
        env!("CARGO_PKG_VERSION"),
    ));

    let kernel = AppKernel::with_store_runtime_and_updater(
        store.clone(),
        LoopbackPolicy::AllowLoopbackLiteral,
        tokio::runtime::Handle::try_current().ok(),
        Some(test_updater),
    )
    .expect("kernel init");

    // 1. Create mock leftover staging + *.old files and verify hydration & clean_update_staging_for_exe
    let fake_exe_dir = tmp.path().join("portable_app");
    std::fs::create_dir_all(&fake_exe_dir).unwrap();
    let fake_exe = fake_exe_dir.join("mdm.exe");
    let fake_old = fake_exe_dir.join("mdm.exe.old");
    std::fs::write(&fake_exe, b"current-exe").unwrap();
    std::fs::write(&fake_old, vec![0xABu8; 2048]).unwrap();

    let stage_dir = store.base_dir().join("updates").join("stage_deadbeef");
    std::fs::create_dir_all(&stage_dir).unwrap();
    std::fs::write(stage_dir.join("Setup.exe"), vec![0xCDu8; 4096]).unwrap();

    kernel.hydrate_update_status_from_disk(Some(&fake_exe));
    assert_eq!(kernel.snapshot().update_status.staging_bytes, 6144);

    // 2. Fetch release catalog and verify snapshot populates available_releases
    let catalog = kernel
        .fetch_release_catalog_async(None)
        .await
        .expect("fetch_release_catalog_async");
    assert!(catalog.ok);
    assert_eq!(catalog.releases.len(), 3);
    assert_eq!(kernel.snapshot().update_status.available_releases.len(), 3);

    // 3. Switch validation rejects reinstall when allow_reinstall == false, and NotFound for unknown tag
    let cur_ver = env!("CARGO_PKG_VERSION");
    let reinstall_err = kernel
        .switch_to_version_async(&format!("v{cur_ver}"), false)
        .await;
    assert!(matches!(reinstall_err, Err(MhsError::Internal(_))));
    assert!(matches!(
        kernel.snapshot().update_status.install_state,
        UpdateInstallState::Failed(_)
    ));

    // 4. Latest-track user notification cadence: first auto-check notifies, < 4 days suppresses,
    //    manual check ALWAYS notifies, and >= 4 days notifies again — WITHOUT wiping available_releases!
    *response_body.lock().unwrap() = make_release_json("v9.1.0", "9.1.0");
    let mut ev_rx = kernel.subscribe_events();
    let drain_notified = |rx: &mut tokio::sync::broadcast::Receiver<UiEvent>| -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let UiEvent::UpdateAvailableNotified { latest_version, .. } = ev {
                out.push(latest_version);
            }
        }
        out
    };

    let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 10, 0, 0).unwrap();
    let r1 = kernel
        .check_for_updates_at(false, t0)
        .await
        .expect("auto check t0");
    assert!(r1.ok && r1.update_available);
    assert_eq!(drain_notified(&mut ev_rx), vec!["9.1.0".to_string()]);
    assert_eq!(
        kernel.snapshot().update_status.available_releases.len(),
        3,
        "check_for_updates must preserve available_releases"
    );

    // Day 1 & Day 3 (< 4 days): suppressed for automatic check
    let _ = kernel
        .check_for_updates_at(false, t0 + ChronoDuration::days(1))
        .await
        .expect("auto check day 1");
    assert!(drain_notified(&mut ev_rx).is_empty());

    let _ = kernel
        .check_for_updates_at(false, t0 + ChronoDuration::days(3))
        .await
        .expect("auto check day 3");
    assert!(drain_notified(&mut ev_rx).is_empty());

    // Manual check on Day 2: ALWAYS notifies immediately
    let _ = kernel
        .check_for_updates_at(true, t0 + ChronoDuration::days(2))
        .await
        .expect("manual check day 2");
    assert_eq!(drain_notified(&mut ev_rx), vec!["9.1.0".to_string()]);

    // Day 4 (>= 4-day gap): notifies again
    let _ = kernel
        .check_for_updates_at(false, t0 + ChronoDuration::days(4))
        .await
        .expect("auto check day 4");
    assert_eq!(drain_notified(&mut ev_rx), vec!["9.1.0".to_string()]);

    // 5. Rolled-back user notification rule: silenced for baseline (v9.1.0), notified EXACTLY ONCE
    //    when brand-new v9.2.0 ships on GitHub, suppressed forever after for v9.2.0, notified ONCE for v9.3.0!
    record_version_switch(
        store.base_dir(),
        "9.1.0",
        cur_ver,
        VersionSwitchDirection::Rollback,
        Some("9.1.0"),
    )
    .expect("seed rollback history");

    let _ = kernel
        .check_for_updates_at(false, t0 + ChronoDuration::days(10))
        .await
        .expect("rollback baseline auto check");
    assert!(
        drain_notified(&mut ev_rx).is_empty(),
        "rolled-back user must NEVER be notified about baseline v9.1.0"
    );
    assert!(kernel.snapshot().update_status.rolled_back_mode);
    assert_eq!(
        kernel
            .snapshot()
            .update_status
            .rollback_baseline_version
            .as_deref(),
        Some("9.1.0")
    );

    // Brand-new v9.2.0 ships -> notifies EXACTLY ONCE
    *response_body.lock().unwrap() = make_release_json("v9.2.0", "9.2.0");
    let _ = kernel
        .check_for_updates_at(false, t0 + ChronoDuration::days(11))
        .await
        .expect("rollback new release v9.2.0 first check");
    assert_eq!(drain_notified(&mut ev_rx), vec!["9.2.0".to_string()]);

    // Even 10 days later, same v9.2.0 MUST stay suppressed for rolled-back user
    let _ = kernel
        .check_for_updates_at(false, t0 + ChronoDuration::days(21))
        .await
        .expect("rollback v9.2.0 repeat check");
    assert!(
        drain_notified(&mut ev_rx).is_empty(),
        "rolled-back user must NOT be notified a second time for v9.2.0"
    );

    // Manual check while rolled back still notifies immediately
    let _ = kernel
        .check_for_updates_at(true, t0 + ChronoDuration::days(22))
        .await
        .expect("rollback manual check");
    assert_eq!(drain_notified(&mut ev_rx), vec!["9.2.0".to_string()]);

    // Another brand-new v9.3.0 ships -> notifies ONCE again, then suppresses on repeat
    *response_body.lock().unwrap() = make_release_json("v9.3.0", "9.3.0");
    let _ = kernel
        .check_for_updates_at(false, t0 + ChronoDuration::days(23))
        .await
        .expect("rollback v9.3.0 first check");
    assert_eq!(drain_notified(&mut ev_rx), vec!["9.3.0".to_string()]);
    let _ = kernel
        .check_for_updates_at(false, t0 + ChronoDuration::days(30))
        .await
        .expect("rollback v9.3.0 repeat check");
    assert!(drain_notified(&mut ev_rx).is_empty());

    // 6. ResetSkippedVersion clears skipped_update_version AND notification throttling markers
    kernel
        .modify_config(|c| c.skipped_update_version = "9.1.0".to_string())
        .unwrap();
    kernel
        .dispatch(EngineCommand::ResetSkippedVersion)
        .expect("ResetSkippedVersion");
    assert!(kernel.config_snapshot().skipped_update_version.is_empty());
    let hist_after_reset = load_version_history(store.base_dir());
    assert!(hist_after_reset.rollback_notified_version.is_empty());
    assert!(hist_after_reset.last_update_notification_utc.is_empty());

    // 7. clean_update_staging_for_exe purges stage_deadbeef + mdm.exe.old -> 0 B remaining
    let cleanup = kernel.clean_update_staging_for_exe(&fake_exe);
    assert!(cleanup.files_removed >= 2);
    assert!(cleanup.dirs_removed >= 1);
    assert!(cleanup.bytes_reclaimed >= 6144);
    assert_eq!(kernel.snapshot().update_status.staging_bytes, 0);
    assert!(!fake_old.exists());
    assert!(!stage_dir.exists());
    assert!(!store.base_dir().join("updates").exists());

    // 8. UpdateInstallState::Swapping round-trips cleanly in UiSnapshot
    let mut swapping_status = kernel.snapshot().update_status.clone();
    swapping_status.install_state = UpdateInstallState::Swapping;
    kernel.set_update_status(swapping_status);
    assert_eq!(
        kernel.snapshot().update_status.install_state,
        UpdateInstallState::Swapping
    );

    srv_handle.abort();
    kernel.shutdown_cleanly_async().await.expect("shutdown");
}
