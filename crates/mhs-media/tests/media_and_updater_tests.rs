#![allow(clippy::bool_assert_comparison)]

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::Query;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Redirect;
use axum::routing::{get, post};
use axum::{Json, Router};
use mhs_core::models::{AppConfig, DebridAccount, RssFeedConfig};
use mhs_core::secret::SecretString;
use mhs_media::debrid::{DebridEndpoints, DebridManager};
use mhs_media::gdrive::GoogleDriveResolver;
use mhs_media::helpers::{
    HelperTool, HelperToolSources, MAX_STDOUT_BUFFER_BYTES, MAX_STDOUT_LINE_BYTES,
    MediaHelpersManager, TempSecretFile,
};
use mhs_media::innertube::{YouTubeInnerTubeResolver, select_best_stream_pair};
use mhs_media::rss::{MAX_FEED_BYTES, RssFeedManager, extract_episode_identity_key};
use mhs_media::updater::{
    AutoUpdater, DEFAULT_REPO_SLUG, GitHubReleaseAsset, InstallMode,
    LATEST_USER_NOTIFICATION_GAP_SECS, LEGACY_REPO_SLUG, MAX_VERSION_HISTORY_ENTRIES,
    ReleaseCheckOptions, UpdateIntent, UpdateNotificationDecision, VERSION_HISTORY_FILE_NAME,
    VersionHistoryFile, VersionSwitchDirection, apply_portable_in_place_swap,
    evaluate_auto_update_notification, load_version_history, measure_update_staging_bytes,
    previous_switch_version, purge_stale_update_staging, record_version_switch, resolve_repo_slug,
    save_version_history, schedule_delete_tree_on_reboot, tidy_old_update_artifacts,
};
use mhs_net::{LoopbackPolicy, NetworkPolicyManager, NicBindingManager};
use mhs_storage::SecretsVault;
use mhs_win32::inspect_file_dacl;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tempfile::TempDir;
use tokio::net::TcpListener;
use url::Url;
use zip::write::SimpleFileOptions;

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn make_test_policy(cfg: AppConfig) -> Arc<NetworkPolicyManager> {
    let nic = Arc::new(NicBindingManager::new(String::new()));
    NetworkPolicyManager::with_components(cfg, nic, LoopbackPolicy::AllowLoopbackLiteral)
}

fn make_test_vault(dir: &Path) -> SecretsVault {
    let data_dir = dir.join("appdata");
    let key_path = dir.join("vault.key");
    std::fs::create_dir_all(&data_dir).expect("create test appdata");
    SecretsVault::with_test_identity("TESTUSER", "TESTPC", &data_dir, &key_path)
        .with_dpapi_disabled()
}

async fn spawn_mock_server(router: Router) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let addr = listener.local_addr().expect("mock local addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (addr, handle)
}

// ===========================================================================
// Suite 1: SEC-10 AutoUpdater (Anti-Downgrade, Origin/Redirect, SHA256SUMS,
//          PinnedVerifiedInstaller Locking & Env Override Compile-Time Gate)
// ===========================================================================

#[derive(Clone)]
struct MockUpdaterState {
    base_url: String,
    installer_bytes: Vec<u8>,
    installer_sha256: String,
}

#[tokio::test]
async fn sec10_updater_rejects_downgrade_untrusted_origin_bad_sha256_pins_handle_and_gates_env() {
    // 1. Verify compile-time env override gate matches debug_assertions.
    assert_eq!(
        AutoUpdater::allow_env_manifest_override(),
        cfg!(debug_assertions),
        "SHIHAB_UPDATE_MANIFEST_URL override must be strictly gated behind #[cfg(debug_assertions)]"
    );
    #[cfg(not(debug_assertions))]
    {
        let mut prod_cfg = AppConfig::default();
        prod_cfg.update_api_override_url = "https://evil.example/manifest.json".to_string();
        assert!(
            AutoUpdater::resolve_release_env_override_for_config(Some(&prod_cfg)).is_none(),
            "release build must ignore custom manifest overrides"
        );
    }

    // 2. Verify production trusted origin allowlist accepts BOTH Rust primary & legacy slugs,
    //    and strictly rejects HTTP, credentials, custom ports, lookalike slugs & off-origin hosts.
    assert!(AutoUpdater::is_trusted_production_url(
        "https://api.github.com/repos/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases?per_page=30"
    ));
    assert!(AutoUpdater::is_trusted_production_url(
        "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/download/v2.2.0/MHS-Download-Manager-Portable-2.2.0-x64.exe"
    ));
    assert!(AutoUpdater::is_trusted_production_url(
        "https://api.github.com/repos/sshihabb007/MHS-DOWNLOAD-MANAGER/releases/latest"
    ));
    assert!(AutoUpdater::is_trusted_production_url(
        "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER/releases/download/v2.1.0/MHS-Download-Manager-Portable.exe"
    ));
    assert!(AutoUpdater::is_trusted_production_url(
        "https://objects.githubusercontent.com/github-production-release-asset/123/update.exe"
    ));
    assert!(AutoUpdater::is_trusted_production_url(
        "https://release-assets.githubusercontent.com/123/update.exe"
    ));
    assert!(!AutoUpdater::is_trusted_production_url(
        "https://github.com/sshihabb007/mhs-download-manager-rust-evil/releases/latest"
    ));
    assert!(!AutoUpdater::is_trusted_production_url(
        "https://api.github.com/repos/sshihabb007/mhs-download-manager-rust-evil/releases"
    ));
    assert!(!AutoUpdater::is_trusted_production_url(
        "https://github.com:8443/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/latest"
    ));
    assert!(!AutoUpdater::is_trusted_production_url(
        "http://evil.example/MHS-Download-Manager-Portable.exe"
    ));
    assert!(!AutoUpdater::is_trusted_production_url(
        "https://evil.example/MHS-Download-Manager-Portable.exe"
    ));
    assert!(!AutoUpdater::is_trusted_production_url(
        "http://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/latest"
    ));
    assert!(!AutoUpdater::is_trusted_production_url(
        "https://user:pass@github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/latest"
    ));
    assert!(!AutoUpdater::is_trusted_production_url(
        "https://github.com/attacker/MHS-DOWNLOAD-MANAGER/releases/latest"
    ));

    // Verify legacy repo slug transparently migrates to the primary Rust repo slug.
    let legacy_cfg = AppConfig {
        update_repo_slug: LEGACY_REPO_SLUG.to_string(),
        ..Default::default()
    };
    assert_eq!(resolve_repo_slug(&legacy_cfg), DEFAULT_REPO_SLUG);
    assert_eq!(resolve_repo_slug(&AppConfig::default()), DEFAULT_REPO_SLUG);

    // 3. Spin up local axum mock GitHub Releases server.
    let fake_exe = b"MZ\x90\x00MOCK_MHS_UPDATER_BINARY_PAYLOAD_V2_1_0".to_vec();
    let real_sha = sha256_hex(&fake_exe);
    let wrong_sha = "f".repeat(64);

    let router_for_url = |state: Arc<MockUpdaterState>| {
        Router::new()
            .route(
                "/repos/sshihabb007/MHS-DOWNLOAD-MANAGER/releases/latest",
                get({
                    let st = state.clone();
                    move || {
                        let base = st.base_url.clone();
                        async move {
                            Json(json!({
                                "tag_name": "v2.1.0",
                                "name": "MHS Download Manager v2.1.0",
                                "body": "Security release",
                                "html_url": format!("{base}/sshihabb007/MHS-DOWNLOAD-MANAGER/releases/tag/v2.1.0"),
                                "published_at": "2026-12-01T00:00:00Z",
                                "draft": false,
                                "prerelease": false,
                                "assets": [
                                    {
                                        "name": "MHS-Download-Manager-Portable.exe",
                                        "size": st.installer_bytes.len(),
                                        "browser_download_url": format!("{base}/download/v2.1.0/MHS-Download-Manager-Portable.exe")
                                    },
                                    {
                                        "name": "SHA256SUMS.txt",
                                        "size": 128,
                                        "browser_download_url": format!("{base}/download/v2.1.0/SHA256SUMS.txt")
                                    }
                                ]
                            }))
                        }
                    }
                }),
            )
            .route(
                "/releases/downgrade",
                get({
                    let st = state.clone();
                    move || {
                        let base = st.base_url.clone();
                        async move {
                            Json(json!({
                                "tag_name": "v1.2.4",
                                "name": "Old v1.2.4",
                                "body": "Legacy",
                                "html_url": format!("{base}/releases/tag/v1.2.4"),
                                "assets": [
                                    {
                                        "name": "MHS-Download-Manager-Portable.exe",
                                        "size": st.installer_bytes.len(),
                                        "browser_download_url": format!("{base}/download/v2.1.0/MHS-Download-Manager-Portable.exe")
                                    },
                                    {
                                        "name": "SHA256SUMS.txt",
                                        "size": 128,
                                        "browser_download_url": format!("{base}/download/v2.1.0/SHA256SUMS.txt")
                                    }
                                ]
                            }))
                        }
                    }
                }),
            )
            .route(
                "/releases/evil-origin",
                get(move || async move {
                    Json(json!({
                        "tag_name": "v2.5.0",
                        "name": "Untrusted Origin Release",
                        "assets": [
                            {
                                "name": "MHS-Download-Manager-Portable.exe",
                                "size": 42,
                                "browser_download_url": "http://evil.example/MHS-Download-Manager-Portable.exe"
                            },
                            {
                                "name": "SHA256SUMS.txt",
                                "size": 128,
                                "browser_download_url": "http://evil.example/SHA256SUMS.txt"
                            }
                        ]
                    }))
                }),
            )
            .route(
                "/download/v2.1.0/SHA256SUMS.txt",
                get({
                    let st = state.clone();
                    move || {
                        let body = format!(
                            "{}  MHS-Download-Manager-Portable.exe\n",
                            st.installer_sha256
                        );
                        async move { body }
                    }
                }),
            )
            .route(
                "/download/v2.1.0/BADSHA256SUMS.txt",
                get({
                    let wrong = wrong_sha.clone();
                    move || {
                        let body = format!("{wrong}  MHS-Download-Manager-Portable.exe\n");
                        async move { body }
                    }
                }),
            )
            .route(
                "/download/v2.1.0/CONFLICT2_SHA256SUMS.txt",
                get({
                    let st = state.clone();
                    let wrong = wrong_sha.clone();
                    move || {
                        let body = format!(
                            "{}  MHS-Download-Manager-Portable.exe\n{}  MHS-Download-Manager-Portable.exe\n",
                            st.installer_sha256, wrong
                        );
                        async move { body }
                    }
                }),
            )
            .route(
                "/download/v2.1.0/CONFLICT3_SHA256SUMS.txt",
                get({
                    let st = state.clone();
                    let wrong = wrong_sha.clone();
                    move || {
                        let body = format!(
                            "{}  MHS-Download-Manager-Portable.exe\n{}  MHS-Download-Manager-Portable.exe\n{}  MHS-Download-Manager-Portable.exe\n",
                            st.installer_sha256, wrong, st.installer_sha256
                        );
                        async move { body }
                    }
                }),
            )
            .route(
                "/download/v2.1.0/MHS-Download-Manager-Portable.exe",
                get({
                    let st = state.clone();
                    move || {
                        let bytes = st.installer_bytes.clone();
                        async move { bytes }
                    }
                }),
            )
            .route(
                "/download/redirect-evil",
                get(|| async { Redirect::temporary("http://evil.example/payload.exe") }),
            )
            .route(
                "/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/latest",
                get(|| async {
                    Redirect::temporary(
                        "/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/tag/v2.9.0",
                    )
                }),
            )
            .route(
                "/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/tag/v2.9.0",
                get(|| async {
                    "<html><body><div class=\"markdown-body\"><p>HTML fallback works</p></div></body></html>"
                }),
            )
            .route(
                "/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/download/v2.9.0/SHA256SUMS.txt",
                get(move || {
                    let s = format!("{real_sha}  MHS-Download-Manager-Portable.exe\n");
                    async move { s }
                }),
            )
            .route(
                "/repos/sshihabb007/MHS-DOWNLOAD-MANAGER/releases-ratelimited",
                get(|| async { (StatusCode::FORBIDDEN, "API rate limit exceeded") }),
            )
    };

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind updater mock");
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let state = Arc::new(MockUpdaterState {
        base_url: base_url.clone(),
        installer_bytes: fake_exe.clone(),
        installer_sha256: sha256_hex(&fake_exe),
    });
    let app = router_for_url(state);
    let srv_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let tmp = TempDir::new().expect("tempdir");
    let cfg = AppConfig::default();
    let policy = make_test_policy(cfg.clone());

    // 4a. Downgrade rejection (`1.2.4` vs `2.0.0`)
    let downgrade_updater = AutoUpdater::with_test_config(
        policy.clone(),
        format!("{base_url}/releases/downgrade"),
        &base_url,
        "2.0.0",
    );
    let down_res = downgrade_updater
        .check_for_updates(&cfg, ReleaseCheckOptions::default())
        .await
        .expect("check downgrade response");
    assert!(down_res.ok);
    assert!(
        !down_res.update_available,
        "remote 1.2.4 must not mark update_available against 2.0.0"
    );
    let down_dl = downgrade_updater
        .download_and_verify(&down_res, &cfg, tmp.path())
        .await;
    assert!(
        down_dl.is_err(),
        "download_and_verify MUST fail closed on downgrade (1.2.4 <= 2.0.0)"
    );

    // 4b. Untrusted download origin (`http://evil.example/...`) rejected
    let evil_updater = AutoUpdater::with_test_config(
        policy.clone(),
        format!("{base_url}/releases/evil-origin"),
        &base_url,
        "2.0.0",
    );
    let evil_res = evil_updater
        .check_for_updates(&cfg, ReleaseCheckOptions::default())
        .await
        .expect("evil origin manifest parsed");
    assert!(
        evil_res.primary_asset.is_none(),
        "assets from http://evil.example MUST be rejected during selection"
    );
    assert!(
        evil_updater
            .download_and_verify(&evil_res, &cfg, tmp.path())
            .await
            .is_err(),
        "cannot download when asset origin was untrusted"
    );

    // Also test redirect to off-origin `http://evil.example/payload.exe`
    let mut redir_check = evil_res.clone();
    redir_check.latest_version = "2.5.0".to_string();
    redir_check.update_available = true;
    redir_check.primary_asset = Some(mhs_media::updater::GitHubReleaseAsset {
        name: "MHS-Download-Manager-Portable.exe".to_string(),
        size: fake_exe.len() as i64,
        browser_download_url: format!("{base_url}/download/redirect-evil"),
        content_type: String::new(),
        digest: format!("sha256:{}", sha256_hex(&fake_exe)),
    });
    assert!(
        evil_updater
            .download_and_verify(&redir_check, &cfg, tmp.path())
            .await
            .is_err(),
        "redirect to http://evil.example MUST fail closed"
    );

    // 4c. Valid v2.1.0 check + tampered SHA256SUMS.txt rejection
    let updater = AutoUpdater::with_test_config(
        policy.clone(),
        format!("{base_url}/repos/sshihabb007/MHS-DOWNLOAD-MANAGER/releases/latest"),
        &base_url,
        "2.0.0",
    );
    let check_ok = updater
        .check_for_updates(&cfg, ReleaseCheckOptions::default())
        .await
        .expect("check v2.1.0");
    assert!(check_ok.ok && check_ok.update_available);
    assert_eq!(check_ok.latest_version, "2.1.0");

    let mut bad_sha_check = check_ok.clone();
    bad_sha_check
        .sha256_sums_asset
        .as_mut()
        .unwrap()
        .browser_download_url = format!("{base_url}/download/v2.1.0/BADSHA256SUMS.txt");
    let bad_sha_res = updater
        .download_and_verify(&bad_sha_check, &cfg, tmp.path())
        .await;
    assert!(
        bad_sha_res.is_err(),
        "mismatched SHA256SUMS.txt MUST fail closed"
    );

    // 4c-2. Conflicting 2-entry and 3-entry SHA256SUMS.txt MUST fail closed even when primary.digest is populated!
    for path_suffix in [
        "/download/v2.1.0/CONFLICT2_SHA256SUMS.txt",
        "/download/v2.1.0/CONFLICT3_SHA256SUMS.txt",
    ] {
        let mut conflict_check = check_ok.clone();
        conflict_check.primary_asset.as_mut().unwrap().digest =
            format!("sha256:{}", sha256_hex(&fake_exe));
        conflict_check
            .sha256_sums_asset
            .as_mut()
            .unwrap()
            .browser_download_url = format!("{base_url}{path_suffix}");
        let res = updater
            .download_and_verify(&conflict_check, &cfg, tmp.path())
            .await;
        assert!(
            matches!(res, Err(mhs_core::error::MhsError::InvalidChecksumSpec(_))),
            "conflicting SHA256SUMS ({path_suffix}) MUST fail closed with InvalidChecksumSpec without falling back to primary.digest: {:?}",
            res.err()
        );
    }

    // 4d. Verified download returns PinnedVerifiedInstaller locking EXE against write/rename/delete (SEC-10)
    let pinned = updater
        .download_and_verify(&check_ok, &cfg, tmp.path())
        .await
        .expect("verified update download + pin");
    assert!(pinned.path().exists());
    assert_eq!(pinned.expected_sha256(), sha256_hex(&fake_exe));
    assert!(
        !pinned
            .is_handle_inheritable()
            .expect("query pin handle inheritance"),
        "SEC-10 pinned EXE handle MUST be non-inheritable"
    );

    let exe_path = pinned.path().to_path_buf();
    // Concurrent write, rename, and delete MUST fail while `pinned` lock is held!
    let write_attempt = OpenOptions::new().write(true).open(&exe_path);
    assert!(
        write_attempt.is_err(),
        "concurrent write on pinned verified EXE MUST fail"
    );
    let renamed_path = exe_path.with_extension("tampered.exe");
    assert!(
        std::fs::rename(&exe_path, &renamed_path).is_err(),
        "concurrent rename on pinned verified EXE MUST fail"
    );
    assert!(
        std::fs::remove_file(&exe_path).is_err(),
        "concurrent delete on pinned verified EXE MUST fail"
    );

    // Verify lock remains held inside `launch_with` callback!
    pinned
        .launch_with(|launch_path| {
            assert_eq!(launch_path, exe_path);
            assert!(
                OpenOptions::new().write(true).open(launch_path).is_err(),
                "handle must stay locked throughout launcher handoff"
            );
            Ok(())
        })
        .expect("launch_with succeeds while lock held");

    // Dropping `pinned` releases the FILE_SHARE_READ lock so cleanup/delete succeeds afterward.
    drop(pinned);
    std::fs::remove_file(&exe_path).expect("delete succeeds after dropping pinned installer lock");

    // 4e. HTML /releases/latest fallback when REST API fails (403)
    let fallback_updater = AutoUpdater::with_test_config(
        policy,
        format!("{base_url}/repos/sshihabb007/MHS-DOWNLOAD-MANAGER/releases-ratelimited"),
        &base_url,
        "2.0.0",
    );
    let web_fallback_res = fallback_updater
        .check_for_updates(&cfg, ReleaseCheckOptions::default())
        .await
        .expect("web fallback check");
    assert!(web_fallback_res.ok);
    assert!(web_fallback_res.update_available);
    assert_eq!(web_fallback_res.latest_version, "2.9.0");
    assert!(
        web_fallback_res
            .release_notes
            .contains("HTML fallback works")
    );
    assert!(web_fallback_res.sha256_sums_asset.is_some());

    srv_handle.abort();
}

// ===========================================================================
// Suite 2: TempSecretFile ACL + Zero-Wipe & MediaHelpersManager Tool Install
// ===========================================================================

#[test]
fn sec_temp_secret_file_restricted_acl_and_zero_wipe_on_drop() {
    let tmp = TempDir::new().expect("tempdir");
    let secret = TempSecretFile::create_ytdlp_cookie_config(
        tmp.path(),
        "SESSION_ID=super_secret_value_abc123\r\nEXTRA=1",
    )
    .expect("create_ytdlp_cookie_config")
    .expect("cookie config present");

    let secret_path = secret.path().to_path_buf();
    assert!(secret_path.exists());

    let content = std::fs::read_to_string(&secret_path).expect("read restricted cookie file");
    assert!(
        content.contains("--add-header \"Cookie:SESSION_ID=super_secret_value_abc123EXTRA=1\""),
        "unexpected cookie config formatting: {content}"
    );
    assert!(!content.contains('\r'));

    #[cfg(windows)]
    {
        let dacl = inspect_file_dacl(&secret_path).expect("inspect_file_dacl");
        assert!(
            dacl.is_protected,
            "TempSecretFile must have SE_DACL_PROTECTED set"
        );
        assert_eq!(
            dacl.aces.len(),
            2,
            "TempSecretFile ACL must grant access ONLY to current user + LocalSystem (got {:?})",
            dacl.aces
        );
        assert!(
            dacl.aces
                .iter()
                .any(|(sid, _)| sid == &dacl.current_user_sid),
            "TempSecretFile ACL must include current user SID"
        );
        assert!(
            dacl.aces.iter().any(|(sid, _)| sid == "S-1-5-18"),
            "TempSecretFile ACL must include LocalSystem (S-1-5-18)"
        );
    }

    // Explicitly exercise zero-wipe routine (called inside Drop before unlink) and verify
    // bytes on disk are scrubbed to 0x00 before removal!
    let scrubbed_len = secret
        .zero_wipe_in_place_for_test()
        .expect("zero_wipe_in_place");
    assert!(scrubbed_len > 10);
    let wiped_bytes = std::fs::read(&secret_path).expect("read scrubbed file");
    assert_eq!(wiped_bytes.len(), scrubbed_len);
    assert!(
        wiped_bytes.iter().all(|&b| b == 0),
        "all bytes must be overwritten with 0x00 before remove_file"
    );

    drop(secret);
    assert!(
        !secret_path.exists(),
        "TempSecretFile MUST be removed on Drop"
    );
}

#[tokio::test]
async fn media_helpers_sha256_verified_install_ytdlp_and_zipped_deno() {
    let mock_ytdlp = b"MZ\x90\x00MOCK_YTDLP_EXE_BYTES".to_vec();
    let mock_ytdlp_sha = sha256_hex(&mock_ytdlp);

    // Build an in-memory zip containing `deno-x86_64/deno.exe`
    let mock_deno_exe = b"MZ\x90\x00MOCK_DENO_EXE_BYTES".to_vec();
    let zip_bytes = {
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut cursor);
            zw.start_file("deno-pkg/deno.exe", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(&mock_deno_exe).unwrap();
            zw.finish().unwrap();
        }
        cursor.into_inner()
    };
    let mock_deno_zip_sha = sha256_hex(&zip_bytes);

    let router = Router::new()
        .route(
            "/ytdlp/yt-dlp.exe",
            get({
                let b = mock_ytdlp.clone();
                move || async move { b }
            }),
        )
        .route(
            "/ytdlp/SHA2-256SUMS",
            get(move || {
                let s = format!("{mock_ytdlp_sha}  yt-dlp.exe\n");
                async move { s }
            }),
        )
        .route(
            "/ytdlp/BADSUMS",
            get(move || async move { format!("{}  yt-dlp.exe\n", "a".repeat(64)) }),
        )
        .route(
            "/deno/deno-x86_64-pc-windows-msvc.zip",
            get(move || async move { zip_bytes }),
        )
        .route(
            "/deno/deno-x86_64-pc-windows-msvc.zip.sha256sum",
            get(move || {
                let s = format!("{mock_deno_zip_sha}  deno-x86_64-pc-windows-msvc.zip\n");
                async move { s }
            }),
        );

    let (addr, srv) = spawn_mock_server(router).await;
    let base_url = format!("http://{addr}");

    let tmp = TempDir::new().expect("tempdir");
    let cfg = AppConfig::default();
    let policy = make_test_policy(cfg.clone());

    let mut bad_sources = HelperToolSources {
        ytdlp_url: format!("{base_url}/ytdlp/yt-dlp.exe"),
        ytdlp_sums_url: format!("{base_url}/ytdlp/BADSUMS"),
        deno_url: format!("{base_url}/deno/deno-x86_64-pc-windows-msvc.zip"),
        deno_sha_url: format!("{base_url}/deno/deno-x86_64-pc-windows-msvc.zip.sha256sum"),
        ..HelperToolSources::default()
    };
    let bad_mgr =
        MediaHelpersManager::with_sources(tmp.path(), policy.clone(), bad_sources.clone());
    assert!(
        bad_mgr.install_tool(HelperTool::YtDlp, None).await.is_err(),
        "helper install MUST fail closed on SHA-256 mismatch"
    );
    assert!(!tmp.path().join("tools").join("yt-dlp.exe").exists());

    bad_sources.ytdlp_sums_url = format!("{base_url}/ytdlp/SHA2-256SUMS");
    let mgr = MediaHelpersManager::with_sources(tmp.path(), policy, bad_sources);

    let ytdlp_path = mgr
        .install_tool(HelperTool::YtDlp, None)
        .await
        .expect("install yt-dlp verified");
    assert_eq!(std::fs::read(&ytdlp_path).unwrap(), mock_ytdlp);

    let deno_path = mgr
        .install_tool(HelperTool::Deno, None)
        .await
        .expect("install deno verified + SafeArchiveExtractor");
    assert_eq!(std::fs::read(&deno_path).unwrap(), mock_deno_exe);
    assert!(
        mgr.detect_js_runtime_spec()
            .is_some_and(|s| s.starts_with("deno:")),
        "deno.exe should be detected as JS runtime"
    );

    srv.abort();
}

// ===========================================================================
// Suite 3: All 5 Debrid Providers + GoogleDriveResolver
// ===========================================================================

#[tokio::test]
async fn all_five_debrid_providers_and_google_drive_resolution() {
    let router = Router::new()
        // 1. Real-Debrid
        .route(
            "/rd/rest/1.0/hosts/domains",
            get(|| async { Json(json!(["rapidgator.net", "1fichier.com"])) }),
        )
        .route(
            "/rd/rest/1.0/unrestrict/link",
            post(|headers: HeaderMap, body: String| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if auth != "Bearer rd_token_123" || !body.contains("rapidgator.net") {
                    return (StatusCode::UNAUTHORIZED, Json(json!({"error": "bad token"})));
                }
                (
                    StatusCode::OK,
                    Json(json!({
                        "download": "https://cdn-rd.example.com/unrestricted/file_rd.zip",
                        "filename": "file_rd.zip",
                        "chunks": 16
                    })),
                )
            }),
        )
        .route(
            "/rd/rest/1.0/user",
            get(|headers: HeaderMap| async move {
                assert_eq!(
                    headers.get("authorization").and_then(|v| v.to_str().ok()),
                    Some("Bearer rd_token_123")
                );
                Json(json!({
                    "username": "rd_alice",
                    "type": "premium",
                    "expiration": "2027-01-01T00:00:00Z"
                }))
            }),
        )
        // 2. AllDebrid
        .route(
            "/ad/v4/link/unlock",
            get(|headers: HeaderMap, Query(q): Query<BTreeMap<String, String>>| async move {
                assert_eq!(
                    headers.get("authorization").and_then(|v| v.to_str().ok()),
                    Some("Bearer ad_token_456")
                );
                assert_eq!(
                    q.get("agent").map(String::as_str),
                    Some("MHS-Download-Manager")
                );
                Json(json!({
                    "status": "success",
                    "data": {
                        "link": "https://cdn-ad.example.com/unrestricted/file_ad.zip",
                        "filename": "file_ad.zip",
                        "max_chunks": 8
                    }
                }))
            }),
        )
        .route(
            "/ad/v4/user",
            get(|| async {
                Json(json!({
                    "status": "success",
                    "data": { "user": { "username": "ad_bob", "isPremium": true, "premiumUntil": 1800000000 } }
                }))
            }),
        )
        // 3. Premiumize
        .route(
            "/pm/api/transfer/directdl",
            post(|headers: HeaderMap, body: String| async move {
                assert_eq!(
                    headers.get("authorization").and_then(|v| v.to_str().ok()),
                    Some("Bearer pm_token_789")
                );
                assert!(body.contains("src="));
                Json(json!({
                    "status": "success",
                    "location": "https://cdn-pm.example.com/unrestricted/file_pm.zip",
                    "filename": "file_pm.zip"
                }))
            }),
        )
        .route(
            "/pm/api/account/info",
            get(|| async { Json(json!({"status": "success", "customer_id": "pm_carol", "premium_until": 1800000000})) }),
        )
        // 4. TorBox
        .route(
            "/tb/v1/api/webdl/createwebdownload",
            post(|headers: HeaderMap| async move {
                assert_eq!(
                    headers.get("authorization").and_then(|v| v.to_str().ok()),
                    Some("Bearer tb_token_abc")
                );
                Json(json!({
                    "success": true,
                    "data": {
                        "webdownload_id": 77,
                        "name": "file_tb.zip"
                    }
                }))
            }),
        )
        .route(
            "/tb/v1/api/webdl/requestdl",
            get(|Query(q): Query<BTreeMap<String, String>>| async move {
                assert_eq!(q.get("web_id").map(String::as_str), Some("77"));
                Json(json!({
                    "success": true,
                    "data": "https://cdn-tb.example.com/unrestricted/file_tb.zip"
                }))
            }),
        )
        .route(
            "/tb/v1/api/user/me",
            get(|| async {
                Json(json!({
                    "success": true,
                    "data": { "email": "tb@example.com", "premium_expires_at": "2027-02-02" }
                }))
            }),
        )
        // 5. Mega-Debrid (query token auth ONLY, must NOT require Bearer!)
        .route(
            "/md/api.php",
            get(|Query(q): Query<BTreeMap<String, String>>| async move {
                assert_eq!(q.get("action").map(String::as_str), Some("getUserHistory"));
                assert_eq!(q.get("token").map(String::as_str), Some("md_token_xyz"));
                Json(json!({"response_code": "ok", "username": "md_dave"}))
            })
            .post(|headers: HeaderMap, Query(q): Query<BTreeMap<String, String>>| async move {
                assert!(
                    headers.get("authorization").is_none(),
                    "Mega-Debrid uses ?token=... query param, not Bearer header"
                );
                assert_eq!(q.get("action").map(String::as_str), Some("getLink"));
                assert_eq!(q.get("token").map(String::as_str), Some("md_token_xyz"));
                Json(json!({
                    "response_code": "ok",
                    "debridLink": "https://cdn-md.example.com/unrestricted/file_md.zip",
                    "filename": "file_md.zip"
                }))
            }),
        );

    let (addr, srv) = spawn_mock_server(router).await;
    let base = format!("http://{addr}");

    let tmp = TempDir::new().expect("tempdir");
    let vault = make_test_vault(tmp.path());
    let endpoints = DebridEndpoints {
        real_debrid: format!("{base}/rd"),
        all_debrid: format!("{base}/ad"),
        premiumize: format!("{base}/pm"),
        torbox: format!("{base}/tb"),
        mega_debrid: format!("{base}/md"),
    };

    let providers = [
        (
            "Real-Debrid",
            "rd_token_123",
            "https://cdn-rd.example.com/unrestricted/file_rd.zip",
            "file_rd.zip",
            16,
        ),
        (
            "AllDebrid",
            "ad_token_456",
            "https://cdn-ad.example.com/unrestricted/file_ad.zip",
            "file_ad.zip",
            8,
        ),
        (
            "Premiumize",
            "pm_token_789",
            "https://cdn-pm.example.com/unrestricted/file_pm.zip",
            "file_pm.zip",
            0,
        ),
        (
            "TorBox",
            "tb_token_abc",
            "https://cdn-tb.example.com/unrestricted/file_tb.zip",
            "file_tb.zip",
            0,
        ),
        (
            "Mega-Debrid",
            "md_token_xyz",
            "https://cdn-md.example.com/unrestricted/file_md.zip",
            "file_md.zip",
            0,
        ),
    ];

    for (provider, token, exp_url, exp_name, exp_chunks) in providers {
        let acct = DebridAccount {
            provider: provider.to_string(),
            enabled: true,
            encrypted_api_token: SecretString::new_plain(token.to_string()),
            ..Default::default()
        };

        let mut cfg = AppConfig {
            debrid_accounts: vec![acct],
            ..Default::default()
        };
        vault.seal_config_in_place(&mut cfg).expect("seal");
        let mut sealed_acct = cfg.debrid_accounts[0].clone();
        let policy = make_test_policy(cfg.clone());
        let mgr = DebridManager::with_endpoints(policy, vault.clone(), endpoints.clone());

        let unlocked = mgr
            .try_unrestrict_url(
                "https://rapidgator.net/file/12345/archive.zip.html",
                "",
                &cfg,
            )
            .await
            .unwrap_or_else(|| panic!("{provider} should unrestrict rapidgator link"));
        assert_eq!(unlocked.unrestricted_url, exp_url);
        assert_eq!(unlocked.file_name, exp_name);
        assert_eq!(unlocked.provider_used, provider);
        assert_eq!(unlocked.max_chunks, exp_chunks);

        let verify = mgr
            .verify_account(&mut sealed_acct)
            .await
            .unwrap_or_else(|e| panic!("{provider} verify_account failed: {e}"));
        assert!(
            verify.active,
            "{provider} account summary={:?}",
            verify.status_summary
        );
    }

    // Google Drive & Docs resolution tests
    let doc_res = GoogleDriveResolver::try_resolve_url(
        "https://docs.google.com/document/d/1AbCdEfGhIjKlMnOpQrStUvWxYz/edit",
    )
    .expect("docs export URL");
    assert_eq!(
        doc_res.direct_url,
        "https://docs.google.com/document/d/1AbCdEfGhIjKlMnOpQrStUvWxYz/export?format=docx"
    );
    assert_eq!(
        doc_res.suggested_file_name.as_deref(),
        Some("google_document_1AbCdEfG.docx")
    );

    let sheet_res = GoogleDriveResolver::try_resolve_url(
        "https://docs.google.com/spreadsheets/d/1XyZ9876543210/edit#gid=0",
    )
    .expect("sheets export URL");
    assert_eq!(
        sheet_res.direct_url,
        "https://docs.google.com/spreadsheets/d/1XyZ9876543210/export?format=xlsx"
    );

    let slide_res = GoogleDriveResolver::try_resolve_url(
        "https://docs.google.com/presentation/d/1SlideIdAbc/present",
    )
    .expect("slides export URL");
    assert_eq!(
        slide_res.direct_url,
        "https://docs.google.com/presentation/d/1SlideIdAbc/export?format=pptx"
    );

    let drive_file = GoogleDriveResolver::try_resolve_url(
        "https://drive.google.com/file/d/1BxiMVs0XRA5nFMdKvBdBZjgmUUqptlbs/view?usp=sharing",
    )
    .expect("drive file URL");
    assert_eq!(
        drive_file.direct_url,
        "https://drive.usercontent.google.com/download?id=1BxiMVs0XRA5nFMdKvBdBZjgmUUqptlbs&export=download&confirm=t"
    );

    // HTML virus-scan confirmation form parsing
    let base_uri = Url::parse("https://drive.usercontent.google.com/download?id=ABC123").unwrap();
    let virus_html = r#"
        <html><body>
        <form id="download-form" action="https://drive.usercontent.google.com/download" method="get">
            <input type="hidden" name="id" value="ABC123">
            <input type="hidden" name="export" value="download">
            <input type="hidden" name="confirm" value="t">
            <input type="hidden" name="uuid" value="dead-beef-1234">
        </form>
        </body></html>
    "#;
    let confirmed = GoogleDriveResolver::try_parse_confirmation_html(virus_html, &base_uri)
        .expect("extract confirmed drive form URL");
    assert!(confirmed.starts_with("https://drive.usercontent.google.com/download?"));
    assert!(confirmed.contains("confirm=t"));
    assert!(confirmed.contains("uuid=dead-beef-1234"));

    // Untrusted off-domain HTML action MUST be rejected
    let evil_html = r#"
        <form id="download-form" action="https://evil.example/steal" method="get">
            <input type="hidden" name="confirm" value="t">
        </form>
    "#;
    assert!(
        GoogleDriveResolver::try_parse_confirmation_html(evil_html, &base_uri).is_none(),
        "off-domain form action in Drive HTML MUST be rejected"
    );

    srv.abort();
}

// ===========================================================================
// Suite 4: XXE-Proof RSS Parser, Atom, Torznab, S##E## Dedup & SSRF Filter
// ===========================================================================

#[tokio::test]
async fn rss_parser_atom_torznab_dedup_regex_ssrf_and_xxe_rejection() {
    let win_ini_xxe = r#"<?xml version="1.0" encoding="utf-8"?>
<!DOCTYPE foo [
  <!ENTITY xxe SYSTEM "file:///C:/Windows/win.ini">
]>
<rss version="2.0"><channel><title>&xxe;</title>
  <item><title>Leak &xxe;</title><link>https://cdn.example.com/a.mkv</link></item>
</channel></rss>"#;

    let rss_20_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <title>Linux ISO &amp; Media Feed</title>
    <item>
      <title>Great Show S01E02 1080p WEB-DL</title>
      <guid>ep-s01e02-a</guid>
      <link>https://cdn.example.com/shows/great_show_s01e02.mkv</link>
      <enclosure url="https://cdn.example.com/shows/great_show_s01e02.mkv" length="1073741824" type="video/x-matroska" />
      <pubDate>Tue, 01 Dec 2026 12:00:00 GMT</pubDate>
    </item>
    <item>
      <title>Great.Show.1x02.720p.HDTV</title>
      <guid>ep-s01e02-dup</guid>
      <link>https://cdn.example.com/shows/great_show_1x02_dup.mkv</link>
    </item>
    <item>
      <title>Bad Movie 2026 CAM 1080p</title>
      <guid>bad-cam-1</guid>
      <link>https://cdn.example.com/movies/bad_cam.mkv</link>
    </item>
    <item>
      <title>SSRF Loopback Trap</title>
      <guid>ssrf-1</guid>
      <enclosure url="http://127.0.0.1:45779/shihab/exit" length="10" type="application/octet-stream" />
    </item>
    <item>
      <title>SSRF Cloud Metadata</title>
      <guid>ssrf-2</guid>
      <link>http://169.254.169.254/latest/meta-data/</link>
    </item>
    <item>
      <title>Ubuntu 26.04 Torznab S02E01</title>
      <guid>torz-1</guid>
      <link>https://indexer.example.com/details/1</link>
      <torznab:attr name="magneturl" value="magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&amp;dn=Ubuntu" />
      <torznab:attr name="size" value="2147483648" />
    </item>
  </channel>
</rss>"#;

    let atom_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Nightly Builds Atom</title>
  <entry>
    <id>atom-1</id>
    <title>Build v2.1.0</title>
    <updated>2026-12-01T10:00:00Z</updated>
    <link rel="alternate" href="https://example.com/notes/1" />
    <link rel="enclosure" href="https://cdn.example.com/builds/v2.1.0.zip" length="4096" />
  </entry>
</feed>"#;

    // 1. Direct XXE parse refusal
    let xxe_res = RssFeedManager::parse_feed_xml(win_ini_xxe.as_bytes());
    assert!(
        xxe_res.is_err(),
        "XML containing <!DOCTYPE> / <!ENTITY> MUST fail closed without expanding entities"
    );

    // 2. Oversized > 8 MiB payload refusal
    let oversized = vec![b'a'; MAX_FEED_BYTES + 16];
    assert!(
        RssFeedManager::parse_feed_xml(&oversized).is_err(),
        "feeds exceeding 8 MiB MUST fail closed"
    );

    // 3. Parse RSS 2.0 + Torznab + SSRF filtering
    let parsed_rss = RssFeedManager::parse_feed_xml(rss_20_xml.as_bytes()).expect("parse RSS 2.0");
    assert_eq!(parsed_rss.feed_title, "Linux ISO & Media Feed");
    assert_eq!(
        parsed_rss.items.len(),
        4,
        "2 SSRF enclosures (127.0.0.1 & 169.254.169.254) must be filtered out"
    );
    let torz = parsed_rss
        .items
        .iter()
        .find(|i| i.guid_id == "torz-1")
        .expect("torznab item");
    assert!(torz.download_url.starts_with("magnet:?xt=urn:btih:"));
    assert_eq!(torz.size_bytes, 2_147_483_648);

    // 3b. FTP / FTPS items are permitted in RSS feeds while internal/loopback FTP SSRF is blocked
    let ftp_rss_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel><title>Mirror Feed</title>
  <item><title>Public FTP</title><guid>ftp-1</guid><link>ftp://ftp.example.com/pub/release.tar.gz</link></item>
  <item><title>Public FTPS</title><guid>ftps-1</guid><enclosure url="ftps://ftp.example.com/pub/release.sig" length="512" /></item>
  <item><title>SSRF FTP Loopback</title><guid>ftp-ssrf</guid><link>ftp://127.0.0.1/secret.bin</link></item>
</channel></rss>"#;
    let parsed_ftp = RssFeedManager::parse_feed_xml(ftp_rss_xml.as_bytes()).expect("parse FTP RSS");
    assert_eq!(
        parsed_ftp.items.len(),
        2,
        "ftp:// and ftps:// public URLs must be allowed while loopback ftp:// is filtered"
    );
    assert!(
        parsed_ftp
            .items
            .iter()
            .any(|i| i.guid_id == "ftp-1" && i.download_url.starts_with("ftp://"))
    );
    assert!(
        parsed_ftp
            .items
            .iter()
            .any(|i| i.guid_id == "ftps-1" && i.download_url.starts_with("ftps://"))
    );

    // 4. Parse Atom feed (preferring rel="enclosure")
    let parsed_atom = RssFeedManager::parse_feed_xml(atom_xml.as_bytes()).expect("parse Atom");
    assert_eq!(parsed_atom.feed_title, "Nightly Builds Atom");
    assert_eq!(parsed_atom.items.len(), 1);
    assert_eq!(
        parsed_atom.items[0].download_url,
        "https://cdn.example.com/builds/v2.1.0.zip"
    );
    assert_eq!(parsed_atom.items[0].size_bytes, 4096);

    // 5. Episode dedup (`S01E02` & `1x02` normalize to identical key) + regex filter
    assert_eq!(
        extract_episode_identity_key("Great Show S01E02 1080p WEB-DL"),
        Some("great_show:s01e02".to_string())
    );
    assert_eq!(
        extract_episode_identity_key("Great.Show.1x02.720p.HDTV"),
        Some("great_show:s01e02".to_string())
    );
    assert!(RssFeedManager::matches_filter(
        "Great Show S01E02 1080p WEB-DL",
        "https://cdn.example.com/a.mkv",
        "(?:1080p|2160p)",
        "CAM|HDCAM"
    ));
    assert!(!RssFeedManager::matches_filter(
        "Bad Movie 2026 CAM 1080p",
        "https://cdn.example.com/bad_cam.mkv",
        "(?:1080p|2160p)",
        "CAM|HDCAM"
    ));

    // 6. Live axum polling state test (initial backlog seeding -> 2nd poll new episode + dedup)
    let poll_round = Arc::new(AtomicUsize::new(0));
    let poll_round_srv = poll_round.clone();
    let rss_router = Router::new().route(
        "/feed.xml",
        get(move || {
            let round = poll_round_srv.load(Ordering::SeqCst);
            async move {
                if round == 0 {
                    r#"<rss version="2.0"><channel><title>Show Feed</title>
                        <item><title>Show S01E01 1080p</title><guid>g1</guid><link>https://cdn.example.com/s01e01.mkv</link></item>
                    </channel></rss>"#
                } else {
                    r#"<rss version="2.0"><channel><title>Show Feed</title>
                        <item><title>Show S01E01 1080p</title><guid>g1</guid><link>https://cdn.example.com/s01e01.mkv</link></item>
                        <item><title>Show S01E02 1080p</title><guid>g2</guid><link>https://cdn.example.com/s01e02.mkv</link></item>
                        <item><title>Show 1x02 1080p REPACK</title><guid>g3</guid><link>https://cdn.example.com/s01e02_repack.mkv</link></item>
                    </channel></rss>"#
                }
            }
        }),
    );
    let (addr, srv) = spawn_mock_server(rss_router).await;

    let mut cfg = AppConfig {
        rss_feeds: vec![RssFeedConfig {
            feed_id: "feed1".to_string(),
            feed_url: format!("http://{addr}/feed.xml"),
            filter_pattern: "*1080p*".to_string(),
            exclude_pattern: "CAM".to_string(),
            auto_download: true,
            check_interval_minutes: 5,
            ..Default::default()
        }],
        ..Default::default()
    };
    let policy = make_test_policy(cfg.clone());
    let rss_mgr = RssFeedManager::new(policy);

    // First poll: seeds backlog without auto-enqueuing historical S01E01
    let first = rss_mgr.poll_due_feeds(&mut cfg).await;
    assert!(first.config_dirty);
    assert!(
        first.matched_enqueues.is_empty(),
        "initial backlog seeding must not enqueue historical items"
    );
    assert!(cfg.rss_feeds[0].initial_backlog_seeded);

    // Advance mock round & reset last_checked so second poll runs
    poll_round.store(1, Ordering::SeqCst);
    cfg.rss_feeds[0].last_checked.clear();
    let second = rss_mgr.poll_due_feeds(&mut cfg).await;
    assert_eq!(
        second.matched_enqueues.len(),
        1,
        "S01E02 enqueued ONCE; 1x02 duplicate episode MUST be deduplicated"
    );
    assert_eq!(second.matched_enqueues[0].entry.guid_id, "g2");

    srv.abort();
}

// ===========================================================================
// Suite 5: YouTube InnerTube Mock Cascade, Format Ranking & 15-Min Cache
// ===========================================================================

#[tokio::test]
async fn youtube_innertube_cascade_visionos_to_android_ranking_and_cache() {
    let visionos_hits = Arc::new(AtomicUsize::new(0));
    let android_hits = Arc::new(AtomicUsize::new(0));

    let v_hits = visionos_hits.clone();
    let a_hits = android_hits.clone();
    let router = Router::new().route(
        "/youtubei/v1/player",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let vh = v_hits.clone();
            let ah = a_hits.clone();
            async move {
                let client_id = headers
                    .get("x-youtube-client-name")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                assert_eq!(body["videoId"], json!("dQw4w9WgXcQ"));

                if client_id == "101" {
                    vh.fetch_add(1, Ordering::SeqCst);
                    return Json(json!({
                        "playabilityStatus": {
                            "status": "LOGIN_REQUIRED",
                            "reason": "VISIONOS blocked for this test video"
                        }
                    }));
                }

                if client_id == "3" {
                    ah.fetch_add(1, Ordering::SeqCst);
                    return Json(json!({
                        "playabilityStatus": { "status": "OK" },
                        "videoDetails": {
                            "videoId": "dQw4w9WgXcQ",
                            "title": "Test InnerTube Video",
                            "lengthSeconds": "212"
                        },
                        "captions": {
                            "playerCaptionsTracklistRenderer": {
                                "captionTracks": [
                                    {
                                        "baseUrl": "https://www.youtube.com/api/timedtext?v=dQw4w9WgXcQ&lang=en",
                                        "name": { "simpleText": "English" },
                                        "vssId": ".en",
                                        "languageCode": "en",
                                        "isTranslatable": true
                                    }
                                ]
                            }
                        },
                        "storyboards": {
                            "playerStoryboardSpecRenderer": {
                                "spec": "https://i.ytimg.com/sb/dQw4w9WgXcQ/storyboard3_L$L/$N.jpg"
                            }
                        },
                        "streamingData": {
                            "formats": [
                                {
                                    "itag": 18,
                                    "url": "https://rr1---sn.googlevideo.com/videoplayback?itag=18&c=ANDROID&clen=5000000&alr=yes&rn=1&rbuf=0&range=0-100",
                                    "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"",
                                    "bitrate": 500000,
                                    "width": 640,
                                    "height": 360,
                                    "fps": 30,
                                    "qualityLabel": "360p",
                                    "contentLength": "5000000"
                                }
                            ],
                            "adaptiveFormats": [
                                {
                                    "itag": 999,
                                    "url": "https://rr1---sn.googlevideo.com/videoplayback?itag=999&c=ANDROID",
                                    "mimeType": "video/mp4; codecs=\"avc1.640028\"",
                                    "bitrate": 4000000,
                                    "width": 1920,
                                    "height": 1080,
                                    "fps": 60,
                                    "qualityLabel": "1080p60",
                                    "drmFamilies": ["WIDEVINE"]
                                },
                                {
                                    "itag": 998,
                                    "signatureCipher": "s=encrypted_sig&url=https://rr1---sn.googlevideo.com/videoplayback",
                                    "mimeType": "video/mp4; codecs=\"avc1.640028\"",
                                    "height": 1080
                                },
                                {
                                    "itag": 997,
                                    "url": "https://rr1---sn.googlevideo.com/videoplayback?itag=997&c=WEB&mime=video%2Fmp4",
                                    "mimeType": "video/mp4; codecs=\"avc1.640028\"",
                                    "height": 1080
                                },
                                {
                                    "itag": 248,
                                    "url": "https://rr1---sn.googlevideo.com/videoplayback?itag=248&c=ANDROID&clen=20000000",
                                    "mimeType": "video/webm; codecs=\"vp9\"",
                                    "bitrate": 2200000,
                                    "width": 1920,
                                    "height": 1080,
                                    "fps": 30,
                                    "qualityLabel": "1080p",
                                    "contentLength": "20000000"
                                },
                                {
                                    "itag": 299,
                                    "url": "https://rr1---sn.googlevideo.com/videoplayback?itag=299&c=ANDROID&clen=35000000&alr=yes&sabr=1&ump=1",
                                    "mimeType": "video/mp4; codecs=\"avc1.64002A\"",
                                    "bitrate": 3200000,
                                    "width": 1920,
                                    "height": 1080,
                                    "fps": 60,
                                    "qualityLabel": "1080p60",
                                    "contentLength": "35000000"
                                },
                                {
                                    "itag": 137,
                                    "url": "https://rr1---sn.googlevideo.com/videoplayback?itag=137&c=ANDROID&clen=30000000&alr=yes&rn=3&rbuf=10&range=0-500",
                                    "mimeType": "video/mp4; codecs=\"avc1.640028\"",
                                    "bitrate": 3000000,
                                    "width": 1920,
                                    "height": 1080,
                                    "fps": 30,
                                    "qualityLabel": "1080p",
                                    "contentLength": "30000000"
                                },
                                {
                                    "itag": 140,
                                    "url": "https://rr1---sn.googlevideo.com/videoplayback?itag=140&c=ANDROID&clen=3400000&alr=yes",
                                    "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                                    "bitrate": 128000,
                                    "audioChannels": 2,
                                    "audioSampleRate": "44100",
                                    "contentLength": "3400000"
                                },
                                {
                                    "itag": 140,
                                    "url": "https://rr1---sn.googlevideo.com/videoplayback?itag=140&c=ANDROID&xtags=drc=1&clen=3400000",
                                    "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                                    "bitrate": 140000,
                                    "audioChannels": 2,
                                    "contentLength": "3400000"
                                },
                                {
                                    "itag": 251,
                                    "url": "https://rr1---sn.googlevideo.com/videoplayback?itag=251&c=ANDROID&clen=3200000",
                                    "mimeType": "audio/webm; codecs=\"opus\"",
                                    "bitrate": 135000,
                                    "audioChannels": 2,
                                    "contentLength": "3200000"
                                }
                            ]
                        }
                    }));
                }

                Json(json!({ "playabilityStatus": { "status": "ERROR" } }))
            }
        }),
    );

    let (addr, srv) = spawn_mock_server(router).await;
    let base_url = format!("http://{addr}");

    let cfg = AppConfig::default();
    let policy = make_test_policy(cfg);
    let resolver = YouTubeInnerTubeResolver::with_test_base_url(
        policy.clone(),
        base_url.clone(),
        Duration::from_secs(15 * 60),
    );

    let reply = resolver
        .resolve_streams("dQw4w9WgXcQ", "CgtTestVisitorData1234", false)
        .await;
    assert!(
        reply.ok,
        "expected cascade to succeed on ANDROID: {reply:?}"
    );
    assert_eq!(reply.client_used, "ANDROID");
    assert_eq!(reply.title, "Test InnerTube Video");
    assert_eq!(reply.duration_sec, 212);
    assert!(visionos_hits.load(Ordering::SeqCst) >= 1);
    assert_eq!(android_hits.load(Ordering::SeqCst), 1);

    // Captions & storyboard metadata extracted cleanly
    assert_eq!(reply.captions.len(), 1);
    assert_eq!(reply.captions[0].language_code, "en");
    assert!(reply.storyboard.is_some());

    // DRM (999), cipher (998), poisoned c=WEB (997), and sabr/ump (299) MUST be filtered out!
    assert!(
        !reply
            .streams
            .iter()
            .any(|s| matches!(s.itag, 999 | 998 | 997 | 299))
    );

    // 1080p winner MUST be H.264 MP4 itag 137 over VP9 WebM itag 248, with stripped params and paired non-DRC m4a 140!
    let s1080 = reply
        .streams
        .iter()
        .find(|s| s.resolution == "1080p")
        .expect("1080p stream");
    assert_eq!(s1080.itag, 137);
    assert!(!s1080.url.contains("alr="));
    assert!(!s1080.url.contains("rn="));
    assert!(!s1080.url.contains("rbuf="));
    assert!(!s1080.url.contains("range="));
    assert!(!s1080.audio_companion_url.contains("drc=1"));
    assert_eq!(s1080.audio_companion_bytes, 3_400_000);

    let (best_primary, best_companion) = select_best_stream_pair(&reply, "1080p", false);
    assert_eq!(best_primary.unwrap().itag, 137);
    assert_eq!(best_companion.unwrap().size_bytes, 3_400_000);

    // Repeat call MUST hit 15-min TTL cache (android_hits remains 1!)
    let cached_reply = resolver.resolve_streams("dQw4w9WgXcQ", "", false).await;
    assert!(cached_reply.ok);
    assert_eq!(android_hits.load(Ordering::SeqCst), 1);

    // force_refresh bypasses cache
    let refreshed = resolver
        .resolve_streams("dQw4w9WgXcQ", "CgtVis", true)
        .await;
    assert!(refreshed.ok);
    assert_eq!(android_hits.load(Ordering::SeqCst), 2);

    // Short-TTL expiry evicts expired cache automatically
    let short_ttl_resolver =
        YouTubeInnerTubeResolver::with_test_base_url(policy, base_url, Duration::from_millis(20));
    let _ = short_ttl_resolver
        .resolve_streams("dQw4w9WgXcQ", "CgtA", false)
        .await;
    tokio::time::sleep(Duration::from_millis(35)).await;
    let _ = short_ttl_resolver
        .resolve_streams("dQw4w9WgXcQ", "CgtA", false)
        .await;
    assert!(android_hits.load(Ordering::SeqCst) >= 4);

    srv.abort();
}

#[tokio::test]
async fn media_helpers_job_subprocess_and_live_stop_q_signal() {
    use std::sync::atomic::AtomicBool;
    use tokio_util::sync::CancellationToken;

    let tmp = TempDir::new().expect("tempdir");
    let cfg = AppConfig::default();
    let policy = make_test_policy(cfg.clone());
    let mgr = MediaHelpersManager::new(tmp.path(), policy);

    let cmd_exe = Path::new(r"C:\Windows\System32\cmd.exe");
    assert!(cmd_exe.is_file());

    // 1. Concurrent stdout/stderr drain without deadlock
    let cancel = CancellationToken::new();
    let lines = Arc::new(AtomicUsize::new(0));
    let lines_cb = lines.clone();
    let out = mgr
        .run_managed_subprocess(
            cmd_exe,
            &[
                "/C".to_string(),
                "echo line_one & echo line_two & echo err_line 1>&2".to_string(),
            ],
            Some(tmp.path()),
            Duration::from_secs(10),
            &cfg,
            &cancel,
            None,
            Some(Arc::new(move |ln: &str| {
                if !ln.trim().is_empty() {
                    lines_cb.fetch_add(1, Ordering::Relaxed);
                }
            })),
        )
        .await
        .expect("run cmd.exe in ScopedJobObject");
    assert_eq!(out.exit_code, 0);
    assert!(out.stdout.contains("line_one"));
    assert!(out.stdout.contains("line_two"));
    assert!(out.stderr.contains("err_line"));
    assert!(lines.load(Ordering::Relaxed) >= 2);
    assert!(!out.stopped_gracefully);

    // 2. Live Stream Stop-and-Save signals stdin `q\n` cleanly and captures output
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_trigger = stop_flag.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        stop_trigger.store(true, Ordering::Release);
    });
    let live_out = mgr
        .run_managed_subprocess(
            cmd_exe,
            &[
                "/V:ON".to_string(),
                "/C".to_string(),
                "set /p INPUT= & echo LIVE_GOT_!INPUT!".to_string(),
            ],
            Some(tmp.path()),
            Duration::from_secs(10),
            &cfg,
            &cancel,
            Some(stop_flag),
            None,
        )
        .await
        .expect("live stdin q\\n shutdown");
    assert!(live_out.stopped_gracefully);
    assert_eq!(live_out.exit_code, 0);
    assert!(
        live_out.stdout.contains("LIVE_GOT_q"),
        "expected child stdin to receive 'q\\n', got: {:?}",
        live_out.stdout
    );
}

// ===========================================================================
// Suite 8 (Round 1 Fixes): Conflict Fail-Closed, Mega-Debrid Scrubbing &
//                          Bounded Chunked Stdout (\r + >128 KiB zero-\n)
// ===========================================================================

#[tokio::test]
async fn round1_sha256sums_conflict_mega_debrid_redaction_and_bounded_stdout() {
    let tmp = TempDir::new().expect("tempdir");

    // 1. Conflicted Deno sidecar SHA256SUMS MUST fail closed without falling back to GitHub API digest.
    let deno_zip = b"PK_MOCK_DENO_ARCHIVE_CONFLICT_TEST".to_vec();
    let deno_sha = sha256_hex(&deno_zip);
    let wrong_sha = "b".repeat(64);
    let deno_sha_api = deno_sha.clone();
    let helper_router = Router::new()
        .route(
            "/deno.zip",
            get(move || async move { deno_zip.clone() }),
        )
        .route(
            "/deno.sha256sum",
            get(move || {
                let txt = format!(
                    "{deno_sha}  deno-x86_64-pc-windows-msvc.zip\n{wrong_sha}  deno-x86_64-pc-windows-msvc.zip\n{deno_sha}  deno-x86_64-pc-windows-msvc.zip\n"
                );
                async move { txt }
            }),
        )
        .route(
            "/deno/release",
            get(move || {
                let d = format!("sha256:{deno_sha_api}");
                async move {
                    Json(json!({
                        "assets": [{
                            "name": "deno-x86_64-pc-windows-msvc.zip",
                            "digest": d
                        }]
                    }))
                }
            }),
        );
    let (h_addr, h_srv) = spawn_mock_server(helper_router).await;
    let h_base = format!("http://{h_addr}");
    let cfg = AppConfig::default();
    let policy = make_test_policy(cfg.clone());
    let helper_mgr = MediaHelpersManager::with_sources(
        tmp.path(),
        policy.clone(),
        HelperToolSources {
            deno_url: format!("{h_base}/deno.zip"),
            deno_sha_url: format!("{h_base}/deno.sha256sum"),
            deno_api_url: format!("{h_base}/deno/release"),
            ..HelperToolSources::default()
        },
    );
    let helper_res = helper_mgr.install_tool(HelperTool::Deno, None).await;
    assert!(
        matches!(
            helper_res,
            Err(mhs_core::error::MhsError::InvalidChecksumSpec(_))
        ),
        "conflicted helper sidecar SHA256SUMS must fail closed without API digest fallback: {helper_res:?}"
    );
    h_srv.abort();

    // 2. Mega-Debrid transport failure & JSON error MUST never leak token in err or acct.account_status!
    const SENTINEL_TOKEN: &str = "MEGA_SECRET_SENTINEL_999";
    let vault = make_test_vault(tmp.path());

    // Bind & immediately drop a listener to guarantee an immediate connection-refused transport failure.
    let dead_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind dead port");
    let dead_port = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);

    let mut md_acct = DebridAccount {
        provider: "Mega-Debrid".to_string(),
        enabled: true,
        encrypted_api_token: SecretString::new_plain(SENTINEL_TOKEN.to_string()),
        ..Default::default()
    };
    let mut cfg_dead = AppConfig {
        debrid_accounts: vec![md_acct.clone()],
        ..Default::default()
    };
    vault.seal_config_in_place(&mut cfg_dead).expect("seal");
    md_acct = cfg_dead.debrid_accounts[0].clone();

    let dead_mgr = DebridManager::with_endpoints(
        policy.clone(),
        vault.clone(),
        DebridEndpoints {
            mega_debrid: format!("http://127.0.0.1:{dead_port}/md"),
            ..DebridEndpoints::default()
        },
    );
    let verify_err = dead_mgr
        .verify_account(&mut md_acct)
        .await
        .expect_err("connection failure should return Err");
    let err_str = verify_err.to_string();
    assert!(
        !err_str.contains(SENTINEL_TOKEN),
        "Mega-Debrid verify error MUST redact token, got: {err_str}"
    );
    assert!(
        !md_acct.account_status.contains(SENTINEL_TOKEN),
        "Mega-Debrid acct.account_status MUST redact token, got: {}",
        md_acct.account_status
    );

    // Also test HTTP 200 error payload echoing the token from Mega-Debrid verify endpoint.
    let md_err_router = Router::new().route(
        "/md/api.php",
        get(|| async {
            Json(json!({
                "response_code": "error",
                "response_text": format!("Rejected token {SENTINEL_TOKEN} for user")
            }))
        }),
    );
    let (md_addr, md_srv) = spawn_mock_server(md_err_router).await;
    let md_err_mgr = DebridManager::with_endpoints(
        policy.clone(),
        vault,
        DebridEndpoints {
            mega_debrid: format!("http://{md_addr}/md"),
            ..DebridEndpoints::default()
        },
    );
    let json_err_check = md_err_mgr
        .verify_account(&mut md_acct)
        .await
        .expect("JSON error payload returns inactive DebridAccountCheck");
    assert!(!json_err_check.active);
    assert!(
        !md_acct.account_status.contains(SENTINEL_TOKEN),
        "Mega-Debrid JSON error account_status MUST redact token, got: {}",
        md_acct.account_status
    );
    md_srv.abort();

    // 3. Bounded chunked stdout:
    //    (a) > 128 KiB (192 KiB) with ZERO `\n` and ZERO `\r` completes without OOM/deadlock and caps at MAX_STDOUT_LINE_BYTES.
    let cmd_exe = Path::new(r"C:\Windows\System32\cmd.exe");
    let zero_nl_file = tmp.path().join("stdout_192k_no_nl.txt");
    std::fs::write(&zero_nl_file, vec![b'A'; 192 * 1024]).expect("write 192KiB no-newline file");

    let cancel = tokio_util::sync::CancellationToken::new();
    let seen_long_line = Arc::new(AtomicUsize::new(0));
    let seen_long_cb = seen_long_line.clone();
    let no_nl_out = helper_mgr
        .run_managed_subprocess(
            cmd_exe,
            &["/C".to_string(), "type stdout_192k_no_nl.txt".to_string()],
            Some(tmp.path()),
            Duration::from_secs(10),
            &cfg,
            &cancel,
            None,
            Some(Arc::new(move |ln: &str| {
                assert!(
                    ln.len() <= MAX_STDOUT_LINE_BYTES,
                    "callback line length {} exceeded MAX_STDOUT_LINE_BYTES ({MAX_STDOUT_LINE_BYTES})",
                    ln.len()
                );
                seen_long_cb.fetch_add(1, Ordering::Relaxed);
            })),
        )
        .await
        .expect("192KiB zero-newline stdout completes cleanly");
    assert_eq!(
        no_nl_out.exit_code, 0,
        "cmd type failed: stderr={:?}",
        no_nl_out.stderr
    );
    assert_eq!(no_nl_out.stdout.len(), MAX_STDOUT_LINE_BYTES);
    assert_eq!(seen_long_line.load(Ordering::Relaxed), 1);

    //    (b) > 128 KiB of `\r`-delimited progress lines (ZERO `\n`) fires callbacks incrementally & drains cleanly!
    let cr_file = tmp.path().join("stdout_140k_cr_lines.txt");
    let mut cr_payload = Vec::with_capacity(160 * 1024);
    for idx in 0..2500u32 {
        use std::io::Write as _;
        let _ = write!(
            cr_payload,
            "[download]  {:04} / 2500  ETA 00:10  512.00KiB/s  padding_bytes_0123456789\r",
            idx
        );
    }
    assert!(cr_payload.len() > 128 * 1024);
    std::fs::write(&cr_file, &cr_payload).expect("write CR progress file");

    let cr_lines = Arc::new(AtomicUsize::new(0));
    let cr_lines_cb = cr_lines.clone();
    let cr_out = helper_mgr
        .run_managed_subprocess(
            cmd_exe,
            &[
                "/C".to_string(),
                "type stdout_140k_cr_lines.txt".to_string(),
            ],
            Some(tmp.path()),
            Duration::from_secs(10),
            &cfg,
            &cancel,
            None,
            Some(Arc::new(move |ln: &str| {
                if ln.starts_with("[download]") {
                    cr_lines_cb.fetch_add(1, Ordering::Relaxed);
                }
            })),
        )
        .await
        .expect(">128KiB CR-delimited stdout completes without deadlock");
    assert_eq!(
        cr_out.exit_code, 0,
        "cmd type CR failed: stderr={:?}",
        cr_out.stderr
    );
    assert!(cr_out.stdout.len() <= MAX_STDOUT_BUFFER_BYTES);
    assert_eq!(
        cr_lines.load(Ordering::Relaxed),
        2500,
        "every \\r-delimited line should dispatch to on_stdout_line"
    );
}

#[tokio::test]
async fn ytdlp_flag_injection_and_temp_secret_file_error_handling() {
    let tmp = TempDir::new().expect("tempdir");
    let cfg = AppConfig::default();
    let policy = make_test_policy(cfg.clone());
    let mgr = MediaHelpersManager::new(tmp.path(), policy);

    let tools_dir = mgr.tools_dir().expect("tools_dir");
    std::fs::write(tools_dir.join("yt-dlp.exe"), b"MZ-DUMMY").unwrap();

    let dl_dir = tmp.path().join("dl");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();

    // Leading `-` in ytdlp_format_selector MUST fail closed before spawning yt-dlp.exe
    let bad_fmt_item = mhs_core::models::DownloadItem {
        url: "https://example.com/watch?v=dQw4w9WgXcQ".to_string(),
        save_directory: dl_dir.to_string_lossy().into_owned(),
        file_name: "video.mp4".to_string(),
        ytdlp_format_selector: "--exec calc.exe".to_string(),
        ..Default::default()
    };
    let fmt_err = mgr
        .execute_ytdlp_download(&bad_fmt_item, &cfg, "", 0, None, &cancel, None)
        .await
        .expect_err("leading '-' in ytdlp_format_selector must fail closed");
    assert!(
        fmt_err.to_string().contains("start with '-'"),
        "unexpected error: {fmt_err}"
    );

    // Leading `-` in subtitle_languages MUST fail closed before spawning yt-dlp.exe
    let bad_sub_item = mhs_core::models::DownloadItem {
        url: "https://example.com/watch?v=dQw4w9WgXcQ".to_string(),
        save_directory: dl_dir.to_string_lossy().into_owned(),
        file_name: "video.mp4".to_string(),
        subtitle_languages: "-o evil".to_string(),
        ..Default::default()
    };
    let sub_err = mgr
        .execute_ytdlp_download(&bad_sub_item, &cfg, "", 0, None, &cancel, None)
        .await
        .expect_err("leading '-' in subtitle_languages must fail closed");
    assert!(
        sub_err.to_string().contains("start with '-'"),
        "unexpected error: {sub_err}"
    );

    // TempSecretFile creates restricted cookie file and wipes + unlinks cleanly on drop
    let cookie_path = {
        let sf = TempSecretFile::create_ytdlp_cookie_config(&tools_dir, "sid=secret123")
            .expect("create_ytdlp_cookie_config")
            .expect("cookie file present");
        let p = sf.path().to_path_buf();
        assert!(p.is_file());
        let dacl = inspect_file_dacl(&p).expect("inspect cookie file DACL");
        assert!(dacl.is_protected);
        assert_eq!(dacl.aces.len(), 2);
        p
    };
    assert!(!cookie_path.exists(), "TempSecretFile must unlink on drop");
}

// ===========================================================================
// Suite 9: Multi-Release Catalog, HTML 403/429 Fallback & SEC-10 Explicit
//          Version Switching (Rollback, Reinstall, Fail-Closed Tamper/Redirect)
// ===========================================================================

#[tokio::test]
async fn version_manager_catalog_html_fallback_and_sec10_explicit_switch() {
    let v201_portable = b"MZ\x90\x00MOCK_PORTABLE_V2_0_1_PAYLOAD".to_vec();
    let v201_portable_sha = sha256_hex(&v201_portable);
    let v220_portable = b"MZ\x90\x00MOCK_PORTABLE_V2_2_0_PAYLOAD".to_vec();
    let v220_portable_sha = sha256_hex(&v220_portable);
    let v201_setup = b"MZ\x90\x00MOCK_SETUP_V2_0_1_PAYLOAD".to_vec();
    let v201_setup_len = v201_setup.len();
    let v201_setup_sha = sha256_hex(&v201_setup);
    let wrong_sha = "e".repeat(64);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind catalog mock");
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    let b_catalog = base_url.clone();
    let p201 = v201_portable.clone();
    let p201_sha = v201_portable_sha.clone();
    let p201_sha_conflict = v201_portable_sha.clone();
    let p201_sha_html = v201_portable_sha.clone();
    let p220 = v220_portable.clone();
    let p220_sha = v220_portable_sha.clone();
    let p220_sha_html = v220_portable_sha.clone();
    let s201_sha = v201_setup_sha.clone();
    let s201_sha_html = v201_setup_sha.clone();
    let bad_sha = wrong_sha.clone();
    let bad_sha_conflict = wrong_sha.clone();
    let bad_sha_html_conflict = wrong_sha.clone();

    let router = Router::new()
        .route(
            "/api/releases",
            get(move || {
                let base = b_catalog.clone();
                let p201_len = p201.len();
                let p220_len = p220.len();
                let s201_len = v201_setup_len;
                async move {
                    // Deliberately unsorted + includes draft, prerelease, and an untrusted evil asset.
                    Json(json!([
                        {
                            "tag_name": "v2.0.1",
                            "name": "MHS v2.0.1",
                            "body": "Bugfix release 2.0.1",
                            "html_url": format!("{base}/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/tag/v2.0.1"),
                            "published_at": "2026-10-01T00:00:00Z",
                            "draft": false,
                            "prerelease": false,
                            "assets": [
                                {
                                    "name": "MHS-Download-Manager-Portable-2.0.1-x64.exe",
                                    "size": p201_len,
                                    "browser_download_url": format!("{base}/dl/v2.0.1/MHS-Download-Manager-Portable-2.0.1-x64.exe")
                                },
                                {
                                    "name": "MHS-Download-Manager-Setup-2.0.1-x64.exe",
                                    "size": s201_len,
                                    "browser_download_url": format!("{base}/dl/v2.0.1/MHS-Download-Manager-Setup-2.0.1-x64.exe")
                                },
                                {
                                    "name": "SHA256SUMS.txt",
                                    "size": 256,
                                    "browser_download_url": format!("{base}/dl/v2.0.1/SHA256SUMS.txt")
                                }
                            ]
                        },
                        {
                            "tag_name": "v2.4.0",
                            "name": "Draft Release",
                            "draft": true,
                            "prerelease": false,
                            "assets": []
                        },
                        {
                            "tag_name": "v2.3.0-beta.1",
                            "name": "Beta Preview",
                            "draft": false,
                            "prerelease": true,
                            "assets": []
                        },
                        {
                            "tag_name": "v2.0.0",
                            "name": "Initial Rust Release",
                            "body": "First Rust release",
                            "html_url": format!("{base}/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/tag/v2.0.0"),
                            "published_at": "2026-09-01T00:00:00Z",
                            "draft": false,
                            "prerelease": false,
                            "assets": []
                        },
                        {
                            "tag_name": "v2.2.0",
                            "name": "Version Manager Release",
                            "body": "Adds version manager",
                            "html_url": format!("{base}/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/tag/v2.2.0"),
                            "published_at": "2026-12-20T00:00:00Z",
                            "draft": false,
                            "prerelease": false,
                            "assets": [
                                {
                                    "name": "MHS-Download-Manager-Portable-2.2.0-x64.exe",
                                    "size": p220_len,
                                    "browser_download_url": format!("{base}/dl/v2.2.0/MHS-Download-Manager-Portable-2.2.0-x64.exe")
                                },
                                {
                                    "name": "SHA256SUMS.txt",
                                    "size": 128,
                                    "browser_download_url": format!("{base}/dl/v2.2.0/SHA256SUMS.txt")
                                }
                            ]
                        },
                        {
                            "tag_name": "v2.1.0",
                            "name": "v2.1.0",
                            "body": "Includes untrusted asset that must be filtered",
                            "html_url": format!("{base}/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/tag/v2.1.0"),
                            "published_at": "2026-11-01T00:00:00Z",
                            "draft": false,
                            "prerelease": false,
                            "assets": [
                                {
                                    "name": "MHS-Download-Manager-Portable-2.1.0-x64.exe",
                                    "size": 100,
                                    "browser_download_url": "http://evil.example/tampered.exe"
                                }
                            ]
                        }
                    ]))
                }
            }),
        )
        .route(
            "/api/ratelimited-403",
            get(|| async { (StatusCode::FORBIDDEN, "rate limited") }),
        )
            .route(
                "/api/ratelimited-429",
                get(|| async { (StatusCode::TOO_MANY_REQUESTS, "too many requests") }),
            )
            .route(
                "/api/setup-only-release",
                get({
                    let base = base_url.clone();
                    let s_len = v201_setup_len;
                    let s_sha = v201_setup_sha.clone();
                    move || async move {
                        Json(json!([
                            {
                                "tag_name": "v2.0.5",
                                "name": "Setup-Only Release",
                                "body": "Contains only Setup installer (no Portable EXE)",
                                "html_url": format!("{base}/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/tag/v2.0.5"),
                                "published_at": "2026-10-15T00:00:00Z",
                                "draft": false,
                                "prerelease": false,
                                "assets": [
                                    {
                                        "name": "MHS-Download-Manager-Setup-2.0.5-x64.exe",
                                        "size": s_len,
                                        "browser_download_url": format!("{base}/dl/v2.0.1/MHS-Download-Manager-Setup-2.0.1-x64.exe"),
                                        "digest": format!("sha256:{s_sha}")
                                    },
                                    {
                                        "name": "SHA256SUMS.txt",
                                        "size": 128,
                                        "browser_download_url": format!("{base}/dl/v2.0.1/SHA256SUMS.txt")
                                    }
                                ]
                            }
                        ]))
                    }
                }),
            )
        .route(
            "/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases",
            get(|| async {
                r#"<html><body>
                    <a href="/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/tag/v2.3.0-rc.1">rc1</a>
                    <a href="/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/tag/v2.0.1">v2.0.1</a>
                    <a href="/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/tag/v2.2.0">v2.2.0</a>
                    <a href="/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/tag/v2.0.0">v2.0.0</a>
                </body></html>"#
            }),
        )
        .route(
            "/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/download/v2.2.0/SHA256SUMS.txt",
            get(move || {
                let txt = format!("{p220_sha_html}  MHS-Download-Manager-Portable-2.2.0-x64.exe\n");
                async move { txt }
            }),
        )
        .route(
            "/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/download/v2.0.1/SHA256SUMS.txt",
            get(move || {
                let txt = format!(
                    "{p201_sha_html}  MHS-Download-Manager-Portable-2.0.1-x64.exe\n{s201_sha_html}  MHS-Download-Manager-Setup-2.0.1-x64.exe\n"
                );
                async move { txt }
            }),
        )
        .route(
            "/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/download/v2.0.0/SHA256SUMS.txt",
            get(move || {
                // Conflicting hashes in HTML fallback SHA256SUMS.txt -> must fail closed (0 trusted assets)
                let txt = format!(
                    "{}  MHS-Download-Manager-Portable-2.0.0-x64.exe\n{}  MHS-Download-Manager-Portable-2.0.0-x64.exe\n",
                    "1".repeat(64),
                    bad_sha_html_conflict
                );
                async move { txt }
            }),
        )
        .route(
            "/dl/v2.0.1/MHS-Download-Manager-Portable-2.0.1-x64.exe",
            get({
                let bytes = v201_portable.clone();
                move || async move { bytes }
            }),
        )
        .route(
            "/dl/v2.0.1/SHA256SUMS.txt",
            get(move || {
                let txt = format!(
                    "{p201_sha}  MHS-Download-Manager-Portable-2.0.1-x64.exe\n{s201_sha}  MHS-Download-Manager-Setup-2.0.1-x64.exe\n"
                );
                async move { txt }
            }),
        )
        .route(
            "/dl/v2.0.1/BADSUMS.txt",
            get(move || {
                let txt = format!("{bad_sha}  MHS-Download-Manager-Portable-2.0.1-x64.exe\n");
                async move { txt }
            }),
        )
        .route(
            "/dl/v2.0.1/CONFLICTSUMS.txt",
            get(move || {
                let txt = format!(
                    "{p201_sha_conflict}  MHS-Download-Manager-Portable-2.0.1-x64.exe\n{bad_sha_conflict}  MHS-Download-Manager-Portable-2.0.1-x64.exe\n"
                );
                async move { txt }
            }),
        )
        .route(
            "/dl/v2.0.1/redirect-evil",
            get(|| async { Redirect::temporary("http://evil.example/v2.0.1.exe") }),
        )
        .route(
            "/dl/v2.2.0/MHS-Download-Manager-Portable-2.2.0-x64.exe",
            get({
                let bytes = v220_portable.clone();
                move || async move { bytes }
            }),
        )
        .route(
            "/dl/v2.2.0/SHA256SUMS.txt",
            get(move || {
                let txt = format!("{p220_sha}  MHS-Download-Manager-Portable-2.2.0-x64.exe\n");
                async move { txt }
            }),
        );

    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let cfg = AppConfig::default();
    let policy = make_test_policy(cfg.clone());
    let tmp = TempDir::new().expect("tempdir");

    // 1. Multi-release catalog sorting, draft/prerelease/untrusted filtering & direction flags
    let updater_210 = AutoUpdater::with_test_config(
        policy.clone(),
        format!("{base_url}/api/releases"),
        &base_url,
        "2.1.0",
    )
    .with_install_mode_override(InstallMode::Portable);

    let cat_stable = updater_210
        .list_releases(&cfg, Some(false))
        .await
        .expect("list stable releases");
    assert!(cat_stable.ok);
    assert_eq!(cat_stable.current_version, "2.1.0");
    assert_eq!(cat_stable.install_mode, InstallMode::Portable);
    let versions: Vec<&str> = cat_stable
        .releases
        .iter()
        .map(|r| r.version.as_str())
        .collect();
    assert_eq!(versions, vec!["2.2.0", "2.1.0", "2.0.1", "2.0.0"]);

    assert!(cat_stable.releases[0].is_latest);
    assert!(!cat_stable.releases[0].is_current);
    assert_eq!(
        cat_stable.releases[0].direction,
        Some(VersionSwitchDirection::Upgrade)
    );
    assert!(cat_stable.releases[0].has_verified_checksum_source());

    assert!(!cat_stable.releases[1].is_latest);
    assert!(cat_stable.releases[1].is_current);
    assert_eq!(
        cat_stable.releases[1].direction,
        Some(VersionSwitchDirection::Reinstall)
    );
    assert!(
        cat_stable.releases[1].primary_asset.is_none(),
        "untrusted http://evil.example asset MUST be stripped"
    );
    assert!(!cat_stable.releases[1].has_verified_checksum_source());

    assert_eq!(
        cat_stable.releases[2].direction,
        Some(VersionSwitchDirection::Rollback)
    );
    assert_eq!(
        cat_stable.releases[2].primary_asset.as_ref().unwrap().name,
        "MHS-Download-Manager-Portable-2.0.1-x64.exe"
    );

    // Prereleases included -> v2.3.0-beta.1 appears first, while v2.2.0 stays marked is_latest
    let cat_pre = updater_210
        .list_releases(&cfg, Some(true))
        .await
        .expect("list with prereleases");
    assert_eq!(cat_pre.releases[0].version, "2.3.0-beta.1");
    assert!(cat_pre.releases[0].is_prerelease);
    assert!(!cat_pre.releases[0].is_latest);
    assert!(cat_pre.releases[1].is_latest);

    // InstalledSetup mode picks Setup asset rather than Portable asset
    let updater_setup = AutoUpdater::with_test_config(
        policy.clone(),
        format!("{base_url}/api/releases"),
        &base_url,
        "2.2.0",
    )
    .with_install_mode_override(InstallMode::InstalledSetup);
    let cat_setup = updater_setup
        .list_releases(&cfg, Some(false))
        .await
        .expect("list setup releases");
    let v201_setup_entry = cat_setup
        .releases
        .iter()
        .find(|r| r.version == "2.0.1")
        .expect("v2.0.1 present");
    assert_eq!(
        v201_setup_entry.primary_asset.as_ref().unwrap().name,
        "MHS-Download-Manager-Setup-2.0.1-x64.exe"
    );

    // Regression: Setup-only release MUST yield primary_asset == None in InstallMode::Portable
    // (never falling back to Setup.exe, which would overwrite portable mdm.exe!) while
    // succeeding in InstallMode::InstalledSetup.
    let setup_only_portable = AutoUpdater::with_test_config(
        policy.clone(),
        format!("{base_url}/api/setup-only-release"),
        &base_url,
        "2.0.0",
    )
    .with_install_mode_override(InstallMode::Portable);
    let setup_only_cat_p = setup_only_portable
        .list_releases(&cfg, Some(false))
        .await
        .expect("list setup-only in portable mode");
    assert!(setup_only_cat_p.ok);
    assert_eq!(setup_only_cat_p.releases.len(), 1);
    assert!(
        setup_only_cat_p.releases[0].primary_asset.is_none(),
        "InstallMode::Portable MUST NOT fall back to Setup.exe on Setup-only releases"
    );
    assert!(!setup_only_cat_p.releases[0].has_verified_checksum_source());
    let setup_only_check_p = setup_only_portable
        .check_for_updates(&cfg, ReleaseCheckOptions::default())
        .await
        .expect("check setup-only in portable mode");
    assert!(setup_only_check_p.primary_asset.is_none());

    let setup_only_installed = AutoUpdater::with_test_config(
        policy.clone(),
        format!("{base_url}/api/setup-only-release"),
        &base_url,
        "2.0.0",
    )
    .with_install_mode_override(InstallMode::InstalledSetup);
    let setup_only_cat_s = setup_only_installed
        .list_releases(&cfg, Some(false))
        .await
        .expect("list setup-only in InstalledSetup mode");
    assert!(setup_only_cat_s.ok);
    assert_eq!(
        setup_only_cat_s.releases[0]
            .primary_asset
            .as_ref()
            .unwrap()
            .name,
        "MHS-Download-Manager-Setup-2.0.5-x64.exe"
    );
    assert!(setup_only_cat_s.releases[0].has_verified_checksum_source());

    // 2. HTML /releases fallback on 403 and 429 rate-limits (with mixed-case URL preservation & conflict fail-closed)
    for err_route in ["/api/ratelimited-403", "/api/ratelimited-429"] {
        let fb_updater = AutoUpdater::with_test_config(
            policy.clone(),
            format!("{base_url}{err_route}"),
            &base_url,
            "2.2.0",
        )
        .with_install_mode_override(InstallMode::Portable);
        let fb_cat = fb_updater
            .list_releases(&cfg, Some(false))
            .await
            .expect("html fallback catalog");
        assert!(fb_cat.ok, "HTML fallback failed for {err_route}");
        let fb_vers: Vec<&str> = fb_cat.releases.iter().map(|r| r.version.as_str()).collect();
        assert_eq!(fb_vers, vec!["2.2.0", "2.0.1", "2.0.0"]);
        let v201_fb = &fb_cat.releases[1];
        assert_eq!(
            v201_fb.primary_asset.as_ref().unwrap().name,
            "MHS-Download-Manager-Portable-2.0.1-x64.exe",
            "HTML fallback must preserve exact original GitHub asset casing"
        );
        assert!(
            v201_fb
                .primary_asset
                .as_ref()
                .unwrap()
                .browser_download_url
                .ends_with("/MHS-Download-Manager-Portable-2.0.1-x64.exe")
        );
        assert!(
            fb_cat.releases[2].primary_asset.is_none(),
            "conflicted SHA256SUMS.txt in HTML fallback MUST yield 0 trusted assets"
        );
    }

    // 3. SEC-10 AutomaticUpgrade anti-downgrade preservation vs ExplicitVersionSwitch rollback/reinstall
    let updater_220 = AutoUpdater::with_test_config(
        policy,
        format!("{base_url}/api/releases"),
        &base_url,
        "2.2.0",
    )
    .with_install_mode_override(InstallMode::Portable);
    let cat_220 = updater_220
        .list_releases(&cfg, Some(false))
        .await
        .expect("list for 2.2.0");
    let entry_201 = cat_220
        .releases
        .iter()
        .find(|r| r.version == "2.0.1")
        .unwrap()
        .clone();
    let entry_220 = cat_220
        .releases
        .iter()
        .find(|r| r.version == "2.2.0")
        .unwrap()
        .clone();
    let check_201 = entry_201.to_update_check_result("2.2.0");
    let check_220 = entry_220.to_update_check_result("2.2.0");

    // AutomaticUpgrade MUST STILL reject both rollback (2.0.1 < 2.2.0) and reinstall (2.2.0 == 2.2.0)
    assert!(
        updater_220
            .download_and_verify(&check_201, &cfg, tmp.path())
            .await
            .is_err(),
        "AutomaticUpgrade MUST refuse downgrade 2.0.1 < 2.2.0"
    );
    assert!(
        updater_220
            .download_release_with_intent(
                &check_220,
                &cfg,
                tmp.path(),
                UpdateIntent::AutomaticUpgrade,
                None,
            )
            .await
            .is_err(),
        "AutomaticUpgrade MUST refuse equal version 2.2.0 == 2.2.0"
    );

    // ExplicitVersionSwitch MUST reject tag mismatch
    assert!(
        updater_220
            .download_release_with_intent(
                &check_201,
                &cfg,
                tmp.path(),
                UpdateIntent::ExplicitVersionSwitch {
                    target_tag: "v2.0.0"
                },
                None,
            )
            .await
            .is_err(),
        "ExplicitVersionSwitch MUST reject mismatched target_tag"
    );

    // ExplicitVersionSwitch MUST fail closed on tampered SHA256SUMS, missing SHA-256,
    // conflicting SHA256SUMS, and off-origin redirects (leaving 0 B staged on failure!)
    let mut bad_sha_201 = check_201.clone();
    bad_sha_201
        .sha256_sums_asset
        .as_mut()
        .unwrap()
        .browser_download_url = format!("{base_url}/dl/v2.0.1/BADSUMS.txt");
    assert!(
        updater_220
            .download_release_with_intent(
                &bad_sha_201,
                &cfg,
                tmp.path(),
                UpdateIntent::ExplicitVersionSwitch {
                    target_tag: "v2.0.1"
                },
                None,
            )
            .await
            .is_err(),
        "ExplicitVersionSwitch MUST fail closed on tampered SHA-256"
    );

    let mut missing_sha_201 = check_201.clone();
    missing_sha_201.sha256_sums_asset = None;
    missing_sha_201
        .primary_asset
        .as_mut()
        .unwrap()
        .digest
        .clear();
    assert!(
        matches!(
            updater_220
                .download_release_with_intent(
                    &missing_sha_201,
                    &cfg,
                    tmp.path(),
                    UpdateIntent::ExplicitVersionSwitch {
                        target_tag: "v2.0.1"
                    },
                    None,
                )
                .await,
            Err(mhs_core::error::MhsError::InvalidChecksumSpec(_))
        ),
        "ExplicitVersionSwitch MUST fail closed when SHA-256 is missing"
    );

    let mut conflict_201 = check_201.clone();
    conflict_201.primary_asset.as_mut().unwrap().digest = format!("sha256:{v201_portable_sha}");
    conflict_201
        .sha256_sums_asset
        .as_mut()
        .unwrap()
        .browser_download_url = format!("{base_url}/dl/v2.0.1/CONFLICTSUMS.txt");
    assert!(
        matches!(
            updater_220
                .download_release_with_intent(
                    &conflict_201,
                    &cfg,
                    tmp.path(),
                    UpdateIntent::ExplicitVersionSwitch {
                        target_tag: "v2.0.1"
                    },
                    None,
                )
                .await,
            Err(mhs_core::error::MhsError::InvalidChecksumSpec(_))
        ),
        "ExplicitVersionSwitch MUST fail closed on conflicting SHA256SUMS"
    );

    let mut redir_201 = check_201.clone();
    redir_201.sha256_sums_asset = None;
    redir_201.primary_asset = Some(GitHubReleaseAsset {
        name: "MHS-Download-Manager-Portable-2.0.1-x64.exe".to_string(),
        size: v201_portable.len() as i64,
        browser_download_url: format!("{base_url}/dl/v2.0.1/redirect-evil"),
        content_type: String::new(),
        digest: format!("sha256:{v201_portable_sha}"),
    });
    assert!(
        updater_220
            .download_release_with_intent(
                &redir_201,
                &cfg,
                tmp.path(),
                UpdateIntent::ExplicitVersionSwitch {
                    target_tag: "v2.0.1"
                },
                None,
            )
            .await
            .is_err(),
        "ExplicitVersionSwitch MUST fail closed on off-origin redirect"
    );
    assert_eq!(
        measure_update_staging_bytes(&tmp.path().join("mdm.exe"), tmp.path()),
        0,
        "failed explicit downloads MUST leave 0 B behind in updates/"
    );

    // Plant a stale updates/stage_stale_old folder and verify ExplicitVersionSwitch purges it BEFORE staging!
    let stale_stage = tmp.path().join("updates").join("stage_stale_old");
    std::fs::create_dir_all(&stale_stage).unwrap();
    std::fs::write(stale_stage.join("dead.exe"), vec![0x41u8; 4096]).unwrap();

    // Explicit rollback to v2.0.1 succeeds with full SEC-10 pinning!
    let pinned_201 = updater_220
        .download_catalog_entry_with_intent(
            &entry_201,
            &cfg,
            tmp.path(),
            UpdateIntent::ExplicitVersionSwitch {
                target_tag: "v2.0.1",
            },
            None,
        )
        .await
        .expect("verified explicit rollback download");
    assert!(
        !stale_stage.exists(),
        "stale stage_* must be purged before new staging"
    );
    assert_eq!(pinned_201.expected_sha256(), v201_portable_sha);
    assert!(!pinned_201.is_handle_inheritable().unwrap());
    assert!(
        OpenOptions::new()
            .write(true)
            .open(pinned_201.path())
            .is_err()
    );
    drop(pinned_201);

    // Explicit reinstall of current v2.2.0 succeeds with full SEC-10 pinning!
    let pinned_220 = updater_220
        .download_catalog_entry_with_intent(
            &entry_220,
            &cfg,
            tmp.path(),
            UpdateIntent::ExplicitVersionSwitch {
                target_tag: "v2.2.0",
            },
            None,
        )
        .await
        .expect("verified explicit reinstall download");
    assert_eq!(pinned_220.expected_sha256(), v220_portable_sha);
    assert!(!pinned_220.is_handle_inheritable().unwrap());
    drop(pinned_220);

    srv.abort();
}

// ===========================================================================
// Suite 10: Atomic Portable In-Place Swap, Extension Swap, Failure Rollback &
//           Zero-Bloat Staging Cleanup (tidy_old_update_artifacts / measure)
// ===========================================================================

#[tokio::test]
async fn portable_in_place_swap_extension_rollback_and_zero_bloat_cleanup() {
    let old_exe_bytes = b"MZ\x90\x00ORIGINAL_V2_2_0_MDM_BINARY".to_vec();
    let new_exe_bytes = b"MZ\x90\x00ROLLBACK_V2_0_1_MDM_BINARY".to_vec();
    let new_exe_sha = sha256_hex(&new_exe_bytes);

    // Build a valid extension ZIP with single nested `extension/` root (verifies unwrap + swap!)
    let good_ext_zip = {
        let mut cur = std::io::Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut cur);
            zw.start_file("extension/manifest.json", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(br#"{"version":"2.0.1"}"#).unwrap();
            zw.start_file("extension/background.js", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"// v2.0.1 bg").unwrap();
            zw.finish().unwrap();
        }
        cur.into_inner()
    };
    let good_ext_sha = sha256_hex(&good_ext_zip);

    // Build an adversarial Zip-Slip extension ZIP
    let evil_ext_zip = {
        let mut cur = std::io::Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut cur);
            zw.start_file("../escaped_evil.txt", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"pwned").unwrap();
            zw.finish().unwrap();
        }
        cur.into_inner()
    };
    let evil_ext_sha = sha256_hex(&evil_ext_zip);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind swap mock");
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    let router = Router::new()
        .route(
            "/dl/portable.exe",
            get({
                let b = new_exe_bytes.clone();
                move || async move { b }
            }),
        )
        .route(
            "/dl/ext_good.zip",
            get({
                let b = good_ext_zip.clone();
                move || async move { b }
            }),
        )
        .route(
            "/dl/ext_evil.zip",
            get({
                let b = evil_ext_zip.clone();
                move || async move { b }
            }),
        );
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let cfg = AppConfig::default();
    let policy = make_test_policy(cfg.clone());
    let updater =
        AutoUpdater::with_test_config(policy, format!("{base_url}/unused"), &base_url, "2.2.0")
            .with_install_mode_override(InstallMode::Portable);

    let make_check =
        |ext_route: &str, ext_sha: &str, ext_len: usize| mhs_media::UpdateCheckResult {
            ok: true,
            update_available: false,
            current_version: "2.2.0".to_string(),
            latest_version: "2.0.1".to_string(),
            tag_name: "v2.0.1".to_string(),
            install_mode: InstallMode::Portable,
            primary_asset: Some(GitHubReleaseAsset {
                name: "MHS-Download-Manager-Portable-2.0.1-x64.exe".to_string(),
                size: new_exe_bytes.len() as i64,
                browser_download_url: format!("{base_url}/dl/portable.exe"),
                content_type: String::new(),
                digest: format!("sha256:{new_exe_sha}"),
            }),
            sha256_sums_asset: None,
            extension_zip_asset: Some(GitHubReleaseAsset {
                name: "MHS-Browser-Extension-2.0.1.zip".to_string(),
                size: ext_len as i64,
                browser_download_url: format!("{base_url}{ext_route}"),
                content_type: String::new(),
                digest: format!("sha256:{ext_sha}"),
            }),
            ..Default::default()
        };

    // 1. Happy path: Portable EXE + extension/ swap + immediate 0 B updates/ deletion!
    let tmp = TempDir::new().expect("tempdir");
    let portable_dir = tmp.path().join("portable");
    let data_dir = tmp.path().join("appdata");
    std::fs::create_dir_all(portable_dir.join("extension")).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();

    let current_exe = portable_dir.join("mdm.exe");
    std::fs::write(&current_exe, &old_exe_bytes).unwrap();
    std::fs::write(
        portable_dir.join("extension").join("manifest.json"),
        br#"{"version":"2.2.0"}"#,
    )
    .unwrap();
    std::fs::write(
        portable_dir.join("extension").join("v22_only.js"),
        b"// obsolete in 2.0.1",
    )
    .unwrap();

    let check_good = make_check("/dl/ext_good.zip", &good_ext_sha, good_ext_zip.len());
    let pinned = updater
        .download_release_with_intent(
            &check_good,
            &cfg,
            &data_dir,
            UpdateIntent::ExplicitVersionSwitch {
                target_tag: "v2.0.1",
            },
            None,
        )
        .await
        .expect("download portable + ext");
    let stage_dir = pinned.stage_dir().expect("stage_dir").to_path_buf();
    assert!(measure_update_staging_bytes(&current_exe, &data_dir) > 0);

    let swapped_path =
        apply_portable_in_place_swap(pinned, &current_exe, &stage_dir).expect("portable swap");
    assert_eq!(swapped_path, current_exe);
    assert_eq!(std::fs::read(&current_exe).unwrap(), new_exe_bytes);
    assert_eq!(
        std::fs::read(portable_dir.join("mdm.exe.old")).unwrap(),
        old_exe_bytes
    );
    assert_eq!(
        std::fs::read(portable_dir.join("extension").join("manifest.json")).unwrap(),
        br#"{"version":"2.0.1"}"#
    );
    assert!(
        portable_dir
            .join("extension")
            .join("background.js")
            .is_file()
    );
    assert!(!portable_dir.join("extension").join("v22_only.js").exists());
    assert!(!portable_dir.join("extension.old").exists());
    assert!(
        !stage_dir.exists(),
        "stage_dir MUST be deleted immediately before apply_portable_in_place_swap returns"
    );
    assert!(
        !data_dir.join("updates").exists(),
        "empty updates/ dir MUST be removed immediately (0 B footprint)"
    );

    // 2. tidy_old_update_artifacts cleans mdm.exe.old + stale files + extension.old + stage_* -> 0 B!
    std::fs::write(portable_dir.join("mdm.exe.shihab_new"), b"leftover_new").unwrap();
    std::fs::write(portable_dir.join("stale.tmp"), b"12345").unwrap();
    std::fs::write(portable_dir.join("stale.part"), b"67890").unwrap();
    std::fs::create_dir_all(portable_dir.join("extension.old")).unwrap();
    std::fs::write(portable_dir.join("extension.old").join("old.js"), b"abcdef").unwrap();
    let dead_stage = data_dir.join("updates").join("stage_aborted_999");
    std::fs::create_dir_all(&dead_stage).unwrap();
    std::fs::write(dead_stage.join("Setup.exe"), vec![0x55u8; 2048]).unwrap();
    std::fs::write(
        data_dir.join("updates").join("loose.download"),
        vec![0x66u8; 512],
    )
    .unwrap();

    let before_bytes = measure_update_staging_bytes(&current_exe, &data_dir);
    assert!(before_bytes >= old_exe_bytes.len() as u64 + 2048 + 512);

    let report = tidy_old_update_artifacts(&current_exe, &data_dir);
    assert!(
        report.errors.is_empty(),
        "unexpected cleanup errors: {:?}",
        report.errors
    );
    assert_eq!(report.bytes_reclaimed, before_bytes);
    assert!(report.files_removed >= 6);
    assert!(report.dirs_removed >= 3);
    assert_eq!(
        measure_update_staging_bytes(&current_exe, &data_dir),
        0,
        "after tidy_old_update_artifacts, staging footprint MUST be 0 B"
    );
    assert!(!data_dir.join("updates").exists());
    assert!(
        current_exe.is_file(),
        "active mdm.exe must never be removed"
    );

    // 3. purge_stale_update_staging skips locked active setup files cleanly without failing sibling cleanup
    let active_stage = data_dir.join("updates").join("stage_active_setup");
    let stale_sibling = data_dir.join("updates").join("stage_old_sibling");
    std::fs::create_dir_all(&active_stage).unwrap();
    std::fs::create_dir_all(&stale_sibling).unwrap();
    let locked_setup_path = active_stage.join("Setup-active.exe");
    std::fs::write(&locked_setup_path, b"LOCKED_SETUP").unwrap();
    std::fs::write(stale_sibling.join("stale.exe"), b"STALE_SIBLING_DATA").unwrap();
    let _active_lock = mhs_win32::open_pinned_read_only_no_inherit(&locked_setup_path).unwrap();

    let locked_report = purge_stale_update_staging(&data_dir);
    assert!(
        !stale_sibling.exists(),
        "unlocked sibling stage_* must be deleted"
    );
    assert!(
        locked_setup_path.exists(),
        "locked active setup must be skipped cleanly"
    );
    assert!(locked_report.bytes_reclaimed >= b"STALE_SIBLING_DATA".len() as u64);
    drop(_active_lock);
    let _ = purge_stale_update_staging(&data_dir);
    assert!(!data_dir.join("updates").exists());

    // 4. Zip-Slip extension archive fails closed BEFORE mutating mdm.exe or extension/
    let tmp_evil = TempDir::new().expect("tempdir evil");
    let p_evil = tmp_evil.path().join("portable");
    let d_evil = tmp_evil.path().join("appdata");
    std::fs::create_dir_all(p_evil.join("extension")).unwrap();
    let evil_exe = p_evil.join("mdm.exe");
    std::fs::write(&evil_exe, &old_exe_bytes).unwrap();
    std::fs::write(
        p_evil.join("extension").join("manifest.json"),
        br#"{"version":"2.2.0"}"#,
    )
    .unwrap();

    let check_evil = make_check("/dl/ext_evil.zip", &evil_ext_sha, evil_ext_zip.len());
    let pinned_evil = updater
        .download_release_with_intent(
            &check_evil,
            &cfg,
            &d_evil,
            UpdateIntent::ExplicitVersionSwitch {
                target_tag: "v2.0.1",
            },
            None,
        )
        .await
        .expect("download evil zip for extraction check");
    let evil_stage = pinned_evil.stage_dir().unwrap().to_path_buf();
    let evil_swap_err = apply_portable_in_place_swap(pinned_evil, &evil_exe, &evil_stage)
        .expect_err("zip-slip extension archive MUST fail closed");
    assert!(
        matches!(
            evil_swap_err,
            mhs_core::error::MhsError::PathUnsafe(_) | mhs_core::error::MhsError::ArchiveUnsafe(_)
        ),
        "expected PathUnsafe or ArchiveUnsafe for zip-slip archive, got: {evil_swap_err:?}"
    );
    assert_eq!(std::fs::read(&evil_exe).unwrap(), old_exe_bytes);
    assert!(!p_evil.join("escaped_evil.txt").exists());
    assert!(!p_evil.join("extension.shihab_new").exists());
    assert!(!p_evil.join("mdm.exe.shihab_new").exists());

    // 5. Mid-swap extension rename failure (locked file in extension/) MUST roll back mdm.exe to original bytes!
    let tmp_lock = TempDir::new().expect("tempdir lock");
    let p_lock = tmp_lock.path().join("portable");
    let d_lock = tmp_lock.path().join("appdata");
    std::fs::create_dir_all(p_lock.join("extension")).unwrap();
    let lock_exe = p_lock.join("mdm.exe");
    let locked_ext_file = p_lock.join("extension").join("manifest.json");
    std::fs::write(&lock_exe, &old_exe_bytes).unwrap();
    std::fs::write(&locked_ext_file, br#"{"version":"2.2.0"}"#).unwrap();
    let _ext_lock = mhs_win32::open_pinned_read_only_no_inherit(&locked_ext_file).unwrap();

    let pinned_lock = updater
        .download_release_with_intent(
            &check_good,
            &cfg,
            &d_lock,
            UpdateIntent::ExplicitVersionSwitch {
                target_tag: "v2.0.1",
            },
            None,
        )
        .await
        .expect("download for lock rollback test");
    let lock_stage = pinned_lock.stage_dir().unwrap().to_path_buf();
    let lock_err = apply_portable_in_place_swap(pinned_lock, &lock_exe, &lock_stage)
        .expect_err("locked extension/ dir rename failure must abort swap");
    assert!(matches!(lock_err, mhs_core::error::MhsError::Io(_)));
    assert_eq!(
        std::fs::read(&lock_exe).unwrap(),
        old_exe_bytes,
        "mdm.exe MUST be restored to original bytes when extension swap fails mid-commit"
    );
    assert_eq!(
        std::fs::read(&locked_ext_file).unwrap(),
        br#"{"version":"2.2.0"}"#
    );
    drop(_ext_lock);

    // 6. schedule_delete_tree_on_reboot safely rejects non-existent and empty paths
    assert!(!schedule_delete_tree_on_reboot(Path::new("")));
    assert!(!schedule_delete_tree_on_reboot(
        &tmp.path().join("does_not_exist_12345")
    ));

    srv.abort();
}

// ===========================================================================
// Suite 11: VersionHistoryFile Persistence (< 2 KB, Cap 10, ACL) &
//           Exact User Notification Policy (Rolled-Back 1x vs Latest 4-Day Gap)
// ===========================================================================

#[test]
fn version_history_persistence_acl_cap_and_exact_notification_policy() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path();

    // Missing or malformed version_history.json fails soft to default
    assert_eq!(
        load_version_history(data_dir),
        VersionHistoryFile::default()
    );
    std::fs::write(data_dir.join(VERSION_HISTORY_FILE_NAME), b"{malformed json").unwrap();
    assert_eq!(
        load_version_history(data_dir),
        VersionHistoryFile::default()
    );

    // Record 15 switches -> capped at MAX_VERSION_HISTORY_ENTRIES (10), < 2 KB, protected ACL
    let mut state = VersionHistoryFile::default();
    for i in 0..15u32 {
        let from = format!("2.0.{i}");
        let to = format!("2.0.{}", i + 1);
        state = record_version_switch(
            data_dir,
            &from,
            &to,
            VersionSwitchDirection::Upgrade,
            Some("2.0.15"),
        )
        .expect("record switch");
    }
    assert_eq!(state.entries.len(), MAX_VERSION_HISTORY_ENTRIES);
    assert_eq!(state.entries.first().unwrap().from_version, "2.0.5");
    assert_eq!(state.entries.last().unwrap().to_version, "2.0.15");

    let hist_path = data_dir.join(VERSION_HISTORY_FILE_NAME);
    let file_size = std::fs::metadata(&hist_path).unwrap().len();
    assert!(
        file_size < 2048,
        "version_history.json must stay strictly < 2 KB (got {file_size} bytes)"
    );
    #[cfg(windows)]
    {
        let dacl = inspect_file_dacl(&hist_path).expect("inspect version_history.json DACL");
        assert!(dacl.is_protected);
        assert_eq!(dacl.aces.len(), 2);
    }

    // previous_switch_version skips Reinstall entries and returns most recent distinct version
    let _ = record_version_switch(
        data_dir,
        "2.0.15",
        "2.0.15",
        VersionSwitchDirection::Reinstall,
        Some("2.0.15"),
    )
    .unwrap();
    let loaded = load_version_history(data_dir);
    assert_eq!(
        previous_switch_version(&loaded, "2.0.15").as_deref(),
        Some("2.0.14")
    );

    // -----------------------------------------------------------------------
    // Exact Policy Test A: ROLLED-BACK USER RULE
    // -----------------------------------------------------------------------
    assert_eq!(LATEST_USER_NOTIFICATION_GAP_SECS, 4 * 24 * 60 * 60);

    let rb_dir = tmp.path().join("rolled_back_user");
    let mut rb_state = record_version_switch(
        &rb_dir,
        "2.2.0",
        "2.0.1",
        VersionSwitchDirection::Rollback,
        Some("2.2.0"),
    )
    .expect("record rollback");
    assert!(rb_state.rolled_back_mode);
    assert_eq!(rb_state.rollback_baseline_version, "2.2.0");
    assert!(rb_state.rollback_notified_version.is_empty());
    assert_eq!(
        previous_switch_version(&rb_state, "2.0.1").as_deref(),
        Some("2.2.0")
    );

    let t0 = chrono::DateTime::parse_from_rfc3339("2026-12-25T12:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);

    // 1. Silenced for baseline (2.2.0) and versions below baseline (2.1.0)
    assert_eq!(
        evaluate_auto_update_notification(&mut rb_state, "2.0.1", "2.2.0", t0, false),
        UpdateNotificationDecision::Suppress
    );
    assert_eq!(
        evaluate_auto_update_notification(
            &mut rb_state,
            "2.0.1",
            "2.1.0",
            t0 + chrono::Duration::days(30),
            false
        ),
        UpdateNotificationDecision::Suppress
    );

    // 2. Manual check ALWAYS notifies when remote > current (even for baseline!)
    assert_eq!(
        evaluate_auto_update_notification(&mut rb_state, "2.0.1", "2.2.0", t0, true),
        UpdateNotificationDecision::Notify
    );

    // 3. Brand-new release 2.3.0 ships on GitHub -> notified EXACTLY ONE TIME!
    assert_eq!(
        evaluate_auto_update_notification(&mut rb_state, "2.0.1", "2.3.0", t0, false),
        UpdateNotificationDecision::Notify
    );
    assert_eq!(rb_state.rollback_notified_version, "2.3.0");
    assert_eq!(rb_state.last_notified_version, "2.3.0");
    assert_eq!(rb_state.last_update_notification_utc, t0.to_rfc3339());

    // 4. Subsequent automatic checks for same 2.3.0 (even 10 days later) -> ALWAYS Suppress!
    assert_eq!(
        evaluate_auto_update_notification(
            &mut rb_state,
            "2.0.1",
            "2.3.0",
            t0 + chrono::Duration::hours(6),
            false
        ),
        UpdateNotificationDecision::Suppress
    );
    assert_eq!(
        evaluate_auto_update_notification(
            &mut rb_state,
            "2.0.1",
            "2.3.0",
            t0 + chrono::Duration::days(10),
            false
        ),
        UpdateNotificationDecision::Suppress
    );

    // 5. Even newer release 2.4.0 ships -> notified ONCE again, then silenced on repeat check!
    let t_240 = t0 + chrono::Duration::days(12);
    assert_eq!(
        evaluate_auto_update_notification(&mut rb_state, "2.0.1", "2.4.0", t_240, false),
        UpdateNotificationDecision::Notify
    );
    assert_eq!(rb_state.rollback_notified_version, "2.4.0");
    assert_eq!(
        evaluate_auto_update_notification(
            &mut rb_state,
            "2.0.1",
            "2.4.0",
            t_240 + chrono::Duration::days(20),
            false
        ),
        UpdateNotificationDecision::Suppress
    );

    // 6. Partial upgrade (2.0.1 -> 2.1.0 < baseline 2.2.0) keeps rolled_back_mode = true;
    //    upgrading to >= baseline (2.2.0) clears rolled_back_mode = false!
    save_version_history(&rb_dir, &rb_state).unwrap();
    let partial_up = record_version_switch(
        &rb_dir,
        "2.0.1",
        "2.1.0",
        VersionSwitchDirection::Upgrade,
        Some("2.4.0"),
    )
    .unwrap();
    assert!(partial_up.rolled_back_mode);
    let caught_up = record_version_switch(
        &rb_dir,
        "2.1.0",
        "2.2.0",
        VersionSwitchDirection::Upgrade,
        Some("2.4.0"),
    )
    .unwrap();
    assert!(!caught_up.rolled_back_mode);

    // 7. When current >= remote, rolled_back_mode clears and decision is Suppress (auto & manual)
    let mut caught_state = VersionHistoryFile {
        rolled_back_mode: true,
        rollback_baseline_version: "2.2.0".to_string(),
        ..Default::default()
    };
    assert_eq!(
        evaluate_auto_update_notification(&mut caught_state, "2.3.0", "2.3.0", t0, false),
        UpdateNotificationDecision::Suppress
    );
    assert!(!caught_state.rolled_back_mode);

    let mut caught_manual = VersionHistoryFile {
        rolled_back_mode: true,
        rollback_baseline_version: "2.2.0".to_string(),
        ..Default::default()
    };
    assert_eq!(
        evaluate_auto_update_notification(&mut caught_manual, "2.3.0", "2.3.0", t0, true),
        UpdateNotificationDecision::Suppress
    );
    assert!(!caught_manual.rolled_back_mode);

    // -----------------------------------------------------------------------
    // Exact Policy Test B: LATEST-TRACK USER 4-DAY GAP RULE
    // -----------------------------------------------------------------------
    let mut latest_state = VersionHistoryFile::default();
    assert!(!latest_state.rolled_back_mode);

    // Day 0: first detection -> Notify!
    assert_eq!(
        evaluate_auto_update_notification(&mut latest_state, "2.2.0", "2.3.0", t0, false),
        UpdateNotificationDecision::Notify
    );
    assert_eq!(latest_state.last_update_notification_utc, t0.to_rfc3339());
    assert_eq!(latest_state.last_notified_version, "2.3.0");

    // Day 1, Day 2, Day 3 (and 3d 23h 59m 59s) -> Suppress!
    assert_eq!(
        evaluate_auto_update_notification(
            &mut latest_state,
            "2.2.0",
            "2.3.0",
            t0 + chrono::Duration::days(1),
            false
        ),
        UpdateNotificationDecision::Suppress
    );
    assert_eq!(
        evaluate_auto_update_notification(
            &mut latest_state,
            "2.2.0",
            "2.3.0",
            t0 + chrono::Duration::days(2),
            false
        ),
        UpdateNotificationDecision::Suppress
    );
    assert_eq!(
        evaluate_auto_update_notification(
            &mut latest_state,
            "2.2.0",
            "2.3.0",
            t0 + chrono::Duration::seconds(LATEST_USER_NOTIFICATION_GAP_SECS - 1),
            false
        ),
        UpdateNotificationDecision::Suppress
    );

    // Manual check during the 4-day gap ALWAYS notifies!
    assert_eq!(
        evaluate_auto_update_notification(
            &mut latest_state,
            "2.2.0",
            "2.3.0",
            t0 + chrono::Duration::days(2),
            true
        ),
        UpdateNotificationDecision::Notify
    );

    // Exactly 4 days later (>= LATEST_USER_NOTIFICATION_GAP_SECS) -> Notify again!
    let t_day4 = t0 + chrono::Duration::seconds(LATEST_USER_NOTIFICATION_GAP_SECS);
    assert_eq!(
        evaluate_auto_update_notification(&mut latest_state, "2.2.0", "2.3.0", t_day4, false),
        UpdateNotificationDecision::Notify
    );
    assert_eq!(
        latest_state.last_update_notification_utc,
        t_day4.to_rfc3339()
    );

    // Day 5 (1 day after Day 4 notification) -> Suppress!
    assert_eq!(
        evaluate_auto_update_notification(
            &mut latest_state,
            "2.2.0",
            "2.3.0",
            t_day4 + chrono::Duration::days(1),
            false
        ),
        UpdateNotificationDecision::Suppress
    );
}
