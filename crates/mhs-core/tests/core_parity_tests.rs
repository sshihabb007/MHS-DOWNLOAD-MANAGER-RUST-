use std::io::Cursor;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use mhs_core::checksum::{
    ChecksumAlgo, ExpectedChecksum, compute_reader_checksum, extract_server_digest_spec,
    parse_expected_checksum, verify_hex_constant_time,
};
use mhs_core::error::{MhsError, MhsResult};
use mhs_core::format::{format_bytes, format_eta, format_speed, wildcard_matches};
use mhs_core::models::{
    AppConfig, BridgeStatusReply, CategoryRule, DebridAccount, DownloadDatabase, DownloadItem,
    DownloadStatus, HostConnectionLimit, PairedRemoteDevice, QueueConfig, QuotaBucketEntry,
    RssFeedConfig, SegmentChunk, SiteLoginCredential,
};
use mhs_core::path_safety::{
    compute_chromium_unpacked_ext_id, is_unc_or_device_path, is_windows_reserved_device_name,
    resolve_part_file_strictly_under_dir, resolve_path_strictly_under_root, sanitize_file_name,
    strip_verbatim_prefix, validate_relative_path_segments,
};
use mhs_core::rate_limit::GcraLimiter;
use mhs_core::secret::{PlainSecret, SealedSecret, SecretString};
use mhs_core::serde_compat::{deserialize_null_default, strip_utf8_bom};
use mhs_core::ssrf::{
    is_always_blocked_ssrf_hostname, is_always_blocked_ssrf_ip,
    is_browser_service_worker_virtual_url, is_disallowed_hostname, is_disallowed_internal_ip,
    is_official_github_https_url, is_official_mhs_release_https_url,
    is_routable_private_lan_hostname, is_routable_private_lan_ip, validate_external_uri,
};
use serde::Deserialize;

fn fixture_path(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("tests")
        .join("fixtures")
        .join("v1_2_4_compat")
        .join(rel)
}

#[test]
fn error_algebra_covers_all_variants_and_conversions() {
    let io_err: MhsError = std::io::Error::new(std::io::ErrorKind::NotFound, "missing").into();
    assert!(matches!(io_err, MhsError::Io(_)));

    let json_err: MhsError = serde_json::from_str::<serde_json::Value>("{bad")
        .unwrap_err()
        .into();
    assert!(matches!(json_err, MhsError::Json(_)));

    let url_err: MhsError = url::Url::parse("not a url").unwrap_err().into();
    assert!(matches!(url_err, MhsError::InvalidUrl(_)));

    let variants: Vec<MhsError> = vec![
        io_err,
        json_err,
        url_err,
        MhsError::SsrfBlocked("169.254.169.254".into()),
        MhsError::PathUnsafe("../evil".into()),
        MhsError::ReservedDeviceName("COM1".into()),
        MhsError::VaultError("bad mac".into()),
        MhsError::ChecksumMismatch {
            algo: "SHA-256".into(),
            expected: "aa".into(),
            actual: "bb".into(),
        },
        MhsError::InvalidChecksumSpec("bogus".into()),
        MhsError::ArchiveUnsafe("zip slip".into()),
        MhsError::MuxerError("bad box".into()),
        MhsError::DrmProtected("pssh".into()),
        MhsError::HttpStatus {
            status: 403,
            message: "Forbidden".into(),
        },
        MhsError::VpnKillSwitch("nic down".into()),
        MhsError::AuthRequired("401".into()),
        MhsError::RateLimited("429".into()),
        MhsError::NotFound("item".into()),
        MhsError::Cancelled,
        MhsError::Internal("bug".into()),
    ];

    for err in variants {
        let msg = err.to_string();
        assert!(!msg.is_empty());
    }

    let ok_val: MhsResult<i32> = Ok(42);
    assert!(matches!(ok_val, Ok(42)));
}

#[test]
fn serde_compat_strips_bom_zero_copy_and_null_defaults() {
    let with_bom = b"\xEF\xBB\xBF{\"k\":1}";
    let stripped = strip_utf8_bom(with_bom);
    assert_eq!(stripped, b"{\"k\":1}");
    assert_eq!(stripped.as_ptr(), unsafe { with_bom.as_ptr().add(3) });

    let without_bom = b"{\"k\":1}";
    let untouched = strip_utf8_bom(without_bom);
    assert_eq!(untouched, without_bom);
    assert_eq!(untouched.as_ptr(), without_bom.as_ptr());

    assert_eq!(strip_utf8_bom(&[]), b"");
    assert_eq!(strip_utf8_bom(&[0xEF, 0xBB]), &[0xEF, 0xBB]);

    #[derive(Deserialize, Debug, PartialEq)]
    struct Sample {
        #[serde(
            default = "default_name",
            deserialize_with = "deserialize_null_default"
        )]
        name: String,
        #[serde(default, deserialize_with = "deserialize_null_default")]
        items: Vec<i32>,
    }

    fn default_name() -> String {
        "fallback".to_string()
    }

    let from_empty: Sample = serde_json::from_str("{}").unwrap();
    assert_eq!(
        from_empty,
        Sample {
            name: "fallback".to_string(),
            items: vec![]
        }
    );

    let from_nulls: Sample = serde_json::from_str("{\"name\": null, \"items\": null}").unwrap();
    assert_eq!(
        from_nulls,
        Sample {
            name: String::new(),
            items: vec![]
        }
    );

    let from_values: Sample =
        serde_json::from_str("{\"name\": \"ok\", \"items\": [1, 2]}").unwrap();
    assert_eq!(
        from_values,
        Sample {
            name: "ok".to_string(),
            items: vec![1, 2]
        }
    );
}

#[test]
fn secret_types_prevent_prefix_collision_and_redact_debug() {
    let plain = PlainSecret::new("dpapi2:literal_user_password");
    assert_eq!(plain.expose(), "dpapi2:literal_user_password");
    let plain_dbg = format!("{plain:?}");
    assert!(plain_dbg.contains("<redacted>"));
    assert!(!plain_dbg.contains("literal_user_password"));

    let sealed = SealedSecret::new("dpapi2:AQAAANCMnd8...");
    assert_eq!(sealed.as_str(), "dpapi2:AQAAANCMnd8...");

    let mut sec = SecretString::new_plain("my-super-secret-value".to_string());
    assert_eq!(sec.expose(), "my-super-secret-value");
    assert_eq!(sec.sealed_cache(), None);
    assert_eq!(sec.raw_persisted(), None);
    assert!(!sec.is_empty());

    let sec_dbg = format!("{sec:?}");
    assert!(sec_dbg.contains("<redacted>"));
    assert!(!sec_dbg.contains("my-super-secret-value"));

    // Unsealed non-empty SecretString MUST refuse serialization
    let unsealed_err = serde_json::to_string(&sec).unwrap_err();
    assert!(
        unsealed_err
            .to_string()
            .contains("refusing to serialize unsealed non-empty SecretString")
    );
    // Empty SecretString serializes cleanly as ""
    assert_eq!(
        serde_json::to_string(&SecretString::new_plain(String::new())).unwrap(),
        "\"\""
    );

    sec.set_sealed_cache("aes3:CACHED_CIPHERTEXT".to_string());
    assert_eq!(sec.sealed_cache(), Some("aes3:CACHED_CIPHERTEXT"));
    assert_eq!(sec.expose(), "my-super-secret-value");
    assert_eq!(
        serde_json::to_string(&sec).unwrap(),
        "\"aes3:CACHED_CIPHERTEXT\""
    );

    // Deserializing persisted ciphertext places raw text in sealed_cache/raw_persisted, leaving expose() empty until unsealed
    let mut persisted: SecretString = serde_json::from_str("\"dpapi2:PERSISTED\"").unwrap();
    assert_eq!(persisted.expose(), "");
    assert_eq!(persisted.raw_persisted(), Some("dpapi2:PERSISTED"));
    assert!(!persisted.is_empty());
    assert_eq!(
        serde_json::to_string(&persisted).unwrap(),
        "\"dpapi2:PERSISTED\""
    );
    persisted.set_unsealed_plain("decrypted-secret".to_string());
    assert_eq!(persisted.expose(), "decrypted-secret");
    assert_eq!(persisted.sealed_cache(), Some("dpapi2:PERSISTED"));
    assert_eq!(
        serde_json::to_string(&persisted).unwrap(),
        "\"dpapi2:PERSISTED\""
    );

    let cached =
        SecretString::from_unsealed_with_cache("tok123".to_string(), "dpapi2:SEALED".to_string());
    assert_eq!(cached.expose(), "tok123");
    assert_eq!(cached.sealed_cache(), Some("dpapi2:SEALED"));
    assert_eq!(serde_json::to_string(&cached).unwrap(), "\"dpapi2:SEALED\"");

    // Mutating plain invalidates sealed_cache and blocks cleartext serialization until re-sealed
    let mut mutated = cached.clone();
    mutated.set_plain("rotated-secret".to_string());
    assert_eq!(mutated.sealed_cache(), None);
    assert!(serde_json::to_string(&mutated).is_err());
    mutated.set_sealed_cache("dpapi2:ROTATED".to_string());
    assert_eq!(
        serde_json::to_string(&mutated).unwrap(),
        "\"dpapi2:ROTATED\""
    );

    // Default AppConfig/DownloadItem with empty SecretStrings serialize cleanly
    assert!(serde_json::to_string(&AppConfig::default()).is_ok());
    assert!(serde_json::to_string(&DownloadItem::default()).is_ok());

    sec.clear();
    assert!(sec.is_empty());
    assert_eq!(sec.expose(), "");
    assert_eq!(sec.sealed_cache(), None);
}

#[test]
fn download_status_and_segment_chunk_math_match_v124() {
    assert_eq!(DownloadStatus::Queued as i32, 0);
    assert_eq!(DownloadStatus::Connecting as i32, 1);
    assert_eq!(DownloadStatus::Downloading as i32, 2);
    assert_eq!(DownloadStatus::Paused as i32, 3);
    assert_eq!(DownloadStatus::Rebuilding as i32, 4);
    assert_eq!(DownloadStatus::Completed as i32, 5);
    assert_eq!(DownloadStatus::Error as i32, 6);
    assert_eq!(DownloadStatus::WaitingRefresh as i32, 7);

    assert_eq!(
        DownloadStatus::Queued.normalize_after_load(),
        DownloadStatus::Queued
    );
    assert_eq!(
        DownloadStatus::Connecting.normalize_after_load(),
        DownloadStatus::Paused
    );
    assert_eq!(
        DownloadStatus::Downloading.normalize_after_load(),
        DownloadStatus::Paused
    );
    assert_eq!(
        DownloadStatus::Paused.normalize_after_load(),
        DownloadStatus::Paused
    );
    assert_eq!(
        DownloadStatus::Rebuilding.normalize_after_load(),
        DownloadStatus::Paused
    );
    assert_eq!(
        DownloadStatus::Completed.normalize_after_load(),
        DownloadStatus::Completed
    );
    assert_eq!(
        DownloadStatus::Error.normalize_after_load(),
        DownloadStatus::Error
    );
    assert_eq!(
        DownloadStatus::WaitingRefresh.normalize_after_load(),
        DownloadStatus::WaitingRefresh
    );

    let seg = SegmentChunk {
        segment_index: 0,
        start_byte: 0,
        end_byte: 65535,
        downloaded_bytes: 32768,
        segment_state: "Paused".into(),
        part_file_path: String::new(),
        ..Default::default()
    };
    assert_eq!(seg.total_span(), 65536);
    assert_eq!(seg.remaining_bytes(), 32768);

    let open_seg = SegmentChunk {
        segment_index: 0,
        start_byte: 0,
        end_byte: -1,
        downloaded_bytes: 1024,
        ..Default::default()
    };
    assert_eq!(open_seg.total_span(), -1);
    assert_eq!(open_seg.remaining_bytes(), -1);

    let over_seg = SegmentChunk {
        segment_index: 1,
        start_byte: 100,
        end_byte: 199,
        downloaded_bytes: 500,
        ..Default::default()
    };
    assert_eq!(over_seg.total_span(), 100);
    assert_eq!(over_seg.remaining_bytes(), 0);
}

#[test]
fn app_config_golden_full_bom_minimal_and_roundtrip() {
    let full_bytes = std::fs::read(fixture_path("config/shihab_config_full_v124.json")).unwrap();
    let cfg: AppConfig = serde_json::from_slice(&full_bytes).unwrap();
    assert!(
        cfg.extra.is_empty(),
        "unexpected unknown keys fell into extra: {:?}",
        cfg.extra
    );
    assert!(cfg.dark_mode);
    assert_eq!(cfg.local_bridge_port, 45779);
    assert_eq!(cfg.remote_web_port, 8463);
    assert_eq!(cfg.click_n_load_port, 9666);
    assert_eq!(cfg.categories.len(), 7);
    assert_eq!(cfg.queues.len(), 2);
    assert_eq!(cfg.debrid_accounts.len(), 5);
    assert_eq!(cfg.site_logins.len(), 1);
    assert_eq!(cfg.site_logins[0].user_name, "alice");
    assert_eq!(cfg.paired_remote_devices.len(), 1);
    assert_eq!(cfg.quota_history.len(), 1);
    assert_eq!(cfg.rss_feeds.len(), 1);
    assert!(cfg.custom_browser_paths.is_empty());
    assert!(cfg.saved_archive_passwords.is_empty());
    assert!(
        cfg.proxy_password
            .raw_persisted()
            .is_some_and(|s| s.starts_with("aes3:"))
    );
    assert_eq!(cfg.proxy_password.expose(), "");
    assert!(
        cfg.local_bridge_token
            .raw_persisted()
            .is_some_and(|s| s.starts_with("aes2:"))
    );
    assert_eq!(cfg.local_bridge_token.expose(), "");

    // Roundtrip config preserving all fields
    let reserialized = serde_json::to_vec(&cfg).unwrap();
    let cfg_rt: AppConfig = serde_json::from_slice(&reserialized).unwrap();
    assert_eq!(cfg, cfg_rt);

    // BOM golden MUST fail raw serde_json and pass with strip_utf8_bom
    let bom_bytes = std::fs::read(fixture_path("config/shihab_config_bom_v124.json")).unwrap();
    assert!(bom_bytes.starts_with(b"\xEF\xBB\xBF"));
    assert!(serde_json::from_slice::<AppConfig>(&bom_bytes).is_err());
    let bom_cfg: AppConfig = serde_json::from_slice(strip_utf8_bom(&bom_bytes)).unwrap();
    assert_eq!(bom_cfg, cfg);

    // Minimal v1.1.0 `{}` MUST apply every C# [OnDeserializing] default
    let min_bytes = std::fs::read(fixture_path("config/shihab_config_minimal_v110.json")).unwrap();
    let min_cfg: AppConfig = serde_json::from_slice(strip_utf8_bom(&min_bytes)).unwrap();
    assert!(min_cfg.dark_mode);
    assert!(min_cfg.show_categories_panel);
    assert!(min_cfg.browser_integration_enabled);
    assert!(min_cfg.show_video_floating_panel);
    assert_eq!(min_cfg.min_video_size_kb, 300);
    assert!(min_cfg.show_start_download_dialog);
    assert!(min_cfg.show_download_progress_dialog);
    assert!(min_cfg.show_download_complete_dialog);
    assert_eq!(min_cfg.default_max_connections, 8);
    assert!(min_cfg.shed_slow_connections);
    assert!(min_cfg.verify_resume_overlap);
    assert!(min_cfg.enable_sparse_files);
    assert!(min_cfg.write_zone_identifier);
    assert!(min_cfg.prevent_system_sleep);
    assert!(min_cfg.ftp_use_passive_mode);
    assert_eq!(min_cfg.auto_retry_interval_sec, 10);
    assert_eq!(min_cfg.max_retry_attempts, 99);
    assert_eq!(min_cfg.global_speed_limit_kb, 1024);
    assert_eq!(min_cfg.proxy_port, 8080);
    assert_eq!(min_cfg.socks_port, 1080);
    assert_eq!(min_cfg.dns_mode, "System");
    assert_eq!(min_cfg.dns_provider, "Cloudflare");
    assert_eq!(
        min_cfg.custom_doh_url,
        "https://cloudflare-dns.com/dns-query"
    );
    assert!(min_cfg.dns_fallback_to_system);
    assert_eq!(min_cfg.plain_dns_server, "1.1.1.1");
    assert!(min_cfg.auto_resume_on_network_restore);
    assert_eq!(min_cfg.extract_subfolder_mode, "Smart");
    assert!(min_cfg.torrent_sequential_default);
    assert!(min_cfg.torrent_enable_dht);
    assert!(min_cfg.torrent_enable_pex);
    assert!(min_cfg.torrent_enable_lsd);
    assert_eq!(min_cfg.remote_web_port, 8463);
    assert!(min_cfg.automation_api_enabled);
    assert_eq!(min_cfg.quota_limit_megabytes, 10240);
    assert_eq!(min_cfg.quota_window_hours, 24);
    assert_eq!(min_cfg.theme_name, "Obsidian Dark");
    assert_eq!(min_cfg.ui_scale_percent, 100);
    assert_eq!(min_cfg.language_code, "en");
    assert_eq!(min_cfg.default_speed_unit, "MBps");
    assert!(min_cfg.crash_monitor_enabled);
    assert!(min_cfg.set_server_file_timestamp);
    assert_eq!(min_cfg.local_bridge_port, 45779);
    assert!(min_cfg.auto_check_updates);
    assert_eq!(
        min_cfg.update_repo_slug,
        "sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-"
    );
    assert_eq!(min_cfg.drop_target_x, -1);
    assert_eq!(min_cfg.drop_target_y, -1);
    assert_eq!(min_cfg.click_n_load_port, 9666);
    assert!(min_cfg.auto_detect_browser_user_agent);
    assert_eq!(min_cfg.prevent_key_name, "Alt");
    assert_eq!(min_cfg.force_key_name, "Ins");
    assert_eq!(min_cfg.virus_scanner_args, "\"%1\"");
    assert_eq!(min_cfg.dial_up_connection_name, "Default System Connection");
    assert!(min_cfg.close_to_tray);

    // Unknown extra field roundtrip
    let with_extra: AppConfig =
        serde_json::from_str("{\"FuturePluginSetting\": {\"enabled\": true}}").unwrap();
    assert_eq!(
        with_extra.extra.get("FuturePluginSetting"),
        Some(&serde_json::json!({"enabled": true}))
    );
    let rt_extra = serde_json::to_string(&with_extra).unwrap();
    assert!(rt_extra.contains("FuturePluginSetting"));
}

#[test]
fn download_database_golden_v124_and_submodels() {
    let dl_bytes =
        std::fs::read(fixture_path("downloads/mehedi_downloads_full_v124.json")).unwrap();
    let db: DownloadDatabase = serde_json::from_slice(strip_utf8_bom(&dl_bytes)).unwrap();
    assert_eq!(db.items.len(), 4);

    for (idx, item) in db.items.iter().enumerate() {
        assert!(
            item.extra.is_empty(),
            "item {idx} had unmapped keys: {:?}",
            item.extra
        );
        for seg in &item.segments {
            assert!(seg.extra.is_empty(), "segment extra: {:?}", seg.extra);
        }
    }

    let it0 = &db.items[0];
    assert_eq!(it0.id, "11111111111111111111111111111111");
    assert_eq!(it0.status(), DownloadStatus::Downloading);
    assert_eq!(it0.status().normalize_after_load(), DownloadStatus::Paused);
    assert_eq!(it0.segments.len(), 4);
    assert_eq!(it0.segments[0].total_span(), 65536);
    assert_eq!(it0.segments[0].remaining_bytes(), 32768);
    assert_eq!(it0.total_bytes, 262144);
    assert_eq!(it0.downloaded_bytes, 131072);

    let it1 = &db.items[1];
    assert_eq!(it1.status(), DownloadStatus::Connecting);
    assert_eq!(it1.status().normalize_after_load(), DownloadStatus::Paused);
    assert!(it1.is_private_incognito);
    assert!(it1.segments.is_empty());
    assert!(it1.selected_torrent_files.is_empty());

    let it2 = &db.items[2];
    assert_eq!(it2.status(), DownloadStatus::Completed);
    assert_eq!(
        it2.status().normalize_after_load(),
        DownloadStatus::Completed
    );
    assert!(it2.is_torrent);
    assert_eq!(it2.selected_torrent_files, vec![0, 2]);
    assert_eq!(it2.torrent_uploaded_bytes, 52428800);

    let it3 = &db.items[3];
    assert_eq!(it3.status(), DownloadStatus::Rebuilding);
    assert_eq!(it3.status().normalize_after_load(), DownloadStatus::Paused);
    assert!(it3.is_hls_stream);
    assert_eq!(
        it3.audio_companion_url,
        "https://video.example.com/audio.m4a"
    );

    // Minimal `{}` DownloadItem defaults
    let default_item: DownloadItem = serde_json::from_str("{}").unwrap();
    assert_eq!(default_item.total_bytes, -1);
    assert_eq!(default_item.audio_companion_bytes, -1);
    assert_eq!(default_item.source_tab_id, -1);
    assert_eq!(default_item.max_connections, 8);
    assert_eq!(default_item.item_speed_limit_kb, 512);
    assert!(default_item.show_complete_dialog);
    assert!(default_item.torrent_sequential);
    assert!(default_item.torrent_create_subfolder);
    assert!(default_item.embed_chapters);
    assert_eq!(default_item.status_code, 3);
    assert_eq!(default_item.status(), DownloadStatus::Paused);
    assert_eq!(default_item.file_name, "download.bin");
    assert_eq!(default_item.category_name, "General");

    // Submodel defaults from `{}`
    let cat: CategoryRule = serde_json::from_str("{}").unwrap();
    assert!(cat.remember_last_save_path);

    let queue: QueueConfig = serde_json::from_str("{}").unwrap();
    assert_eq!(queue.queue_name, "Main Download Queue");
    assert_eq!(queue.max_concurrent_files, 4);
    assert_eq!(queue.retries_per_file, 3);
    assert_eq!(queue.periodic_sync_minutes, 120);
    assert_eq!(queue.start_time_hhmm, "01:00");
    assert_eq!(queue.stop_time_hhmm, "07:00");
    assert_eq!(queue.active_days_csv, "Sun,Mon,Tue,Wed,Thu,Fri,Sat");
    assert_eq!(queue.system_power_action_when_done, "None");

    let hcl: HostConnectionLimit = serde_json::from_str("{}").unwrap();
    assert_eq!(hcl.max_connections, 4);

    let deb: DebridAccount = serde_json::from_str("{}").unwrap();
    assert_eq!(deb.provider, "Real-Debrid");
    assert_eq!(deb.account_status, "Not signed in");

    let rss: RssFeedConfig = serde_json::from_str("{}").unwrap();
    assert_eq!(rss.title, "RSS Feed");
    assert_eq!(rss.filter_pattern, "*");
    assert_eq!(rss.category_name, "General");
    assert_eq!(rss.check_interval_minutes, 30);
    assert!(!rss.feed_id.is_empty());

    let paired: PairedRemoteDevice = serde_json::from_str("{}").unwrap();
    assert_eq!(paired.device_name, "Mobile Web Remote");
    assert!(!paired.device_id.is_empty());

    let _login: SiteLoginCredential = serde_json::from_str("{}").unwrap();
    let _quota: QuotaBucketEntry = serde_json::from_str("{}").unwrap();

    // Roundtrip DownloadDatabase
    let rt_bytes = serde_json::to_vec(&db).unwrap();
    let db_rt: DownloadDatabase = serde_json::from_slice(&rt_bytes).unwrap();
    assert_eq!(db, db_rt);

    // Domain helper methods on DownloadItem, CategoryRule, and AppConfig
    let mut norm_item = it0.clone();
    norm_item.normalize_after_load();
    assert_eq!(norm_item.status(), DownloadStatus::Paused);
    assert_eq!(norm_item.status_text, "Paused");
    assert!((norm_item.percent() - 50.0).abs() < 1e-6);
    assert!(
        norm_item
            .capabilities()
            .contains(mhs_core::models::DownloadCapabilities::RESUME_SUPPORTED)
    );
    assert!((it2.percent() - 100.0).abs() < 1e-6);

    let full_cfg: AppConfig = serde_json::from_slice(
        &std::fs::read(fixture_path("config/shihab_config_full_v124.json")).unwrap(),
    )
    .unwrap();
    assert!(full_cfg.matches_auto_capture_extension("zip"));
    assert!(full_cfg.matches_auto_capture_extension(".R05"));
    assert!(!full_cfg.matches_auto_capture_extension("txt"));
    assert!(full_cfg.categories[1].matches_extension("r12"));
    assert!(!full_cfg.categories[1].matches_extension("pdf"));

    let mut limited_cfg = full_cfg.clone();
    limited_cfg
        .host_connection_limits
        .push(HostConnectionLimit {
            host_pattern: "*.cdn.example.com".into(),
            max_connections: 3,
            ..Default::default()
        });
    assert_eq!(
        limited_cfg.effective_max_connections_for_host("edge.cdn.example.com", 16),
        3
    );
    assert_eq!(
        limited_cfg.effective_max_connections_for_host("other.example.com", 64),
        32
    );
    limited_cfg.allow_more_than_32_connections = true;
    assert_eq!(
        limited_cfg.effective_max_connections_for_host("other.example.com", 64),
        64
    );

    assert_eq!(
        AppConfig::default_categories(Path::new(r"C:\Users\Test\Downloads")).len(),
        7
    );
    assert_eq!(AppConfig::default_queues().len(), 2);
    assert_eq!(AppConfig::default_debrid_accounts().len(), 5);
}

#[test]
fn bridge_status_reply_matches_golden_wire_contract() {
    let raw = std::fs::read(fixture_path("wire/bridge_ping_golden.json")).unwrap();
    let golden_val: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    let reply: BridgeStatusReply = serde_json::from_slice(&raw).unwrap();

    assert!(reply.ok);
    assert_eq!(reply.app.as_deref(), Some("MHS Download Manager"));
    assert_eq!(reply.version.as_deref(), Some("1.2.4"));
    assert!(reply.integration_enabled);
    assert!(reply.show_video_panel);
    assert_eq!(reply.min_video_size_kb, 300);
    assert_eq!(reply.prevent_key.as_deref(), Some("Alt"));
    assert_eq!(reply.force_key.as_deref(), Some("Ins"));
    assert_eq!(
        reply.message.as_deref(),
        Some("MHS Download Manager Bridge Ready")
    );
    assert_eq!(reply.auto_capture_extensions, None);

    let roundtrip_val = serde_json::to_value(&reply).unwrap();
    assert_eq!(roundtrip_val, golden_val);
}

#[test]
fn gcra_limiter_burst_clamp_rate_change_and_100_thread_accuracy() {
    // Unlimited rate
    let unlimited = GcraLimiter::new(0, 4096);
    assert_eq!(unlimited.acquire_delay(10_000_000), Duration::ZERO);

    // Burst allowance: 1_000_000 B/s => burst = max(65_536, 250_000) = 250_000 B (250ms)
    let lim = GcraLimiter::new(1_000_000, 4096);
    assert_eq!(lim.acquire_delay(100_000), Duration::ZERO);
    assert_eq!(lim.acquire_delay(100_000), Duration::ZERO);

    // Next 100_000 pushes 50_000 over burst => ~50ms delay
    let delay = lim.acquire_delay(100_000);
    assert!(delay >= Duration::from_millis(40) && delay <= Duration::from_millis(60));

    // Massive chunk clamps per-slice delay to <= 250ms
    let clamped = lim.acquire_delay(5_000_000);
    assert_eq!(clamped, Duration::from_millis(250));

    // Switching rate to 0 immediately unblocks; min_floor_bps applies to non-zero rates
    lim.set_rate(0);
    assert_eq!(lim.acquire_delay(1_000_000), Duration::ZERO);

    let floored = GcraLimiter::new(100, 8192);
    // Floor 8192 B/s, burst = 65_536 B; after consuming 65_536 + 8_192 B, delay clamped to 250ms
    assert_eq!(floored.acquire_delay(65_536), Duration::ZERO);
    let floored_delay = floored.acquire_delay(8_192);
    assert_eq!(floored_delay, Duration::from_millis(250));
    // pending_delay observes remaining debt without advancing TAT, and clears immediately on set_rate(0)
    assert_eq!(floored.pending_delay(), Duration::from_millis(250));
    floored.set_rate(0);
    assert_eq!(floored.pending_delay(), Duration::ZERO);

    // Slow-rate (< 256 KiB/s) debt draining via pending_delay()
    let slow = GcraLimiter::new(65_536, 4096); // burst = 65_536 B (1.0s)
    assert_eq!(slow.acquire_delay(65_536), Duration::ZERO);
    let drain_start = Instant::now();
    let mut slice = slow.acquire_delay(32_768); // 500ms debt -> clamped to 250ms
    assert_eq!(slice, Duration::from_millis(250));
    while !slice.is_zero() {
        std::thread::sleep(slice);
        slice = slow.pending_delay();
    }
    let drained_elapsed = drain_start.elapsed();
    assert!(
        drained_elapsed >= Duration::from_millis(450),
        "expected >= 450ms slow-rate drain, got {drained_elapsed:?}"
    );
    assert_eq!(slow.pending_delay(), Duration::ZERO);

    // Concurrent set_rate transition from slow to fast must not inject stale slow-rate debt
    let transition_lim = Arc::new(GcraLimiter::new(4096, 4096));
    let tx_stop = Arc::new(AtomicBool::new(false));
    let mut workers = Vec::new();
    for _ in 0..8 {
        let lim_ref = Arc::clone(&transition_lim);
        let stop_ref = Arc::clone(&tx_stop);
        workers.push(std::thread::spawn(move || {
            while !stop_ref.load(Ordering::Relaxed) {
                let _ = lim_ref.acquire_delay(65_536);
            }
        }));
    }
    std::thread::sleep(Duration::from_millis(20));
    transition_lim.set_rate(100_000_000); // switch to 100 MB/s
    tx_stop.store(true, Ordering::Release);
    for w in workers {
        w.join().unwrap();
    }
    assert_eq!(
        transition_lim.pending_delay(),
        Duration::ZERO,
        "stale slow-rate debt leaked across set_rate transition"
    );

    // 100 concurrent threads lock-free rate accuracy within +-3%
    let rate_bps = 2_000_000u64; // 2 MB/s -> 500 KB burst (250ms)
    let concurrent_lim = Arc::new(GcraLimiter::new(rate_bps, 4096));
    // Drain initial burst cleanly before measuring steady-state window
    assert_eq!(concurrent_lim.acquire_delay(500_000), Duration::ZERO);

    let stop = Arc::new(AtomicBool::new(false));
    let total_bytes = Arc::new(AtomicU64::new(0));
    let start = Instant::now();

    let mut handles = Vec::with_capacity(100);
    for _ in 0..100 {
        let lim_ref = Arc::clone(&concurrent_lim);
        let stop_ref = Arc::clone(&stop);
        let bytes_ref = Arc::clone(&total_bytes);
        handles.push(std::thread::spawn(move || {
            let chunk = 4096u64;
            while !stop_ref.load(Ordering::Relaxed) {
                let d = lim_ref.acquire_delay(chunk);
                if !d.is_zero() {
                    std::thread::sleep(d);
                }
                bytes_ref.fetch_add(chunk, Ordering::Relaxed);
            }
        }));
    }

    std::thread::sleep(Duration::from_millis(1500));
    stop.store(true, Ordering::Release);
    for h in handles {
        h.join().unwrap();
    }
    let elapsed = start.elapsed().as_secs_f64();
    let expected_bytes = rate_bps as f64 * elapsed;
    let actual_bytes = total_bytes.load(Ordering::Relaxed) as f64;
    let ratio = actual_bytes / expected_bytes;
    assert!(
        (0.97..=1.03).contains(&ratio),
        "100-thread GCRA ratio {ratio:.4} outside +-3% (actual={actual_bytes}, expected={expected_bytes:.0}, elapsed={elapsed:.3}s)"
    );
}

#[test]
fn path_safety_reserved_names_sanitization_confinement_and_ext_id_goldens() {
    // Reserved Windows device names (incl. superscripts and trailing spaces/dots)
    for reserved in [
        "CON",
        "prn",
        "AUX",
        "nul",
        "CLOCK$",
        "CONIN$",
        "CONOUT$",
        "COM1",
        "com9",
        "COM\u{00B9}",
        "COM\u{00B2}",
        "COM\u{00B3}",
        "COM\u{00B9}.txt",
        "LPT1",
        "lpt9",
        "LPT\u{00B9}",
        "LPT\u{00B2}",
        "LPT\u{00B3}.tar.gz",
        "con .bin",
        "NUL  .tar.gz",
        "AUX..",
        "COM1.a.b",
    ] {
        assert!(
            is_windows_reserved_device_name(reserved),
            "expected reserved: {reserved:?}"
        );
    }

    for ok_name in [
        "",
        "   ",
        "CONSOLE.txt",
        "COM10.txt",
        "LPT0.txt",
        "file.con.txt",
    ] {
        assert!(
            !is_windows_reserved_device_name(ok_name),
            "expected non-reserved: {ok_name:?}"
        );
    }

    // Sanitize file names
    assert_eq!(sanitize_file_name(""), "shihab_download.bin");
    assert_eq!(sanitize_file_name("   "), "shihab_download.bin");
    assert_eq!(sanitize_file_name("."), "shihab_download.bin");
    assert_eq!(sanitize_file_name(".."), "shihab_download.bin");
    assert_eq!(sanitize_file_name("con .bin"), "_con .bin");
    assert_eq!(sanitize_file_name("COM\u{00B9}.txt"), "_COM\u{00B9}.txt");
    assert_eq!(
        sanitize_file_name(" \"bad:name*with?chars<and>|\\/\x01\x7F.mp4\" "),
        "bad_name_with_chars_and______.mp4"
    );
    assert_eq!(sanitize_file_name("trailing. . "), "trailing");

    // 160-char truncation preserving <= 24 char extension
    let long_name = format!("{}.mp4", "a".repeat(200));
    let sanitized = sanitize_file_name(&long_name);
    assert_eq!(sanitized.chars().count(), 160);
    assert!(sanitized.ends_with(".mp4"));

    // Extension > 24 chars is dropped before truncation
    let long_huge_ext = format!("{}.{}", "b".repeat(165), "x".repeat(30));
    let sanitized_huge = sanitize_file_name(&long_huge_ext);
    assert_eq!(sanitized_huge, "b".repeat(160));

    // Extension <= 24 chars (exact boundary = 24) is preserved
    let boundary_ext = format!(".{}", "z".repeat(23));
    let long_boundary_ext = format!("{}{}", "c".repeat(170), boundary_ext);
    let sanitized_boundary = sanitize_file_name(&long_boundary_ext);
    assert_eq!(sanitized_boundary.chars().count(), 160);
    assert!(sanitized_boundary.ends_with(&boundary_ext));

    // Verbatim prefix stripping & UNC/device rejection (incl. multi-byte UTF-8 boundary checks)
    assert_eq!(strip_verbatim_prefix(r"\\?\C:\foo\bar"), r"C:\foo\bar");
    assert_eq!(strip_verbatim_prefix(r"\\?\বাংলা"), "বাংলা");
    assert_eq!(strip_verbatim_prefix(r"\\?\€"), "€");
    assert_eq!(
        strip_verbatim_prefix(r"\\?\UNC\server\share\file"),
        r"\\?\UNC\server\share\file"
    );
    assert_eq!(strip_verbatim_prefix(r"C:\foo\bar"), r"C:\foo\bar");

    assert!(is_unc_or_device_path(r"\\server\share"));
    assert!(is_unc_or_device_path("//server/share"));
    assert!(is_unc_or_device_path(r"\\?\C:\Windows"));
    assert!(is_unc_or_device_path(r"\\.\PhysicalDrive0"));
    assert!(is_unc_or_device_path(""));
    assert!(!is_unc_or_device_path(r"C:\Users\Alice\Downloads"));

    // Relative segment & strict root confinement
    assert_eq!(
        validate_relative_path_segments("sub/dir/file.zip").unwrap(),
        vec!["sub", "dir", "file.zip"]
    );
    assert!(matches!(
        validate_relative_path_segments("../evil.dll"),
        Err(MhsError::PathUnsafe(_))
    ));
    assert!(matches!(
        validate_relative_path_segments("sub/../../evil.dll"),
        Err(MhsError::PathUnsafe(_))
    ));
    assert!(matches!(
        validate_relative_path_segments("foo:ads"),
        Err(MhsError::PathUnsafe(_))
    ));
    assert!(matches!(
        validate_relative_path_segments("/rooted"),
        Err(MhsError::PathUnsafe(_))
    ));
    assert!(matches!(
        validate_relative_path_segments(r"\rooted"),
        Err(MhsError::PathUnsafe(_))
    ));
    assert!(matches!(
        validate_relative_path_segments("sub/bad."),
        Err(MhsError::PathUnsafe(_))
    ));
    assert!(matches!(
        validate_relative_path_segments("sub/bad "),
        Err(MhsError::PathUnsafe(_))
    ));
    assert!(matches!(
        validate_relative_path_segments("sub/LPT\u{00B3}.tar.gz"),
        Err(MhsError::ReservedDeviceName(_))
    ));

    let root = Path::new(r"C:\MhsExtractRoot");
    let ok_path = resolve_path_strictly_under_root(root, "nested/folder/out.bin").unwrap();
    assert_eq!(ok_path, root.join("nested").join("folder").join("out.bin"));
    assert!(resolve_path_strictly_under_root(root, "../escape.exe").is_err());
    assert!(resolve_path_strictly_under_root(root, "CON.txt").is_err());

    // Chromium unpacked extension ID goldens + verbatim stripping
    #[derive(Deserialize)]
    struct ExtGolden {
        input: String,
        #[serde(rename = "extId")]
        ext_id: String,
    }
    let ext_bytes = std::fs::read(fixture_path("wire/extension_id_goldens.json")).unwrap();
    let goldens: Vec<ExtGolden> = serde_json::from_slice(&ext_bytes).unwrap();
    assert_eq!(goldens.len(), 4);
    for g in &goldens {
        assert_eq!(
            compute_chromium_unpacked_ext_id(&g.input),
            g.ext_id,
            "mismatch for input {}",
            g.input
        );
        let verbatim = format!(r"\\?\{}", g.input);
        assert_eq!(
            compute_chromium_unpacked_ext_id(&verbatim),
            g.ext_id,
            "verbatim mismatch for input {}",
            g.input
        );
    }
    assert_eq!(
        compute_chromium_unpacked_ext_id("c:/users/alice/mdm/extension/"),
        "dcjkehgmjadjnlganbdlbiblnimeinle"
    );
}

#[test]
fn ssrf_ip_hostname_github_allowlists_and_uri_validation() {
    // Disallowed IPv4
    for addr in [
        [0, 0, 0, 0],
        [0, 10, 0, 1],
        [10, 0, 0, 1],
        [127, 0, 0, 1],
        [169, 254, 169, 254],
        [172, 16, 0, 1],
        [172, 31, 255, 254],
        [192, 168, 1, 1],
        [100, 64, 0, 1],
        [100, 127, 255, 254],
        [192, 0, 0, 1],
        [192, 0, 2, 1],
        [198, 18, 0, 1],
        [198, 19, 255, 254],
        [198, 51, 100, 1],
        [203, 0, 113, 1],
        [224, 0, 0, 1],
        [255, 255, 255, 255],
    ] {
        assert!(
            is_disallowed_internal_ip(IpAddr::V4(Ipv4Addr::from(addr))),
            "expected blocked IPv4 {addr:?}"
        );
    }

    // Allowed public IPv4
    for addr in [
        [1, 1, 1, 1],
        [8, 8, 8, 8],
        [93, 184, 216, 34],
        [100, 63, 255, 254],
        [100, 128, 0, 1],
        [172, 15, 255, 254],
        [172, 32, 0, 1],
    ] {
        assert!(
            !is_disallowed_internal_ip(IpAddr::V4(Ipv4Addr::from(addr))),
            "expected allowed IPv4 {addr:?}"
        );
    }

    // Disallowed IPv6
    for v6_str in [
        "::",
        "::1",
        "::ffff:127.0.0.1",
        "::ffff:169.254.169.254",
        "::ffff:10.0.0.1",
        "::127.0.0.1",
        "fe80::1",
        "fec0::1",
        "ff02::1",
        "fc00::1",
        "fd00:ec2::254",
        "2001:0000:4136:e378:8000:63bf:3fff:fdd2",
    ] {
        let ip: IpAddr = IpAddr::V6(v6_str.parse::<Ipv6Addr>().unwrap());
        assert!(
            is_disallowed_internal_ip(ip),
            "expected blocked IPv6 {v6_str}"
        );
    }

    // Allowed public IPv6
    for v6_str in [
        "2606:4700:4700::1111",
        "2001:4860:4860::8888",
        "::ffff:8.8.8.8",
    ] {
        let ip: IpAddr = IpAddr::V6(v6_str.parse::<Ipv6Addr>().unwrap());
        assert!(
            !is_disallowed_internal_ip(ip),
            "expected allowed IPv6 {v6_str}"
        );
    }

    // Hostname checks
    for bad_host in [
        "",
        "   ",
        "localhost",
        "LOCALHOST.",
        "api.localhost",
        "nas.local",
        "metadata.google.internal",
        "db.internal",
        "[::1]",
        "169.254.169.254",
    ] {
        assert!(
            is_disallowed_hostname(bad_host),
            "expected blocked host {bad_host:?}"
        );
    }
    assert!(!is_disallowed_hostname("cdn.example.com"));
    assert!(!is_disallowed_hostname("1.1.1.1"));

    // Official GitHub URLs (primary Rust repo + backward-compatible legacy repo)
    for official_mhs in [
        "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-",
        "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases",
        "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/latest",
        "https://github.com/sshihabb007/mhs-download-manager-rust-/releases/download/v2.2.0/MHS-Download-Manager-Portable-2.2.0-x64.exe",
        "https://api.github.com/repos/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases?per_page=30",
        "https://api.github.com/repos/sshihabb007/mhs-download-manager-rust-/releases/latest",
        "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER",
        "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER/releases/latest",
        "https://api.github.com/repos/sshihabb007/MHS-DOWNLOAD-MANAGER/releases/latest",
        "https://objects.githubusercontent.com/github-production-release-asset/123",
        "https://release-assets.githubusercontent.com/123/asset.exe",
        "https://github-releases.githubusercontent.com/123/asset.exe",
    ] {
        assert!(
            is_official_mhs_release_https_url(official_mhs),
            "expected official MHS release URL allowed: {official_mhs}"
        );
        assert!(
            is_official_github_https_url(official_mhs),
            "expected official GitHub URL allowed: {official_mhs}"
        );
    }

    for rejected_mhs in [
        "http://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases",
        "http://api.github.com/repos/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases",
        "https://user:pass@github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases",
        "https://github.com:8443/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases",
        "https://api.github.com:8443/repos/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases",
        "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-EVIL/releases/latest",
        "https://github.com/sshihabb007/mhs-download-manager-rust-evil",
        "https://api.github.com/repos/sshihabb007/mhs-download-manager-rust-evil/releases",
        "https://github.com/sshihabb007/mhs-download-manager-evil/releases",
        "https://api.github.com/repos/sshihabb007/mhs-download-manager-evil/releases",
        "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/../../attacker/repo",
        "https://evil.example/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases",
        "https://github.com.evil.example/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases",
    ] {
        assert!(
            !is_official_mhs_release_https_url(rejected_mhs),
            "expected untrusted MHS release URL rejected: {rejected_mhs}"
        );
        assert!(
            !is_official_github_https_url(rejected_mhs),
            "expected untrusted GitHub URL rejected: {rejected_mhs}"
        );
    }

    assert!(!is_official_mhs_release_https_url(
        "https://github.com/yt-dlp/yt-dlp/releases/latest"
    ));
    assert!(is_official_github_https_url(
        "https://github.com/yt-dlp/yt-dlp/releases/latest"
    ));
    assert!(is_official_github_https_url(
        "https://api.github.com/repos/BtbN/FFmpeg-Builds/releases/latest"
    ));
    assert!(!is_official_github_https_url(
        "http://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER/releases"
    ));
    assert!(!is_official_github_https_url(
        "https://user:pass@github.com/sshihabb007/MHS-DOWNLOAD-MANAGER/releases"
    ));
    assert!(!is_official_github_https_url(
        "https://github.com/yt-dlp/../evil/repo"
    ));
    assert!(!is_official_github_https_url("https://github.com/বাংলা"));
    assert!(!is_official_mhs_release_https_url("https://github.com/€"));

    // validate_external_uri
    assert!(validate_external_uri("https://cdn.example.com/a.zip", false).is_ok());
    assert!(validate_external_uri("mailto:support@example.com", false).is_ok());
    assert!(validate_external_uri("ftp://ftp.example.com/a.zip", false).is_err());
    assert!(validate_external_uri("ftp://ftp.example.com/a.zip", true).is_ok());
    assert!(validate_external_uri("magnet:?xt=urn:btih:0123", false).is_err());
    assert!(validate_external_uri("magnet:?xt=urn:btih:0123", true).is_ok());
    assert!(validate_external_uri("file:///C:/Windows/System32/calc.exe", true).is_err());
    assert!(validate_external_uri("javascript:alert(1)", true).is_err());
    assert!(validate_external_uri("https://example.com/\nEvil", true).is_err());
}

#[test]
fn checksum_parsing_server_digest_hashing_and_constant_time_verify() {
    // BSD format
    let bsd = parse_expected_checksum(
        "SHA256 (sample.bin) = E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855",
    )
    .unwrap();
    assert_eq!(
        bsd,
        ExpectedChecksum {
            algo: ChecksumAlgo::Sha256,
            hex: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into()
        }
    );

    // algo:hex / algo=base64
    let sha1_b64 = parse_expected_checksum("sha-1=2jmj7l5rSw0yVb/vlWAYkK/YBwk=").unwrap();
    assert_eq!(sha1_b64.algo, ChecksumAlgo::Sha1);
    assert_eq!(sha1_b64.hex, "da39a3ee5e6b4b0d3255bfef95601890afd80709");

    let crc = parse_expected_checksum("crc:00000000").unwrap();
    assert_eq!(crc.algo, ChecksumAlgo::Crc32);
    assert_eq!(crc.hex, "00000000");

    // Bare hex lengths 8, 32, 40, 64, 128 + trailing filename
    assert_eq!(
        parse_expected_checksum("deadbeef").unwrap().algo,
        ChecksumAlgo::Crc32
    );
    assert_eq!(
        parse_expected_checksum("d41d8cd98f00b204e9800998ecf8427e  empty.bin")
            .unwrap()
            .algo,
        ChecksumAlgo::Md5
    );
    assert_eq!(
        parse_expected_checksum(&"a".repeat(40)).unwrap().algo,
        ChecksumAlgo::Sha1
    );
    assert_eq!(
        parse_expected_checksum(&format!("{} *file.iso", "b".repeat(64)))
            .unwrap()
            .algo,
        ChecksumAlgo::Sha256
    );
    assert_eq!(
        parse_expected_checksum(&"c".repeat(128)).unwrap().algo,
        ChecksumAlgo::Sha512
    );

    // Fail-closed invalid specs
    for bad in [
        "",
        "   ",
        "sha3:abcdef01",
        "sha256:short",
        "1234567890",
        "not_hex!",
        "md5:not-base64-at-all!",
    ] {
        assert!(
            matches!(
                parse_expected_checksum(bad),
                Err(MhsError::InvalidChecksumSpec(_))
            ),
            "expected failure for {bad:?}"
        );
    }

    // Server digest extraction priority & 206 rules
    let headers = vec![
        (
            "Repr-Digest".to_string(),
            "md5=:1B2M2Y8AsgTpgAmY7PhCfg==:, sha-256=:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=:"
                .to_string(),
        ),
        (
            "Content-MD5".to_string(),
            "1B2M2Y8AsgTpgAmY7PhCfg==".to_string(),
        ),
        (
            "ETag".to_string(),
            "\"d41d8cd98f00b204e9800998ecf8427e\"".to_string(),
        ),
    ];
    let repr = extract_server_digest_spec(200, &headers).unwrap();
    assert_eq!(repr.algo, ChecksumAlgo::Sha256);
    assert_eq!(
        repr.hex,
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );

    // On 206, Repr-Digest / Content-MD5 / ETag are ignored; ONLY x-goog-hash survives
    assert_eq!(extract_server_digest_spec(206, &headers), None);

    let goog_headers = vec![
        (
            "ETag".to_string(),
            "\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"".to_string(),
        ),
        (
            "x-goog-hash".to_string(),
            "crc32c=AAAAAA==, md5=1B2M2Y8AsgTpgAmY7PhCfg==".to_string(),
        ),
    ];
    let goog_206 = extract_server_digest_spec(206, &goog_headers).unwrap();
    assert_eq!(goog_206.algo, ChecksumAlgo::Md5);
    assert_eq!(goog_206.hex, "d41d8cd98f00b204e9800998ecf8427e");

    // Weak ETag ignored
    let weak_etag = vec![(
        "ETag".to_string(),
        "W/\"d41d8cd98f00b204e9800998ecf8427e\"".to_string(),
    )];
    assert_eq!(extract_server_digest_spec(200, &weak_etag), None);

    // Multi-byte UTF-8 headers crossing byte offsets 2 and 4 must never panic
    for utf8_headers in [
        vec![("ETag".to_string(), "\"€...\"".to_string())],
        vec![("ETag".to_string(), "€abc".to_string())],
        vec![("x-goog-hash".to_string(), "€a=1".to_string())],
        vec![("x-goog-hash".to_string(), "a€=1".to_string())],
    ] {
        assert_eq!(extract_server_digest_spec(200, &utf8_headers), None);
    }

    // Reader checksums on "abc" and streaming >64KiB sample.bin.expected
    assert_eq!(
        compute_reader_checksum(Cursor::new(b"abc"), ChecksumAlgo::Crc32).unwrap(),
        "352441c2"
    );
    assert_eq!(
        compute_reader_checksum(Cursor::new(b"abc"), ChecksumAlgo::Md5).unwrap(),
        "900150983cd24fb0d6963f7d28e17f72"
    );
    assert_eq!(
        compute_reader_checksum(Cursor::new(b"abc"), ChecksumAlgo::Sha1).unwrap(),
        "a9993e364706816aba3e25717850c26c9cd0d89d"
    );
    assert_eq!(
        compute_reader_checksum(Cursor::new(b"abc"), ChecksumAlgo::Sha256).unwrap(),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        compute_reader_checksum(Cursor::new(b"abc"), ChecksumAlgo::Sha512).unwrap(),
        "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
    );

    let sample_bytes = std::fs::read(fixture_path("downloads/sample.bin.expected")).unwrap();
    let sample_sha =
        compute_reader_checksum(Cursor::new(&sample_bytes), ChecksumAlgo::Sha256).unwrap();
    assert_eq!(sample_sha.len(), 64);
    assert!(verify_hex_constant_time(
        &sample_sha.to_ascii_uppercase(),
        &sample_sha
    ));
    assert!(!verify_hex_constant_time("", ""));
    assert!(!verify_hex_constant_time("abcd", "abce"));
    assert!(!verify_hex_constant_time("abcd", "abcdef"));
}

#[test]
fn format_helpers_wildcard_bytes_speed_eta_and_redos_immunity() {
    assert!(wildcard_matches("CDN.Example.COM", "*.example.com"));
    assert!(wildcard_matches("R01", "r0*"));
    assert!(wildcard_matches("ab", "a?"));
    assert!(!wildcard_matches("abc", "a?"));
    assert!(!wildcard_matches("anything", ""));
    assert!(!wildcard_matches("anything", "   "));
    assert!(wildcard_matches("", "   "));

    // Adversarial ReDoS pattern must complete immediately in O(N*M)
    let start = Instant::now();
    let text = format!("{}c", "a".repeat(10_000));
    let pattern = "a*a*a*a*a*a*a*a*a*a*a*a*b";
    assert!(!wildcard_matches(&text, pattern));
    assert!(start.elapsed() < Duration::from_millis(100));

    assert_eq!(format_bytes(-1), "Unknown");
    assert_eq!(format_bytes(0), "0 Bytes");
    assert_eq!(format_bytes(512), "512 Bytes");
    assert_eq!(format_bytes(1024), "1.0 KB");
    assert_eq!(format_bytes(1_048_576), "1.00 MB");
    assert_eq!(format_bytes(1_073_741_824), "1.00 GB");

    assert_eq!(format_speed(0.0, "MBps"), "");
    assert_eq!(format_speed(1.0, "MBps"), "");
    assert_eq!(format_speed(512.0, "MBps"), "512 B/sec");
    assert_eq!(format_speed(1024.0, "MBps"), "1.0 KB/sec");
    assert_eq!(format_speed(1_048_576.0, "MBps"), "1.00 MB/sec");
    assert_eq!(format_speed(1_073_741_824.0, "MBps"), "1.00 GB/sec");

    assert_eq!(format_speed(100.0, "Mbps"), "800 bps");
    assert_eq!(format_speed(1_250.0, "Mbps"), "10.0 Kbps");
    assert_eq!(format_speed(125_000.0, "Mbps"), "1.00 Mbps");
    assert_eq!(format_speed(125_000_000.0, "Mbps"), "1.00 Gbps");

    assert_eq!(format_eta(-1), "");
    assert_eq!(format_eta(0), "0 sec");
    assert_eq!(format_eta(45), "45 sec");
    assert_eq!(format_eta(125), "2 min 5 sec");
    assert_eq!(format_eta(3665), "1 hr 1 min");
}

#[test]
fn saved_archive_passwords_deserialize_skips_null_elements() {
    let with_nulls: AppConfig = serde_json::from_str(
        r#"{"ShihabSavedArchivePasswords":[null,"aes2:secret",null,"plain"]}"#,
    )
    .expect("config with null elements in ShihabSavedArchivePasswords");
    assert_eq!(
        with_nulls.saved_archive_passwords,
        vec![
            SecretString::from_persisted("aes2:secret".to_string()),
            SecretString::from_persisted("plain".to_string()),
        ]
    );

    let only_null_elem: AppConfig =
        serde_json::from_str(r#"{"ShihabSavedArchivePasswords":[null]}"#)
            .expect("config with [null] element");
    assert!(only_null_elem.saved_archive_passwords.is_empty());

    let null_array: AppConfig = serde_json::from_str(r#"{"ShihabSavedArchivePasswords":null}"#)
        .expect("config with null ShihabSavedArchivePasswords");
    assert!(null_array.saved_archive_passwords.is_empty());
}

#[test]
fn secret_constant_time_eq_and_app_config_debug_redacts_pairing_code() {
    let p1 = PlainSecret::new("super-secret-token-12345");
    let p2 = PlainSecret::new("super-secret-token-12345");
    let p3 = PlainSecret::new("super-secret-token-12346");
    let p4 = PlainSecret::new("short");
    assert_eq!(p1, p2);
    assert_ne!(p1, p3);
    assert_ne!(p1, p4);

    let s1 = SecretString::from_unsealed_with_cache(
        "plain-abc".to_string(),
        "aes3:sealed-xyz".to_string(),
    );
    let s2 = SecretString::from_unsealed_with_cache(
        "plain-abc".to_string(),
        "aes3:sealed-xyz".to_string(),
    );
    let s3 = SecretString::from_unsealed_with_cache(
        "plain-abd".to_string(),
        "aes3:sealed-xyz".to_string(),
    );
    let s4 = SecretString::from_unsealed_with_cache(
        "plain-abc".to_string(),
        "aes3:sealed-xyw".to_string(),
    );
    assert_eq!(s1, s2);
    assert_ne!(s1, s3);
    assert_ne!(s1, s4);

    let cfg = AppConfig {
        remote_pairing_code: "87654321".to_string(),
        local_bridge_token: SecretString::new_plain("bridge-secret-abcdef".to_string()),
        proxy_password: SecretString::new_plain("proxy-pass-999".to_string()),
        paired_remote_devices: vec![PairedRemoteDevice {
            device_id: "dev1".to_string(),
            device_name: "Phone".to_string(),
            token_hash: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                .to_string(),
            ..Default::default()
        }],
        ..Default::default()
    };

    let dbg = format!("{cfg:?}");
    assert!(
        !dbg.contains("87654321"),
        "AppConfig Debug output must redact remote_pairing_code: {dbg}"
    );
    assert!(
        !dbg.contains("bridge-secret-abcdef"),
        "AppConfig Debug output must redact local_bridge_token"
    );
    assert!(
        !dbg.contains("proxy-pass-999"),
        "AppConfig Debug output must redact proxy_password"
    );
    assert!(
        !dbg.contains("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
        "PairedRemoteDevice Debug output must redact token_hash"
    );
    assert!(dbg.contains("[REDACTED]"));
}

#[test]
fn resolve_part_file_strictly_under_dir_enforces_containment_and_fallback() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let save_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&save_dir).expect("create save_dir");

    // 1. Empty raw_part_path -> sanitized fallback under save_dir
    let fallback_named =
        resolve_part_file_strictly_under_dir(&save_dir, "", "video.mp4").expect("named fallback");
    assert_eq!(fallback_named, save_dir.join("video.mp4.shihabpart"));

    let fallback_empty =
        resolve_part_file_strictly_under_dir(&save_dir, "   ", "   ").expect("empty fallback");
    assert_eq!(
        fallback_empty,
        save_dir.join("shihab_download.bin.shihabpart")
    );

    let fallback_reserved =
        resolve_part_file_strictly_under_dir(&save_dir, "", "CON").expect("reserved fallback");
    assert_eq!(fallback_reserved, save_dir.join("_CON.shihabpart"));

    // 2. Valid relative and absolute child part paths under save_dir
    let rel_ok = resolve_part_file_strictly_under_dir(&save_dir, "clip.mp4.mhs.part", "clip.mp4")
        .expect("relative child");
    assert_eq!(rel_ok, save_dir.join("clip.mp4.mhs.part"));

    let abs_child = save_dir.join("clip.mp4.shihabpart");
    let abs_ok = resolve_part_file_strictly_under_dir(
        &save_dir,
        abs_child.to_str().expect("utf8"),
        "clip.mp4",
    )
    .expect("absolute child under save_dir");
    assert_eq!(abs_ok, abs_child);

    // 3. Reject traversal, outside absolute paths, sibling-prefix, UNC, device paths, ADS, reserved names
    let outside_sibling = tmp.path().join("downloads_evil").join("escape.part");
    let traversal_abs = format!(r"{}\..\escape.part", save_dir.display());
    let ads_abs = format!(r"{}\clip.part:hidden", save_dir.display());
    let device_verbatim = format!(r"\\?\{}\clip.part", save_dir.display());

    for bad in [
        r"..\evil.part",
        r"sub\..\..\evil.part",
        r"\evil.part",
        r"/evil.part",
        r"C:\Windows\System32\evil.part",
        r"C:drive_relative.part",
        r"\\server\share\evil.part",
        r"//server/share/evil.part",
        r"\\.\COM1",
        r"foo.part:bar",
        outside_sibling.to_str().expect("utf8"),
        traversal_abs.as_str(),
        ads_abs.as_str(),
        device_verbatim.as_str(),
        save_dir.to_str().expect("utf8"),
    ] {
        let err = resolve_part_file_strictly_under_dir(&save_dir, bad, "clip.mp4").unwrap_err();
        assert!(
            matches!(err, MhsError::PathUnsafe(_)),
            "expected PathUnsafe for {bad:?}, got {err:?}"
        );
    }

    let reserved_err =
        resolve_part_file_strictly_under_dir(&save_dir, "CON.shihabpart", "clip.mp4").unwrap_err();
    assert!(matches!(reserved_err, MhsError::ReservedDeviceName(_)));
}

#[test]
fn ssrf_routable_private_lan_vs_always_blocked_and_sw_virtual_urls() {
    // Routable private LAN / ISP / BDIX / CGNAT / ULA IPs
    for lan_ip_str in [
        "10.16.100.244",
        "172.16.172.166",
        "192.168.1.50",
        "100.64.1.2",
        "fd12:3456::1",
        "::ffff:172.16.172.166",
        "::ffff:0:10.16.100.244",
        "::192.168.1.50",
    ] {
        let ip: IpAddr = lan_ip_str.parse().unwrap();
        assert!(
            is_routable_private_lan_ip(ip),
            "expected routable private LAN IP: {lan_ip_str}"
        );
        assert!(
            !is_always_blocked_ssrf_ip(ip),
            "expected NOT always-blocked SSRF IP: {lan_ip_str}"
        );
        assert!(
            is_disallowed_internal_ip(ip),
            "expected disallowed internal IP: {lan_ip_str}"
        );
    }

    // Always-blocked SSRF targets (loopback, unspecified, IMDS, link-local, multicast, etc.)
    for always_blocked_str in [
        "127.0.0.1",
        "169.254.169.254",
        "100.100.100.200",
        "0.0.0.0",
        "224.0.0.1",
        "::",
        "::1",
        "fe80::1",
        "fec0::1",
        "ff02::1",
        "fd00:ec2::254",
        "2001:0000:4136:e378:8000:63bf:3fff:fdd2",
        "::ffff:127.0.0.1",
        "::ffff:169.254.169.254",
        "::ffff:100.100.100.200",
        "::ffff:0:169.254.169.254",
        "::127.0.0.1",
    ] {
        let ip: IpAddr = always_blocked_str.parse().unwrap();
        assert!(
            is_always_blocked_ssrf_ip(ip),
            "expected always-blocked SSRF IP: {always_blocked_str}"
        );
        assert!(
            !is_routable_private_lan_ip(ip),
            "expected NOT routable private LAN IP: {always_blocked_str}"
        );
    }

    // Public IPs are neither routable private LAN nor always-blocked
    for public_str in [
        "8.8.8.8",
        "1.1.1.1",
        "2606:4700:4700::1111",
        "::ffff:8.8.8.8",
    ] {
        let ip: IpAddr = public_str.parse().unwrap();
        assert!(!is_routable_private_lan_ip(ip), "public IP {public_str}");
        assert!(!is_always_blocked_ssrf_ip(ip), "public IP {public_str}");
    }

    // Hostname classification
    for always_blocked_host in [
        "",
        "   ",
        "localhost",
        "LOCALHOST.",
        "api.localhost",
        "db.internal",
        "metadata.google.internal",
        "metadata.goog",
        "METADATA.GOOG.",
        "127.0.0.1",
        "169.254.169.254",
        "100.100.100.200",
        "[::1]",
        "[fd00:ec2::254]",
        "fe80::1%eth0",
    ] {
        assert!(
            is_always_blocked_ssrf_hostname(always_blocked_host),
            "expected always-blocked hostname: {always_blocked_host:?}"
        );
        assert!(
            !is_routable_private_lan_hostname(always_blocked_host),
            "expected NOT routable private LAN hostname: {always_blocked_host:?}"
        );
        assert!(
            is_disallowed_hostname(always_blocked_host),
            "expected disallowed hostname: {always_blocked_host:?}"
        );
    }

    for lan_host in [
        "172.16.172.166",
        "10.16.100.244",
        "192.168.1.50",
        "nas.local",
        "[fd12:3456::1]",
    ] {
        assert!(
            !is_always_blocked_ssrf_hostname(lan_host),
            "expected NOT always-blocked hostname: {lan_host:?}"
        );
        assert!(
            is_routable_private_lan_hostname(lan_host),
            "expected routable private LAN hostname: {lan_host:?}"
        );
        assert!(
            is_disallowed_hostname(lan_host),
            "expected disallowed hostname: {lan_host:?}"
        );
    }

    for public_host in ["dflix.live", "cdn.example.com", "8.8.8.8"] {
        assert!(!is_always_blocked_ssrf_hostname(public_host));
        assert!(!is_routable_private_lan_hostname(public_host));
        assert!(!is_disallowed_hostname(public_host));
    }

    // Browser Service Worker virtual streaming URLs
    assert!(is_browser_service_worker_virtual_url(
        "https://wetransfer.com/download/local-bartender?id=eyJhcGlCYXNIIjoiL2FwaS92NCIsInRyYW5zZmVySWQiOiJhYmMifQ=="
    ));
    assert!(is_browser_service_worker_virtual_url(
        "https://www.wetransfer.com/download/local-bartender/chunk/file.zip"
    ));
    assert!(is_browser_service_worker_virtual_url(
        "https://local-bartender-eu.wetransfer.net/download/local-bartender?id=123"
    ));
    assert!(is_browser_service_worker_virtual_url(
        "https://example.com/streamsaver/12345/archive.zip"
    ));
    assert!(is_browser_service_worker_virtual_url(
        "https://jimmywarting.github.io/StreamSaver.js/mitm.html?version=2.0.0"
    ));
    assert!(is_browser_service_worker_virtual_url(
        "https://drive.proton.me/sw/download/abc123"
    ));

    // Direct presigned WeTransfer CDN & ordinary URLs MUST NOT be flagged as SW virtual
    assert!(!is_browser_service_worker_virtual_url(
        "https://download.wetransfer.com/eugv/abcdef123456/file.zip?token=xyz"
    ));
    assert!(!is_browser_service_worker_virtual_url(
        "https://dflix.live/api/stream/133964"
    ));
    assert!(!is_browser_service_worker_virtual_url(
        "https://wetransfer.com/downloads/abc123/def456"
    ));
    assert!(!is_browser_service_worker_virtual_url(
        "ftp://wetransfer.com/download/local-bartender"
    ));
}

#[test]
fn app_config_allow_private_network_downloads_defaults_and_roundtrip() {
    let default_cfg = AppConfig::default();
    assert!(default_cfg.allow_private_network_downloads);
    let dbg = format!("{default_cfg:?}");
    assert!(dbg.contains("allow_private_network_downloads: true"));

    let empty_cfg: AppConfig = serde_json::from_str("{}").unwrap();
    assert!(empty_cfg.allow_private_network_downloads);

    let null_cfg: AppConfig =
        serde_json::from_str(r#"{"ShihabAllowPrivateNetworkDownloads": null}"#).unwrap();
    assert!(null_cfg.allow_private_network_downloads);

    let false_cfg: AppConfig =
        serde_json::from_str(r#"{"ShihabAllowPrivateNetworkDownloads": false}"#).unwrap();
    assert!(!false_cfg.allow_private_network_downloads);

    let serialized = serde_json::to_string(&false_cfg).unwrap();
    assert!(serialized.contains(r#""ShihabAllowPrivateNetworkDownloads":false"#));
    let roundtripped: AppConfig = serde_json::from_str(&serialized).unwrap();
    assert!(!roundtripped.allow_private_network_downloads);
}

#[test]
fn app_config_default_rust_repo_slug_and_cross_version_compat() {
    assert_eq!(env!("CARGO_PKG_VERSION"), "2.2.0");
    let default_cfg = AppConfig::default();
    assert_eq!(
        default_cfg.update_repo_slug,
        "sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-"
    );

    // Legacy v2.0.0-v2.1.0 config with legacy C# repo slug + unknown future fields round-trips cleanly.
    let legacy_and_future_json = r#"{
        "ShihabUpdateRepoSlug": "sshihabb007/MHS-DOWNLOAD-MANAGER",
        "ShihabSkippedUpdateVersion": "2.1.0",
        "FutureV25Setting": {"enabled": true, "cadenceDays": 4}
    }"#;
    let parsed: AppConfig = serde_json::from_str(legacy_and_future_json).unwrap();
    assert_eq!(parsed.update_repo_slug, "sshihabb007/MHS-DOWNLOAD-MANAGER");
    assert_eq!(parsed.skipped_update_version, "2.1.0");
    assert_eq!(
        parsed.extra.get("FutureV25Setting"),
        Some(&serde_json::json!({"enabled": true, "cadenceDays": 4}))
    );
    let rt_json = serde_json::to_string(&parsed).unwrap();
    assert!(rt_json.contains("FutureV25Setting"));
}
