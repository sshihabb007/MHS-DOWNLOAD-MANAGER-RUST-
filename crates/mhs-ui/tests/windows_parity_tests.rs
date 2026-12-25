use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use mhs_app::{
    DEFAULT_REPO_SLUG, DownloadRowView, EngineCommand, GitHubReleaseAsset, InstallMode,
    QueueSummaryView, ReleaseCatalogEntry, UiEvent, UiSnapshot, UpdateCheckResult,
    UpdateInstallState, UpdateStatusView, VersionSwitchDirection,
};
use mhs_core::models::{
    AppConfig, DownloadStatus, PairedRemoteDevice, SegmentChunk, SiteLoginCredential,
};
use mhs_core::secret::SecretString;
use mhs_storage::ThemeRegistry;
use mhs_ui::widgets::{
    DrawCommand, DrawList, GridKeyModifiers, MemoryClipboard, PieceState, SpeedUnit,
};
use mhs_ui::windows::{
    AboutDialog, AddBrowserModal, AddDownloadDialog, AddDownloadMode, AutoUpdaterDialog,
    AutoUpdaterStage, BatchDownloadDialog, BrowserIntegrationModal, CategoryEditorModal,
    ChecksumToolDialog, CompletionPopupDialog, ContextMenuModal, CrashRecoveryDialog,
    CreateTorrentDialog, CustomThemeWcagModal, DebridAccountModal, DeleteConfirmDialog, DialogId,
    DownloadPanelsModal, DropTargetState, DuplicateCheckResult, FileTypesExclusionsModal,
    FloatingDropTarget, ImportExportDialog, KNOWN_BROWSERS, LanRemotePairingDialog, MAX_BATCH_URLS,
    MainWindow, MainWindowConfig, MainWindowController, MediaHelpersDialog, MediaHelpersTab,
    MenuBarId, NetworkDiagnosticsDialog, OPTIONS_DIALOG_HEIGHT_DIP, OPTIONS_DIALOG_WIDTH_DIP,
    OptionsDialog, OptionsOutcome, OptionsSideEffect, OptionsSubModalKind, OptionsTab,
    ProgressDialog, ProgressTab, PropertiesDialog, ProxyBypassModal, QuickAddDialog,
    RegistrationDialog, RepaintTimerDirective, RssFeedManagerDialog, SUPPORTED_LANGUAGES,
    SchedulerDialog, ShortcutKeysModal, SiteGrabberDialog, SiteGrabberFilter, SiteLoginModal,
    SnoozeChoice, SpeedLimiterDialog, SpeedTestDialog, StandalonePopupManager, TellAFriendDialog,
    TorrentInspectorDialog, TorrentInspectorTab, TrayIconController, TrayIconState,
    TrayMenuCommand, UiRouter, WorkspacePillId, run_bench_first_paint, validate_download_url,
    validate_hhmm, validate_http_only_url, validate_port,
};
use mhs_ui::{RectPx, ThemePaletteRuntime};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows::Win32::System::Threading::{
    GR_GDIOBJECTS, GR_USEROBJECTS, GetCurrentProcess, GetGuiResources,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, PostMessageW, TranslateMessage, WM_MOUSEMOVE,
    WM_PAINT,
};

static WIN32_SOAK_LOCK: Mutex<()> = Mutex::new(());

fn pump_thread_messages() {
    let mut msg = MSG::default();
    let mut count = 0u32;
    while count < 256 && unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() } {
        unsafe {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
        count += 1;
    }
}

fn sample_row(id: &str, status: DownloadStatus, is_torrent: bool) -> DownloadRowView {
    DownloadRowView {
        id: id.to_string(),
        url: format!("https://cdn.example.com/releases/{id}.zip"),
        file_name: format!("{id}.zip"),
        save_directory: "C:\\Users\\Test\\Downloads".to_string(),
        category_name: if is_torrent {
            "Torrents".to_string()
        } else {
            "Compressed".to_string()
        },
        queue_name: "Main Download Queue".to_string(),
        status,
        status_text: format!("{status:?}"),
        total_bytes: 10_485_760,
        downloaded_bytes: if status == DownloadStatus::Completed {
            10_485_760
        } else {
            5_242_880
        },
        percent: if status == DownloadStatus::Completed {
            100.0
        } else {
            50.0
        },
        speed_bps: if status == DownloadStatus::Downloading {
            2_097_152.0
        } else {
            0.0
        },
        eta_seconds: if status == DownloadStatus::Downloading {
            3
        } else {
            -1
        },
        date_added: "2026-12-04 10:00:00".to_string(),
        last_try_date: "2026-12-04 10:00:00".to_string(),
        checksum_status: String::new(),
        expected_checksum: String::new(),
        computed_checksum: String::new(),
        sha256_hex: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_string(),
        is_active: matches!(
            status,
            DownloadStatus::Downloading | DownloadStatus::Connecting | DownloadStatus::Rebuilding
        ),
        is_private: false,
        is_hls: false,
        is_torrent,
        is_ytdlp: false,
        is_gallery: false,
        resume_supported: true,
        max_connections: 8,
        use_item_speed_limit: false,
        item_speed_limit_kb: 512,
        server_ip: "93.184.216.34".to_string(),
        server_country_code: "US".to_string(),
        torrent_uploaded_bytes: if is_torrent { 1_048_576 } else { 0 },
        torrent_upload_speed_bps: if is_torrent { 131_072.0 } else { 0.0 },
        torrent_active_peers: if is_torrent { 14 } else { 0 },
        torrent_listen_port: if is_torrent { 51413 } else { 0 },
        active_workers: if status == DownloadStatus::Downloading {
            4
        } else {
            0
        },
        segments: vec![
            SegmentChunk {
                segment_index: 1,
                start_byte: 0,
                end_byte: 5_242_879,
                downloaded_bytes: 5_242_880,
                segment_state: "Completed.".to_string(),
                ..Default::default()
            },
            SegmentChunk {
                segment_index: 2,
                start_byte: 5_242_880,
                end_byte: 10_485_759,
                downloaded_bytes: 1_048_576,
                segment_state: "Receiving data...".to_string(),
                ..Default::default()
            },
        ],
        torrent_pieces: Vec::new(),
        referer: String::new(),
        description: String::new(),
        auth_user: String::new(),
        auth_password: String::new(),
        archive_password: String::new(),
        etag: String::new(),
        etag_host: String::new(),
        auto_extract: false,
        bypass_debrid: false,
        show_complete_dialog: true,
        open_when_complete: false,
        exit_app_on_complete: false,
        deferred_rename_target: String::new(),
        speed_limit_kbps: 0,
        torrent_files: Vec::new(),
        torrent_peers: Vec::new(),
        torrent_trackers: Vec::new(),
    }
}

fn sample_snapshot(active_count: usize) -> UiSnapshot {
    let mut items = vec![
        sample_row("done-001", DownloadStatus::Completed, false),
        sample_row("paused-002", DownloadStatus::Paused, false),
    ];
    for idx in 0..active_count {
        items.push(sample_row(
            &format!("active-{idx}"),
            DownloadStatus::Downloading,
            idx % 2 == 1,
        ));
    }
    UiSnapshot {
        generation: 42,
        total_count: items.len(),
        active_count,
        queued_count: 1,
        paused_count: 1,
        completed_count: 1,
        error_count: 0,
        global_speed_bps: (active_count as f64) * 2_097_152.0,
        active_socket_count: active_count * 4,
        queues: vec![
            QueueSummaryView {
                queue_name: "Main Download Queue".to_string(),
                is_running: active_count > 0,
                max_concurrent_files: 4,
                total_items: items.len(),
                active_items: active_count,
                queued_items: 1,
                paused_items: 1,
                completed_items: 1,
                error_items: 0,
                enable_scheduled_start: false,
                start_time_hhmm: "01:00".to_string(),
                enable_scheduled_stop: false,
                stop_time_hhmm: "07:00".to_string(),
                enable_periodic_sync: false,
            },
            QueueSummaryView {
                queue_name: "Synchronization Queue".to_string(),
                is_running: false,
                max_concurrent_files: 2,
                total_items: 0,
                active_items: 0,
                queued_items: 0,
                paused_items: 0,
                completed_items: 0,
                error_items: 0,
                enable_scheduled_start: false,
                start_time_hhmm: "02:00".to_string(),
                enable_scheduled_stop: false,
                stop_time_hhmm: "06:00".to_string(),
                enable_periodic_sync: true,
            },
        ],
        free_disk_bytes: 120 * 1024 * 1024 * 1024,
        items,
        ..Default::default()
    }
}

// ============================================================================
// Suite 1: All 11 Options Tabs + 7 Sub-Modals + Cancel Deep-Copy Rollback
// ============================================================================
#[test]
fn options_11_tabs_and_7_submodals_cancel_rollback_and_apply() {
    assert_eq!(OptionsTab::ALL.len(), 11);

    let mut live_cfg = AppConfig {
        categories: AppConfig::default_categories(&PathBuf::from("C:\\Users\\Test\\Downloads")),
        queues: AppConfig::default_queues(),
        debrid_accounts: AppConfig::default_debrid_accounts(),
        ..Default::default()
    };
    let baseline = live_cfg.clone();

    // 1. Open OptionsDialog, verify exact v1.2.4 11 tabs, 2-row swap, 17 browsers & 14 languages,
    // mutate across tabs + sub-modals, then CANCEL!
    let mut dlg = OptionsDialog::new(&live_cfg, None);
    let expected_titles = [
        "General",
        "File types",
        "Save to",
        "Downloads",
        "Connection",
        "Proxy / Socks",
        "Sites Logins",
        "Dial Up / VPN",
        "Sounds",
        "Debrid & Vault",
        "Updates & P2P",
    ];
    assert_eq!(dlg.tab_strip.multiline_split_index(), Some(6));
    assert_eq!(dlg.browsers_clb.items.len(), KNOWN_BROWSERS.len());
    assert_eq!(
        dlg.browsers_clb.items[0],
        ("Apple Safari".to_string(), false)
    );
    assert_eq!(dlg.browsers_clb.items[1], ("Arc Browser".to_string(), true));
    assert_eq!(
        dlg.browsers_clb.items[2],
        ("Brave Browser".to_string(), true)
    );
    assert_eq!(dlg.lang_dropdown.options().len(), SUPPORTED_LANGUAGES.len());

    let palette =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    let opt_bounds = mhs_ui::RectF::new(
        20.0,
        20.0,
        OPTIONS_DIALOG_WIDTH_DIP,
        OPTIONS_DIALOG_HEIGHT_DIP,
    );
    let mut dl = DrawList::new();
    for (idx, tab) in OptionsTab::ALL.iter().enumerate() {
        dlg.select_tab(*tab);
        assert_eq!(dlg.active_tab(), *tab);
        assert_eq!(dlg.tab_strip.selected_index(), idx);
        assert_eq!(tab.title(), expected_titles[idx]);
    }

    // Verify Win32 TCS_MULTILINE 2-row swap in OptionsDialog draw layout
    dlg.select_tab(OptionsTab::SitesLogins);
    dlg.build_draw_list(opt_bounds, &palette, &mut dl).unwrap();
    assert!(
        dlg.tab_strip.tab_rects()[6].y > dlg.tab_strip.tab_rects()[0].y,
        "Row B (Sites Logins) must swap below Row A when active"
    );
    dlg.select_tab(OptionsTab::General);
    dl.clear();
    dlg.build_draw_list(opt_bounds, &palette, &mut dl).unwrap();
    assert!(
        dlg.tab_strip.tab_rects()[0].y > dlg.tab_strip.tab_rects()[6].y,
        "Row A (General) must swap below Row B when active"
    );

    // Mutate across all 11 tabs in draft only:
    dlg.draft.monitor_clipboard = true; // Tab 0: General
    dlg.draft.auto_capture_extensions = "zip mp4".to_string(); // Tab 1: File types
    dlg.draft.set_server_file_timestamp = true; // Tab 2: Save to
    dlg.draft.auto_extract_archives = true; // Tab 3: Downloads
    dlg.draft.default_max_connections = 64; // Tab 4: Connection
    dlg.draft.allow_more_than_32_connections = true;
    dlg.draft.use_http_proxy = true; // Tab 5: Proxy / Socks
    dlg.draft.proxy_address = "10.20.30.40".to_string();
    dlg.draft.proxy_port = 8888;
    dlg.draft.dns_mode = "EncryptedDoH".to_string();
    dlg.draft.site_logins.push(SiteLoginCredential {
        server_pattern: "members.example.com".to_string(),
        user_name: "alice".to_string(),
        password: SecretString::new_plain("secret".to_string()),
        ..Default::default()
    }); // Tab 6: Sites Logins
    dlg.draft.redial_if_disconnected = true; // Tab 7: Dial Up / VPN
    dlg.draft.play_sound_complete = true; // Tab 8: Sounds
    dlg.draft.remote_web_enabled = true; // Tab 9: Debrid & Vault
    dlg.draft.theme_name = "Midnight Nord".to_string();
    dlg.draft.ui_scale_percent = 125;
    dlg.draft.torrent_listen_port = 51415; // Tab 10: Updates & P2P

    // Exercise Phase 2 sub-modals too:
    let mut add_browser_modal = AddBrowserModal::new();
    add_browser_modal
        .exe_path_input
        .set_text(r"C:\Apps\waterfox-custom.exe");
    add_browser_modal
        .apply_to_draft(&mut dlg.draft)
        .expect("apply add browser modal");

    let mut keys_modal = ShortcutKeysModal::new(&dlg.draft);
    keys_modal.prevent_dropdown.select(Some(1));
    keys_modal.apply_to_draft(&mut dlg.draft);
    assert_eq!(dlg.draft.prevent_key_name, "Ctrl");

    let mut ctx_modal = ContextMenuModal::new(&dlg.draft);
    ctx_modal.dl_all.checked = false;
    ctx_modal.apply_to_draft(&mut dlg.draft);

    let mut dp_modal = DownloadPanelsModal::new(&dlg.draft);
    dp_modal.min_video_kb_input.set_text("600");
    dp_modal
        .apply_to_draft(&mut dlg.draft)
        .expect("apply download panels modal");
    assert_eq!(dlg.draft.min_video_size_kb, 600);

    // Exercise all 7 sub-modals against the draft:
    let mut login_modal = SiteLoginModal::new(None);
    login_modal.server_input.set_text("dl.example.org");
    login_modal.user_input.set_text("bob");
    login_modal.password_input.set_text("pw123");
    login_modal
        .apply_to_draft(&mut dlg.draft)
        .expect("apply site login modal");

    let mut cat_modal = CategoryEditorModal::new(None, &PathBuf::from("C:\\Downloads"));
    cat_modal.name_input.set_text("ISOs");
    cat_modal.extensions_input.set_text("iso img");
    cat_modal.folder_input.set_text("C:\\Downloads\\ISOs");
    cat_modal
        .apply_to_draft(&mut dlg.draft)
        .expect("apply category modal");

    let mut proxy_modal = ProxyBypassModal::new(&dlg.draft);
    proxy_modal
        .excluded_sites_input
        .set_text("localhost *.corp.internal");
    proxy_modal
        .apply_to_draft(&mut dlg.draft)
        .expect("apply proxy bypass modal");

    let mut filetypes_modal = FileTypesExclusionsModal::new(&dlg.draft);
    filetypes_modal.extensions_input.set_text("zip rar iso");
    filetypes_modal.capture_min_size_kb = 1024;
    filetypes_modal
        .apply_to_draft(&mut dlg.draft)
        .expect("apply filetypes modal");

    let mut debrid_modal = DebridAccountModal::new("Real-Debrid", None);
    debrid_modal.enabled.checked = true;
    debrid_modal.username_input.set_text("debrid_user");
    debrid_modal.token_input.set_text("tok_123456");
    debrid_modal
        .apply_to_draft(&mut dlg.draft)
        .expect("apply debrid modal");

    let mut browser_modal = BrowserIntegrationModal::new(&dlg.draft);
    browser_modal.prevent_key = "Ctrl".to_string();
    browser_modal.force_key = "Shift+Alt".to_string();
    browser_modal.min_video_kb = 500;
    browser_modal
        .apply_to_draft(&mut dlg.draft)
        .expect("apply browser integration modal");

    // Low contrast custom theme MUST fail closed WCAG check!
    let mut bad_theme_modal = CustomThemeWcagModal::new("LowContrast");
    bad_theme_modal.bg_main_input.set_text("#FFFFFF");
    bad_theme_modal.text_primary_input.set_text("#EEEEEE");
    assert!(
        bad_theme_modal.validate_wcag().is_err(),
        "WCAG low contrast preset must fail validation"
    );
    assert!(bad_theme_modal.primary_contrast_ratio().unwrap() < 4.5);

    // High contrast valid custom theme passes WCAG check:
    let mut good_theme_modal = CustomThemeWcagModal::new("OceanNight");
    good_theme_modal.bg_main_input.set_text("#0B1622");
    good_theme_modal.bg_card_input.set_text("#122335");
    good_theme_modal.bg_sidebar_input.set_text("#09111B");
    good_theme_modal.accent_input.set_text("#38BDF8");
    good_theme_modal.text_primary_input.set_text("#F0F9FF");
    good_theme_modal.text_secondary_input.set_text("#94A3B8");
    good_theme_modal.grid_alt_input.set_text("#162A40");
    good_theme_modal
        .validate_wcag()
        .expect("high-contrast theme passes WCAG");
    assert!(good_theme_modal.primary_contrast_ratio().unwrap() >= 4.5);
    assert!(good_theme_modal.wcag_status_label().contains("PASS"));
    good_theme_modal
        .apply_to_draft(&mut dlg.draft)
        .expect("apply custom theme modal");

    // Cancel discards ALL draft edits cleanly -> zero mutations on live_cfg!
    let outcome = dlg.cancel();
    assert!(matches!(outcome, OptionsOutcome::Cancelled));
    assert_eq!(
        live_cfg, baseline,
        "Cancel must leave live AppConfig completely unchanged"
    );

    // 2. Apply emits EngineCommand::UpdateConfig with validated mutations!
    let mut dlg2 = OptionsDialog::new(&live_cfg, None);
    dlg2.draft.theme_name = "Midnight Nord".to_string();
    dlg2.draft.ui_scale_percent = 125;
    dlg2.draft.proxy_port = 99999;
    assert!(dlg2.apply().is_err(), "invalid proxy port must fail apply");
    dlg2.draft.proxy_port = 8080;

    let cmd = dlg2.apply().expect("valid draft applies cleanly");
    match cmd {
        EngineCommand::UpdateConfig(updated) => {
            assert_eq!(updated.theme_name, "Midnight Nord");
            assert_eq!(updated.ui_scale_percent, 125);
            live_cfg = *updated;
        }
        other => panic!("expected EngineCommand::UpdateConfig, got {other:?}"),
    }
    assert_ne!(live_cfg, baseline);
    assert_eq!(live_cfg.theme_name, "Midnight Nord");

    // Verify DrawList renders without panic for each of the 11 tabs using ThemePaletteRuntime
    let palette =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    let mut dl = DrawList::new();
    for tab in OptionsTab::ALL {
        dlg2.select_tab(tab);
        dl.clear();
        dlg2.build_draw_list(
            mhs_ui::RectF::new(20.0, 20.0, 680.0, 560.0),
            &palette,
            &mut dl,
        )
        .expect("render options tab");
        assert!(!dl.commands().is_empty());
    }
}

// ============================================================================
// Suite 2: All 20+ Dialog Families Instantiate, Validate, Render & Emit Commands
// ============================================================================
#[test]
fn all_20_dialog_families_instantiate_validate_and_emit_commands() {
    let mut cfg = AppConfig {
        categories: AppConfig::default_categories(&PathBuf::from("C:\\Users\\Test\\Downloads")),
        queues: AppConfig::default_queues(),
        debrid_accounts: AppConfig::default_debrid_accounts(),
        ..Default::default()
    };
    let palette =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    let bounds = mhs_ui::RectF::new(10.0, 10.0, 760.0, 540.0);
    let base_dir = PathBuf::from("C:\\Users\\Test\\Downloads");
    let store_dir = PathBuf::from("C:\\Users\\Test\\AppData\\Local\\ShihabMehediIDM");
    let mut dl = DrawList::new();

    // Common invalid validator assertions
    assert!(validate_port(0).is_err());
    assert!(validate_port(65536).is_err());
    assert!(validate_port(8463).is_ok());
    assert!(validate_hhmm("25:99").is_err());
    assert!(validate_hhmm("abc").is_err());
    assert_eq!(validate_hhmm("7:5").unwrap(), "07:05");
    assert!(
        validate_download_url("magnet:?xt=urn:btih:0123456789abcdef\r\n").is_err(),
        "magnet URI with trailing CRLF control chars must be rejected"
    );
    assert!(
        validate_http_only_url("https://example.com/\n").is_err(),
        "http URL with trailing LF must be rejected"
    );

    // 1. AddDownloadDialog (Add & Edit + Duplicate check + category auto-match + save_dir safety)
    let mut add_dlg = AddDownloadDialog::new_add(&cfg, Some("javascript:alert(1)"), &base_dir);
    add_dlg.set_store_base_dir(store_dir.clone());
    assert!(
        add_dlg.validate(&cfg).is_err(),
        "javascript: scheme must fail"
    );
    add_dlg
        .url_input
        .set_text("https://cdn.example.com/archive.zip");
    add_dlg.auto_match_category_and_path(&cfg, &base_dir);
    assert_eq!(add_dlg.selected_category(), "Compressed");
    // Unsafe save directory MUST fail both validate() and to_engine_command()!
    let orig_safe_dir = add_dlg.save_dir_input.text().to_string();
    add_dlg.save_dir_input.set_text(r"C:\Windows\System32");
    assert!(
        add_dlg.validate(&cfg).is_err(),
        "System32 save_dir must fail AddDownloadDialog::validate"
    );
    assert!(
        add_dlg.to_engine_command(true, &cfg, &store_dir).is_err(),
        "System32 save_dir must fail AddDownloadDialog::to_engine_command without raw fallback"
    );
    add_dlg.save_dir_input.set_text(&orig_safe_dir);

    let existing = [sample_row("existing-1", DownloadStatus::Completed, false)];
    let mut dup_dlg = AddDownloadDialog::new_add(
        &cfg,
        Some("https://cdn.example.com/releases/existing-1.zip"),
        &base_dir,
    );
    assert!(matches!(
        dup_dlg.check_duplicate(&existing),
        DuplicateCheckResult::DuplicateCompleted { .. }
    ));
    let add_cmd = add_dlg
        .to_engine_command(true, &cfg, &store_dir)
        .expect("valid add download command");
    assert!(matches!(add_cmd, EngineCommand::AddDownload(_)));
    let edit_dlg = AddDownloadDialog::new_edit(&existing[0], &cfg);
    assert!(matches!(
        edit_dlg.mode,
        AddDownloadMode::EditDownload { .. }
    ));
    dl.clear();
    add_dlg.build_draw_list(bounds, &palette, &mut dl).unwrap();
    assert!(!dl.commands().is_empty());

    // 2. ProgressDialog (3+3 tabs, unit toggle, speed limit validation, pause/resume/cancel)
    let tor_row = sample_row("tor-1", DownloadStatus::Downloading, true);
    let mut prog = ProgressDialog::new(&tor_row, SpeedUnit::MegaBytesPerSec);
    assert_eq!(prog.tabs.tabs().len(), 6, "torrent row exposes 3+3=6 tabs");
    prog.update_from_row(&tor_row, Some(&[PieceState::Completed, PieceState::Active]));
    dl.clear();
    prog.build_draw_list(bounds, &palette, &mut dl).unwrap();
    assert!(
        dl.commands()
            .iter()
            .any(|c| matches!(c, DrawCommand::FillRoundedRectHorizontalGradient { .. }))
    );
    assert!(dl.contains_text("50.0%"));
    assert!(dl.contains_text("Yes (SHA-1 Verified)"));
    assert!(dl.contains_text("Start positions and download progress by connections"));
    assert_eq!(prog.toggle_speed_unit(), SpeedUnit::MegaBitsPerSec);
    assert!(prog.set_item_speed_limit_kbps(0).is_err());
    assert!(prog.set_item_speed_limit_kbps(512).is_ok());
    assert!(matches!(prog.pause_command(), EngineCommand::Pause { .. }));
    assert!(matches!(
        prog.resume_command(),
        EngineCommand::Resume { .. }
    ));
    assert!(matches!(
        prog.cancel_command(false),
        EngineCommand::Remove { .. }
    ));
    prog.select_tab(ProgressTab::Files);
    dl.clear();
    prog.build_draw_list(bounds, &palette, &mut dl).unwrap();
    assert!(!dl.commands().is_empty());

    // 3. PropertiesDialog (validate bad URL, copy hash, render)
    let mut props = PropertiesDialog::new(&tor_row, &cfg);
    props.url_input.set_text("file:///C:/Windows/win.ini");
    assert!(props.validate(&cfg).is_err());
    props
        .url_input
        .set_text("https://cdn.example.com/releases/tor-1.zip");
    assert!(props.validate(&cfg).is_ok());
    let mut clip = MemoryClipboard::default();
    assert!(props.copy_hash_to_clipboard(&mut clip));
    assert_eq!(clip.text(), tor_row.sha256_hex);
    dl.clear();
    props.build_draw_list(bounds, &palette, &mut dl).unwrap();
    assert!(!dl.commands().is_empty());

    // 4. AboutDialog (developer profile from https://sshihabb007.github.io/ + circular avatar + clickable links)
    let about = AboutDialog::new(&cfg, false, 12);
    dl.clear();
    about.build_draw_list(bounds, &palette, &mut dl).unwrap();
    assert!(dl.contains_text("Mehedi Hasan Shihab"));
    assert!(dl.contains_text("Sr. Software Engineer"));
    assert!(dl.contains_text("BERI"));
    assert!(dl.contains_text("AIUB"));
    assert!(dl.contains_text("https://sshihabb007.github.io/"));
    assert!(dl.contains_text("https://github.com/sshihabb007"));
    assert!(dl.contains_text("https://www.linkedin.com/in/mehedi-hasan-shihab"));
    assert!(dl.contains_text("https://www.facebook.com/sshihabb007/"));
    assert!(dl.contains_text("sshihabb007@gmail.com"));
    assert!(
        dl.commands()
            .iter()
            .any(|c| matches!(c, mhs_ui::DrawCommand::DrawAuthorAvatar { .. })),
        "AboutDialog must render circular developer avatar"
    );
    for (act, expected) in [
        ("about_portfolio", "https://sshihabb007.github.io/"),
        ("about_github", "https://github.com/sshihabb007"),
        (
            "about_linkedin",
            "https://www.linkedin.com/in/mehedi-hasan-shihab",
        ),
        ("about_facebook", "https://www.facebook.com/sshihabb007/"),
        (
            "about_email",
            "mailto:sshihabb007@gmail.com?subject=MHS%20Download%20Manager",
        ),
        (
            "about_repo",
            "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-",
        ),
    ] {
        let got = about
            .external_url_for_action(act)
            .expect("known about link");
        assert_eq!(got, expected);
        assert!(
            mhs_core::ssrf::validate_external_uri(got, false).is_ok(),
            "about link must pass external URI validation: {got}"
        );
    }

    // Verify embedded author_shihab.jpg decodes to a circular premultiplied BGRA avatar
    // and official mdm.ico loads as shared small/big HICONs (never generic IDI_APPLICATION)
    // (serialize GDI+/USER init against process-wide GetGuiResources soak measurements)
    let (aw, ah, abgra) = {
        let _gdi_guard = WIN32_SOAK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sm_icon = mhs_ui::load_shared_app_hicon(true);
        let lg_icon = mhs_ui::load_shared_app_hicon(false);
        assert!(
            !sm_icon.is_invalid(),
            "small tray/window HICON must be valid"
        );
        assert!(
            !lg_icon.is_invalid(),
            "large taskbar/window HICON must be valid"
        );
        let default_app = unsafe {
            windows::Win32::UI::WindowsAndMessaging::LoadIconW(
                None,
                windows::Win32::UI::WindowsAndMessaging::IDI_APPLICATION,
            )
            .unwrap_or_default()
        };
        assert_ne!(
            sm_icon, default_app,
            "tray icon must load official mdm.ico, not generic IDI_APPLICATION"
        );
        assert_ne!(
            lg_icon, default_app,
            "window icon must load official mdm.ico, not generic IDI_APPLICATION"
        );
        assert_eq!(
            sm_icon,
            mhs_ui::load_shared_app_hicon(true),
            "shared tray HICON must be cached without leaking new USER handles"
        );
        mhs_ui::decoded_author_avatar_bgra()
            .expect("embedded assets/author_shihab.jpg must decode cleanly via GDI+")
    };
    assert_eq!((*aw, *ah), (192, 192));
    assert_eq!(abgra.len(), (192 * 192 * 4) as usize);
    assert_eq!(
        abgra[3], 0,
        "top-left corner outside circle must be transparent"
    );
    let center_idx = ((96 * 192 + 96) * 4) as usize;
    assert_eq!(
        abgra[center_idx + 3],
        255,
        "center pixel inside circle must be opaque"
    );

    // Verify UiRouter sizes AboutDialog cleanly and routes Portfolio link click to open_url_request
    let mut about_router = UiRouter::new();
    about_router.set_about_runtime_info(false, 7);
    about_router.open(DialogId::About, &cfg, None);
    let (aw_dip, ah_dip) = about_router
        .preferred_size()
        .expect("AboutDialog must expose preferred size");
    assert_eq!(
        (aw_dip, ah_dip),
        (
            mhs_ui::windows::ABOUT_DIALOG_WIDTH_DIP,
            mhs_ui::windows::ABOUT_DIALOG_HEIGHT_DIP
        )
    );
    let about_bounds = mhs_ui::RectF::new(0.0, 0.0, aw_dip, ah_dip);
    dl.clear();
    about_router
        .build_draw_list(about_bounds, &palette, &mut dl)
        .unwrap();
    // Click on the Visit Portfolio footer button (leftmost button in the 5-button FlexEnd row)
    let mut dummy_clip = MemoryClipboard::default();
    let click_out = about_router.handle_left_click(160.0, ah_dip - 22.0, &cfg, &mut dummy_clip);
    assert_eq!(
        click_out.open_url_request.as_deref(),
        Some("https://sshihabb007.github.io/")
    );
    assert!(
        !click_out.closed,
        "opening portfolio link must keep About dialog open"
    );

    // Click inline Facebook link inside Developer card (header 36 + hero 184 + gap 10 + row6 142 + 10 = y 382)
    let fb_out = about_router.handle_left_click(260.0, 382.0, &cfg, &mut dummy_clip);
    assert_eq!(
        fb_out.open_url_request.as_deref(),
        Some("https://www.facebook.com/sshihabb007/")
    );
    assert!(!fb_out.closed);

    // 5. QuickAddDialog
    let mut quick = QuickAddDialog::new();
    quick.url_input.set_text("javascript:alert(1)");
    assert!(quick.to_engine_command(&cfg, &base_dir).is_err());
    quick.url_input.set_text("https://example.org/file.exe");
    assert!(matches!(
        quick.to_engine_command(&cfg, &base_dir).unwrap(),
        EngineCommand::AddDownload(_)
    ));
    dl.clear();
    quick.build_draw_list(bounds, &palette, &mut dl).unwrap();

    // 6. SpeedLimiterDialog
    let mut lim = SpeedLimiterDialog::new(false, 2048);
    lim.enabled.checked = true;
    lim.limit_input.set_text("0");
    assert!(lim.to_engine_command().is_err());
    lim.limit_input.set_text("4096");
    assert!(matches!(
        lim.to_engine_command().unwrap(),
        EngineCommand::SetGlobalSpeedLimit {
            enabled: true,
            limit_kbps: 4096
        }
    ));
    dl.clear();
    lim.build_draw_list(bounds, &palette, &mut dl).unwrap();

    // 7. CompletionPopupDialog
    let mut comp = CompletionPopupDialog::new(vec![existing[0].clone()], &cfg);
    comp.set_snooze(SnoozeChoice::UntilRestart, &mut cfg);
    assert_eq!(cfg.complete_dialog_snooze_until_utc, "RESTART");
    comp.set_snooze(SnoozeChoice::NoSnooze, &mut cfg);
    assert!(cfg.complete_dialog_snooze_until_utc.is_empty());
    dl.clear();
    comp.build_draw_list(bounds, &palette, &mut dl).unwrap();

    // 8. DeleteConfirmDialog
    let mut del_dlg = DeleteConfirmDialog::new(vec![existing[0].clone()], false);
    del_dlg.also_delete_disk_files.checked = true;
    let del_cmds = del_dlg.to_engine_commands();
    assert_eq!(del_cmds.len(), 1);
    assert!(matches!(
        del_cmds[0],
        EngineCommand::Remove {
            delete_file: true,
            ..
        }
    ));

    // 9. RegistrationDialog & 10. TellAFriendDialog
    let reg = RegistrationDialog::new(&cfg);
    assert!(matches!(
        reg.check_updates_command(),
        EngineCommand::TriggerUpdateCheck
    ));
    let mut tell = TellAFriendDialog::new(&cfg);
    assert!(tell.copy_link(&mut clip));
    assert!(clip.text().contains("github.com"));

    // 11. SchedulerDialog
    let mut sched = SchedulerDialog::new(&cfg, &existing);
    sched.start_time_input.set_text("99:99");
    assert!(sched.validate_selected().is_err());
    sched.start_time_input.set_text("02:30");
    sched.stop_time_input.set_text("06:45");
    sched.once_date_input.set_text("2026-12-31");
    assert!(sched.apply_to_config(&mut cfg).is_ok());
    dl.clear();
    sched.build_draw_list(bounds, &palette, &mut dl).unwrap();

    // 12. BatchDownloadDialog + 13. SiteGrabberDialog + 14. ImportExportDialog
    let mut grab = SiteGrabberDialog::new("javascript:alert(1)");
    grab.discovered_urls
        .push(("https://example.org/files/a.zip".into(), "zip".into(), true));
    assert!(
        grab.to_engine_command(true).is_err(),
        "SiteGrabberDialog::to_engine_command must validate start_url"
    );
    let mut grab = SiteGrabberDialog::new("https://example.org/files/");
    assert_eq!(SiteGrabberFilter::ALL.len(), 6);
    grab.discovered_urls
        .push(("https://example.org/files/a.zip".into(), "zip".into(), true));
    assert!(grab.to_engine_command(true).is_ok());
    dl.clear();
    grab.build_draw_list(bounds, &palette, &mut dl).unwrap();

    let ie = ImportExportDialog::new(&existing);
    let ef2 = ie.export_ef2_text();
    let parsed_ef2 = ImportExportDialog::import_text(&ef2).expect("parse exported ef2");
    assert_eq!(parsed_ef2.len(), 1);
    assert_eq!(parsed_ef2[0].url, existing[0].url);
    assert!(matches!(
        ie.to_engine_command(false).unwrap(),
        EngineCommand::AddBatch(_)
    ));

    // 15. TorrentInspectorDialog (3 tabs + selective files + 512-bucket PieceMap + scheme/path safety)
    let mut bad_tor = TorrentInspectorDialog::new("javascript:alert(1)");
    assert!(
        bad_tor.to_engine_command(true, &cfg).is_err(),
        "javascript: URI must be rejected by TorrentInspectorDialog"
    );
    let mut bad_tor_file = TorrentInspectorDialog::new(r"C:\nonexistent\missing.torrent");
    assert!(
        bad_tor_file.to_engine_command(true, &cfg).is_err(),
        "missing/non-bencode local .torrent path must be rejected"
    );
    let mut tor_insp = TorrentInspectorDialog::new(
        "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Ubuntu",
    );
    tor_insp.select_tab(TorrentInspectorTab::PeersTrackersPieceMap);
    tor_insp.pieces = vec![
        PieceState::Completed,
        PieceState::Active,
        PieceState::Missing,
    ];
    assert!(matches!(
        tor_insp.to_engine_command(true, &cfg).unwrap(),
        EngineCommand::AddDownload(_)
    ));
    dl.clear();
    tor_insp.build_draw_list(bounds, &palette, &mut dl).unwrap();

    // 16. CreateTorrentDialog
    let mut ctor = CreateTorrentDialog::new();
    assert!(ctor.validate().is_err(), "empty source path must fail");
    ctor.source_path_input.set_text("C:\\temp\\payload.iso");
    ctor.output_path_input
        .set_text("C:\\temp\\payload.iso.torrent");
    assert!(ctor.validate().is_ok());
    dl.clear();
    ctor.build_draw_list(bounds, &palette, &mut dl).unwrap();

    // 17. MediaHelpersDialog (3 tabs + 4 managed helpers)
    let mut media = MediaHelpersDialog::new(&base_dir);
    assert_eq!(media.helper_rows.len(), 4);
    media.select_tab(MediaHelpersTab::ManagedHelpers);
    dl.clear();
    media.build_draw_list(bounds, &palette, &mut dl).unwrap();

    // 18. RssFeedManagerDialog
    let mut rss = RssFeedManagerDialog::new(&cfg);
    assert!(rss.add_feed("ftp://bad-feed", "*", "", 30).is_err());
    rss.add_feed("https://example.com/feed.xml", "*.mkv", "sample", 15)
        .expect("valid RSS feed");
    assert_eq!(rss.feeds.len(), 1);
    assert!(matches!(
        rss.apply_config(&cfg),
        EngineCommand::UpdateConfig(_)
    ));

    // 19. LanRemotePairingDialog (QR matrix + 8-digit pairing + 10-min countdown + device revoke)
    cfg.paired_remote_devices.push(PairedRemoteDevice {
        device_id: "dev-1".to_string(),
        device_name: "Pixel".to_string(),
        token_hash: "abc".to_string(),
        paired_date: "2026-12-04 10:00:00".to_string(),
        last_seen_ip: "192.168.1.40".to_string(),
        ..Default::default()
    });
    let mut pairing = LanRemotePairingDialog::new(&mut cfg);
    assert_eq!(pairing.pairing_code.len(), 8);
    assert!(!pairing.qr_matrix.is_empty());
    assert!(pairing.countdown_seconds_remaining() > 0);
    assert!(pairing.revoke_device("dev-1"));
    assert!(pairing.paired_devices.is_empty());
    dl.clear();
    pairing.build_draw_list(bounds, &palette, &mut dl).unwrap();

    // 20. NetworkDiagnosticsDialog + 21. SpeedTestDialog + 22. ChecksumToolDialog + 23. CrashRecoveryDialog
    let diag = NetworkDiagnosticsDialog::new(&cfg, true);
    dl.clear();
    diag.build_draw_list(bounds, &palette, &mut dl).unwrap();

    let mut spd_test = SpeedTestDialog::new();
    spd_test.test_url_input.set_text("javascript:bad");
    assert!(spd_test.validate().is_err());
    spd_test
        .test_url_input
        .set_text("https://speed.cloudflare.com/__down?bytes=10485760");
    assert!(spd_test.validate().is_ok());

    let mut cksum = ChecksumToolDialog::new();
    assert!(cksum.verify_file().is_err());

    let crash = CrashRecoveryDialog::new(vec![existing[0].clone()]);
    assert_eq!(crash.resume_all_commands().len(), 1);

    // 24. AutoUpdaterDialog
    let upd_info = UpdateCheckResult {
        ok: true,
        update_available: true,
        current_version: "2.0.0".to_string(),
        latest_version: "2.1.0".to_string(),
        tag_name: "v2.1.0".to_string(),
        release_title: "v2.1.0".to_string(),
        release_notes: "Faster D2D UI & QUIC".to_string(),
        html_url: "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER/releases/tag/v2.1.0"
            .to_string(),
        published_at: "2026-12-04T00:00:00Z".to_string(),
        is_prerelease: false,
        install_mode: InstallMode::Portable,
        primary_asset: Some(GitHubReleaseAsset {
            name: "mdm-portable.zip".to_string(),
            browser_download_url: "https://github.com/test/mdm.zip".to_string(),
            size: 12_582_912,
            content_type: "application/zip".to_string(),
            digest: String::new(),
        }),
        sha256_sums_asset: None,
        extension_zip_asset: None,
        error_message: String::new(),
    };
    let mut updater = AutoUpdaterDialog::new(upd_info);
    updater.start_install_and_restart();
    assert!(matches!(
        updater.stage,
        AutoUpdaterStage::Downloading { .. }
    ));
    assert!(matches!(
        updater.skip_this_version(&mut cfg),
        EngineCommand::UpdateConfig(_)
    ));
    assert_eq!(cfg.skipped_update_version, "2.1.0");
    dl.clear();
    updater.build_draw_list(bounds, &palette, &mut dl).unwrap();

    // Ensure UiRouter opens and renders every DialogId cleanly
    let mut router = UiRouter::new();
    for id in [
        DialogId::AddDownload,
        DialogId::About,
        DialogId::QuickAdd,
        DialogId::SpeedLimiter,
        DialogId::Registration,
        DialogId::TellAFriend,
        DialogId::Options,
        DialogId::Scheduler,
        DialogId::BatchDownload,
        DialogId::SiteGrabber,
        DialogId::ImportExport,
        DialogId::TorrentInspector,
        DialogId::CreateTorrent,
        DialogId::MediaHelpers,
        DialogId::RssFeedManager,
        DialogId::LanRemotePairing,
        DialogId::NetworkDiagnostics,
        DialogId::SpeedTest,
        DialogId::ChecksumTool,
    ] {
        router.open(id, &cfg, None);
        assert!(router.is_open());
    }
}

// ============================================================================
// Suite 3: Batch Expansion ([01-05], [a-c], and MAX_BATCH_URLS = 5_000 Cap)
// ============================================================================
#[test]
fn batch_expansion_padded_numeric_alphabetic_and_oversized_cap() {
    let urls = BatchDownloadDialog::expand_pattern("https://cdn.example.com/archive_[01-05].zip")
        .expect("padded numeric expansion");
    assert_eq!(
        urls,
        vec![
            "https://cdn.example.com/archive_01.zip",
            "https://cdn.example.com/archive_02.zip",
            "https://cdn.example.com/archive_03.zip",
            "https://cdn.example.com/archive_04.zip",
            "https://cdn.example.com/archive_05.zip",
        ]
    );

    let alpha = BatchDownloadDialog::expand_pattern("https://cdn.example.com/part_[a-c].bin")
        .expect("alphabetic expansion");
    assert_eq!(
        alpha,
        vec![
            "https://cdn.example.com/part_a.bin",
            "https://cdn.example.com/part_b.bin",
            "https://cdn.example.com/part_c.bin",
        ]
    );

    // Undersized / reversed / invalid scheme fails closed
    assert!(BatchDownloadDialog::expand_pattern("https://cdn.example.com/p_[05-01].bin").is_err());
    assert!(BatchDownloadDialog::expand_pattern("javascript:alert([01-03])").is_err());

    // Oversized cap (> MAX_BATCH_URLS = 5_000) MUST fail closed cleanly!
    assert_eq!(MAX_BATCH_URLS, 5_000);
    let err = BatchDownloadDialog::expand_pattern("https://cdn.example.com/f_[0001-99999].zip")
        .expect_err("oversized batch range must fail closed");
    assert!(err.contains("5000") || err.contains("exceed") || err.contains("limit"));
}

// ============================================================================
// Suite 4: MainWindowController Active/Idle Zero-Timer Policy & 600ms Coalescing
// ============================================================================
#[test]
fn main_window_controller_zero_idle_timers_600ms_coalescing_tray_and_drop() {
    let cfg = AppConfig::default();
    let mut ctrl = MainWindowController::new(&cfg);

    // Visible + 0 active -> timer stopped!
    let idle_snap = sample_snapshot(0);
    assert_eq!(
        ctrl.sync_from_snapshot(&idle_snap, &cfg),
        RepaintTimerDirective::Unchanged
    );
    assert!(!ctrl.should_run_repaint_timer());

    // Active download while visible -> 60 Hz timer starts!
    let active_snap = sample_snapshot(2);
    assert_eq!(
        ctrl.sync_from_snapshot(&active_snap, &cfg),
        RepaintTimerDirective::Start60Hz
    );
    assert!(ctrl.should_run_repaint_timer());

    // Minimize or hide to tray even while active -> timer STOPS immediately (zero idle wakeups!)
    assert_eq!(
        ctrl.set_window_visibility(true, true),
        RepaintTimerDirective::Stop
    );
    assert!(!ctrl.should_run_repaint_timer());
    assert_eq!(
        ctrl.set_window_visibility(false, false),
        RepaintTimerDirective::Unchanged
    );
    assert!(!ctrl.should_run_repaint_timer());

    // Restore visible while still active -> timer restarts
    assert_eq!(
        ctrl.set_window_visibility(true, false),
        RepaintTimerDirective::Start60Hz
    );
    assert!(ctrl.should_run_repaint_timer());

    // Drop to 0 active -> timer stops!
    assert_eq!(
        ctrl.sync_from_snapshot(&idle_snap, &cfg),
        RepaintTimerDirective::Stop
    );
    assert!(!ctrl.should_run_repaint_timer());

    // 600 ms completion popup coalescing!
    let t0 = Instant::now();
    ctrl.on_download_completed(sample_row("f1", DownloadStatus::Completed, false), &cfg, t0);
    assert!(
        ctrl.poll_completion_coalesce(&cfg, t0 + Duration::from_millis(300))
            .is_none(),
        "must wait 600 ms coalescing window"
    );
    ctrl.on_download_completed(
        sample_row("f2", DownloadStatus::Completed, false),
        &cfg,
        t0 + Duration::from_millis(400),
    );
    assert!(
        ctrl.poll_completion_coalesce(&cfg, t0 + Duration::from_millis(700))
            .is_none(),
        "second completion within 600 ms resets coalesce timer cleanly"
    );
    let popup = ctrl
        .poll_completion_coalesce(&cfg, t0 + Duration::from_millis(1050))
        .expect("coalesced multi-file popup after 600 ms");
    assert_eq!(popup.files.len(), 2);

    // Tray & Floating Drop Target states
    let mut tray = TrayIconState::new(true);
    tray.update_from_snapshot(&active_snap, SpeedUnit::MegaBytesPerSec);
    assert!(tray.tooltip.contains("2 active"));
    let menu = tray.menu_entries();
    assert!(
        menu.iter()
            .any(|(cmd, _, _)| *cmd == TrayMenuCommand::ShowHide)
    );
    assert!(
        menu.iter()
            .any(|(cmd, _, _)| *cmd == TrayMenuCommand::AddUrl)
    );
    assert!(
        menu.iter()
            .any(|(cmd, _, _)| *cmd == TrayMenuCommand::StopAll)
    );
    assert!(
        menu.iter()
            .any(|(cmd, _, _)| *cmd == TrayMenuCommand::TellAFriend)
    );
    assert!(
        menu.iter()
            .any(|(cmd, _, _)| *cmd == TrayMenuCommand::CheckUpdates)
    );
    assert!(
        menu.iter()
            .any(|(cmd, _, _)| *cmd == TrayMenuCommand::About)
    );
    assert!(menu.iter().any(|(cmd, _, _)| *cmd == TrayMenuCommand::Exit));

    let mut drop_state = DropTargetState::new(-1, -1, RectPx::new(0, 0, 1920, 1040));
    drop_state.update_from_snapshot(&active_snap, SpeedUnit::MegaBytesPerSec);
    assert_ne!(drop_state.speed_label, "Drop URL");
    let mut dl = DrawList::new();
    let palette =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    drop_state.build_draw_list(&palette, &mut dl);
    assert!(!dl.commands().is_empty());
}

struct TestOleGuard(bool);
impl TestOleGuard {
    fn init() -> Self {
        let ok = unsafe { OleInitialize(None) }.is_ok();
        Self(ok)
    }
}
impl Drop for TestOleGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { OleUninitialize() };
        }
    }
}

// ============================================================================
// Suite 5: Real Win32 MainWindow + Tray + FloatingDropTarget Handle Soak & Bench
// ============================================================================
#[test]
fn real_win32_main_window_tray_drop_target_handle_soak_and_first_paint_bench() {
    let _guard = WIN32_SOAK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _ole = TestOleGuard::init();

    let cfg = AppConfig::default();
    let dark = ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    let light = ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Classic Light", 125);
    let snap = sample_snapshot(1);

    // Warm up once so process-wide D3D11/DXGI/DirectWrite/Shell/OLE caches settle.
    {
        let mut win = MainWindow::new(
            MainWindowConfig {
                visible: false,
                prefer_warp: true,
                enable_tray: true,
                enable_drop_target: true,
                ..Default::default()
            },
            &cfg,
            dark.clone(),
        )
        .expect("warmup MainWindow");
        assert!(
            win.is_ole_drop_registered(),
            "MainWindow RegisterDragDrop must succeed under OLE STA"
        );
        // Hidden/minimized should never mark should_present_frame() == true
        assert!(!win.should_present_frame());
        win.render_frame(&snap, &cfg).expect("warmup render_frame");
        assert!(!win.needs_render());
        win.open_dialog(DialogId::Options, &cfg, None);
        assert!(win.needs_render());
        win.render_frame(&snap, &cfg)
            .expect("warmup modal render_frame");
        assert!(!win.needs_render());
        // Verify WM_PAINT followed by non-dirty WM_MOUSEMOVE preserves needs_render, while
        // hidden MainWindow keeps should_present_frame() == false (never presents offscreen at 60 Hz).
        unsafe {
            let _ = PostMessageW(Some(win.hwnd()), WM_PAINT, WPARAM(0), LPARAM(0));
            let _ = PostMessageW(Some(win.hwnd()), WM_MOUSEMOVE, WPARAM(0), LPARAM(0));
        }
        pump_thread_messages();
        assert!(
            win.needs_render(),
            "WM_PAINT must mark needs_render=true even when followed by queued WM_MOUSEMOVE"
        );
        assert!(
            !win.should_present_frame(),
            "hidden window must not present frames"
        );
        drop(win);
        pump_thread_messages();
    }

    let proc_handle = unsafe { GetCurrentProcess() };
    let gdi_before = unsafe { GetGuiResources(proc_handle, GR_GDIOBJECTS) };
    let user_before = unsafe { GetGuiResources(proc_handle, GR_USEROBJECTS) };

    for i in 0..8u32 {
        let palette = if i % 2 == 0 {
            dark.clone()
        } else {
            light.clone()
        };
        let mut win = MainWindow::new(
            MainWindowConfig {
                visible: false,
                prefer_warp: true,
                enable_tray: true,
                enable_drop_target: true,
                ..Default::default()
            },
            &cfg,
            palette,
        )
        .expect("soak MainWindow");
        assert!(win.is_ole_drop_registered());
        win.render_frame(&snap, &cfg).expect("soak render_frame");
        win.open_dialog(DialogId::LanRemotePairing, &cfg, None);
        win.render_frame(&snap, &cfg)
            .expect("soak dialog render_frame");
        drop(win);
        pump_thread_messages();

        // Also soak standalone TrayIconController & FloatingDropTarget lifecycle cleanly
        let dummy_drop =
            FloatingDropTarget::new(-1, -1, dark.clone(), true).expect("soak FloatingDropTarget");
        assert!(
            dummy_drop.is_ole_drop_registered(),
            "FloatingDropTarget RegisterDragDrop must succeed under OLE STA"
        );
        let _ = dummy_drop.render_frame(&dark);
        let tray = TrayIconController::new(dummy_drop.hwnd(), true, false)
            .expect("soak TrayIconController");
        drop(tray);
        drop(dummy_drop);
        pump_thread_messages();
    }

    let gdi_after = unsafe { GetGuiResources(proc_handle, GR_GDIOBJECTS) };
    let user_after = unsafe { GetGuiResources(proc_handle, GR_USEROBJECTS) };
    assert!(
        gdi_after <= gdi_before,
        "GDI handle leak detected: before={gdi_before}, after={gdi_after}"
    );
    assert!(
        user_after <= user_before,
        "USER handle leak detected: before={user_before}, after={user_after}"
    );

    // Exercise run_bench_first_paint QPC probe directly
    let qpc_start = mhs_ui::windows::query_performance_counter();
    let qpc_freq = mhs_ui::windows::query_performance_frequency();
    let bench = run_bench_first_paint(qpc_start, qpc_freq, &cfg, None)
        .expect("run_bench_first_paint succeeds");
    assert!(bench.first_paint_ms >= 0.0 && bench.first_paint_ms.is_finite());
    assert!(bench.working_set_mib > 0.1 && bench.working_set_mib.is_finite());
}

// ============================================================================
// Suite 6: Live Modal Input, Focus Cycling, Dropdown/Slider, & Rollback Tests
// ============================================================================
#[test]
fn live_modal_input_hit_testing_dropdown_slider_and_options_rollback() {
    let mut cfg = AppConfig {
        categories: AppConfig::default_categories(&PathBuf::from("C:\\Users\\Test\\Downloads")),
        queues: AppConfig::default_queues(),
        debrid_accounts: AppConfig::default_debrid_accounts(),
        ..Default::default()
    };
    cfg.paired_remote_devices.push(PairedRemoteDevice {
        device_id: "dev-9".to_string(),
        device_name: "Pixel".to_string(),
        token_hash: "xyz".to_string(),
        paired_date: "2026-12-04 12:00:00".to_string(),
        last_seen_ip: "192.168.1.9".to_string(),
        ..Default::default()
    });
    let palette =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    let snap = sample_snapshot(0);
    let mut ctrl = MainWindowController::new(&cfg);
    ctrl.set_paths(
        PathBuf::from("C:\\Users\\Test\\Downloads"),
        Some(PathBuf::from(
            "C:\\Users\\Test\\AppData\\Local\\ShihabMehediIDM",
        )),
    );
    let client_bounds = mhs_ui::RectF::new(0.0, 0.0, 1180.0, 760.0);
    let mods = GridKeyModifiers::default();
    let mut clip = MemoryClipboard::default();
    let mut dl = DrawList::new();

    // 1. AddDownload: type URL live + click Start Download footer button -> emits EngineCommand::AddDownload
    assert_eq!(ctrl.speed_unit, SpeedUnit::MegaBytesPerSec);
    ctrl.router.open(DialogId::AddDownload, &cfg, None);
    dl.clear();
    ctrl.build_draw_list(client_bounds, &snap, &palette, &mut dl)
        .unwrap();
    for ch in "https://cdn.example.com/release.zip".chars() {
        assert!(ctrl.handle_char_with_clipboard(ch, &mut clip));
    }
    let start_center = ctrl
        .router
        .find_hit_rect("add_start")
        .expect("add_start button hitbox")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(
        start_center.x,
        start_center.y,
        mods,
        &cfg,
        &mut clip
    ));
    assert!(!ctrl.router.is_open(), "valid add_start closes modal");
    assert_eq!(ctrl.pending_commands.len(), 1);
    assert!(matches!(
        ctrl.pending_commands[0],
        EngineCommand::AddDownload(_)
    ));
    ctrl.pending_commands.clear();

    // 2. Options: verify 680x560 size, wheel-scroll browsers CheckedListBox, toggle item, Help sub-modal,
    // Connection (tab 4), Proxy/Socks (tab 5) ProxyBypass Escape close, then Cancel -> ZERO commands!
    ctrl.router.open(DialogId::Options, &cfg, None);
    assert_eq!(
        ctrl.router.preferred_size(),
        Some((OPTIONS_DIALOG_WIDTH_DIP, OPTIONS_DIALOG_HEIGHT_DIP))
    );
    assert!(
        ctrl.router.focused_control_id().is_none(),
        "OptionsDialog General tab starts with clean no text focus so arrow keys navigate tabs"
    );
    dl.clear();
    ctrl.build_draw_list(client_bounds, &snap, &palette, &mut dl)
        .unwrap();
    assert_eq!(ctrl.router.last_bounds().width, OPTIONS_DIALOG_WIDTH_DIP);
    assert_eq!(ctrl.router.last_bounds().height, OPTIONS_DIALOG_HEIGHT_DIP);
    assert!(dl.contains_text("Browser/System Integration"));
    assert!(dl.contains_text("Capture downloads from the following browsers:"));

    // Mouse-wheel scroll & click inside browsers CheckedListBox
    assert!(ctrl.handle_wheel(-2.0));
    let clb_rect = ctrl
        .router
        .find_hit_rect("opt_gen_browsers")
        .expect("opt_gen_browsers CheckedListBox hitbox");
    assert!(ctrl.handle_left_click_with_clipboard(
        clb_rect.x + 18.0,
        clb_rect.y + 10.0,
        mods,
        &cfg,
        &mut clip
    ));

    // Help footer button opens OptionsHelp sub-modal; [x] closes ONLY the sub-modal
    let help_center = ctrl
        .router
        .find_hit_rect("opt_help")
        .expect("opt_help footer button")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(
        help_center.x,
        help_center.y,
        mods,
        &cfg,
        &mut clip
    ));
    let sub_close = ctrl
        .router
        .find_hit_rect("modal_close")
        .expect("sub-modal [x] hitbox")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(sub_close.x, sub_close.y, mods, &cfg, &mut clip));
    assert!(ctrl.router.is_open());

    // Clear focus back out of CheckedListBox by clicking tab 4 (Connection) via keyboard VK_RIGHT x4
    for _ in 0..4 {
        assert!(ctrl.handle_key_down_with_clipboard(0x27, mods, false, &cfg, &mut clip));
    }
    let inc_center = ctrl
        .router
        .find_hit_rect("opt_conn_inc")
        .expect("opt_conn_inc button on Connection tab (tab 4)")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(
        inc_center.x,
        inc_center.y,
        mods,
        &cfg,
        &mut clip
    ));
    // Open HostLimits sub-modal on Connection tab (tab 4), type host, verify Escape closes ONLY sub-modal
    let hl_btn = ctrl
        .router
        .find_hit_rect("opt_sub:HostLimits")
        .expect("HostLimits sub-modal button on Connection tab (tab 4)")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(hl_btn.x, hl_btn.y, mods, &cfg, &mut clip));
    for ch in "cdn.example.com".chars() {
        assert!(ctrl.handle_char_with_clipboard(ch, &mut clip));
    }
    assert!(ctrl.handle_key_down_with_clipboard(0x1B, mods, false, &cfg, &mut clip));
    assert!(
        ctrl.router.is_open(),
        "Escape inside sub-modal must close only sub-modal, keeping OptionsDialog open"
    );

    // Advance from Connection (4) to Proxy / Socks (5) and edit inline PAC script URL directly
    assert!(ctrl.handle_key_down_with_clipboard(0x27, mods, false, &cfg, &mut clip));
    let pac_center = ctrl
        .router
        .find_hit_rect("opt_prx_pac")
        .expect("inline opt_prx_pac TextInput on Proxy / Socks tab (tab 5)")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(
        pac_center.x,
        pac_center.y,
        mods,
        &cfg,
        &mut clip
    ));
    for ch in "https://corp.example.com/proxy.pac".chars() {
        assert!(ctrl.handle_char_with_clipboard(ch, &mut clip));
    }
    let cancel_center = ctrl
        .router
        .find_hit_rect("opt_cancel")
        .expect("opt_cancel button")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(
        cancel_center.x,
        cancel_center.y,
        mods,
        &cfg,
        &mut clip
    ));
    assert!(!ctrl.router.is_open());
    assert!(
        ctrl.pending_commands.is_empty(),
        "opt_cancel must discard draft edits with zero emitted UpdateConfig commands"
    );

    // 3. SpeedLimiter: Tab focus + Slider click/drag updates limit_input + Apply emits SetGlobalSpeedLimit
    ctrl.router.open(DialogId::SpeedLimiter, &cfg, None);
    dl.clear();
    ctrl.build_draw_list(client_bounds, &snap, &palette, &mut dl)
        .unwrap();
    let slider_rect = ctrl
        .router
        .find_hit_rect("spd_limit_slider")
        .expect("slider hitbox");
    assert!(ctrl.handle_left_click_with_clipboard(
        slider_rect.x + slider_rect.width * 0.25,
        slider_rect.center().y,
        mods,
        &cfg,
        &mut clip
    ));
    assert!(ctrl.handle_mouse_move(
        slider_rect.x + slider_rect.width * 0.50,
        slider_rect.center().y
    ));
    assert!(ctrl.handle_left_up(
        slider_rect.x + slider_rect.width * 0.50,
        slider_rect.center().y
    ));
    let apply_center = ctrl
        .router
        .find_hit_rect("lim_apply")
        .expect("lim_apply hitbox")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(
        apply_center.x,
        apply_center.y,
        mods,
        &cfg,
        &mut clip
    ));
    assert!(matches!(
        ctrl.pending_commands.as_slice(),
        [EngineCommand::SetGlobalSpeedLimit { .. }]
    ));
    ctrl.pending_commands.clear();

    // 4. Dropdown open & selection click + Tab focus cycling in SiteGrabber
    ctrl.router.open(DialogId::SiteGrabber, &cfg, None);
    dl.clear();
    ctrl.build_draw_list(client_bounds, &snap, &palette, &mut dl)
        .unwrap();
    let before_focus = ctrl.router.focused_control_id().map(str::to_string);
    assert!(ctrl.handle_key_down_with_clipboard(0x09, mods, false, &cfg, &mut clip));
    let after_focus = ctrl.router.focused_control_id().map(str::to_string);
    assert_ne!(before_focus, after_focus, "Tab key must cycle dialog focus");

    let dd_rect = ctrl
        .router
        .find_hit_rect("grab_filter")
        .expect("grab_filter dropdown hitbox");
    assert!(ctrl.handle_left_click_with_clipboard(
        dd_rect.center().x,
        dd_rect.center().y,
        mods,
        &cfg,
        &mut clip
    ));
    // Click second dropdown option (~40 DIP below dropdown box)
    assert!(ctrl.handle_left_click_with_clipboard(
        dd_rect.center().x,
        dd_rect.bottom() + 34.0,
        mods,
        &cfg,
        &mut clip
    ));
    ctrl.router.close();

    // 5. CompletionPopup: snooze action + Open records shell open request without spawning child in tests
    let row = sample_row("done-comp", DownloadStatus::Completed, false);
    ctrl.router
        .open_completion_popup(CompletionPopupDialog::new(vec![row], &cfg));
    dl.clear();
    ctrl.build_draw_list(client_bounds, &snap, &palette, &mut dl)
        .unwrap();
    let snooze_btn = ctrl
        .router
        .find_hit_rect("comp_snooze")
        .expect("comp_snooze button")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(
        snooze_btn.x,
        snooze_btn.y,
        mods,
        &cfg,
        &mut clip
    ));
    let open_btn = ctrl
        .router
        .find_hit_rect("comp_open")
        .expect("comp_open button")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(open_btn.x, open_btn.y, mods, &cfg, &mut clip));
    assert!(!ctrl.router.is_open());
    assert!(ctrl.last_shell_open_request.is_some());
    assert!(
        ctrl.pending_commands
            .iter()
            .any(|c| matches!(c, EngineCommand::UpdateConfig(_)))
    );
    ctrl.pending_commands.clear();

    // 6. LanRemotePairing: Revoke button & Skip update button in AutoUpdater
    ctrl.router.open(DialogId::LanRemotePairing, &cfg, None);
    dl.clear();
    ctrl.build_draw_list(client_bounds, &snap, &palette, &mut dl)
        .unwrap();
    let rev_btn = ctrl
        .router
        .find_hit_rect("rem_revoke:0")
        .expect("rem_revoke:0 hitbox")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(rev_btn.x, rev_btn.y, mods, &cfg, &mut clip));
    let rem_save = ctrl
        .router
        .find_hit_rect("rem_save")
        .expect("rem_save hitbox")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(rem_save.x, rem_save.y, mods, &cfg, &mut clip));
    assert!(matches!(
        ctrl.pending_commands.as_slice(),
        [EngineCommand::UpdateConfig(_)]
    ));
    ctrl.pending_commands.clear();

    ctrl.router.open(DialogId::AutoUpdater, &cfg, None);
    dl.clear();
    ctrl.build_draw_list(client_bounds, &snap, &palette, &mut dl)
        .unwrap();
    let skip_btn = ctrl
        .router
        .find_hit_rect("upd_skip")
        .expect("upd_skip hitbox")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(skip_btn.x, skip_btn.y, mods, &cfg, &mut clip));
    assert!(matches!(
        ctrl.pending_commands.as_slice(),
        [EngineCommand::UpdateConfig(_)]
    ));
    ctrl.pending_commands.clear();

    // 7. AddDownload invalid save_dir stays open on add_start click with ZERO emitted commands
    ctrl.router.open_add_url_with_overrides(
        &cfg,
        "https://cdn.example.com/blocked.zip",
        &PathBuf::from("C:\\Users\\Test\\Downloads"),
        Some(r"C:\Windows\System32"),
        None,
    );
    dl.clear();
    ctrl.build_draw_list(client_bounds, &snap, &palette, &mut dl)
        .unwrap();
    let bad_start = ctrl
        .router
        .find_hit_rect("add_start")
        .expect("add_start button hitbox")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(bad_start.x, bad_start.y, mods, &cfg, &mut clip));
    assert!(
        ctrl.router.is_open(),
        "AddDownloadDialog must remain open when save directory is invalid/unsafe"
    );
    assert!(ctrl.pending_commands.is_empty());
    ctrl.router.close();

    // 8. ProgressDialog live unit toggle, Stop & Save MP4 for yt-dlp items, & TabStrip click
    let mut ytdlp_row = sample_row("prog-live", DownloadStatus::Downloading, false);
    ytdlp_row.is_ytdlp = true;
    ctrl.router.open(DialogId::Progress, &cfg, Some(&ytdlp_row));
    dl.clear();
    ctrl.build_draw_list(client_bounds, &snap, &palette, &mut dl)
        .unwrap();
    let stop_live_btn = ctrl
        .router
        .find_hit_rect("prog_stop_live")
        .expect("prog_stop_live hitbox on yt-dlp download")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(
        stop_live_btn.x,
        stop_live_btn.y,
        mods,
        &cfg,
        &mut clip
    ));
    assert!(matches!(
        ctrl.pending_commands.as_slice(),
        [EngineCommand::StopLiveRecording { target }] if target == "prog-live"
    ));
    ctrl.pending_commands.clear();
    let unit_btn = ctrl
        .router
        .find_hit_rect("prog_unit_toggle")
        .expect("prog_unit_toggle hitbox")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(unit_btn.x, unit_btn.y, mods, &cfg, &mut clip));
    let prog_tabs = ctrl
        .router
        .find_hit_rect("tab_strip")
        .expect("progress tab_strip hitbox");
    assert!(ctrl.handle_left_click_with_clipboard(
        prog_tabs.x + 125.0,
        prog_tabs.center().y,
        mods,
        &cfg,
        &mut clip
    ));
    let prog_slider = ctrl
        .router
        .find_hit_rect("prog_speed_slider")
        .expect("prog_speed_slider hitbox");
    assert!(ctrl.handle_left_click_with_clipboard(
        prog_slider.x + prog_slider.width * 0.4,
        prog_slider.center().y,
        mods,
        &cfg,
        &mut clip
    ));
    assert!(ctrl.handle_left_up(
        prog_slider.x + prog_slider.width * 0.4,
        prog_slider.center().y
    ));
    let prog_close = ctrl
        .router
        .find_hit_rect("prog_close")
        .expect("prog_close hitbox")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(
        prog_close.x,
        prog_close.y,
        mods,
        &cfg,
        &mut clip
    ));
    assert!(!ctrl.router.is_open());
    assert!(
        ctrl.pending_commands
            .iter()
            .any(|c| matches!(c, EngineCommand::SetItemSpeedLimit { id, .. } if id == "prog-live")),
        "dragging prog_speed_slider must emit EngineCommand::SetItemSpeedLimit for prog-live"
    );
    ctrl.pending_commands.clear();

    // 9. OptionsDialog: navigate to SitesLogins (tab 6), add inline site login,
    // return to General (tab 0), pick UI Scale 125% & Speed Unit Mbps from open_upward dropdowns,
    // click opt_ok -> emits UpdateConfig + updates MainWindowController.speed_unit!
    ctrl.router.open(DialogId::Options, &cfg, None);
    dl.clear();
    ctrl.build_draw_list(client_bounds, &snap, &palette, &mut dl)
        .unwrap();
    let opt_tabs = ctrl
        .router
        .find_hit_rect("tab_strip")
        .expect("options tab_strip");
    for _ in 0..6 {
        assert!(ctrl.handle_key_down_with_clipboard(0x27, mods, false, &cfg, &mut clip));
    }
    let srv_inp = ctrl
        .router
        .find_hit_rect("opt_login_srv")
        .expect("opt_login_srv on Sites Logins tab (tab 6)")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(srv_inp.x, srv_inp.y, mods, &cfg, &mut clip));
    for ch in "dl.example.org".chars() {
        assert!(ctrl.handle_char_with_clipboard(ch, &mut clip));
    }
    assert!(ctrl.handle_key_down_with_clipboard(0x09, mods, false, &cfg, &mut clip));
    for ch in "alice".chars() {
        assert!(ctrl.handle_char_with_clipboard(ch, &mut clip));
    }
    let login_add = ctrl
        .router
        .find_hit_rect("opt_add_login_quick")
        .expect("opt_add_login_quick hitbox")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(login_add.x, login_add.y, mods, &cfg, &mut clip));
    assert!(
        ctrl.router.is_open(),
        "OptionsDialog stays open after adding site login"
    );

    // Return from SitesLogins (6) to General (0) by clicking General tab in the top row of multiline tab strip
    assert!(ctrl.handle_left_click_with_clipboard(
        opt_tabs.x + 28.0,
        opt_tabs.y + 12.0,
        mods,
        &cfg,
        &mut clip
    ));
    assert_eq!(
        ctrl.router.active_options().map(|d| d.active_tab()),
        Some(OptionsTab::General)
    );

    let scale_dd = ctrl
        .router
        .find_hit_rect("opt_gen_scale")
        .expect("opt_gen_scale dropdown on General tab");
    assert!(ctrl.handle_left_click_with_clipboard(
        scale_dd.center().x,
        scale_dd.center().y,
        mods,
        &cfg,
        &mut clip
    ));
    // UI Scale popup opens upward (["80%", "100%", "125%", "150%", "175%", "200%"]): item 2 is "125%"
    let scale_list = ctrl
        .router
        .active_options()
        .and_then(|d| d.scale_dropdown.option_list_rect(scale_dd))
        .expect("open opt_gen_scale popup rect");
    assert!(ctrl.handle_left_click_with_clipboard(
        scale_list.x + 12.0,
        scale_list.y + 2.0 + 2.0 * 24.0 + 12.0,
        mods,
        &cfg,
        &mut clip
    ));

    let speed_dd = ctrl
        .router
        .find_hit_rect("opt_gen_speed_unit")
        .expect("opt_gen_speed_unit dropdown on General tab");
    assert!(ctrl.handle_left_click_with_clipboard(
        speed_dd.center().x,
        speed_dd.center().y,
        mods,
        &cfg,
        &mut clip
    ));
    let speed_list = ctrl
        .router
        .active_options()
        .and_then(|d| d.speed_unit_dropdown.option_list_rect(speed_dd))
        .expect("open opt_gen_speed_unit popup rect");
    assert!(ctrl.handle_left_click_with_clipboard(
        speed_list.x + 12.0,
        speed_list.y + 2.0 + 24.0 + 12.0,
        mods,
        &cfg,
        &mut clip
    ));

    // Language upward dropdown: item 1 ("bn - ...")
    let lang_dd = ctrl
        .router
        .find_hit_rect("opt_gen_lang")
        .expect("opt_gen_lang dropdown on General tab");
    assert!(ctrl.handle_left_click_with_clipboard(
        lang_dd.center().x,
        lang_dd.center().y,
        mods,
        &cfg,
        &mut clip
    ));
    let lang_list = ctrl
        .router
        .active_options()
        .and_then(|d| d.lang_dropdown.option_list_rect(lang_dd))
        .expect("open opt_gen_lang popup rect");
    assert!(ctrl.handle_left_click_with_clipboard(
        lang_list.x + 12.0,
        lang_list.y + 2.0 + 21.0 + 10.5,
        mods,
        &cfg,
        &mut clip
    ));

    // Add browser button triggers native file browse and adds custom .exe into CheckedListBox + draft
    let add_br_btn = ctrl
        .router
        .find_hit_rect("opt_browse_add_browser")
        .expect("opt_browse_add_browser button on General tab")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(
        add_br_btn.x,
        add_br_btn.y,
        mods,
        &cfg,
        &mut clip
    ));
    assert!(
        ctrl.router
            .apply_browse_file_result("opt_add_browser", r"C:\Apps\custom-fox.exe")
    );
    assert!(ctrl.router.is_open());

    // Hover state updates cleanly on tab strip and CheckedListBox without false repeats
    assert!(ctrl.handle_mouse_move(opt_tabs.x + 12.0, opt_tabs.y + 8.0));
    assert!(!ctrl.handle_mouse_move(opt_tabs.x + 14.0, opt_tabs.y + 8.0));
    let clb_box = ctrl
        .router
        .find_hit_rect("opt_gen_browsers")
        .expect("opt_gen_browsers hitbox");
    assert!(ctrl.handle_mouse_move(clb_box.x + 20.0, clb_box.y + 8.0));
    assert!(!ctrl.handle_mouse_move(clb_box.x + 24.0, clb_box.y + 8.0));

    // Live typing in Global Hotkey syncs straight into draft on keystroke
    let hk_box = ctrl
        .router
        .find_hit_rect("opt_gen_hotkey")
        .expect("opt_gen_hotkey hitbox")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(hk_box.x, hk_box.y, mods, &cfg, &mut clip));
    assert!(ctrl.handle_key_down_with_clipboard(
        0x41,
        GridKeyModifiers {
            ctrl: true,
            shift: false,
        },
        false,
        &cfg,
        &mut clip,
    ));
    for ch in "Ctrl+Shift+M".chars() {
        assert!(ctrl.handle_char_with_clipboard(ch, &mut clip));
    }

    let opt_ok = ctrl
        .router
        .find_hit_rect("opt_ok")
        .expect("opt_ok hitbox")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(opt_ok.x, opt_ok.y, mods, &cfg, &mut clip));
    assert!(!ctrl.router.is_open());
    assert_eq!(ctrl.speed_unit, SpeedUnit::MegaBitsPerSec);
    match ctrl.pending_commands.as_slice() {
        [EngineCommand::UpdateConfig(updated)] => {
            assert_eq!(updated.ui_scale_percent, 125);
            assert_eq!(updated.default_speed_unit, "Mbps");
            assert_eq!(updated.language_code, "bn");
            assert_eq!(updated.global_hotkey_spec, "Ctrl+Shift+M");
            assert!(
                updated
                    .custom_browser_paths
                    .iter()
                    .any(|p| p == r"C:\Apps\custom-fox.exe"),
                "AddBrowser sub-modal must persist custom_browser_paths"
            );
            assert!(
                updated.enabled_browsers_csv.contains("custom-fox.exe"),
                "AddBrowser sub-modal must enable added executable in CheckedListBox CSV"
            );
            assert!(
                updated
                    .site_logins
                    .iter()
                    .any(|s| s.server_pattern == "dl.example.org" && s.user_name == "alice"),
                "sub-modal SiteLogin must be persisted on OK/Apply"
            );
        }
        other => panic!("expected UpdateConfig, got {other:?}"),
    }
    ctrl.pending_commands.clear();

    // Direct click on header [x] (modal_close) closes OptionsDialog cleanly without saving
    ctrl.router.open(DialogId::Options, &cfg, None);
    dl.clear();
    ctrl.build_draw_list(client_bounds, &snap, &palette, &mut dl)
        .unwrap();
    let close_x = ctrl
        .router
        .find_hit_rect("modal_close")
        .expect("modal_close header [x] hitbox")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(close_x.x, close_x.y, mods, &cfg, &mut clip));
    assert!(!ctrl.router.is_open());
    assert!(ctrl.pending_commands.is_empty());
}

#[test]
fn pairing_live_sync_registration_update_and_updater_live_progress_stages() {
    use mhs_app::{UpdateInstallState, UpdateStatusView};

    let mut cfg = AppConfig {
        categories: AppConfig::default_categories(&PathBuf::from("C:\\Users\\Test\\Downloads")),
        queues: AppConfig::default_queues(),
        debrid_accounts: AppConfig::default_debrid_accounts(),
        ..Default::default()
    };
    let palette =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    let snap = sample_snapshot(0);
    let mut ctrl = MainWindowController::new(&cfg);
    let client_bounds = mhs_ui::RectF::new(0.0, 0.0, 1180.0, 760.0);
    let mods = GridKeyModifiers::default();
    let mut clip = MemoryClipboard::default();
    let mut dl = DrawList::new();

    // 1. Opening LanRemotePairing via Workspace Header Remote QR pill generates CSPRNG code & queues immediate UpdateConfig
    assert!(cfg.remote_pairing_code.is_empty());
    dl.clear();
    ctrl.build_draw_list(client_bounds, &snap, &palette, &mut dl)
        .unwrap();
    let qr_center = ctrl
        .header_pill_rect(WorkspacePillId::RemoteQr)
        .expect("RemoteQr pill hitbox")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(qr_center.x, qr_center.y, mods, &cfg, &mut clip));
    assert_eq!(ctrl.router.active_id(), Some(DialogId::LanRemotePairing));
    let initial_pairing_code = match ctrl.pending_commands.as_slice() {
        [EngineCommand::UpdateConfig(updated)] => {
            assert_eq!(updated.remote_pairing_code.len(), 8);
            assert!(
                updated
                    .remote_pairing_code
                    .chars()
                    .all(|c| c.is_ascii_digit())
            );
            assert!(!updated.remote_pairing_expires_utc.trim().is_empty());
            updated.remote_pairing_code.clone()
        }
        other => panic!("expected immediate UpdateConfig on pairing open, got {other:?}"),
    };
    ctrl.pending_commands.clear();

    // Clicking "rem_regen" immediately rotates CSPRNG code and emits UpdateConfig without closing modal
    dl.clear();
    ctrl.build_draw_list(client_bounds, &snap, &palette, &mut dl)
        .unwrap();
    let regen_btn = ctrl
        .router
        .find_hit_rect("rem_regen")
        .expect("rem_regen hitbox")
        .center();
    let mut saw_distinct_regen = false;
    let mut prev_code = initial_pairing_code;
    for _ in 0..3 {
        ctrl.pending_commands.clear();
        assert!(ctrl.handle_left_click_with_clipboard(
            regen_btn.x,
            regen_btn.y,
            mods,
            &cfg,
            &mut clip
        ));
        assert!(ctrl.router.is_open());
        match ctrl.pending_commands.as_slice() {
            [EngineCommand::UpdateConfig(updated)] => {
                assert_eq!(updated.remote_pairing_code.len(), 8);
                assert!(
                    updated
                        .remote_pairing_code
                        .chars()
                        .all(|c| c.is_ascii_digit())
                );
                if updated.remote_pairing_code != prev_code {
                    saw_distinct_regen = true;
                }
                prev_code = updated.remote_pairing_code.clone();
                cfg = (**updated).clone();
            }
            other => panic!("expected UpdateConfig on rem_regen, got {other:?}"),
        }
    }
    assert!(
        saw_distinct_regen,
        "CSPRNG pairing regeneration must produce fresh distinct codes"
    );
    ctrl.pending_commands.clear();
    ctrl.router.close();

    // 2. Registration "reg_upd" emits CheckForUpdates { force: true } + OpenUpdater and closes dialog
    ctrl.router.open(DialogId::Registration, &cfg, None);
    dl.clear();
    ctrl.build_draw_list(client_bounds, &snap, &palette, &mut dl)
        .unwrap();
    let reg_upd = ctrl
        .router
        .find_hit_rect("reg_upd")
        .expect("reg_upd hitbox")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(reg_upd.x, reg_upd.y, mods, &cfg, &mut clip));
    assert!(!ctrl.router.is_open());
    assert!(matches!(
        ctrl.pending_commands.as_slice(),
        [
            EngineCommand::CheckForUpdates { force: true },
            EngineCommand::OpenUpdater
        ]
    ));
    ctrl.pending_commands.clear();

    // 3. Opening AutoUpdater before any update check starts in Checking and queues CheckForUpdates { force: true }
    ctrl.router.open(DialogId::AutoUpdater, &cfg, None);
    let open_cmds = ctrl.router.take_pending_commands();
    assert!(matches!(
        open_cmds.as_slice(),
        [EngineCommand::CheckForUpdates { force: true }]
    ));

    // Syncing snapshot with live UpdateCheckResult updates the open dialog to UpdateAvailable & shows real version
    let live_res = UpdateCheckResult {
        ok: true,
        update_available: true,
        current_version: "2.0.0".to_string(),
        latest_version: "2.5.0".to_string(),
        tag_name: "v2.5.0".to_string(),
        release_title: "MHS Download Manager v2.5.0".to_string(),
        install_mode: InstallMode::InstalledSetup,
        primary_asset: Some(GitHubReleaseAsset {
            name: "MHS-Download-Manager-Setup.exe".to_string(),
            size: 4_000_000,
            browser_download_url: "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER/releases/download/v2.5.0/Setup.exe".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut upd_snap = sample_snapshot(0);
    upd_snap.update_status = UpdateStatusView {
        update_available: true,
        current_version: "2.0.0".to_string(),
        latest_version: Some("2.5.0".to_string()),
        checking: false,
        latest_result: Some(live_res.clone()),
        install_state: UpdateInstallState::Idle,
        ..Default::default()
    };
    ctrl.sync_from_snapshot(&upd_snap, &cfg);
    dl.clear();
    ctrl.build_draw_list(client_bounds, &upd_snap, &palette, &mut dl)
        .unwrap();
    let dl_text = format!("{dl:?}");
    assert!(
        dl_text.contains("2.5.0"),
        "AutoUpdaterDialog must render real synced version v2.5.0"
    );

    // Clicking "upd_now" emits EngineCommand::ApplyVerifiedUpdate and enters Downloading stage
    let upd_now = ctrl
        .router
        .find_hit_rect("upd_now")
        .expect("upd_now hitbox")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(upd_now.x, upd_now.y, mods, &cfg, &mut clip));
    assert!(matches!(
        ctrl.pending_commands.as_slice(),
        [EngineCommand::ApplyVerifiedUpdate]
    ));
    ctrl.pending_commands.clear();

    // Snapshot updates drive VerifyingSha256 & Failed live UI text cleanly
    upd_snap.update_status.install_state = UpdateInstallState::VerifyingSha256;
    ctrl.sync_from_snapshot(&upd_snap, &cfg);
    dl.clear();
    ctrl.build_draw_list(client_bounds, &upd_snap, &palette, &mut dl)
        .unwrap();
    assert!(format!("{dl:?}").contains("SHA-256"));

    upd_snap.update_status.install_state = UpdateInstallState::Failed("hash mismatch".to_string());
    upd_snap.update_status.last_error = Some("hash mismatch".to_string());
    ctrl.sync_from_snapshot(&upd_snap, &cfg);
    dl.clear();
    ctrl.build_draw_list(client_bounds, &upd_snap, &palette, &mut dl)
        .unwrap();
    assert!(format!("{dl:?}").contains("hash mismatch"));
}

#[test]
fn v124_shell_parity_menubar_ribbon_header_footer_context_menu_and_storage_toggle() {
    use mhs_ui::widgets::{RibbonActionId, SidebarHit};

    let def_cfg = MainWindowConfig::default();
    assert_eq!(def_cfg.width_dip, 1180.0);
    assert_eq!(def_cfg.height_dip, 690.0);
    assert!(def_cfg.title.contains("(Mehedi Hasan Shihab)"));

    let mut cfg = AppConfig {
        categories: AppConfig::default_categories(&PathBuf::from("C:\\Users\\Test\\Downloads")),
        queues: AppConfig::default_queues(),
        debrid_accounts: AppConfig::default_debrid_accounts(),
        ..Default::default()
    };
    cfg.global_speed_limit_kb = 1500;
    let dark = ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    let light = ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Classic Light", 100);

    let mut snap = sample_snapshot(1);
    snap.items
        .push(sample_row("done-1", DownloadStatus::Completed, false));
    snap.items
        .push(sample_row("tor-1", DownloadStatus::Paused, true));
    snap.total_count = snap.items.len();
    snap.completed_count = 1;
    snap.paused_count = 1;

    let mut ctrl = MainWindowController::new(&cfg);
    ctrl.sync_from_snapshot(&snap, &cfg);
    let bounds = mhs_ui::RectF::new(0.0, 0.0, 1180.0, 690.0);
    let mods = GridKeyModifiers::default();
    let mut clip = MemoryClipboard::default();
    let mut dl = DrawList::new();

    // Verify full layout in both dark & light themes: MenuBar, Ribbon, 224 DIP Sidebar, Header, Footer 4 pills
    ctrl.build_draw_list(bounds, &snap, &dark, &mut dl).unwrap();
    // Exact non-overlapping nested taffy bounds verification (prevents parent-origin offset regressions)
    let mb_r = ctrl.menubar_item_rect(MenuBarId::Tasks);
    let sb_r = ctrl.search_box_rect();
    let gd_r = ctrl.grid_rect();
    assert!(
        (mb_r.y - 34.0).abs() < 2.0,
        "Menu bar must sit right under 32 DIP caption, got {mb_r:?}"
    );
    assert!(
        (gd_r.x - 224.0).abs() < 1.0,
        "Grid must start right of 224 DIP sidebar, got {gd_r:?}"
    );
    assert!(
        (sb_r.y - 135.0).abs() < 2.0 && sb_r.x > 224.0,
        "Search box must sit inside 42 DIP workspace header right of sidebar, got {sb_r:?}"
    );
    assert!(
        (gd_r.y - 170.0).abs() < 1.0 && (gd_r.bottom() - (bounds.bottom() - 38.0)).abs() < 1.0,
        "Grid must span between workspace header (y=170) and 38 DIP footer (bottom=652), got {gd_r:?}"
    );
    assert!(dl.contains_text("Tasks"));
    assert!(dl.contains_text("File"));
    assert!(dl.contains_text("Downloads"));
    assert!(dl.contains_text("View"));
    assert!(dl.contains_text("Help"));
    assert!(dl.contains_text("Registration"));
    assert!(dl.contains_text("TRANSFERS"));
    assert!(dl.contains_text("All Downloads (5)"));
    assert!(dl.contains_text("5 items"));
    assert!(dl.contains_text("Torrent"));
    assert!(dl.contains_text("Media / YT"));
    assert!(dl.contains_text("Remote QR"));
    assert!(dl.contains_text("Filter transfers..."));
    assert!(dl.contains_text("Total:"));
    assert!(dl.contains_text("Downloaded:"));
    assert!(dl.contains_text("Speed:"));
    assert!(dl.contains_text("Active Sockets: 4"));

    dl.clear();
    ctrl.build_draw_list(bounds, &snap, &light, &mut dl)
        .unwrap();
    assert!(dl.contains_text("Delete Completed"));

    // 1. DeleteCompleted ribbon button removes completed item without deleting disk file
    ctrl.dispatch_ribbon_action(RibbonActionId::DeleteCompleted, &cfg);
    assert!(ctrl.pending_commands.iter().any(|c| matches!(
        c,
        EngineCommand::Remove { id, delete_file: false } if id == "done-1"
    )));
    ctrl.pending_commands.clear();

    // 2. LocalStorageCard speed link toggles global speed limiter inline
    let spd_toggle = ctrl
        .sidebar
        .hitboxes()
        .iter()
        .find(|h| h.tag == SidebarHit::StorageSpeedToggle)
        .expect("StorageSpeedToggle hitbox")
        .rect
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(
        spd_toggle.x,
        spd_toggle.y,
        mods,
        &cfg,
        &mut clip
    ));
    assert!(matches!(
        ctrl.pending_commands.as_slice(),
        [EngineCommand::SetGlobalSpeedLimit {
            enabled: true,
            limit_kbps: 1500
        }]
    ));
    ctrl.pending_commands.clear();

    // 3. Inline search filter & "×" clear button
    let sb = ctrl.search_box_rect().center();
    assert!(ctrl.handle_left_click_with_clipboard(sb.x, sb.y, mods, &cfg, &mut clip));
    for ch in "tor-1".chars() {
        assert!(ctrl.handle_char_with_clipboard(ch, &mut clip));
    }
    assert_eq!(ctrl.filtered_rows.len(), 1);
    assert_eq!(ctrl.filtered_rows[0].id, "tor-1");
    dl.clear();
    ctrl.build_draw_list(bounds, &snap, &dark, &mut dl).unwrap();
    assert!(dl.contains_text("\u{00D7}"));
    let clr = ctrl.search_clear_rect().center();
    assert!(ctrl.handle_left_click_with_clipboard(clr.x, clr.y, mods, &cfg, &mut clip));
    assert_eq!(ctrl.search_input.text(), "");
    assert_eq!(ctrl.filtered_rows.len(), 5);

    // 4. Row right-click opens Row Context Menu (including Torrent SHA-1 recheck on torrent row "tor-1" at index 4)
    let row4_pt = mhs_ui::PointF::new(
        ctrl.grid_rect().x + 80.0,
        ctrl.grid_rect().y + ctrl.grid.header_height() + ctrl.grid.row_height() * 4.5,
    );
    assert!(ctrl.handle_right_click(row4_pt.x, row4_pt.y, &cfg));
    assert!(ctrl.has_open_floating_popup());
    dl.clear();
    ctrl.build_draw_list(bounds, &snap, &dark, &mut dl).unwrap();
    assert!(dl.contains_text("Resume Download"));
    assert!(dl.contains_text("Force Recheck Torrent (SHA-1)"));
    assert!(dl.contains_text("Move to Queue"));
    assert!(dl.contains_text("Remove + Delete File from Disk..."));

    // Escape closes context menu cleanly without side effects
    assert!(ctrl.handle_key_down_with_clipboard(0x1B, mods, false, &cfg, &mut clip));
    assert!(!ctrl.has_open_floating_popup());

    // 5. Menu bar click opens Tasks popup & hovering View switches popup seamlessly
    let tasks_pt = ctrl.menubar_item_rect(MenuBarId::Tasks).center();
    assert!(ctrl.handle_left_click_with_clipboard(tasks_pt.x, tasks_pt.y, mods, &cfg, &mut clip));
    assert!(ctrl.has_open_floating_popup());
    dl.clear();
    ctrl.build_draw_list(bounds, &snap, &dark, &mut dl).unwrap();
    assert!(dl.contains_text("Add batch download from clipboard"));

    let view_pt = ctrl.menubar_item_rect(MenuBarId::View).center();
    assert!(ctrl.handle_mouse_move(view_pt.x, view_pt.y));
    dl.clear();
    ctrl.build_draw_list(bounds, &snap, &dark, &mut dl).unwrap();
    assert!(dl.contains_text("Show Categories / Transfers Sidebar"));
    assert!(dl.contains_text("UI Scale"));

    // Click "Show Categories / Transfers Sidebar" (first item inside View popup) -> hides sidebar & widens grid
    let prev_grid_w = ctrl.grid_rect().width;
    let first_view_item = mhs_ui::PointF::new(
        view_pt.x + 20.0,
        ctrl.menubar_item_rect(MenuBarId::View).bottom() + 18.0,
    );
    assert!(ctrl.handle_left_click_with_clipboard(
        first_view_item.x,
        first_view_item.y,
        mods,
        &cfg,
        &mut clip
    ));
    assert!(!ctrl.is_sidebar_visible());
    dl.clear();
    ctrl.build_draw_list(bounds, &snap, &dark, &mut dl).unwrap();
    assert!(ctrl.grid_rect().width > prev_grid_w + 150.0);
    assert!(matches!(
        ctrl.pending_commands.as_slice(),
        [EngineCommand::UpdateConfig(updated)] if !updated.show_categories_panel
    ));
}

#[test]
fn v124_standalone_popup_dialogs_and_metadata_preservation() {
    use mhs_app::{AddDownloadRequest, BatchCaptureRequest, BatchLinkEntry};
    use mhs_ui::windows::{
        BATCH_LINKS_WINDOW_HEIGHT_DIP, BATCH_LINKS_WINDOW_WIDTH_DIP, BrowserBatchLinksDialog,
        COMPLETION_BATCH_HEIGHT_DIP, COMPLETION_BATCH_WIDTH_DIP, COMPLETION_SINGLE_HEIGHT_DIP,
        COMPLETION_SINGLE_WIDTH_DIP, FILE_INFO_WINDOW_HEIGHT_DIP, FILE_INFO_WINDOW_WIDTH_DIP,
        PROGRESS_WINDOW_HEIGHT_COLLAPSED_DIP, PROGRESS_WINDOW_HEIGHT_EXPANDED_DIP,
        PROGRESS_WINDOW_WIDTH_DIP, TORRENT_ADD_WINDOW_HEIGHT_DIP, TORRENT_ADD_WINDOW_WIDTH_DIP,
    };

    assert_eq!(FILE_INFO_WINDOW_WIDTH_DIP, 626.0);
    assert_eq!(FILE_INFO_WINDOW_HEIGHT_DIP, 402.0);
    assert_eq!(TORRENT_ADD_WINDOW_WIDTH_DIP, 740.0);
    assert_eq!(TORRENT_ADD_WINDOW_HEIGHT_DIP, 560.0);
    assert_eq!(PROGRESS_WINDOW_WIDTH_DIP, 596.0);
    assert_eq!(PROGRESS_WINDOW_HEIGHT_EXPANDED_DIP, 474.0);
    assert_eq!(PROGRESS_WINDOW_HEIGHT_COLLAPSED_DIP, 318.0);
    assert_eq!(COMPLETION_SINGLE_WIDTH_DIP, 590.0);
    assert_eq!(COMPLETION_SINGLE_HEIGHT_DIP, 285.0);
    assert_eq!(COMPLETION_BATCH_WIDTH_DIP, 490.0);
    assert_eq!(COMPLETION_BATCH_HEIGHT_DIP, 260.0);
    assert_eq!(BATCH_LINKS_WINDOW_WIDTH_DIP, 800.0);
    assert_eq!(BATCH_LINKS_WINDOW_HEIGHT_DIP, 535.0);

    let dl_root = PathBuf::from(r"C:\Users\Test\Downloads");
    let store_dir = PathBuf::from(r"C:\Users\Test\AppData\Local\ShihabMehediIDM");
    let cfg = AppConfig {
        categories: AppConfig::default_categories(&dl_root),
        queues: AppConfig::default_queues(),
        ..Default::default()
    };
    let palette =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    let mut dl = DrawList::new();

    // 1. AddDownloadDialog::from_capture_request (smart googlevideo filename, probe update, metadata preservation)
    let capture_req = AddDownloadRequest {
        url: "https://rr2---sn-xyz.googlevideo.com/videoplayback?mime=video%2Fmp4&itag=137".into(),
        file_name: Some("videoplayback".into()),
        referer: Some("https://www.youtube.com/watch?v=99".into()),
        cookies: Some("VISITOR_INFO1=ok".into()),
        user_agent: Some("Chrome/130".into()),
        origin: Some("https://www.youtube.com".into()),
        audio_url: Some("https://rr2---sn-xyz.googlevideo.com/videoplayback?itag=140".into()),
        audio_size: Some(1_048_576),
        file_size: None,
        mime_type: Some("video/mp4".into()),
        tab_title: Some("System Design Deep Dive".into()),
        quality_label: Some("1080p".into()),
        tab_id: 19,
        post_body: Some("track=1".into()),
        start_immediately: true,
        ..Default::default()
    };
    let mut file_info = AddDownloadDialog::from_capture_request(&cfg, &capture_req, &dl_root, 55);
    assert!(file_info.standalone);
    assert_eq!(file_info.mode, AddDownloadMode::FileInfoCapture);
    assert_eq!(
        file_info.file_name_input.text(),
        "System Design Deep Dive [1080p].mp4"
    );
    assert!(file_info.probing);

    assert!(file_info.apply_probe_result(55, 10_485_760, true, Some("ignored_generic.mp4"), None));
    assert!(!file_info.probing);
    assert!(
        file_info
            .size_resume_badge
            .contains("Resume capability: Yes")
    );
    assert!(file_info.size_resume_badge.contains("audio"));

    // Probe must unconditionally overwrite a pre-populated extension bitrate estimate (> 0)
    let fb_est_req = AddDownloadRequest {
        url: "https://scontent.fdac207-1.fna.fbcdn.net/v/video.mp4".into(),
        file_name: Some("fb_reel.mp4".into()),
        file_size: Some(11_880_000),
        audio_url: Some("https://scontent.fdac207-1.fna.fbcdn.net/v/audio.m4a".into()),
        audio_size: Some(100_000),
        start_immediately: true,
        ..Default::default()
    };
    let mut fb_dlg = AddDownloadDialog::from_capture_request(&cfg, &fb_est_req, &dl_root, 77);
    assert!(fb_dlg.apply_probe_result(77, 262_144, true, None, None));
    assert_eq!(fb_dlg.total_bytes, 362_144);
    match fb_dlg
        .to_engine_command(true, &cfg, &store_dir)
        .expect("fb cmd")
    {
        EngineCommand::AddDownload(boxed) => {
            assert_eq!(boxed.file_size, Some(262_144));
        }
        other => panic!("unexpected cmd: {other:?}"),
    }

    dl.clear();
    file_info
        .build_draw_list(
            mhs_ui::RectF::new(0.0, 0.0, 626.0, 402.0),
            &palette,
            &mut dl,
        )
        .unwrap();
    assert!(dl.contains_text("Download Later"));
    assert!(dl.contains_text("Start Download"));
    assert!(dl.contains_text("Browse..."));

    let start_cmd = file_info
        .to_engine_command(true, &cfg, &store_dir)
        .expect("start cmd");
    match start_cmd {
        EngineCommand::AddDownload(boxed) => {
            assert!(boxed.start_immediately);
            assert!(boxed.open_progress_popup);
            assert_eq!(boxed.audio_url, capture_req.audio_url);
            assert_eq!(boxed.audio_size, Some(1_048_576));
            assert_eq!(boxed.file_size, Some(10_485_760));
            assert_eq!(boxed.quality_label.as_deref(), Some("1080p"));
            assert_eq!(boxed.cookies.as_deref(), Some("VISITOR_INFO1=ok"));
            assert_eq!(boxed.origin.as_deref(), Some("https://www.youtube.com"));
            assert_eq!(boxed.user_agent.as_deref(), Some("Chrome/130"));
            assert_eq!(boxed.post_body.as_deref(), Some("track=1"));
            assert_eq!(boxed.tab_id, 19);
            assert_eq!(boxed.resume_supported, Some(true));
        }
        other => panic!("expected AddDownload, got {other:?}"),
    }

    // Regression: YouTube streams set omit_cookies=true with incognito=false;
    // must NOT check Private / Incognito while still forwarding omit_cookies=true.
    let yt_omit_req = AddDownloadRequest {
        omit_cookies: true,
        incognito: false,
        ..capture_req.clone()
    };
    let mut yt_info = AddDownloadDialog::from_capture_request(&cfg, &yt_omit_req, &dl_root, 56);
    assert!(
        !yt_info.incognito.checked,
        "omit_cookies must not falsely enable Private/Incognito history stripping"
    );
    match yt_info
        .to_engine_command(true, &cfg, &store_dir)
        .expect("yt omit cmd")
    {
        EngineCommand::AddDownload(boxed) => {
            assert!(!boxed.incognito);
            assert!(boxed.omit_cookies);
            assert!(boxed.cookies.is_none());
        }
        other => panic!("expected AddDownload, got {other:?}"),
    }

    let later_cmd = file_info
        .to_engine_command(false, &cfg, &store_dir)
        .expect("later cmd");
    match later_cmd {
        EngineCommand::AddDownload(boxed) => {
            assert!(!boxed.start_immediately);
            assert!(!boxed.open_progress_popup);
            assert_eq!(boxed.queue.as_deref(), Some("Main Download Queue"));
        }
        other => panic!("expected AddDownload, got {other:?}"),
    }

    // 2. TorrentInspectorDialog::from_capture_request (740x560)
    let tor_req = AddDownloadRequest {
        url: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=UbuntuISO".into(),
        start_immediately: true,
        ..Default::default()
    };
    let mut tor_add = TorrentInspectorDialog::from_capture_request(&cfg, &tor_req, &dl_root);
    assert!(tor_add.standalone);
    assert_eq!(tor_add.rename_input.text(), "UbuntuISO");
    assert!(!tor_add.info_hash_hex.is_empty());
    dl.clear();
    tor_add
        .build_draw_list(
            mhs_ui::RectF::new(0.0, 0.0, 740.0, 560.0),
            &palette,
            &mut dl,
        )
        .unwrap();
    assert!(dl.contains_text("Browse..."));

    // 3. ProgressDialog::new_standalone (596x474 expanded <-> 596x318 collapsed, Pause on Cancel, dual bars & connections table)
    let mut row = sample_row("prog-1", DownloadStatus::Downloading, false);
    row.is_ytdlp = true;
    row.percent = 42.5;
    row.server_ip = "203.0.113.42".to_string();
    row.server_country_code = "IN".to_string();
    row.status_text = "Downloading audio (50%)...".to_string();
    let mut prog = ProgressDialog::new_standalone(&row, SpeedUnit::MegaBytesPerSec);
    assert!(prog.standalone);
    assert_eq!(prog.server_ip, "203.0.113.42");
    assert_eq!(prog.server_country_code, "IN");
    assert_eq!(prog.window_title(), "42.5% \u{2014} prog-1.zip");
    assert_eq!(prog.target_window_size_dip(), (596.0, 474.0));

    // Expanded (596x474): verify BOTH Overall gradient bar + SegmentMapBar + 1-based Connections Table + colored Resume capability
    dl.clear();
    prog.build_draw_list(
        mhs_ui::RectF::new(0.0, 0.0, 596.0, 474.0),
        &palette,
        &mut dl,
    )
    .unwrap();
    assert!(dl.commands().iter().any(|c| matches!(
        c,
        DrawCommand::FillRoundedRectHorizontalGradient { start, end, .. }
            if start.token == mhs_ui::ColorToken::ProgressBarGradStart
                && end.token == mhs_ui::ColorToken::ProgressBarGradEnd
    )));
    assert!(dl.contains_text("42.5%"));
    assert!(dl.contains_text("Downloading audio (50%)..."));
    assert!(dl.contains_text("Yes   \u{2022}   Server: [IN] 203.0.113.42"));
    assert!(dl.commands().iter().any(|c| matches!(
        c,
        DrawCommand::DrawText { color, .. } if color.token == mhs_ui::ColorToken::AccentGreen
    )));
    assert!(dl.contains_text("Start positions and download progress by connections"));
    assert!(dl.commands().iter().any(|c| matches!(
        c,
        DrawCommand::FillRect { color, .. } if color.token == mhs_ui::ColorToken::SegmentMapFill
    )));
    assert!(dl.commands().iter().any(|c| matches!(
        c,
        DrawCommand::DrawLine { stroke_width, color, .. }
            if (*stroke_width - 1.5).abs() < 0.01 && color.token == mhs_ui::ColorToken::SegmentMapMarker
    )));
    let texts = dl.collect_texts();
    assert!(
        texts.contains(&"1"),
        "expected 1-based segment index '1', got {texts:?}"
    );
    assert!(
        texts.contains(&"2"),
        "expected 1-based segment index '2', got {texts:?}"
    );
    assert!(dl.contains_text("0 B - "));
    assert!(dl.contains_text("Completed."));
    assert!(dl.contains_text("Receiving data..."));

    // Empty segments + legacy raw percentage status_text -> top Overall bar still renders AND semantic Status / Single stream active shown
    let mut empty_seg_row = sample_row("prog-empty", DownloadStatus::Downloading, false);
    empty_seg_row.segments.clear();
    empty_seg_row.status_text = "99.6%".to_string();
    empty_seg_row.percent = 99.6;
    empty_seg_row.speed_bps = 0.0;
    empty_seg_row.resume_supported = false;
    empty_seg_row.server_ip.clear();
    empty_seg_row.server_country_code.clear();
    prog.update_from_row(&empty_seg_row, None);
    assert_eq!(prog.toggle_speed_unit(), SpeedUnit::MegaBitsPerSec);
    dl.clear();
    prog.build_draw_list(
        mhs_ui::RectF::new(0.0, 0.0, 596.0, 474.0),
        &palette,
        &mut dl,
    )
    .unwrap();
    assert!(
        dl.commands()
            .iter()
            .any(|c| matches!(c, DrawCommand::FillRoundedRectHorizontalGradient { .. }))
    );
    let empty_texts = dl.collect_texts();
    assert_eq!(
        empty_texts.iter().filter(|&&t| t == "99.6%").count(),
        1,
        "raw '99.6%' must appear ONLY on the overall progress bar, never on Status or Connections Table: {empty_texts:?}"
    );
    assert!(dl.contains_text("Downloading"));
    assert!(dl.contains_text("Single stream active"));
    assert!(dl.contains_text("0 bps"));
    assert!(dl.commands().iter().any(|c| matches!(
        c,
        DrawCommand::DrawText { color, .. } if color.token == mhs_ui::ColorToken::AccentAmber
    )));

    // Server IP without country code omits [cc] cleanly
    let mut no_cc_row = empty_seg_row.clone();
    no_cc_row.resume_supported = true;
    no_cc_row.server_ip = "198.51.100.77".to_string();
    prog.update_from_row(&no_cc_row, None);
    dl.clear();
    prog.build_draw_list(
        mhs_ui::RectF::new(0.0, 0.0, 596.0, 474.0),
        &palette,
        &mut dl,
    )
    .unwrap();
    assert!(dl.contains_text("Yes   \u{2022}   Server: 198.51.100.77"));

    // Rebuilding rich status message & fallback
    let mut rebuild_row = empty_seg_row.clone();
    rebuild_row.status = DownloadStatus::Rebuilding;
    rebuild_row.status_text = "Merging video + audio...".to_string();
    prog.update_from_row(&rebuild_row, None);
    dl.clear();
    prog.build_draw_list(
        mhs_ui::RectF::new(0.0, 0.0, 596.0, 474.0),
        &palette,
        &mut dl,
    )
    .unwrap();
    assert!(dl.contains_text("Merging video + audio..."));

    rebuild_row.status_text = "99.6%".to_string();
    prog.update_from_row(&rebuild_row, None);
    dl.clear();
    prog.build_draw_list(
        mhs_ui::RectF::new(0.0, 0.0, 596.0, 474.0),
        &palette,
        &mut dl,
    )
    .unwrap();
    assert!(dl.contains_text("Merging / Finalizing..."));

    // Live indeterminate stream (total_bytes <= 0, downloaded > 0, active) -> "Live" bar & "Stream" row
    let mut live_row = empty_seg_row.clone();
    live_row.total_bytes = -1;
    live_row.downloaded_bytes = 524_288;
    live_row.percent = 0.0;
    live_row.status_text.clear();
    live_row.segments = vec![SegmentChunk {
        segment_index: 1,
        start_byte: 0,
        end_byte: -1,
        downloaded_bytes: 524_288,
        segment_state: "Receiving data...".to_string(),
        ..Default::default()
    }];
    prog.update_from_row(&live_row, None);
    dl.clear();
    prog.build_draw_list(
        mhs_ui::RectF::new(0.0, 0.0, 596.0, 474.0),
        &palette,
        &mut dl,
    )
    .unwrap();
    assert!(dl.contains_text("Live"));
    assert!(dl.contains_text("Stream"));
    assert!(
        dl.commands()
            .iter()
            .any(|c| matches!(c, DrawCommand::FillRoundedRectHorizontalGradient { .. }))
    );

    // Torrent row: SHA-1 Verified resume readout + torrent_pieces sync from row
    let mut tor_prog_row = sample_row("prog-tor", DownloadStatus::Downloading, true);
    tor_prog_row.torrent_pieces = vec![2, 1, 0, 2];
    prog.update_from_row(&tor_prog_row, None);
    assert_eq!(
        prog.torrent_pieces,
        vec![
            PieceState::Completed,
            PieceState::Active,
            PieceState::Missing,
            PieceState::Completed
        ]
    );
    dl.clear();
    prog.build_draw_list(
        mhs_ui::RectF::new(0.0, 0.0, 596.0, 474.0),
        &palette,
        &mut dl,
    )
    .unwrap();
    assert!(dl.contains_text("Yes (SHA-1 Verified)"));
    assert!(dl.contains_text("Peers: 14"));
    assert!(dl.contains_text("Ratio: 0.10"));

    // Restore original row and test collapse to 596x318
    prog.update_from_row(&row, None);
    assert!(!prog.toggle_details());
    assert_eq!(prog.target_window_size_dip(), (596.0, 318.0));
    assert!(matches!(
        prog.standalone_cancel_command(),
        Some(EngineCommand::Pause { ref target }) if target == "prog-1"
    ));
    dl.clear();
    prog.build_draw_list(
        mhs_ui::RectF::new(0.0, 0.0, 596.0, 318.0),
        &palette,
        &mut dl,
    )
    .unwrap();
    assert!(dl.contains_text("Download status"));
    assert!(dl.contains_text("Show details >>"));
    assert!(dl.contains_text("Stop & Save MP4"));
    assert!(
        dl.commands()
            .iter()
            .any(|c| matches!(c, DrawCommand::FillRoundedRectHorizontalGradient { .. }))
    );

    // 4. CompletionPopupDialog::new_standalone (590x285 single / 490x260 batch)
    let mut done1 = sample_row("done-s", DownloadStatus::Completed, false);
    done1.downloaded_bytes = 2_048_000;
    let comp_single = CompletionPopupDialog::new_standalone(vec![done1.clone()], &cfg);
    assert_eq!(comp_single.preferred_window_size_dip(), (590.0, 285.0));
    dl.clear();
    comp_single
        .build_draw_list(
            mhs_ui::RectF::new(0.0, 0.0, 590.0, 285.0),
            &palette,
            &mut dl,
        )
        .unwrap();
    assert!(dl.contains_text("Open With"));

    let comp_batch = CompletionPopupDialog::new_standalone(vec![done1.clone(), done1], &cfg);
    assert_eq!(comp_batch.preferred_window_size_dip(), (490.0, 260.0));

    // 5. BrowserBatchLinksDialog (800x535, hides HTML by default, check/uncheck filtering)
    let mut batch_dlg = BrowserBatchLinksDialog::from_capture_request(&BatchCaptureRequest {
        page_url: "https://example.org/releases".into(),
        page_title: "Releases".into(),
        cookies: String::new(),
        user_agent: String::new(),
        links: vec![
            BatchLinkEntry {
                url: "https://example.org/index.html".into(),
                text: "Home".into(),
                file_type: "html".into(),
                referer: String::new(),
            },
            BatchLinkEntry {
                url: "https://example.org/app.zip".into(),
                text: "App Archive".into(),
                file_type: "zip".into(),
                referer: String::new(),
            },
        ],
        start_immediately: false,
        incognito: true,
        save_directory: None,
    });
    assert_eq!(batch_dlg.selected_count(), 1);
    assert!(batch_dlg.incognito);
    batch_dlg.uncheck_all_visible();
    assert!(batch_dlg.to_engine_command().is_err());
    batch_dlg.check_all_visible();
    match batch_dlg.to_engine_command() {
        Ok(EngineCommand::AddBatch(req)) => {
            assert!(
                req.incognito,
                "BrowserBatchLinksDialog must propagate incognito flag into EngineCommand::AddBatch"
            );
        }
        other => panic!("expected Ok(EngineCommand::AddBatch(_)), got {other:?}"),
    }
}

#[test]
fn real_win32_standalone_popup_manager_handle_soak_and_chrome_config() {
    use mhs_app::{AddDownloadRequest, BatchCaptureRequest, BatchLinkEntry};
    use mhs_ui::windows::{COMPLETION_COALESCE_WINDOW, StandalonePopupManager};
    use mhs_ui::{
        CaptionButton, CaptionButtonConfig, ChromeHitZone, ChromeWindow, ChromeWindowConfig,
        PointPx, classify_nc_hit_test_with_buttons,
    };

    let _guard = WIN32_SOAK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _ole = TestOleGuard::init();

    // 1. Verify CaptionButtonConfig hit-testing for FileInfo / Completion / Resizable chrome layouts
    let file_info_cfg = ChromeWindowConfig {
        resizable: false,
        show_background_minimize: false,
        show_minimize_button: true,
        show_disabled_maximize_slot: true,
        ..Default::default()
    };
    let fi_buttons = CaptionButtonConfig::from_window_config(&file_info_cfg);
    assert!(!fi_buttons.maximize_enabled);
    assert!(fi_buttons.show_maximize);
    let win_rect = RectPx::new(0, 0, 626, 402);
    // Disabled slot 2 (`538..582`) must NOT hit MaximizeRestore; resize edge (`x = 2`) returns Client
    assert_eq!(
        classify_nc_hit_test_with_buttons(
            PointPx::new(560, 10),
            win_rect,
            96.0,
            false,
            32.0,
            0.0,
            fi_buttons,
        ),
        ChromeHitZone::Client
    );
    assert_eq!(
        classify_nc_hit_test_with_buttons(
            PointPx::new(600, 10),
            win_rect,
            96.0,
            false,
            32.0,
            0.0,
            fi_buttons,
        ),
        ChromeHitZone::CaptionButton(CaptionButton::Close)
    );

    // 2. ChromeWindow dynamic set_title + resize_client_dip test (hidden)
    let dark = ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    let light = ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Classic Light", 100);
    {
        let mut chrome = ChromeWindow::new(
            ChromeWindowConfig {
                title: "Initial".into(),
                width_dip: 596.0,
                height_dip: 474.0,
                min_width_dip: 596.0,
                min_height_dip: 318.0,
                resizable: false,
                visible: false,
                top_most: false,
                center_on_screen: true,
                show_background_minimize: true,
                show_minimize_button: true,
                show_disabled_maximize_slot: true,
                ..Default::default()
            },
            dark.clone(),
        )
        .expect("create hidden ChromeWindow");
        chrome.set_title("50.0% \u{2014} file.zip");
        let (_, h_before, _) = chrome.client_size_and_dpi();
        chrome.resize_client_dip(596.0, 318.0);
        let (_, h_after, _) = chrome.client_size_and_dpi();
        assert!(
            h_after < h_before,
            "expected collapse height {h_after} < {h_before}"
        );
        drop(chrome);
        pump_thread_messages();
    }

    let dl_base = PathBuf::from(r"C:\Users\Test\Downloads");
    let store_base = PathBuf::from(r"C:\Users\Test\AppData\Local\ShihabMehediIDM");
    let cfg = AppConfig {
        categories: AppConfig::default_categories(&dl_base),
        queues: AppConfig::default_queues(),
        show_download_complete_dialog: true,
        ..Default::default()
    };

    // Warmup cycle so D3D/D2D/DXGI caches stabilize before measuring handle delta
    {
        let mut mgr = StandalonePopupManager::new_hidden_for_test(
            true,
            dark.clone(),
            &cfg,
            store_base.clone(),
        )
        .expect("warmup popup mgr");
        mgr.enqueue_capture(
            AddDownloadRequest {
                url: "https://example.org/warm.zip".into(),
                start_immediately: true,
                ..Default::default()
            },
            &cfg,
        );
        mgr.open_or_focus_progress(&sample_row("w1", DownloadStatus::Downloading, false), &cfg);
        mgr.render_all_for_test().expect("warmup render");
        mgr.close_all();
        drop(mgr);
        pump_thread_messages();
    }

    let proc_handle = unsafe { GetCurrentProcess() };
    let gdi_before = unsafe { GetGuiResources(proc_handle, GR_GDIOBJECTS) };
    let user_before = unsafe { GetGuiResources(proc_handle, GR_USEROBJECTS) };

    for iter in 0..6u32 {
        let pal = if iter % 2 == 0 {
            dark.clone()
        } else {
            light.clone()
        };
        let mut mgr =
            StandalonePopupManager::new_hidden_for_test(true, pal, &cfg, store_base.clone())
                .expect("soak popup mgr");

        mgr.enqueue_capture(
            AddDownloadRequest {
                url: format!("https://example.org/item_{iter}.zip"),
                start_immediately: true,
                ..Default::default()
            },
            &cfg,
        );
        assert!(mgr.has_active_capture());
        mgr.apply_probe_result(1, 2048, true, None, None);

        let prog_row = sample_row(&format!("p-{iter}"), DownloadStatus::Downloading, false);
        mgr.open_or_focus_progress(&prog_row, &cfg);
        assert_eq!(mgr.open_progress_count(), 1);

        mgr.open_batch_capture(
            BatchCaptureRequest {
                page_url: "https://example.org".into(),
                page_title: "Batch".into(),
                cookies: String::new(),
                user_agent: String::new(),
                links: vec![BatchLinkEntry {
                    url: "https://example.org/f.zip".into(),
                    text: "F".into(),
                    file_type: "zip".into(),
                    referer: String::new(),
                }],
                start_immediately: false,
                incognito: false,
                save_directory: None,
            },
            &cfg,
        );
        assert!(mgr.has_batch_popup());

        let t0 = Instant::now();
        mgr.on_download_completed(
            sample_row(&format!("p-{iter}"), DownloadStatus::Completed, false),
            &cfg,
            t0,
        );
        // Progress popup for finished download closes immediately; Completion opens after 600 ms
        assert_eq!(mgr.open_progress_count(), 0);
        assert!(mgr.has_pending_coalesce());
        mgr.poll_completion_coalesce(
            &cfg,
            t0 + COMPLETION_COALESCE_WINDOW + Duration::from_millis(5),
        );
        assert_eq!(mgr.open_completion_count(), 1);

        mgr.apply_theme(light.clone());
        mgr.render_all_for_test().expect("soak render all popups");
        mgr.close_all();
        drop(mgr);
        pump_thread_messages();
    }

    let gdi_after = unsafe { GetGuiResources(proc_handle, GR_GDIOBJECTS) };
    let user_after = unsafe { GetGuiResources(proc_handle, GR_USEROBJECTS) };
    assert!(
        gdi_after <= gdi_before,
        "Standalone popup GDI handle leak detected: before={gdi_before}, after={gdi_after}"
    );
    assert!(
        user_after <= user_before,
        "Standalone popup USER handle leak detected: before={user_before}, after={user_after}"
    );
}

#[test]
fn options_dialog_dial_up_vpn_private_lan_toggle_roundtrips_via_click_and_keyboard() {
    let mut cfg = AppConfig {
        categories: AppConfig::default_categories(&PathBuf::from(r"C:\Users\Test\Downloads")),
        queues: AppConfig::default_queues(),
        debrid_accounts: AppConfig::default_debrid_accounts(),
        ..Default::default()
    };
    assert!(
        cfg.allow_private_network_downloads,
        "AppConfig default must enable allow_private_network_downloads"
    );

    // 1. Direct OptionsDialog load + apply round-trip for both true and false configs.
    let dlg_default = OptionsDialog::new(&cfg, None);
    assert!(dlg_default.draft.allow_private_network_downloads);

    let mut cfg_disabled = cfg.clone();
    cfg_disabled.allow_private_network_downloads = false;
    let mut dlg_disabled = OptionsDialog::new(&cfg_disabled, None);
    assert!(!dlg_disabled.draft.allow_private_network_downloads);
    dlg_disabled.draft.allow_private_network_downloads = true;
    match dlg_disabled.apply().expect("apply valid options draft") {
        EngineCommand::UpdateConfig(updated) => {
            assert!(updated.allow_private_network_downloads);
        }
        other => panic!("expected EngineCommand::UpdateConfig, got {other:?}"),
    }

    // 2. Full OptionsDialog Tab 7 (Dial Up / VPN) render, non-overlapping layout, mouse click toggle, and OK commit.
    let palette =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    let snap = sample_snapshot(0);
    let mut ctrl = MainWindowController::new(&cfg);
    let client_bounds = mhs_ui::RectF::new(0.0, 0.0, 1180.0, 760.0);
    let mods = GridKeyModifiers::default();
    let mut clip = MemoryClipboard::default();
    let mut dl = DrawList::new();

    ctrl.router.open(DialogId::Options, &cfg, None);
    dl.clear();
    ctrl.build_draw_list(client_bounds, &snap, &palette, &mut dl)
        .unwrap();
    for _ in 0..7 {
        assert!(ctrl.handle_key_down_with_clipboard(0x27, mods, false, &cfg, &mut clip));
    }
    dl.clear();
    ctrl.build_draw_list(client_bounds, &snap, &palette, &mut dl)
        .unwrap();

    assert!(
        dl.contains_text("Allow local LAN / ISP FTP downloads (RFC 1918 & CGNAT)"),
        "Dial Up / VPN tab must render the LAN/ISP-FTP checkbox label"
    );
    assert!(
        dl.contains_text("Allows local network, NAS & ISP media servers (e.g. BDIX/FTP). Loopback & cloud metadata stay blocked."),
        "Dial Up / VPN tab must render the muted explanatory subtext"
    );

    let netwatch_rect = ctrl
        .router
        .find_hit_rect("opt_tog:netwatch")
        .expect("opt_tog:netwatch hitbox on Dial Up / VPN tab");
    let lan_rect = ctrl
        .router
        .find_hit_rect("opt_tog:allow_private_lan")
        .expect("opt_tog:allow_private_lan hitbox on Dial Up / VPN tab");
    let ok_rect = ctrl
        .router
        .find_hit_rect("opt_ok")
        .expect("opt_ok button hitbox");

    assert!(
        lan_rect.y > netwatch_rect.bottom(),
        "LAN checkbox (y={}) must sit cleanly below vpn_grp/netwatch (bottom={})",
        lan_rect.y,
        netwatch_rect.bottom()
    );
    assert!(
        lan_rect.bottom() + 32.0 < ok_rect.y,
        "LAN checkbox + 32 DIP subtext (bottom={}) must stay cleanly above footer OK button (y={})",
        lan_rect.bottom() + 32.0,
        ok_rect.y
    );

    // Click checkbox -> flips true -> false, then click OK -> emits UpdateConfig(false).
    let lan_center = lan_rect.center();
    assert!(ctrl.handle_left_click_with_clipboard(
        lan_center.x,
        lan_center.y,
        mods,
        &cfg,
        &mut clip
    ));
    let ok_center = ok_rect.center();
    assert!(ctrl.handle_left_click_with_clipboard(ok_center.x, ok_center.y, mods, &cfg, &mut clip));
    assert!(!ctrl.router.is_open());

    match ctrl.pending_commands.as_slice() {
        [EngineCommand::UpdateConfig(updated)] => {
            assert!(
                !updated.allow_private_network_downloads,
                "clicking opt_tog:allow_private_lan + OK must persist false"
            );
            cfg = updated.as_ref().clone();
        }
        other => panic!("expected single EngineCommand::UpdateConfig, got {other:?}"),
    }
    ctrl.pending_commands.clear();

    // 3. Re-open with false, navigate via VK_TAB to opt_tog:allow_private_lan, toggle via VK_SPACE, and click OK -> true.
    ctrl.router.open(DialogId::Options, &cfg, None);
    dl.clear();
    ctrl.build_draw_list(client_bounds, &snap, &palette, &mut dl)
        .unwrap();
    for _ in 0..7 {
        assert!(ctrl.handle_key_down_with_clipboard(0x27, mods, false, &cfg, &mut clip));
    }

    let mut reached_lan_toggle = false;
    for _ in 0..16 {
        assert!(ctrl.handle_key_down_with_clipboard(0x09, mods, false, &cfg, &mut clip));
        if ctrl.router.focused_control_id() == Some("opt_tog:allow_private_lan") {
            reached_lan_toggle = true;
            break;
        }
    }
    assert!(
        reached_lan_toggle,
        "VK_TAB must focus opt_tog:allow_private_lan on Tab 7"
    );
    assert!(ctrl.handle_key_down_with_clipboard(0x20, mods, false, &cfg, &mut clip));

    let ok_center_2 = ctrl
        .router
        .find_hit_rect("opt_ok")
        .expect("opt_ok hitbox")
        .center();
    assert!(ctrl.handle_left_click_with_clipboard(
        ok_center_2.x,
        ok_center_2.y,
        mods,
        &cfg,
        &mut clip
    ));
    assert!(!ctrl.router.is_open());

    match ctrl.pending_commands.as_slice() {
        [EngineCommand::UpdateConfig(restored)] => {
            assert!(
                restored.allow_private_network_downloads,
                "VK_SPACE on focused opt_tog:allow_private_lan + OK must persist true"
            );
        }
        other => panic!("expected single EngineCommand::UpdateConfig, got {other:?}"),
    }
}

#[test]
fn ui_scale_125_and_150_layout_and_hit_test_alignment() {
    use mhs_ui::{DEFAULT_DPI, RibbonActionId, RibbonHit};
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClientRect, SendMessageW, WM_LBUTTONDOWN, WM_LBUTTONUP,
    };

    let reg = ThemeRegistry::default();
    let snap = UiSnapshot {
        items: vec![sample_row("scale-1", DownloadStatus::Downloading, false)],
        ..UiSnapshot::default()
    };
    let mods = GridKeyModifiers::default();

    // 1. Controller layout + hit-test round-trip at 100%, 125%, and 150% UI scale.
    for scale_pct in [100i32, 125, 150] {
        let cfg = AppConfig {
            ui_scale_percent: scale_pct,
            ..Default::default()
        };
        let initial_clip_mon = cfg.monitor_clipboard;
        let palette = ThemePaletteRuntime::from_registry(&reg, "Obsidian Dark", scale_pct);
        assert_eq!(palette.scale_percent(), scale_pct);
        let expected_scale = scale_pct as f32 / 100.0;
        assert!(
            (palette.scale_factor() - expected_scale).abs() < 1e-6,
            "scale_factor mismatch at {scale_pct}%"
        );

        let dip_bounds = mhs_ui::RectF::new(
            0.0,
            0.0,
            (1280.0 / expected_scale).max(160.0),
            (900.0 / expected_scale).max(120.0),
        );
        let mut ctrl = MainWindowController::new(&cfg);
        let mut dl = DrawList::new();
        let mut clip = MemoryClipboard::default();

        ctrl.build_draw_list(dip_bounds, &snap, &palette, &mut dl)
            .expect("main window draw list at scaled viewport");
        let opt_ribbon = ctrl
            .ribbon
            .hitboxes()
            .iter()
            .find(|h| h.tag == RibbonHit::Primary(RibbonActionId::Options))
            .expect("Options ribbon button hitbox at scaled viewport")
            .rect;
        assert!(
            opt_ribbon.x >= 0.0
                && opt_ribbon.right() <= dip_bounds.right() + 0.5
                && opt_ribbon.y >= 0.0
                && opt_ribbon.bottom() <= dip_bounds.bottom(),
            "Options ribbon hit {opt_ribbon:?} must lie within scaled dip_bounds {dip_bounds:?} at {scale_pct}%"
        );

        let rc = opt_ribbon.center();
        assert!(ctrl.handle_left_click_with_clipboard(rc.x, rc.y, mods, &cfg, &mut clip));
        assert_eq!(ctrl.router.active_id(), Some(DialogId::Options));

        dl.clear();
        ctrl.build_draw_list(dip_bounds, &snap, &palette, &mut dl)
            .expect("options dialog draw list at scaled viewport");
        let tog_rect = ctrl
            .router
            .find_hit_rect("opt_tog:monitor_clipboard")
            .expect("opt_tog:monitor_clipboard hitbox at scaled viewport");
        let ok_rect = ctrl
            .router
            .find_hit_rect("opt_ok")
            .expect("opt_ok hitbox at scaled viewport");
        assert!(
            tog_rect.bottom() < ok_rect.y,
            "Options content hit ({tog_rect:?}) must stay strictly above footer OK ({ok_rect:?}) at {scale_pct}%"
        );

        let tc = tog_rect.center();
        assert!(ctrl.handle_left_click_with_clipboard(tc.x, tc.y, mods, &cfg, &mut clip));
        let okc = ok_rect.center();
        assert!(ctrl.handle_left_click_with_clipboard(okc.x, okc.y, mods, &cfg, &mut clip));
        assert!(!ctrl.router.is_open());
        assert!(
            ctrl.pending_commands.iter().any(|cmd| matches!(
                cmd,
                EngineCommand::UpdateConfig(updated) if updated.monitor_clipboard == !initial_clip_mon
            )),
            "clicking opt_tog:monitor_clipboard + opt_ok at {scale_pct}% must emit toggled UpdateConfig"
        );
    }

    // 2. Real Win32 hidden MainWindow physical-px <-> scaled-DIP hit alignment at 125% & 150%.
    let _guard = WIN32_SOAK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut cfg = AppConfig {
        ui_scale_percent: 125,
        ..Default::default()
    };
    let init_palette = ThemePaletteRuntime::from_registry(&reg, "Obsidian Dark", 125);
    let win_cfg = MainWindowConfig {
        visible: false,
        prefer_warp: true,
        enable_tray: false,
        enable_drop_target: false,
        width_dip: 1280.0,
        height_dip: 900.0,
        ..Default::default()
    };
    let mut win = MainWindow::new(win_cfg, &cfg, init_palette).expect("create hidden MainWindow");

    for scale_pct in [125i32, 150] {
        cfg.ui_scale_percent = scale_pct;
        let expected_mon = !cfg.monitor_clipboard;
        let palette = ThemePaletteRuntime::from_registry(&reg, "Obsidian Dark", scale_pct);
        win.apply_theme(palette.clone());
        win.open_dialog(DialogId::Options, &cfg, None);
        win.render_frame(&snap, &cfg)
            .expect("render real hidden MainWindow at scaled UI");
        let _ = win.drain_engine_commands();

        let hwnd = win.hwnd();
        let mut client_rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut client_rc);
        }
        let client_w = (client_rc.right - client_rc.left).max(1) as f32;
        let client_h = (client_rc.bottom - client_rc.top).max(1) as f32;
        let raw_dpi = unsafe { GetDpiForWindow(hwnd) } as f32;
        let dpi = if raw_dpi >= 48.0 {
            raw_dpi
        } else {
            DEFAULT_DPI
        };
        let combined_scale = (dpi / DEFAULT_DPI) * palette.scale_factor();
        let dip_bounds = mhs_ui::RectF::new(
            0.0,
            0.0,
            (client_w / combined_scale).max(160.0),
            (client_h / combined_scale).max(120.0),
        );

        let mut mirror = MainWindowController::new(&cfg);
        mirror.router.open(DialogId::Options, &cfg, None);
        let mut mirror_dl = DrawList::new();
        mirror
            .build_draw_list(dip_bounds, &snap, &palette, &mut mirror_dl)
            .unwrap();
        let tog_dip = mirror
            .router
            .find_hit_rect("opt_tog:monitor_clipboard")
            .expect("mirror toggle rect")
            .center();
        let ok_dip = mirror
            .router
            .find_hit_rect("opt_ok")
            .expect("mirror ok rect")
            .center();

        let pack_lparam = |dip_x: f32, dip_y: f32| -> LPARAM {
            let px_x = (dip_x * combined_scale).round().clamp(0.0, 32000.0) as u32;
            let px_y = (dip_y * combined_scale).round().clamp(0.0, 32000.0) as u32;
            LPARAM(((px_y << 16) | (px_x & 0xFFFF)) as isize)
        };

        for lp in [
            pack_lparam(tog_dip.x, tog_dip.y),
            pack_lparam(ok_dip.x, ok_dip.y),
        ] {
            unsafe {
                let _ = SendMessageW(hwnd, WM_LBUTTONDOWN, Some(WPARAM(1)), Some(lp));
                let _ = SendMessageW(hwnd, WM_LBUTTONUP, Some(WPARAM(0)), Some(lp));
            }
        }
        pump_thread_messages();

        let cmds = win.drain_engine_commands();
        let updated_cfg = cmds.into_iter().find_map(|c| match c {
            EngineCommand::UpdateConfig(u) => Some(u),
            _ => None,
        });
        let updated = updated_cfg.unwrap_or_else(|| {
            panic!(
                "real Win32 WM_LBUTTONDOWN at {scale_pct}% (scale={combined_scale:.3}) must hit opt_tog + opt_ok and emit UpdateConfig"
            )
        });
        assert_eq!(
            updated.monitor_clipboard, expected_mon,
            "real Win32 hit-test at {scale_pct}% must toggle monitor_clipboard cleanly"
        );
        cfg = updated.as_ref().clone();
    }

    drop(win);
    pump_thread_messages();
}

#[test]
fn options_all_11_tabs_zero_banner_footer_overlap_and_autoscroll() {
    let cfg = AppConfig::default();
    let palette =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);

    // Representative bottom-most or key controls per tab (0..=10) to validate clipping and scroll reachability.
    let tab_probe_controls: [(OptionsTab, &[&str]); 11] = [
        (
            OptionsTab::General,
            &[
                "opt_tog:monitor_clipboard",
                "opt_gen_browsers",
                "opt_restart_bridge",
            ],
        ),
        (
            OptionsTab::FileTypes,
            &["opt_ft_types", "opt_ft_excl_sites", "opt_ft_min_kb"],
        ),
        (
            OptionsTab::SaveTo,
            &["opt_save_cat", "opt_save_tmp_dir", "opt_tog:server_time"],
        ),
        (
            OptionsTab::Downloads,
            &["opt_dl_theme", "opt_dl_av_exe", "opt_register_native"],
        ),
        (
            OptionsTab::Connection,
            &["opt_conn_max", "opt_conn_ua", "opt_tog:quota"],
        ),
        (
            OptionsTab::ProxySocks,
            &["opt_prx_host", "opt_prx_pac", "opt_prx_nextdns"],
        ),
        (
            OptionsTab::SitesLogins,
            &["opt_login_srv", "opt_add_login_quick"],
        ),
        (
            OptionsTab::DialUpVpn,
            &[
                "opt_dial_conn",
                "opt_dial_adapter",
                "opt_tog:allow_private_lan",
            ],
        ),
        (
            OptionsTab::Sounds,
            &["opt_snd_comp", "opt_play_snd_comp", "opt_play_snd_err"],
        ),
        (
            OptionsTab::DebridVault,
            &["opt_deb_prov", "opt_deb_save_quick", "opt_purge_vault"],
        ),
        (
            OptionsTab::UpdatesP2p,
            &["opt_p2p_port", "opt_check_updates", "opt_reset_skipped_ver"],
        ),
    ];

    // Pass 1: Standard 680x560 dialog AND compact 680x420 viewport with active 26 DIP status banner.
    for (label, bounds) in [
        (
            "standard 680x560",
            mhs_ui::RectF::new(
                0.0,
                0.0,
                OPTIONS_DIALOG_WIDTH_DIP,
                OPTIONS_DIALOG_HEIGHT_DIP,
            ),
        ),
        (
            "compact 680x420",
            mhs_ui::RectF::new(0.0, 0.0, 680.0, 420.0),
        ),
    ] {
        let mut router = UiRouter::new();
        router.open(DialogId::Options, &cfg, None);
        if let Some(dlg) = router.active_options_mut() {
            dlg.apply_side_effect_status(
                "Status banner active: verifying zero overlap with tab page and footer".to_string(),
                false,
            );
        }

        let mut dl = DrawList::new();
        for &(tab, controls) in &tab_probe_controls {
            if let Some(dlg) = router.active_options_mut() {
                dlg.select_tab(tab);
            }
            dl.clear();
            router
                .build_draw_list(bounds, &palette, &mut dl)
                .expect("render options tab");
            // Second pass settles measured content height & scrollbar geometry.
            dl.clear();
            router
                .build_draw_list(bounds, &palette, &mut dl)
                .expect("render options tab settled");

            let ok_rect = router
                .find_hit_rect("opt_ok")
                .expect("opt_ok footer button");
            let cancel_rect = router
                .find_hit_rect("opt_cancel")
                .expect("opt_cancel footer button");
            let help_rect = router
                .find_hit_rect("opt_help")
                .expect("opt_help footer button");
            assert!(
                (ok_rect.y - cancel_rect.y).abs() < 1.0 && (ok_rect.y - help_rect.y).abs() < 1.0,
                "footer buttons misaligned on {tab:?} ({label})"
            );

            // Banner strip occupies 26 DIP directly above the footer bar (footer top is above ok_rect.y).
            let banner_ceiling_y = ok_rect.y - 26.0;
            let mut visible_count = 0usize;
            for &ctrl_id in controls {
                if let Some(rect) = router.find_hit_rect(ctrl_id) {
                    visible_count += 1;
                    assert!(
                        rect.bottom() <= banner_ceiling_y + 1.0,
                        "{ctrl_id} on {tab:?} ({label}) bottom={} overlaps banner/footer ceiling={banner_ceiling_y}",
                        rect.bottom()
                    );
                }
            }
            if visible_count == 0 {
                // On compact viewports, tabs whose top area is a tall read-only table (e.g. SitesLogins)
                // must engage AutoScroll so scrolling down brings their controls into hit bounds.
                let max_scroll = router
                    .active_options()
                    .expect("expected OptionsDialog")
                    .max_scroll_for_tab(tab);
                assert!(
                    max_scroll > 20.0,
                    "if no top controls are visible on {tab:?} ({label}), AutoScroll must engage (max_scroll={max_scroll})"
                );
            }
        }
    }

    // Pass 2: Verify AutoScroll engages on compact viewport (680x420) and scrolls bottom controls into hit bounds.
    let compact = mhs_ui::RectF::new(0.0, 0.0, 680.0, 420.0);
    let mut router = UiRouter::new();
    router.open(DialogId::Options, &cfg, None);
    let mut dl = DrawList::new();

    for (tab, bottom_ctrl_id) in [
        (OptionsTab::Downloads, "opt_register_native"),
        (OptionsTab::Connection, "opt_tog:quota"),
        (OptionsTab::ProxySocks, "opt_prx_nextdns"),
        (OptionsTab::SitesLogins, "opt_add_login_quick"),
        (OptionsTab::DialUpVpn, "opt_tog:allow_private_lan"),
        (OptionsTab::DebridVault, "opt_purge_vault"),
        (OptionsTab::UpdatesP2p, "opt_tog:crash_mon"),
    ] {
        if let Some(dlg) = router.active_options_mut() {
            dlg.select_tab(tab);
            dlg.apply_side_effect_status("Banner active during scroll check".to_string(), false);
        }
        dl.clear();
        router.build_draw_list(compact, &palette, &mut dl).unwrap();
        dl.clear();
        router.build_draw_list(compact, &palette, &mut dl).unwrap();

        let max_scroll = router
            .active_options()
            .expect("expected OptionsDialog")
            .max_scroll_for_tab(tab);
        assert!(
            max_scroll > 20.0,
            "{tab:?} must report positive max_scroll on 680x420 viewport, got {max_scroll}"
        );

        // Scroll down via wheel over empty right margin of the page so page AutoScroll (not inner list) scrolls.
        for _ in 0..8 {
            assert!(router.handle_wheel_at(-2.0, compact.width - 30.0, compact.height * 0.5));
        }
        dl.clear();
        router.build_draw_list(compact, &palette, &mut dl).unwrap();

        let scrolled_y = router
            .active_options()
            .map_or(0.0, |dlg| dlg.scroll_offset_for_tab(tab));
        assert!(
            scrolled_y > 0.0,
            "{tab:?} scroll_offset_for_tab must increase after downward wheel"
        );

        let ok_rect = router.find_hit_rect("opt_ok").expect("opt_ok");
        let bottom_rect = router.find_hit_rect(bottom_ctrl_id).unwrap_or_else(|| {
            panic!("{bottom_ctrl_id} on {tab:?} must be hit-testable after scrolling down")
        });
        assert!(
            bottom_rect.bottom() <= ok_rect.y - 25.0,
            "scrolled {bottom_ctrl_id} on {tab:?} bottom={} must stay strictly above banner+footer (ok_y={})",
            bottom_rect.bottom(),
            ok_rect.y
        );

        // Scroll back to top cleanly.
        for _ in 0..12 {
            let _ = router.handle_wheel_at(2.0, compact.width - 30.0, compact.height * 0.5);
        }
        let reset_y = router
            .active_options()
            .map_or(-1.0, |dlg| dlg.scroll_offset_for_tab(tab));
        assert!(
            reset_y.abs() < 0.01,
            "{tab:?} scroll offset must return to 0.0 after upward wheel, got {reset_y}"
        );
    }
}

#[test]
fn options_all_side_effects_and_browse_targets_end_to_end() {
    use mhs_ui::windows::{
        BROWSE_FILE_ADD_BROWSER, BROWSE_FILE_SOUND_COMPLETE, BROWSE_FILE_SOUND_ERROR,
        BROWSE_FILE_VIRUS_SCANNER, BROWSE_FOLDER_CAT_DEFAULT, BROWSE_FOLDER_TEMP_DIR,
    };

    let cfg = AppConfig {
        skipped_update_version: "9.9.9".to_string(),
        ..Default::default()
    };
    let palette =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    let bounds = mhs_ui::RectF::new(0.0, 0.0, 760.0, 640.0);

    let mut router = UiRouter::new();
    router.open(DialogId::Options, &cfg, None);
    let mut dl = DrawList::new();
    let mut clip = MemoryClipboard::default();

    let click_control = |router: &mut UiRouter,
                         dl: &mut DrawList,
                         tab: OptionsTab,
                         control_id: &str,
                         cfg: &AppConfig,
                         clip: &mut MemoryClipboard| {
        if let Some(dlg) = router.active_options_mut()
            && dlg.active_tab() != tab
        {
            dlg.select_tab(tab);
        }
        dl.clear();
        router.build_draw_list(bounds, &palette, dl).unwrap();
        dl.clear();
        router.build_draw_list(bounds, &palette, dl).unwrap();
        // If scrolled below fold, scroll down until hit rect appears.
        let mut rect = router.find_hit_rect(control_id);
        for _ in 0..8 {
            if rect.is_some() {
                break;
            }
            let _ = router.handle_wheel_at(-2.0, bounds.width - 30.0, bounds.height * 0.5);
            dl.clear();
            router.build_draw_list(bounds, &palette, dl).unwrap();
            rect = router.find_hit_rect(control_id);
        }
        let c = rect
            .unwrap_or_else(|| panic!("expected hitbox '{control_id}' on {tab:?}"))
            .center();
        router.handle_left_click(c.x, c.y, cfg, clip)
    };

    // --- Side effect 1: RestartBridge (Tab 0 General) ---
    let out = click_control(
        &mut router,
        &mut dl,
        OptionsTab::General,
        "opt_restart_bridge",
        &cfg,
        &mut clip,
    );
    assert!(
        out.commands
            .iter()
            .any(|c| matches!(c, EngineCommand::RestartBridge)),
        "opt_restart_bridge must emit EngineCommand::RestartBridge"
    );

    // --- Browse target 1: opt_add_browser (Tab 0 General) ---
    let out = click_control(
        &mut router,
        &mut dl,
        OptionsTab::General,
        "opt_browse_add_browser",
        &cfg,
        &mut clip,
    );
    assert_eq!(
        out.browse_file_target.as_ref().map(|(t, _, _)| t.as_str()),
        Some(BROWSE_FILE_ADD_BROWSER)
    );
    assert!(router.apply_browse_file_result(BROWSE_FILE_ADD_BROWSER, r"C:\Browsers\MyBrowser.exe"));

    // --- Browse target 2 & 3: opt_cat_folder & opt_tmp_dir (Tab 2 Save to) ---
    let out = click_control(
        &mut router,
        &mut dl,
        OptionsTab::SaveTo,
        "opt_browse_cat_folder",
        &cfg,
        &mut clip,
    );
    assert_eq!(out.browse_folder_target, Some(BROWSE_FOLDER_CAT_DEFAULT));
    assert!(router.apply_browse_result(BROWSE_FOLDER_CAT_DEFAULT, r"D:\Downloads\CustomCat"));

    let out = click_control(
        &mut router,
        &mut dl,
        OptionsTab::SaveTo,
        "opt_browse_tmp_dir",
        &cfg,
        &mut clip,
    );
    assert_eq!(out.browse_folder_target, Some(BROWSE_FOLDER_TEMP_DIR));
    assert!(router.apply_browse_result(BROWSE_FOLDER_TEMP_DIR, r"D:\Temp\MhsTmp"));

    // --- Browse target 4: opt_av_exe (Tab 3 Downloads) ---
    let out = click_control(
        &mut router,
        &mut dl,
        OptionsTab::Downloads,
        "opt_browse_av_exe",
        &cfg,
        &mut clip,
    );
    assert_eq!(
        out.browse_file_target.as_ref().map(|(t, _, _)| t.as_str()),
        Some(BROWSE_FILE_VIRUS_SCANNER)
    );
    assert!(router.apply_browse_file_result(
        BROWSE_FILE_VIRUS_SCANNER,
        r"C:\Program Files\Windows Defender\MpCmdRun.exe"
    ));

    // --- Side effect 2: RegisterNativeHost (Tab 3 Downloads) ---
    let _ = click_control(
        &mut router,
        &mut dl,
        OptionsTab::Downloads,
        "opt_dl_native_ext_id",
        &cfg,
        &mut clip,
    );
    for ch in "abcdefghijklmnopabcdefghijklmnop".chars() {
        let _ = router.handle_char(ch, &mut clip);
    }
    let out = click_control(
        &mut router,
        &mut dl,
        OptionsTab::Downloads,
        "opt_register_native",
        &cfg,
        &mut clip,
    );
    assert!(
        out.commands.iter().any(|c| matches!(
            c,
            EngineCommand::RegisterNativeHost {
                extension_id: Some(id),
                ..
            } if id == "abcdefghijklmnopabcdefghijklmnop"
        )),
        "opt_register_native must emit EngineCommand::RegisterNativeHost with typed extension_id"
    );

    // --- Browse targets 5 & 6 + Side effect 3: PreviewSound (Tab 8 Sounds) ---
    let out = click_control(
        &mut router,
        &mut dl,
        OptionsTab::Sounds,
        "opt_browse_snd_comp",
        &cfg,
        &mut clip,
    );
    assert_eq!(
        out.browse_file_target.as_ref().map(|(t, _, _)| t.as_str()),
        Some(BROWSE_FILE_SOUND_COMPLETE)
    );
    assert!(router.apply_browse_file_result(BROWSE_FILE_SOUND_COMPLETE, r"C:\Media\done.wav"));

    let out = click_control(
        &mut router,
        &mut dl,
        OptionsTab::Sounds,
        "opt_browse_snd_err",
        &cfg,
        &mut clip,
    );
    assert_eq!(
        out.browse_file_target.as_ref().map(|(t, _, _)| t.as_str()),
        Some(BROWSE_FILE_SOUND_ERROR)
    );
    assert!(router.apply_browse_file_result(BROWSE_FILE_SOUND_ERROR, r"C:\Media\err.wav"));

    let out = click_control(
        &mut router,
        &mut dl,
        OptionsTab::Sounds,
        "opt_play_snd_comp",
        &cfg,
        &mut clip,
    );
    assert!(
        out.commands.iter().any(|c| matches!(
            c,
            EngineCommand::PreviewSound {
                wav_path: Some(p),
                is_error: false
            } if p == r"C:\Media\done.wav"
        )),
        "opt_play_snd_comp must emit PreviewSound(is_error: false) with browsed WAV path"
    );

    let out = click_control(
        &mut router,
        &mut dl,
        OptionsTab::Sounds,
        "opt_play_snd_err",
        &cfg,
        &mut clip,
    );
    assert!(
        out.commands.iter().any(|c| matches!(
            c,
            EngineCommand::PreviewSound {
                wav_path: Some(p),
                is_error: true
            } if p == r"C:\Media\err.wav"
        )),
        "opt_play_snd_err must emit PreviewSound(is_error: true) with browsed WAV path"
    );

    // --- Side effect 4: VerifyDebrid (Tab 9 Debrid & Vault) ---
    let _ = click_control(
        &mut router,
        &mut dl,
        OptionsTab::DebridVault,
        "opt_deb_tok",
        &cfg,
        &mut clip,
    );
    for ch in "rd_live_token_123".chars() {
        let _ = router.handle_char(ch, &mut clip);
    }
    let out = click_control(
        &mut router,
        &mut dl,
        OptionsTab::DebridVault,
        "opt_deb_save_quick",
        &cfg,
        &mut clip,
    );
    assert!(
        out.commands.iter().any(|c| matches!(
            c,
            EngineCommand::VerifyDebridAccount { api_token, .. } if api_token == "rd_live_token_123"
        )),
        "opt_deb_save_quick must emit VerifyDebridAccount"
    );

    // --- Side effect 5: PurgeVault with two-step confirmation (No cancels, Yes purges) ---
    let out = click_control(
        &mut router,
        &mut dl,
        OptionsTab::DebridVault,
        "opt_purge_vault",
        &cfg,
        &mut clip,
    );
    assert!(
        out.commands.is_empty(),
        "first click on opt_purge_vault must open confirmation dialog without purging yet"
    );
    assert!(
        router
            .active_options()
            .is_some_and(|d| d.is_purge_confirm_open() && !d.vault_was_purged())
    );

    dl.clear();
    router.build_draw_list(bounds, &palette, &mut dl).unwrap();
    let no_c = router
        .find_hit_rect("opt_purge_confirm_no")
        .expect("opt_purge_confirm_no hitbox")
        .center();
    let out = router.handle_left_click(no_c.x, no_c.y, &cfg, &mut clip);
    assert!(out.commands.is_empty());
    assert!(
        router
            .active_options()
            .is_some_and(|d| !d.is_purge_confirm_open() && !d.vault_was_purged())
    );

    let _ = click_control(
        &mut router,
        &mut dl,
        OptionsTab::DebridVault,
        "opt_purge_vault",
        &cfg,
        &mut clip,
    );
    dl.clear();
    router.build_draw_list(bounds, &palette, &mut dl).unwrap();
    let yes_c = router
        .find_hit_rect("opt_purge_confirm_yes")
        .expect("opt_purge_confirm_yes hitbox")
        .center();
    let out = router.handle_left_click(yes_c.x, yes_c.y, &cfg, &mut clip);
    assert!(
        out.commands
            .iter()
            .any(|c| matches!(c, EngineCommand::ForgetAllSignIns)),
        "confirming opt_purge_confirm_yes must emit EngineCommand::ForgetAllSignIns"
    );
    assert!(
        router
            .active_options()
            .is_some_and(|d| !d.is_purge_confirm_open() && d.vault_was_purged())
    );

    // --- Side effects 6 & 7: CheckForUpdates & ResetSkippedVersion (Tab 10 Updates & P2P) ---
    let out = click_control(
        &mut router,
        &mut dl,
        OptionsTab::UpdatesP2p,
        "opt_check_updates",
        &cfg,
        &mut clip,
    );
    assert!(
        out.commands
            .iter()
            .any(|c| matches!(c, EngineCommand::CheckForUpdates { force: true })),
        "opt_check_updates must emit EngineCommand::CheckForUpdates {{ force: true }}"
    );

    let out = click_control(
        &mut router,
        &mut dl,
        OptionsTab::UpdatesP2p,
        "opt_reset_skipped_ver",
        &cfg,
        &mut clip,
    );
    assert!(
        out.commands
            .iter()
            .any(|c| matches!(c, EngineCommand::ResetSkippedVersion)),
        "opt_reset_skipped_ver must emit EngineCommand::ResetSkippedVersion"
    );

    // --- Save via opt_ok and verify every browsed path + cleared skipped version persists into UpdateConfig ---
    let out = click_control(
        &mut router,
        &mut dl,
        OptionsTab::UpdatesP2p,
        "opt_ok",
        &cfg,
        &mut clip,
    );
    assert!(out.closed);
    let saved = out
        .commands
        .into_iter()
        .find_map(|c| match c {
            EngineCommand::UpdateConfig(u) => Some(u),
            _ => None,
        })
        .expect("opt_ok must emit EngineCommand::UpdateConfig");
    assert_eq!(saved.temporary_directory, r"D:\Temp\MhsTmp");
    assert_eq!(
        saved.virus_scanner_exe,
        r"C:\Program Files\Windows Defender\MpCmdRun.exe"
    );
    assert_eq!(saved.sound_complete_wav, r"C:\Media\done.wav");
    assert_eq!(saved.sound_error_wav, r"C:\Media\err.wav");
    assert!(saved.skipped_update_version.is_empty());
    assert!(
        saved
            .enabled_browsers_csv
            .to_ascii_lowercase()
            .contains("mybrowser"),
        "browsed custom browser must persist in enabled_browsers_csv, got {:?}",
        saved.enabled_browsers_csv
    );
    assert!(
        saved
            .categories
            .iter()
            .any(|c| c.default_folder == r"D:\Downloads\CustomCat"),
        "browsed category default_folder must persist"
    );
}

fn sample_release_entry(
    version: &str,
    direction: VersionSwitchDirection,
    is_current: bool,
    is_latest: bool,
    has_sha256: bool,
    has_asset: bool,
    install_mode: InstallMode,
) -> ReleaseCatalogEntry {
    let tag = format!("v{version}");
    let base_url = format!("https://github.com/{DEFAULT_REPO_SLUG}");
    let asset_name = match install_mode {
        InstallMode::Portable => format!("MHS-Download-Manager-{version}-Portable-x64.exe"),
        InstallMode::InstalledSetup => format!("MHS-Download-Manager-Setup-{version}-x64.exe"),
    };
    ReleaseCatalogEntry {
        tag_name: tag.clone(),
        version: version.to_string(),
        release_title: format!("MHS Download Manager {tag}"),
        release_notes: format!("## Highlights for {tag}\n- Zero-bloat verified release package"),
        html_url: format!("{base_url}/releases/tag/{tag}"),
        published_at: "2026-12-20T12:00:00Z".to_string(),
        is_prerelease: false,
        is_current,
        is_latest,
        direction: Some(direction),
        install_mode,
        primary_asset: has_asset.then(|| GitHubReleaseAsset {
            name: asset_name.clone(),
            size: 5_242_880,
            browser_download_url: format!("{base_url}/releases/download/{tag}/{asset_name}"),
            digest: if has_sha256 {
                "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                    .to_string()
            } else {
                String::new()
            },
            ..Default::default()
        }),
        sha256_sums_asset: has_sha256.then(|| GitHubReleaseAsset {
            name: "SHA256SUMS.txt".to_string(),
            size: 256,
            browser_download_url: format!("{base_url}/releases/download/{tag}/SHA256SUMS.txt"),
            digest: String::new(),
            ..Default::default()
        }),
        extension_zip_asset: None,
    }
}

#[test]
fn options_tab10_version_manager_catalog_modal_and_side_effects() {
    let cfg = AppConfig {
        update_repo_slug: "sshihabb007/MHS-DOWNLOAD-MANAGER".to_string(),
        skipped_update_version: "2.3.0".to_string(),
        ..Default::default()
    };
    let palette =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    let bounds = mhs_ui::RectF::new(
        0.0,
        0.0,
        OPTIONS_DIALOG_WIDTH_DIP,
        OPTIONS_DIALOG_HEIGHT_DIP,
    );
    let mut dl = DrawList::new();
    let mut clip = MemoryClipboard::default();

    let mut router = UiRouter::new();
    router.open(DialogId::Options, &cfg, None);
    dl.clear();
    router.build_draw_list(bounds, &palette, &mut dl).unwrap();

    // 1. Clicking Tab 10 ("Updates & P2P") when catalog is empty auto-emits FetchReleaseCatalog!
    let tab10_rect = router
        .active_options()
        .expect("options open")
        .tab_strip
        .tab_rects()[OptionsTab::UpdatesP2p as usize];
    let tab_click = router.handle_left_click(
        tab10_rect.center().x,
        tab10_rect.center().y,
        &cfg,
        &mut clip,
    );
    assert!(
        tab_click
            .commands
            .iter()
            .any(|c| matches!(c, EngineCommand::FetchReleaseCatalog { .. })),
        "switching to Tab 10 with empty catalog must auto-emit FetchReleaseCatalog"
    );

    // Loading state renders gracefully while fetching_releases == true
    dl.clear();
    router.build_draw_list(bounds, &palette, &mut dl).unwrap();
    assert!(dl.contains_text("Loading GitHub releases..."));
    assert!(
        dl.contains_text(DEFAULT_REPO_SLUG),
        "legacy default slug must render as Rust repo {DEFAULT_REPO_SLUG}"
    );
    assert!(
        dl.contains_text("notify every 4 days"),
        "auto-check label must reflect 4-day notification cadence"
    );

    // 2. Sync populated catalog (Upgrade v2.3.0, Current v2.2.0, Rollback v2.1.0, Missing SHA v2.0.0)
    let releases = vec![
        sample_release_entry(
            "2.3.0",
            VersionSwitchDirection::Upgrade,
            false,
            true,
            true,
            true,
            InstallMode::InstalledSetup,
        ),
        sample_release_entry(
            "2.2.0",
            VersionSwitchDirection::Reinstall,
            true,
            false,
            true,
            true,
            InstallMode::InstalledSetup,
        ),
        sample_release_entry(
            "2.1.0",
            VersionSwitchDirection::Rollback,
            false,
            false,
            true,
            true,
            InstallMode::InstalledSetup,
        ),
        sample_release_entry(
            "2.0.0",
            VersionSwitchDirection::Rollback,
            false,
            false,
            false,
            true,
            InstallMode::InstalledSetup,
        ),
    ];
    let mut snap = sample_snapshot(0);
    snap.update_status = UpdateStatusView {
        update_available: true,
        current_version: "2.2.0".to_string(),
        latest_version: Some("2.3.0".to_string()),
        available_releases: releases,
        fetching_releases: false,
        staging_bytes: 5_242_880,
        previous_version: Some("2.1.0".to_string()),
        install_mode: InstallMode::InstalledSetup,
        rolled_back_mode: true,
        rollback_baseline_version: Some("2.2.0".to_string()),
        ..Default::default()
    };
    router.sync_from_snapshot(&snap, &cfg);

    // Render and verify status strip, staging bytes, Rolled Back badge, and zero overlapping rects
    dl.clear();
    router.build_draw_list(bounds, &palette, &mut dl).unwrap();
    dl.clear();
    router.build_draw_list(bounds, &palette, &mut dl).unwrap();
    assert!(dl.contains_text("Installed: v2.2.0 (Setup)"));
    assert!(dl.contains_text("Staging: 5.00 MB"));
    assert!(dl.contains_text("Rolled Back"));
    assert!(dl.contains_text("SHA-256 Verified"));
    assert!(dl.contains_text("Upgrade to v2.3.0"));
    assert!(dl.contains_text("Quick Rollback to v2.1.0"));

    // Verify top action bar buttons have non-empty, non-overlapping hit rects
    let action_ids = [
        "opt_check_updates",
        "opt_refresh_releases",
        "opt_clean_staging",
        "opt_reset_skipped_ver",
    ];
    let action_rects: Vec<mhs_ui::RectF> = action_ids
        .iter()
        .map(|id| {
            let r = router
                .find_hit_rect(id)
                .unwrap_or_else(|| panic!("expected hitbox for {id}"));
            assert!(r.width > 40.0 && r.height > 18.0, "empty rect for {id}");
            r
        })
        .collect();
    for pair in action_rects.windows(2) {
        assert!(
            pair[0].right() <= pair[1].x + 0.5,
            "action bar buttons overlap: {:?} vs {:?}",
            pair[0],
            pair[1]
        );
    }

    // Verify [Clean Staging] & [Refresh Versions] & [GitHub Notes] side effects
    let clean_c = router.find_hit_rect("opt_clean_staging").unwrap().center();
    let clean_out = router.handle_left_click(clean_c.x, clean_c.y, &cfg, &mut clip);
    assert!(
        clean_out
            .commands
            .iter()
            .any(|c| matches!(c, EngineCommand::CleanUpdateStaging)),
        "Clean Staging must emit EngineCommand::CleanUpdateStaging"
    );

    let refresh_c = router
        .find_hit_rect("opt_refresh_releases")
        .unwrap()
        .center();
    let refresh_out = router.handle_left_click(refresh_c.x, refresh_c.y, &cfg, &mut clip);
    assert!(
        refresh_out
            .commands
            .iter()
            .any(|c| matches!(c, EngineCommand::FetchReleaseCatalog { .. })),
        "Refresh Versions must emit EngineCommand::FetchReleaseCatalog"
    );
    // Re-sync catalog after clicking refresh (which set fetching_releases=true locally)
    router.sync_from_snapshot(&snap, &cfg);
    dl.clear();
    router.build_draw_list(bounds, &palette, &mut dl).unwrap();

    // Scroll down slightly so the release info strip and dynamic action row are completely visible
    let _ = router.handle_wheel_at(-4.0, bounds.width - 28.0, bounds.height * 0.5);
    dl.clear();
    router.build_draw_list(bounds, &palette, &mut dl).unwrap();

    // [GitHub Notes] emits HTTPS open_url_request
    let notes_c = router
        .find_hit_rect("opt_rel_github_notes")
        .expect("opt_rel_github_notes hitbox")
        .center();
    let notes_out = router.handle_left_click(notes_c.x, notes_c.y, &cfg, &mut clip);
    assert_eq!(
        notes_out.open_url_request.as_deref(),
        Some("https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/tag/v2.3.0")
    );

    // 3. Selecting each row changes dynamic action button text (Reinstall / Rollback / Disabled missing SHA-256)
    let click_row =
        |router: &mut UiRouter, dl: &mut DrawList, row_idx: usize, clip: &mut MemoryClipboard| {
            let r = router
                .find_hit_rect(&format!("opt_rel_row:{row_idx}"))
                .unwrap_or_else(|| panic!("row {row_idx} hitbox"))
                .center();
            router.handle_left_click(r.x, r.y, &cfg, clip);
            dl.clear();
            router.build_draw_list(bounds, &palette, dl).unwrap();
        };

    // Row 1: Current v2.2.0 -> Reinstall v2.2.0
    click_row(&mut router, &mut dl, 1, &mut clip);
    assert!(dl.contains_text("Reinstall v2.2.0"));
    assert!(router.find_hit_rect("opt_rel_switch").is_some());

    // Row 3: v2.0.0 missing SHA-256 -> Missing SHA-256 badge AND switch button disabled (no active hitbox)
    click_row(&mut router, &mut dl, 3, &mut clip);
    assert!(dl.contains_text("Missing SHA-256"));
    assert!(dl.contains_text("Rollback to v2.0.0"));
    assert!(
        router.find_hit_rect("opt_rel_switch").is_none(),
        "switch button must be disabled cleanly when release lacks SHA-256"
    );

    // Row 2: Rollback v2.1.0 -> Rollback to v2.1.0 (enabled)
    click_row(&mut router, &mut dl, 2, &mut clip);
    assert!(dl.contains_text("Rollback to v2.1.0"));
    assert!(dl.contains_text("SHA-256 Verified"));

    // 4. Clicking [Quick Rollback to v2.1.0] opens VersionSwitchConfirm modal for previous_version
    let qrb_c = router
        .find_hit_rect("opt_quick_rollback")
        .expect("opt_quick_rollback hitbox")
        .center();
    router.handle_left_click(qrb_c.x, qrb_c.y, &cfg, &mut clip);
    assert_eq!(
        router.active_options().and_then(|d| d.active_sub_modal),
        Some(OptionsSubModalKind::VersionSwitchConfirm)
    );
    dl.clear();
    router.build_draw_list(bounds, &palette, &mut dl).unwrap();
    assert!(dl.contains_text("ROLLBACK"));
    assert!(dl.contains_text("v2.2.0  ->  v2.1.0"));
    assert!(dl.contains_text("only be notified once"));
    assert!(
        dl.contains_text("Legacy Setup (< v2.2.0)"),
        "Setup rollback to < v2.2.0 must show reboot/v2.2.0+ cleanup note"
    );

    // Clicking Cancel closes VersionSwitchConfirm cleanly without emitting SwitchToVersion
    let cancel_c = router
        .find_hit_rect("vsw_cancel")
        .expect("vsw_cancel hitbox")
        .center();
    let cancel_out = router.handle_left_click(cancel_c.x, cancel_c.y, &cfg, &mut clip);
    assert!(cancel_out.commands.is_empty());
    assert_eq!(
        router.active_options().and_then(|d| d.active_sub_modal),
        None
    );

    // 5. Clicking dynamic [Rollback to v2.1.0] opens confirm modal; confirming emits SwitchToVersion
    // AND transitions UiRouter straight into AutoUpdaterDialog in Rollback switch-progress mode!
    let sw_c = router
        .find_hit_rect("opt_rel_switch")
        .expect("opt_rel_switch hitbox")
        .center();
    router.handle_left_click(sw_c.x, sw_c.y, &cfg, &mut clip);
    assert_eq!(
        router.active_options().and_then(|d| d.active_sub_modal),
        Some(OptionsSubModalKind::VersionSwitchConfirm)
    );
    dl.clear();
    router.build_draw_list(bounds, &palette, &mut dl).unwrap();

    let confirm_c = router
        .find_hit_rect("vsw_confirm")
        .expect("vsw_confirm hitbox")
        .center();
    let confirm_out = router.handle_left_click(confirm_c.x, confirm_c.y, &cfg, &mut clip);
    assert!(
        confirm_out.commands.iter().any(|c| matches!(
            c,
            EngineCommand::SwitchToVersion {
                tag_name,
                allow_reinstall: false
            } if tag_name == "v2.1.0"
        )),
        "confirming VersionSwitchConfirm must emit EngineCommand::SwitchToVersion for v2.1.0"
    );
    assert_eq!(
        router.active_id(),
        Some(DialogId::AutoUpdater),
        "confirming version switch must open AutoUpdaterDialog in switch-progress mode"
    );
    dl.clear();
    router.build_draw_list(bounds, &palette, &mut dl).unwrap();
    assert!(dl.contains_text("Rolling Back to v2.1.0"));
    assert!(dl.contains_text("Downloading v2.1.0"));

    // Verify direct OptionsDialog side-effect emission on confirm_version_switch()
    let mut direct_dlg = OptionsDialog::new(&cfg, None);
    direct_dlg.sync_update_status(&snap.update_status);
    direct_dlg.selected_release_index = Some(1); // v2.2.0 Reinstall
    assert!(direct_dlg.open_version_switch_confirm_for_selected());
    direct_dlg.confirm_version_switch().unwrap();
    let effs = direct_dlg.take_side_effects();
    assert!(effs.contains(&OptionsSideEffect::SwitchToVersion {
        tag_name: "v2.2.0".to_string(),
        allow_reinstall: true,
    }));
}

#[test]
fn auto_updater_dialog_renders_rollback_reinstall_phases_and_rust_fallback_url() {
    let palette =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    let bounds = mhs_ui::RectF::new(0.0, 0.0, 560.0, 440.0);
    let mut dl = DrawList::new();

    // Fallback GitHub URL points to the Rust repo
    let blank = AutoUpdaterDialog::new(UpdateCheckResult::default());
    assert_eq!(
        blank.github_release_url(),
        Some("https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases")
    );

    // Rollback flow: Downloading -> Verifying SHA-256 -> Swapping & Cleaning -> Restarting
    let rb_entry = sample_release_entry(
        "2.0.1",
        VersionSwitchDirection::Rollback,
        false,
        false,
        true,
        true,
        InstallMode::Portable,
    );
    let mut rb_dlg = AutoUpdaterDialog::for_version_switch(
        "v2.0.1",
        "2.2.0",
        VersionSwitchDirection::Rollback,
        InstallMode::Portable,
        Some(&rb_entry),
    );
    rb_dlg.apply_download_progress(2_621_440, 5_242_880, "Downloading");
    assert!(rb_dlg.is_downloading());
    dl.clear();
    rb_dlg.build_draw_list(bounds, &palette, &mut dl).unwrap();
    assert!(dl.contains_text("Version Rollback"));
    assert!(dl.contains_text("Rolling Back to v2.0.1"));
    assert!(dl.contains_text("Downloading v2.0.1"));
    assert!(dl.contains_text("Cancel Download"));

    rb_dlg.apply_download_progress(5_242_880, 5_242_880, "VerifyingSha256");
    assert_eq!(rb_dlg.stage, AutoUpdaterStage::VerifyingSha256);
    dl.clear();
    rb_dlg.build_draw_list(bounds, &palette, &mut dl).unwrap();
    assert!(dl.contains_text("Verifying SHA-256..."));

    rb_dlg.apply_download_progress(5_242_880, 5_242_880, "Swapping");
    assert_eq!(rb_dlg.stage, AutoUpdaterStage::Swapping);
    dl.clear();
    rb_dlg.build_draw_list(bounds, &palette, &mut dl).unwrap();
    assert!(dl.contains_text("Swapping & Cleaning Old Files..."));

    rb_dlg.apply_download_progress(5_242_880, 5_242_880, "ReadyToRestart");
    assert_eq!(rb_dlg.stage, AutoUpdaterStage::ReadyToRestart);
    dl.clear();
    rb_dlg.build_draw_list(bounds, &palette, &mut dl).unwrap();
    assert!(dl.contains_text("Restarting..."));

    // Reinstall flow & Cancel during download
    let mut re_dlg = AutoUpdaterDialog::for_version_switch(
        "v2.2.0",
        "2.2.0",
        VersionSwitchDirection::Reinstall,
        InstallMode::Portable,
        None,
    );
    dl.clear();
    re_dlg.build_draw_list(bounds, &palette, &mut dl).unwrap();
    assert!(dl.contains_text("Reinstall Version"));
    assert!(dl.contains_text("Reinstalling v2.2.0"));
    assert!(matches!(
        re_dlg.cancel_or_close_command(),
        Some(EngineCommand::CancelUpdate)
    ));
    assert_eq!(re_dlg.stage, AutoUpdaterStage::UpdateAvailable);

    // Verify UiEvent::UpdateDownloadProgress drives Swapping live through UiRouter
    let cfg = AppConfig::default();
    let mut router = UiRouter::new();
    router.open_updater_for_switch("v2.0.1", false);
    assert!(router.handle_ui_event(&UiEvent::UpdateDownloadProgress {
        bytes_received: 100,
        total_bytes: 100,
        stage: "Swapping".to_string(),
    }));
    dl.clear();
    router.build_draw_list(bounds, &palette, &mut dl).unwrap();
    assert!(dl.contains_text("Swapping & Cleaning Old Files..."));
    let _ = cfg;
}

#[test]
fn standalone_popup_manager_syncs_update_status_into_options_popup() {
    let _guard = WIN32_SOAK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let ole_ok = unsafe { OleInitialize(None).is_ok() };
    let cfg = AppConfig::default();
    let palette =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    let tmp = std::env::temp_dir().join("mhs_ui_popup_update_sync_test");
    let _ = std::fs::create_dir_all(&tmp);

    let mut mgr = StandalonePopupManager::new_hidden_for_test(true, palette, &cfg, tmp.clone())
        .expect("create hidden popup manager");
    mgr.open_options(&cfg, Some(OptionsTab::UpdatesP2p as usize));
    assert!(mgr.has_options_popup());

    // Opening directly on Tab 10 queues FetchReleaseCatalog
    let (init_cmds, _) = mgr.pump_events_and_render(&cfg);
    assert!(
        init_cmds
            .iter()
            .any(|c| matches!(c, EngineCommand::FetchReleaseCatalog { .. })),
        "opening standalone Options directly on Tab 10 must emit FetchReleaseCatalog"
    );

    // Syncing a snapshot while progress_popups is empty must still update options_popup!
    let mut snap = sample_snapshot(0);
    snap.update_status = UpdateStatusView {
        current_version: "2.2.0".to_string(),
        staging_bytes: 1_048_576,
        previous_version: Some("2.1.0".to_string()),
        rolled_back_mode: true,
        available_releases: vec![sample_release_entry(
            "2.1.0",
            VersionSwitchDirection::Rollback,
            false,
            false,
            true,
            true,
            InstallMode::Portable,
        )],
        ..Default::default()
    };
    mgr.sync_snapshot(&snap, &cfg);
    let synced = mgr
        .options_update_status_snapshot()
        .expect("options popup still open");
    assert_eq!(synced.staging_bytes, 1_048_576);
    assert_eq!(synced.previous_version.as_deref(), Some("2.1.0"));
    assert!(synced.rolled_back_mode);
    assert_eq!(synced.available_releases.len(), 1);
    mgr.render_all_for_test()
        .expect("render standalone options popup cleanly");

    mgr.close_all();
    pump_thread_messages();
    drop(mgr);
    if ole_ok {
        unsafe {
            OleUninitialize();
        }
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn explicit_upgrade_retry_swapping_snapshot_and_tab10_banner_resolution_regressions() {
    let palette =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    let bounds = mhs_ui::RectF::new(0.0, 0.0, 560.0, 440.0);
    let opt_bounds = mhs_ui::RectF::new(
        0.0,
        0.0,
        OPTIONS_DIALOG_WIDTH_DIP,
        OPTIONS_DIALOG_HEIGHT_DIP,
    );
    let mut dl = DrawList::new();
    let mut clip = MemoryClipboard::default();

    // 1. Explicit non-latest Upgrade (v2.0.0 -> v2.1.0 when v2.3.0 is latest_result):
    //    cancel + Idle snapshot with target_version=None must NOT clobber v2.1.0 with v2.3.0,
    //    and retrying via `upd_now` must emit SwitchToVersion(v2.1.0), NOT ApplyVerifiedUpdate!
    let cfg = AppConfig::default();
    let rel_210 = sample_release_entry(
        "2.1.0",
        VersionSwitchDirection::Upgrade,
        false,
        false,
        true,
        true,
        InstallMode::Portable,
    );
    let rel_230 = sample_release_entry(
        "2.3.0",
        VersionSwitchDirection::Upgrade,
        false,
        true,
        true,
        true,
        InstallMode::Portable,
    );
    let latest_230_check = rel_230.to_update_check_result("2.0.0");

    let mut router = UiRouter::new();
    let mut snap = sample_snapshot(0);
    snap.update_status = UpdateStatusView {
        update_available: true,
        current_version: "2.0.0".to_string(),
        latest_version: Some("2.3.0".to_string()),
        latest_result: Some(latest_230_check.clone()),
        available_releases: vec![rel_230.clone(), rel_210.clone()],
        install_mode: InstallMode::Portable,
        ..Default::default()
    };
    router.sync_from_snapshot(&snap, &cfg);
    router.open_updater_for_switch("v2.1.0", false);
    dl.clear();
    router.build_draw_list(bounds, &palette, &mut dl).unwrap();
    assert!(dl.contains_text("Updating to v2.1.0"));

    // Click Cancel Download (upd_later)
    let cancel_c = router
        .find_hit_rect("upd_later")
        .expect("upd_later hitbox")
        .center();
    let cancel_out = router.handle_left_click(cancel_c.x, cancel_c.y, &cfg, &mut clip);
    assert!(
        cancel_out
            .commands
            .iter()
            .any(|c| matches!(c, EngineCommand::CancelUpdate))
    );

    // Kernel clears target_version/target_direction on CancelUpdate and publishes Idle snapshot
    snap.update_status.target_version = None;
    snap.update_status.target_direction = None;
    snap.update_status.install_state = UpdateInstallState::Idle;
    router.sync_from_snapshot(&snap, &cfg);
    dl.clear();
    router.build_draw_list(bounds, &palette, &mut dl).unwrap();
    assert!(
        dl.contains_text("v2.0.0 -> v2.1.0"),
        "cancelling explicit non-latest upgrade must preserve v2.1.0 and not clobber with v2.3.0"
    );

    // Clicking upd_now retries SwitchToVersion("v2.1.0"), NOT ApplyVerifiedUpdate
    let retry_c = router
        .find_hit_rect("upd_now")
        .expect("upd_now hitbox")
        .center();
    let retry_out = router.handle_left_click(retry_c.x, retry_c.y, &cfg, &mut clip);
    assert!(
        retry_out.commands.iter().any(|c| matches!(
            c,
            EngineCommand::SwitchToVersion {
                tag_name,
                allow_reinstall: false
            } if tag_name == "v2.1.0"
        )),
        "retrying explicit upgrade must emit SwitchToVersion(v2.1.0), got {:?}",
        retry_out.commands
    );

    // 2. UpdateInstallState::Swapping in snapshot preserves Swapping stage & disables Options switch button
    snap.update_status.target_version = Some("2.1.0".to_string());
    snap.update_status.target_direction = Some(VersionSwitchDirection::Upgrade);
    snap.update_status.install_state = UpdateInstallState::Swapping;
    router.sync_from_snapshot(&snap, &cfg);
    dl.clear();
    router.build_draw_list(bounds, &palette, &mut dl).unwrap();
    assert!(dl.contains_text("Swapping & Cleaning Old Files..."));

    let mut opt_swapping = OptionsDialog::new(&cfg, None);
    opt_swapping.select_tab(OptionsTab::UpdatesP2p);
    opt_swapping.sync_update_status(&snap.update_status);
    assert!(
        !opt_swapping.open_version_switch_confirm_for_selected(),
        "OptionsDialog must block starting another switch while UpdateInstallState::Swapping"
    );

    // 3. Manual Check / Refresh Versions / Clean Staging in Tab 10 resolve status_banner cleanly
    let mut opt_router = UiRouter::new();
    opt_router.open(DialogId::Options, &cfg, None);
    opt_router
        .active_options_mut()
        .unwrap()
        .select_tab(OptionsTab::UpdatesP2p);
    dl.clear();
    opt_router
        .build_draw_list(opt_bounds, &palette, &mut dl)
        .unwrap();

    // Click Check for Updates Now... -> Checking banner -> Up-to-date snapshot resolves banner!
    let chk_c = opt_router
        .find_hit_rect("opt_check_updates")
        .expect("opt_check_updates")
        .center();
    opt_router.handle_left_click(chk_c.x, chk_c.y, &cfg, &mut clip);
    assert_eq!(
        opt_router
            .active_options()
            .and_then(|d| d.status_banner.as_ref())
            .map(|(m, _)| m.as_str()),
        Some("Checking GitHub Releases for software updates...")
    );
    let mut up_to_date_snap = sample_snapshot(0);
    up_to_date_snap.update_status = UpdateStatusView {
        update_available: false,
        current_version: "2.2.0".to_string(),
        checking: false,
        latest_result: Some(UpdateCheckResult {
            ok: true,
            update_available: false,
            current_version: "2.2.0".to_string(),
            latest_version: "2.2.0".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    };
    opt_router.sync_from_snapshot(&up_to_date_snap, &cfg);
    let (msg, is_err) = opt_router
        .active_options()
        .and_then(|d| d.status_banner.as_ref())
        .expect("resolved banner after up-to-date check");
    assert!(!is_err);
    assert!(
        msg.contains("up to date") && msg.contains("v2.2.0"),
        "expected up-to-date banner, got: {msg}"
    );

    // Manual check failure resolves to error banner
    opt_router.handle_left_click(chk_c.x, chk_c.y, &cfg, &mut clip);
    let mut err_snap = sample_snapshot(0);
    err_snap.update_status = UpdateStatusView {
        checking: false,
        last_error: Some("GitHub API rate limit exceeded".to_string()),
        ..Default::default()
    };
    opt_router.sync_from_snapshot(&err_snap, &cfg);
    let (msg, is_err) = opt_router
        .active_options()
        .and_then(|d| d.status_banner.as_ref())
        .expect("resolved error banner");
    assert!(is_err);
    assert!(msg.contains("GitHub API rate limit exceeded"));

    // Clean Staging resolves banner with remaining bytes
    let cln_c = opt_router
        .find_hit_rect("opt_clean_staging")
        .expect("opt_clean_staging")
        .center();
    opt_router.handle_left_click(cln_c.x, cln_c.y, &cfg, &mut clip);
    let mut cleaned_snap = sample_snapshot(0);
    cleaned_snap.update_status.staging_bytes = 0;
    opt_router.sync_from_snapshot(&cleaned_snap, &cfg);
    let (msg, is_err) = opt_router
        .active_options()
        .and_then(|d| d.status_banner.as_ref())
        .expect("resolved clean staging banner");
    assert!(!is_err);
    assert!(msg.contains("0 B"));

    // Refresh Versions resolves banner with loaded release count
    let ref_c = opt_router
        .find_hit_rect("opt_refresh_releases")
        .expect("opt_refresh_releases")
        .center();
    opt_router.handle_left_click(ref_c.x, ref_c.y, &cfg, &mut clip);
    let mut loaded_snap = sample_snapshot(0);
    loaded_snap.update_status.fetching_releases = false;
    loaded_snap.update_status.available_releases = vec![rel_230, rel_210];
    opt_router.sync_from_snapshot(&loaded_snap, &cfg);
    let (msg, is_err) = opt_router
        .active_options()
        .and_then(|d| d.status_banner.as_ref())
        .expect("resolved refresh banner");
    assert!(!is_err);
    assert!(msg.contains("Loaded 2 GitHub releases"));

    // 4. properties_about dialogs default empty/legacy slug to Rust repo while preserving custom slugs
    for raw_slug in ["", "sshihabb007/MHS-DOWNLOAD-MANAGER"] {
        let legacy_cfg = AppConfig {
            update_repo_slug: raw_slug.to_string(),
            ..Default::default()
        };
        let expected_repo = format!("https://github.com/{DEFAULT_REPO_SLUG}");
        assert_eq!(
            AboutDialog::new(&legacy_cfg, false, 0).repo_url,
            expected_repo
        );
        assert_eq!(RegistrationDialog::new(&legacy_cfg).repo_url, expected_repo);
        assert_eq!(TellAFriendDialog::new(&legacy_cfg).repo_url, expected_repo);
    }
    let custom_cfg = AppConfig {
        update_repo_slug: "myorg/custom-mdm-fork".to_string(),
        ..Default::default()
    };
    assert_eq!(
        AboutDialog::new(&custom_cfg, false, 0).repo_url,
        "https://github.com/myorg/custom-mdm-fork"
    );
    assert_eq!(
        RegistrationDialog::new(&custom_cfg).repo_url,
        "https://github.com/myorg/custom-mdm-fork"
    );
    assert_eq!(
        TellAFriendDialog::new(&custom_cfg).repo_url,
        "https://github.com/myorg/custom-mdm-fork"
    );
}
