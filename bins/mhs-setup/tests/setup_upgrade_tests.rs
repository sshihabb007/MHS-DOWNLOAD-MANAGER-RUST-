use std::ffi::OsString;
use std::io::{Cursor, Write};
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

use mhs_setup::install_ops::{
    INSTALL_MANIFEST_FILE_NAME, INSTALL_MANIFEST_SCHEMA_VERSION, InstallManifest, SetupOptions,
    URL_INFO_ABOUT, cleanup_stale_update_staging_dirs, collect_json_string_array,
    compute_chromium_unpacked_ext_id, escape_json_literal, extract_payload_zip_safely,
    install_from_payload_zip_reader_with_data_dir, is_owned_uninstall_dir_with_locations,
    is_safe_install_dir, normalize_manifest_relative_path, parse_install_manifest_json,
    parse_setup_args, read_install_manifest, read_pinned_bounded_bytes,
    sync_installer_startup_config_flag, sync_startup_config_if_allowed,
    validate_and_cleanup_uninstall_fallback_dir, write_native_host_manifests,
};
use zip::CompressionMethod;
use zip::write::SimpleFileOptions;

static JUNCTION_GATE: Mutex<()> = Mutex::new(());

fn create_junction(link_path: &Path, target_path: &Path) {
    let output = {
        let _gate = JUNCTION_GATE.lock().unwrap_or_else(|e| e.into_inner());
        Command::new("cmd.exe")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(link_path)
            .arg(target_path)
            .output()
            .expect("spawn cmd.exe mklink /J")
    };
    assert!(
        output.status.success(),
        "mklink /J failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn build_zip_bytes<'a>(
    entries: impl IntoIterator<Item = (&'a str, &'a [u8], Option<u32>, bool)>,
) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut cursor);
        for (name, data, ext_attrs, is_symlink) in entries {
            let mut opts =
                SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            if let Some(attrs) = ext_attrs {
                opts = opts.unix_permissions(attrs >> 16);
            }
            if is_symlink {
                writer
                    .add_symlink(name, "C:\\Windows\\System32\\evil.dll", opts)
                    .expect("add_symlink");
            } else if name.ends_with('/') {
                writer.add_directory(name, opts).expect("add_directory");
            } else {
                writer.start_file(name, opts).expect("start_file");
                writer.write_all(data).expect("write_all");
            }
        }
        writer.finish().expect("finish zip");
    }
    cursor.into_inner()
}

fn build_zip_with_raw_win_attrs(name: &str, data: &[u8], win_attrs: u32) -> Vec<u8> {
    build_zip_with_raw_cdh_attrs(name, data, 0, win_attrs)
}

fn build_zip_with_raw_cdh_attrs(
    name: &str,
    data: &[u8],
    version_made_by_os: u8,
    ext_attrs: u32,
) -> Vec<u8> {
    // Build a valid minimal ZIP archive and patch central-directory OS + external file attributes.
    let mut raw = build_zip_bytes([(name, data, None, false)]);
    let pos = raw
        .windows(4)
        .position(|w| w == b"PK\x01\x02")
        .expect("CDH signature");
    raw[pos + 5] = version_made_by_os;
    raw[pos + 38..pos + 42].copy_from_slice(&ext_attrs.to_le_bytes());
    raw
}

#[test]
fn cli_flags_parse_with_v124_parity_and_reject_invalid_values() {
    let full_args: Vec<OsString> = vec![
        "Setup.exe",
        "--shihab-silent",
        "--shihab-no-registry",
        "--shihab-install-dir",
        r"D:\Apps\MHS Download Manager",
        "--shihab-auto-install",
        "--shihab-update-mode",
        "--shihab-wait-pid",
        "4242",
        "--shihab-relaunch",
        "--shihab-updated-from",
        "1.2.4",
        "--shihab-elevated-worker",
        "--shihab-uninstall",
        "--mehedi-no-desktop-shortcut",
        "--mehedi-no-start-menu",
        "--mehedi-no-startup",
        "--mehedi-no-browser-host",
        "--mehedi-no-torrent-assoc",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();

    let parsed = parse_setup_args(&full_args).expect("parse full v1.2.4+v2.0.0 flag set");
    assert_ne!(parsed, SetupOptions::default());
    assert!(parsed.silent);
    assert!(parsed.no_registry);
    assert_eq!(
        parsed.install_dir.as_deref(),
        Some(Path::new(r"D:\Apps\MHS Download Manager"))
    );
    assert!(parsed.auto_install);
    assert!(parsed.update_mode);
    assert_eq!(parsed.wait_pid, Some(4242));
    assert!(parsed.relaunch);
    assert_eq!(parsed.updated_from.as_deref(), Some("1.2.4"));
    assert!(parsed.elevated_worker);
    assert!(parsed.uninstall_mode);
    assert!(!parsed.desktop_shortcut);
    assert!(!parsed.start_menu);
    assert!(!parsed.startup);
    assert!(!parsed.browser_host);
    assert!(!parsed.torrent_assoc);

    // Case-insensitive `/S`, `/D`, and legacy v1.2.4 `--mehedi-no-*` aliases
    let legacy_args: Vec<OsString> = vec![
        "Setup.exe",
        "/s",
        "/d",
        r"C:\Tools\MDM",
        "--mehedi-no-desktop",
        "--mehedi-no-startmenu",
        "--mehedi-no-nativehost",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    let parsed_legacy = parse_setup_args(&legacy_args).expect("parse /s /d and v1.2.4 aliases");
    assert!(parsed_legacy.silent);
    assert_eq!(
        parsed_legacy.install_dir.as_deref(),
        Some(Path::new(r"C:\Tools\MDM"))
    );
    assert!(!parsed_legacy.desktop_shortcut);
    assert!(!parsed_legacy.start_menu);
    assert!(parsed_legacy.startup);
    assert!(!parsed_legacy.browser_host);
    assert!(parsed_legacy.torrent_assoc);

    // Missing/invalid option values must fail cleanly
    for bad in [
        vec!["Setup.exe", "--shihab-install-dir"],
        vec!["Setup.exe", "/D", "   "],
        vec!["Setup.exe", "--shihab-wait-pid"],
        vec!["Setup.exe", "--shihab-wait-pid", "0"],
        vec!["Setup.exe", "--shihab-wait-pid", "notapid"],
        vec!["Setup.exe", "--shihab-updated-from"],
    ] {
        let os_bad: Vec<OsString> = bad.into_iter().map(OsString::from).collect();
        assert!(parse_setup_args(&os_bad).is_err(), "expected error");
    }
}

#[test]
fn native_messaging_manifests_preserve_allowed_origins_and_merge_unpacked_id() {
    // 1. Verify exact v1.2.4 golden Chromium extension ID computation
    assert_eq!(
        compute_chromium_unpacked_ext_id(Path::new(
            r"C:\Program Files (x86)\MHS Download Manager\extension"
        )),
        "ocdoljgldlhgnpabnbpbahhojeolaenp"
    );
    assert_eq!(
        compute_chromium_unpacked_ext_id(Path::new(r"c:\users\alice\mdm\extension\")),
        "dcjkehgmjadjnlganbdlbiblnimeinle"
    );
    assert_eq!(
        compute_chromium_unpacked_ext_id(Path::new(
            r"\\?\C:\Program Files (x86)\MHS Download Manager\extension"
        )),
        "ocdoljgldlhgnpabnbpbahhojeolaenp"
    );

    let tmp = tempfile::tempdir().unwrap();
    let install_dir = tmp.path().join("MHS Download Manager");
    let ext_dir = install_dir.join("extension");
    let manifest_dir = tmp.path().join("manifests");
    let legacy_dir = tmp.path().join("legacy_appdata");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::create_dir_all(&manifest_dir).unwrap();
    std::fs::create_dir_all(&legacy_dir).unwrap();

    // Seed pre-existing v1.2.4 Chromium & Firefox manifests with user-pinned origins/extensions
    let pinned_chrome_1 = "chrome-extension://abcdefghijklmnopabcdefghijklmnop/";
    let pinned_chrome_2 = "chrome-extension://ponmlkjihgfedcbaponmlkjihgfedcba/";
    let pre_chrome = format!(
        "{{\r\n  \"name\": \"com.shihab.mehedi.idm\",\r\n  \"path\": \"C:\\\\old\\\\launcher.cmd\",\r\n  \"type\": \"stdio\",\r\n  \"allowed_origins\": [\r\n    \"{pinned_chrome_1}\"\r\n  ]\r\n}}\r\n"
    );
    std::fs::write(manifest_dir.join("com.shihab.mehedi.idm.json"), pre_chrome).unwrap();

    let legacy_chrome = format!("{{\r\n  \"allowed_origins\": [\"{pinned_chrome_2}\"]\r\n}}");
    std::fs::write(legacy_dir.join("com.shihab.mehedi.idm.json"), legacy_chrome).unwrap();

    let pre_firefox = "{\r\n  \"name\": \"com.shihab.mehedi.idm\",\r\n  \"allowed_extensions\": [\r\n    \"idm@shihab.mehedi\",\r\n    \"custom-pin@shihab.mehedi\"\r\n  ],\r\n  \"allowed_origins\": [\r\n    \"chrome-extension://bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/\"\r\n  ]\r\n}\r\n";
    std::fs::write(
        manifest_dir.join("com.shihab.mehedi.idm.firefox.json"),
        pre_firefox,
    )
    .unwrap();

    let exe_path = install_dir.join("mdm.exe");
    write_native_host_manifests(&manifest_dir, Some(&legacy_dir), &exe_path, &ext_dir)
        .expect("write_native_host_manifests");

    let ext_dir_long =
        mhs_win32::get_long_path_no_verbatim(&ext_dir).unwrap_or_else(|_| ext_dir.clone());
    let expected_ext_id = compute_chromium_unpacked_ext_id(&ext_dir_long);
    let expected_new_origin = format!("chrome-extension://{expected_ext_id}/");

    let updated_chrome =
        std::fs::read_to_string(manifest_dir.join("com.shihab.mehedi.idm.json")).unwrap();
    assert!(
        updated_chrome.contains(&expected_new_origin),
        "new unpacked extension ID must be added: {updated_chrome}"
    );
    assert!(
        updated_chrome.contains(pinned_chrome_1),
        "existing manifest allowed_origins must be preserved: {updated_chrome}"
    );
    assert!(
        updated_chrome.contains(pinned_chrome_2),
        "legacy AppData allowed_origins must be merged: {updated_chrome}"
    );
    assert!(
        updated_chrome.contains("shihab_native_host_launcher.cmd"),
        "manifest path must point to launcher cmd: {updated_chrome}"
    );

    let launcher_cmd =
        std::fs::read_to_string(manifest_dir.join("shihab_native_host_launcher.cmd")).unwrap();
    assert!(launcher_cmd.contains("--shihab-native-messaging-host"));

    let updated_firefox =
        std::fs::read_to_string(manifest_dir.join("com.shihab.mehedi.idm.firefox.json")).unwrap();
    assert!(updated_firefox.contains("idm@shihab.mehedi"));
    assert!(
        updated_firefox.contains("custom-pin@shihab.mehedi"),
        "existing Firefox allowed_extensions must be preserved: {updated_firefox}"
    );
    assert!(
        updated_firefox.contains("chrome-extension://bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/"),
        "existing allowed_origins in Firefox manifest must be preserved if present: {updated_firefox}"
    );
}

#[test]
fn simulated_v124_to_v200_upgrade_preserves_user_data_and_part_files() {
    let tmp = tempfile::tempdir().unwrap();
    let install_dir = tmp.path().join("MHS Download Manager");
    let ext_dir = install_dir.join("extension");
    let data_dir = tmp.path().join("LocalAppData").join("ShihabMehediIDM");
    let downloads_dir = tmp.path().join("Downloads");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&downloads_dir).unwrap();

    // Seed v1.2.4 installed files
    std::fs::write(install_dir.join("mdm.exe"), b"OLD-V124-MDM").unwrap();
    std::fs::write(install_dir.join("Uninstall.exe"), b"OLD-V124-UNINSTALL").unwrap();
    std::fs::write(ext_dir.join("manifest.json"), b"{\"version\":\"1.2.4\"}").unwrap();

    // Seed v1.2.4 user state & active download partial file
    let cfg_bytes = br#"{"MehediLocalBridgePort":45779,"ShihabLaunchOnStartup":true}"#.to_vec();
    let dl_bytes = br#"{"ShihabItems":[{"ShihabId":"dl-1","ShihabTotalBytes":1048576}]}"#.to_vec();
    let token_bytes = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_vec();
    let vault_key_bytes = vec![0xA5u8; 32];
    let part_bytes = vec![0x5Au8; 65536];

    std::fs::write(data_dir.join("shihab_config.json"), &cfg_bytes).unwrap();
    std::fs::write(data_dir.join("mehedi_downloads.json"), &dl_bytes).unwrap();
    std::fs::write(data_dir.join("bridge.token"), &token_bytes).unwrap();
    std::fs::write(data_dir.join("vault.key"), &vault_key_bytes).unwrap();
    std::fs::write(downloads_dir.join("ubuntu.iso.mhs.part"), &part_bytes).unwrap();

    // Build v2.0.0 payload ZIP
    let v2_mdm = b"MZ-RUST-V200-MDM-BINARY";
    let v2_uninst = b"MZ-RUST-V200-UNINSTALL";
    let v2_manifest = br#"{"manifest_version":3,"version":"1.2.4"}"#;
    let v2_content = b"// content";
    let v2_hook = b"// hook";
    let v2_bg = b"// bg";
    let v2_popup = b"<html></html>";
    let v2_readme = b"# MHS Download Manager 2.0.0";
    let v2_license = b"MIT License";

    let zip_bytes = build_zip_bytes([
        ("mdm.exe", v2_mdm.as_slice(), None, false),
        ("Uninstall.exe", v2_uninst.as_slice(), None, false),
        (
            "extension/manifest.json",
            v2_manifest.as_slice(),
            None,
            false,
        ),
        (
            "extension/mehedi_content.js",
            v2_content.as_slice(),
            None,
            false,
        ),
        (
            "extension/mehedi_page_hook.js",
            v2_hook.as_slice(),
            None,
            false,
        ),
        (
            "extension/shihab_background.js",
            v2_bg.as_slice(),
            None,
            false,
        ),
        (
            "extension/shihab_popup.html",
            v2_popup.as_slice(),
            None,
            false,
        ),
        ("README.md", v2_readme.as_slice(), None, false),
        ("LICENSE", v2_license.as_slice(), None, false),
    ]);

    let opts = SetupOptions {
        silent: true,
        no_registry: true,
        install_dir: Some(install_dir.clone()),
        update_mode: true,
        updated_from: Some("1.2.4".to_string()),
        ..SetupOptions::default()
    };

    let outcome = install_from_payload_zip_reader_with_data_dir(
        Cursor::new(zip_bytes),
        &install_dir,
        &opts,
        Some(&data_dir),
        &mut |_, _| {},
    )
    .expect("v1.2.4 -> v2.0.0 in-place upgrade");
    assert!(outcome.extracted_bytes > 0);

    // Verify upgraded payload files
    assert_eq!(std::fs::read(install_dir.join("mdm.exe")).unwrap(), v2_mdm);
    assert_eq!(
        std::fs::read(install_dir.join("Uninstall.exe")).unwrap(),
        v2_uninst
    );
    assert_eq!(
        std::fs::read(ext_dir.join("manifest.json")).unwrap(),
        v2_manifest
    );
    assert_eq!(
        std::fs::read(install_dir.join("README.md")).unwrap(),
        v2_readme
    );
    assert_eq!(
        std::fs::read(install_dir.join("LICENSE")).unwrap(),
        v2_license
    );

    // Verify ALL user data & .mhs.part files remain 100% untouched byte-for-byte
    assert_eq!(
        std::fs::read(data_dir.join("shihab_config.json")).unwrap(),
        cfg_bytes
    );
    assert_eq!(
        std::fs::read(data_dir.join("mehedi_downloads.json")).unwrap(),
        dl_bytes
    );
    assert_eq!(
        std::fs::read(data_dir.join("bridge.token")).unwrap(),
        token_bytes
    );
    assert_eq!(
        std::fs::read(data_dir.join("vault.key")).unwrap(),
        vault_key_bytes
    );
    assert_eq!(
        std::fs::read(downloads_dir.join("ubuntu.iso.mhs.part")).unwrap(),
        part_bytes
    );
}

#[test]
fn rejects_zip_slip_ads_reserved_names_symlinks_reparse_and_junctions_fail_closed() {
    let tmp = tempfile::tempdir().unwrap();

    // 1. Zip-Slip (with an earlier benign entry that must NOT be committed if later entry is evil)
    let dest_slip = tmp.path().join("dest_slip");
    let slip_zip = build_zip_bytes([
        ("good.txt", b"should-not-persist".as_slice(), None, false),
        ("../../evil.dll", b"pwned".as_slice(), None, false),
    ]);
    assert!(
        extract_payload_zip_safely(Cursor::new(slip_zip), &dest_slip, &mut |_, _, _| {}).is_err(),
        "Zip-Slip must fail closed"
    );
    assert!(!tmp.path().join("evil.dll").exists());
    assert!(!dest_slip.join("good.txt").exists());

    // 2. Alternate Data Stream (`:`)
    let dest_ads = tmp.path().join("dest_ads");
    let ads_zip = build_zip_bytes([("foo:bar", b"ads".as_slice(), None, false)]);
    assert!(
        extract_payload_zip_safely(Cursor::new(ads_zip), &dest_ads, &mut |_, _, _| {}).is_err(),
        "NTFS ADS entry must fail closed"
    );

    // 3. Windows reserved device name (`COM¹.txt`)
    let dest_res = tmp.path().join("dest_reserved");
    let res_zip = build_zip_bytes([("COM\u{00B9}.txt", b"device".as_slice(), None, false)]);
    assert!(
        extract_payload_zip_safely(Cursor::new(res_zip), &dest_res, &mut |_, _, _| {}).is_err(),
        "COM¹.txt reserved device name must fail closed"
    );

    // 4. Unix symlink (`0xA000`)
    let dest_sym = tmp.path().join("dest_symlink");
    let sym_zip = build_zip_bytes([("extension/link", b"".as_slice(), None, true)]);
    assert!(
        extract_payload_zip_safely(Cursor::new(sym_zip), &dest_sym, &mut |_, _, _| {}).is_err(),
        "Unix symlink 0xA000 must fail closed"
    );

    // 5. Windows reparse point (`0x0400`)
    let dest_rep = tmp.path().join("dest_win_reparse");
    let rep_zip = build_zip_with_raw_win_attrs("extension/reparse.txt", b"rep", 0x0400);
    assert!(
        extract_payload_zip_safely(Cursor::new(rep_zip), &dest_rep, &mut |_, _, _| {}).is_err(),
        "Windows reparse point 0x0400 must fail closed"
    );

    // 5b. Combined Unix regular mode (`0x8000` / `0x81A4 << 16`) + Windows reparse (`0x0400`)
    let dest_combo_rep = tmp.path().join("dest_combo_reparse");
    let combo_zip = build_zip_with_raw_cdh_attrs(
        "extension/combo_reparse.txt",
        b"rep",
        3,
        (0x81A4_u32 << 16) | 0x0400,
    );
    assert!(
        extract_payload_zip_safely(Cursor::new(combo_zip), &dest_combo_rep, &mut |_, _, _| {})
            .is_err(),
        "Combined unix_type=0x8000 + Windows 0x0400 reparse point must fail closed"
    );
    assert!(!dest_combo_rep.join("extension").exists());

    // 6. Rooted/drive path
    let dest_root = tmp.path().join("dest_rooted");
    let root_zip =
        build_zip_bytes([("/Windows/System32/evil.dll", b"bad".as_slice(), None, false)]);
    assert!(
        extract_payload_zip_safely(Cursor::new(root_zip), &dest_root, &mut |_, _, _| {}).is_err(),
        "Rooted path must fail closed"
    );

    // 7. Zip-bomb (> 200:1 ratio above 10 MiB)
    let dest_bomb = tmp.path().join("dest_bomb");
    let zeros = vec![0u8; 12 * 1024 * 1024];
    let bomb_zip = build_zip_bytes([("bomb.bin", zeros.as_slice(), None, false)]);
    assert!(
        extract_payload_zip_safely(Cursor::new(bomb_zip), &dest_bomb, &mut |_, _, _| {}).is_err(),
        "Zip-bomb (> 200:1 above 10 MiB) must fail closed"
    );
    assert!(!dest_bomb.join("bomb.bin").exists());

    // 8. NTFS junction destination must be refused
    let real_target = tmp.path().join("real_target");
    std::fs::create_dir_all(&real_target).unwrap();
    let junc_dest = tmp.path().join("junction_install_dir");
    create_junction(&junc_dest, &real_target);
    assert!(!is_safe_install_dir(&junc_dest));
    let ok_zip = build_zip_bytes([("mdm.exe", b"MZ".as_slice(), None, false)]);
    assert!(
        extract_payload_zip_safely(Cursor::new(ok_zip), &junc_dest, &mut |_, _, _| {}).is_err(),
        "NTFS junction destination must fail closed"
    );
    assert!(!real_target.join("mdm.exe").exists());
}

#[test]
fn preserves_existing_shihab_config_on_upgrade_or_silent_and_rejects_oversize_read() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("DataDir");
    std::fs::create_dir_all(&data_dir).unwrap();

    // 1. Existing `shihab_config.json` with ShihabLaunchOnStartup = false MUST survive
    //    both update_mode and silent installs untouched.
    let cfg_path = data_dir.join("shihab_config.json");
    let initial_cfg = br#"{"MehediLocalBridgePort":45779,"ShihabLaunchOnStartup":false}"#;
    std::fs::write(&cfg_path, initial_cfg).unwrap();

    let update_opts = SetupOptions {
        silent: true,
        update_mode: true,
        startup: true,
        ..SetupOptions::default()
    };
    sync_startup_config_if_allowed(Some(&data_dir), &update_opts, true);
    assert_eq!(std::fs::read(&cfg_path).unwrap(), initial_cfg);

    let silent_fresh_opts = SetupOptions {
        silent: true,
        update_mode: false,
        startup: true,
        ..SetupOptions::default()
    };
    sync_startup_config_if_allowed(Some(&data_dir), &silent_fresh_opts, false);
    assert_eq!(
        std::fs::read(&cfg_path).unwrap(),
        initial_cfg,
        "silent install must NOT mutate pre-existing shihab_config.json"
    );

    let untoggled_wizard_opts = SetupOptions {
        silent: false,
        update_mode: false,
        startup: true,
        interactive_startup_toggled: false,
        ..SetupOptions::default()
    };
    sync_startup_config_if_allowed(Some(&data_dir), &untoggled_wizard_opts, false);
    assert_eq!(std::fs::read(&cfg_path).unwrap(), initial_cfg);

    // Explicit interactive fresh-install user toggle SHOULD update the flag cleanly.
    let toggled_wizard_opts = SetupOptions {
        silent: false,
        update_mode: false,
        startup: true,
        interactive_startup_toggled: true,
        ..SetupOptions::default()
    };
    sync_startup_config_if_allowed(Some(&data_dir), &toggled_wizard_opts, false);
    assert_eq!(
        std::fs::read(&cfg_path).unwrap(),
        br#"{"MehediLocalBridgePort":45779,"ShihabLaunchOnStartup":true}"#
    );

    // 2. Also verify silent install via `install_from_payload_zip_reader_with_data_dir` leaves
    //    existing config with `ShihabLaunchOnStartup: false` untouched.
    let install_dir = tmp.path().join("MHS Download Manager");
    std::fs::write(&cfg_path, initial_cfg).unwrap();
    let v2_zip = build_zip_bytes([
        ("mdm.exe", b"MZ-MDM".as_slice(), None, false),
        ("Uninstall.exe", b"MZ-UNINST".as_slice(), None, false),
        ("extension/manifest.json", b"{}".as_slice(), None, false),
        (
            "extension/mehedi_content.js",
            b"// c".as_slice(),
            None,
            false,
        ),
        (
            "extension/mehedi_page_hook.js",
            b"// h".as_slice(),
            None,
            false,
        ),
        (
            "extension/shihab_background.js",
            b"// b".as_slice(),
            None,
            false,
        ),
        (
            "extension/shihab_popup.html",
            b"<html></html>".as_slice(),
            None,
            false,
        ),
    ]);
    let silent_no_reg = SetupOptions {
        silent: true,
        no_registry: true,
        startup: true,
        ..SetupOptions::default()
    };
    install_from_payload_zip_reader_with_data_dir(
        Cursor::new(v2_zip),
        &install_dir,
        &silent_no_reg,
        Some(&data_dir),
        &mut |_, _| {},
    )
    .expect("silent install with data_dir override");
    assert_eq!(std::fs::read(&cfg_path).unwrap(), initial_cfg);

    // 3. `read_pinned_bounded_bytes` MUST return `None` when file > max_bytes (zero silent truncation)
    let cap = 512 * 1024usize;
    let exact_file = tmp.path().join("exact_512k.bin");
    std::fs::write(&exact_file, vec![b'x'; cap]).unwrap();
    assert_eq!(
        read_pinned_bounded_bytes(&exact_file, cap).map(|v| v.len()),
        Some(cap)
    );

    let oversize_file = tmp.path().join("oversize_512k_plus_1.bin");
    let mut over_bytes = br#"{"ShihabLaunchOnStartup":false,"pad":""#.to_vec();
    over_bytes.resize(cap + 1, b'y');
    std::fs::write(&oversize_file, &over_bytes).unwrap();
    assert_eq!(read_pinned_bounded_bytes(&oversize_file, cap), None);

    // And `sync_installer_startup_config_flag` must leave a > 512 KiB `shihab_config.json` intact.
    std::fs::write(&cfg_path, &over_bytes).unwrap();
    sync_installer_startup_config_flag(&data_dir, true);
    assert_eq!(std::fs::read(&cfg_path).unwrap().len(), cap + 1);
}

#[test]
fn native_host_manifest_json_escapes_unicode_tabs_quotes_and_controls_roundtrip_rfc8259() {
    assert_eq!(
        escape_json_literal("a\x08b\x0cc\nd\re\tf\x01g\x7fh\\i\"j"),
        r#"a\bb\fc\nd\re\tf\u0001g\u007fh\\i\"j"#
    );

    let tmp = tempfile::tempdir().unwrap();
    let install_dir = tmp.path().join("MHS Download Manager");
    let ext_dir = install_dir.join("extension");
    let manifest_dir = tmp.path().join("manifests");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::create_dir_all(&manifest_dir).unwrap();

    // Direct RFC 8259 JSON parser roundtrip for unicode escapes, tabs, quotes, and UTF-16 surrogates.
    let raw_json_sample = concat!(
        "{\r\n",
        "  \"sample\": [\r\n",
        "    \"custom-origin-\\u0041\\t-\\\"quoted\\\"/\",\r\n",
        "    \"emoji-\\uD83D\\uDE00-origin/\"\r\n",
        "  ]\r\n",
        "}\r\n"
    );
    let sample_path = tmp.path().join("sample_rfc8259.json");
    std::fs::write(&sample_path, raw_json_sample).unwrap();
    let parsed_sample = collect_json_string_array(&sample_path, "sample");
    assert_eq!(
        parsed_sample,
        vec![
            "custom-origin-A\t-\"quoted\"/".to_string(),
            "emoji-\u{1F600}-origin/".to_string(),
        ]
    );

    // Seed existing manifest containing a valid \u0041-encoded 32-char [a-p] Chrome extension ID
    // alongside non-Chrome, wildcard, and control-injected entries that AUD-P2-13 MUST reject.
    let pre_chrome = concat!(
        "{\r\n",
        "  \"name\": \"com.shihab.mehedi.idm\",\r\n",
        "  \"allowed_origins\": [\r\n",
        "    \"chrome-extension://\\u0041bcdefghijklmnopabcdefghijklmnop/\",\r\n",
        "    \"custom-origin-\\u0041\\t-\\\"quoted\\\"/\",\r\n",
        "    \"emoji-\\uD83D\\uDE00-origin/\",\r\n",
        "    \"chrome-extension://*/\",\r\n",
        "    \"chrome-extension://zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz/\",\r\n",
        "    \"https://evil.example/\",\r\n",
        "    \"bad-ctrl-\\u0007-origin/\",\r\n",
        "    \"bad-bs-\\b-origin/\"\r\n",
        "  ]\r\n",
        "}\r\n"
    );
    let chrome_manifest = manifest_dir.join("com.shihab.mehedi.idm.json");
    std::fs::write(&chrome_manifest, pre_chrome).unwrap();

    let pre_firefox = concat!(
        "{\r\n",
        "  \"name\": \"com.shihab.mehedi.idm\",\r\n",
        "  \"allowed_extensions\": [\r\n",
        "    \"custom-addon@example.org\",\r\n",
        "    \"{12345678-1234-1234-1234-123456789abc}\",\r\n",
        "    \"*\",\r\n",
        "    \"bad addon with spaces\",\r\n",
        "    \"evil\\u0007@example.org\"\r\n",
        "  ],\r\n",
        "  \"allowed_origins\": [\r\n",
        "    \"chrome-extension://ponmlkjihgfedcbaponmlkjihgfedcba/\",\r\n",
        "    \"https://untrusted.example/\"\r\n",
        "  ]\r\n",
        "}\r\n"
    );
    let firefox_manifest = manifest_dir.join("com.shihab.mehedi.idm.firefox.json");
    std::fs::write(&firefox_manifest, pre_firefox).unwrap();

    let exe_path = install_dir.join("mdm.exe");
    write_native_host_manifests(&manifest_dir, None, &exe_path, &ext_dir)
        .expect("write_native_host_manifests");

    let out_text = std::fs::read_to_string(&chrome_manifest).unwrap();
    assert!(
        !out_text
            .chars()
            .any(|c| (c as u32) < 0x20 && c != '\r' && c != '\n'),
        "RFC 8259 forbids unescaped control characters inside JSON output: {out_text:?}"
    );
    assert!(!out_text.contains("custom-origin"));
    assert!(!out_text.contains("emoji-"));
    assert!(!out_text.contains("chrome-extension://*/"));
    assert!(!out_text.contains("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"));
    assert!(!out_text.contains("evil.example"));
    assert!(!out_text.contains("bad-ctrl"));
    assert!(!out_text.contains("bad-bs"));

    let roundtrip = collect_json_string_array(&chrome_manifest, "allowed_origins");
    assert!(
        roundtrip.contains(&"chrome-extension://abcdefghijklmnopabcdefghijklmnop/".to_string()),
        "decoded \\u0041 Chrome extension ID should normalize cleanly: {roundtrip:?}"
    );
    assert_eq!(
        roundtrip.len(),
        2,
        "only computed unpacked origin + valid 32-char [a-p] Chrome origin should survive: {roundtrip:?}"
    );

    let ff_exts = collect_json_string_array(&firefox_manifest, "allowed_extensions");
    assert!(ff_exts.contains(&"idm@shihab.mehedi".to_string()));
    assert!(ff_exts.contains(&"custom-addon@example.org".to_string()));
    assert!(ff_exts.contains(&"{12345678-1234-1234-1234-123456789abc}".to_string()));
    assert!(
        !ff_exts
            .iter()
            .any(|e| e == "*" || e.contains("bad addon") || e.contains("evil"))
    );

    let ff_origins = collect_json_string_array(&firefox_manifest, "allowed_origins");
    assert_eq!(
        ff_origins,
        vec!["chrome-extension://ponmlkjihgfedcbaponmlkjihgfedcba/".to_string()]
    );
}

#[test]
fn uninstall_fallback_refuses_unrelated_dirs_and_preserves_non_mhs_user_files() {
    let tmp = tempfile::tempdir().unwrap();

    // 1. Unrelated directory without `mdm.exe` and not in registered InstallLocation MUST be refused!
    let unrelated = tmp.path().join("UserPersonalDocuments");
    std::fs::create_dir_all(&unrelated).unwrap();
    let personal_doc = unrelated.join("important.pdf");
    std::fs::write(&personal_doc, b"%PDF-1.7-secret").unwrap();

    assert!(!is_owned_uninstall_dir_with_locations(&unrelated, &[]));
    let refused = validate_and_cleanup_uninstall_fallback_dir(&unrelated, &[], None);
    assert!(
        refused.is_err(),
        "fallback uninstall must refuse unrelated directory without mdm.exe"
    );
    assert_eq!(std::fs::read(&personal_doc).unwrap(), b"%PDF-1.7-secret");

    // 2. Owned directory without `Uninstall.exe` that also holds unrelated user files:
    //    must delete ONLY known MHS payload entries and preserve user files + directory!
    let mixed_dir = tmp.path().join("MixedInstall");
    let mixed_ext = mixed_dir.join("extension");
    let user_sub = mixed_dir.join("my_custom_folder");
    std::fs::create_dir_all(&mixed_ext).unwrap();
    std::fs::create_dir_all(&user_sub).unwrap();
    std::fs::write(mixed_dir.join("mdm.exe"), b"MZ-MDM").unwrap();
    std::fs::write(mixed_dir.join("README.md"), b"readme").unwrap();
    std::fs::write(mixed_dir.join("LICENSE"), b"mit").unwrap();
    std::fs::write(mixed_dir.join("com.shihab.mehedi.idm.json"), b"{}").unwrap();
    std::fs::write(mixed_ext.join("manifest.json"), b"{}").unwrap();
    std::fs::write(mixed_dir.join("user_notes.txt"), b"keep-me").unwrap();
    std::fs::write(user_sub.join("project.bin"), b"keep-folder").unwrap();

    let mixed_removed_dir = validate_and_cleanup_uninstall_fallback_dir(&mixed_dir, &[], None)
        .expect("owned mixed_dir should clean MHS payload");
    assert!(
        !mixed_removed_dir,
        "non-empty dir containing user files must NOT be removed"
    );
    assert!(!mixed_dir.join("mdm.exe").exists());
    assert!(!mixed_dir.join("README.md").exists());
    assert!(!mixed_dir.join("LICENSE").exists());
    assert!(!mixed_dir.join("com.shihab.mehedi.idm.json").exists());
    assert!(!mixed_ext.exists());
    assert_eq!(
        std::fs::read(mixed_dir.join("user_notes.txt")).unwrap(),
        b"keep-me"
    );
    assert_eq!(
        std::fs::read(user_sub.join("project.bin")).unwrap(),
        b"keep-folder"
    );

    // 3. Clean owned directory (without mdm.exe on disk, matched via registered InstallLocation):
    //    only MHS payload -> removes everything and removes empty install dir.
    let reg_dir = tmp.path().join("RegisteredOnly");
    std::fs::create_dir_all(reg_dir.join("extension")).unwrap();
    std::fs::write(reg_dir.join("README.md"), b"readme").unwrap();
    std::fs::write(reg_dir.join("extension").join("manifest.json"), b"{}").unwrap();
    let reg_removed_dir =
        validate_and_cleanup_uninstall_fallback_dir(&reg_dir, std::slice::from_ref(&reg_dir), None)
            .expect("registered location fallback cleanup");
    assert!(reg_removed_dir, "empty owned dir should be removed");
    assert!(!reg_dir.exists());
}

fn build_zip_with_spoofed_cdh_comp_size(
    name: &str,
    data: &[u8],
    spoofed_comp_size: u32,
) -> Vec<u8> {
    let mut raw = build_zip_bytes([(name, data, None, false)]);
    let pos = raw
        .windows(4)
        .rposition(|w| w == b"PK\x01\x02")
        .expect("CDH signature");
    raw[pos + 20..pos + 24].copy_from_slice(&spoofed_comp_size.to_le_bytes());
    raw
}

#[test]
fn sec08_rejects_spoofed_central_directory_compressed_size_on_large_deflate_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let install_dir = tmp.path().join("SpoofedBombInstall");

    // > 10 MiB (12 MiB) all-zeros payload compresses down to ~12 KiB, then spoof CDH compressed_size = u32::MAX.
    let bomb_payload = vec![0u8; 12 * 1024 * 1024];
    let spoofed_zip = build_zip_with_spoofed_cdh_comp_size("mdm.exe", &bomb_payload, u32::MAX);
    assert!(spoofed_zip.len() < 128 * 1024);

    let err =
        extract_payload_zip_safely(Cursor::new(&spoofed_zip), &install_dir, &mut |_, _, _| {})
            .expect_err("spoofed central-directory compressed_size MUST NOT bypass zip bomb guard");
    assert!(
        err.contains("ratio") || err.contains("Spoofed ZIP"),
        "expected zip bomb ratio or spoofed compressed_size rejection, got: {err}"
    );
    assert!(!install_dir.join("mdm.exe").exists());

    // Even under the 10 MiB ratio grace window, declared_comp > archive_len MUST fail closed.
    let small_spoofed = build_zip_with_spoofed_cdh_comp_size("mdm.exe", b"hello", u32::MAX);
    let err_small =
        extract_payload_zip_safely(Cursor::new(&small_spoofed), &install_dir, &mut |_, _, _| {})
            .expect_err("spoofed compressed_size > archive_len MUST fail closed");
    assert!(
        err_small.contains("Spoofed ZIP"),
        "expected spoofed compressed_size error, got: {err_small}"
    );
}

#[test]
fn url_info_about_targets_rust_repo_and_cleanup_stage_flag_parses() {
    assert_eq!(
        URL_INFO_ABOUT,
        "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-"
    );

    let two_token: Vec<OsString> = vec![
        "Setup.exe",
        "--shihab-silent",
        "--shihab-cleanup-stage",
        r"C:\Users\Alice\AppData\Local\ShihabMehediIDM\updates\stage_1234",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    let parsed_two = parse_setup_args(&two_token).expect("parse two-token --shihab-cleanup-stage");
    assert_eq!(
        parsed_two.cleanup_stage_dir.as_deref(),
        Some(Path::new(
            r"C:\Users\Alice\AppData\Local\ShihabMehediIDM\updates\stage_1234"
        ))
    );

    let eq_token: Vec<OsString> = vec![
        "Setup.exe",
        r"--SHIHAB-CLEANUP-STAGE=D:\Data\updates\stage_abcd",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    let parsed_eq = parse_setup_args(&eq_token).expect("parse --shihab-cleanup-stage=");
    assert_eq!(
        parsed_eq.cleanup_stage_dir.as_deref(),
        Some(Path::new(r"D:\Data\updates\stage_abcd"))
    );

    for bad in [
        vec!["Setup.exe", "--shihab-cleanup-stage"],
        vec!["Setup.exe", "--shihab-cleanup-stage", "   "],
        vec!["Setup.exe", "--shihab-cleanup-stage="],
        vec!["Setup.exe", "--shihab-cleanup-stage=   "],
    ] {
        let os_bad: Vec<OsString> = bad.into_iter().map(OsString::from).collect();
        assert!(
            parse_setup_args(&os_bad).is_err(),
            "expected error for {os_bad:?}"
        );
    }
}

#[test]
fn rollback_prunes_obsolete_files_and_empty_subdirs_and_updates_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let install_dir = tmp.path().join("MHS Download Manager");
    let data_dir = tmp.path().join("DataDir");
    std::fs::create_dir_all(&data_dir).unwrap();

    let v220_zip = build_zip_bytes([
        ("mdm.exe", b"MZ-V220-MDM".as_slice(), None, false),
        ("Uninstall.exe", b"MZ-V220-UNINST".as_slice(), None, false),
        (
            "extension/manifest.json",
            br#"{"version":"2.2.0"}"#.as_slice(),
            None,
            false,
        ),
        (
            "extension/mehedi_content.js",
            b"// content v220".as_slice(),
            None,
            false,
        ),
        (
            "extension/mehedi_page_hook.js",
            b"// hook v220".as_slice(),
            None,
            false,
        ),
        (
            "extension/shihab_background.js",
            b"// bg v220".as_slice(),
            None,
            false,
        ),
        (
            "extension/shihab_popup.html",
            b"<html>v220</html>".as_slice(),
            None,
            false,
        ),
        ("README.md", b"# v2.2.0".as_slice(), None, false),
        ("LICENSE", b"MIT".as_slice(), None, false),
        ("extra_v22.dat", b"only-in-v220".as_slice(), None, false),
        (
            "sub/old_only.dat",
            b"nested-only-in-v220".as_slice(),
            None,
            false,
        ),
        (
            "deep/a/b/v22_only.dat",
            b"deep-only-in-v220".as_slice(),
            None,
            false,
        ),
        (
            "mixed_sub/old_v22.dat",
            b"mixed-obsolete".as_slice(),
            None,
            false,
        ),
    ]);

    let opts = SetupOptions {
        silent: true,
        no_registry: true,
        install_dir: Some(install_dir.clone()),
        update_mode: true,
        ..SetupOptions::default()
    };

    install_from_payload_zip_reader_with_data_dir(
        Cursor::new(v220_zip),
        &install_dir,
        &opts,
        Some(&data_dir),
        &mut |_, _| {},
    )
    .expect("install mock v2.2.0 payload");

    let manifest_path = install_dir.join(INSTALL_MANIFEST_FILE_NAME);
    assert!(manifest_path.is_file(), "install_manifest.json must exist");
    let raw_v220_manifest = std::fs::read(&manifest_path).unwrap();
    assert!(
        raw_v220_manifest.len() < 2048,
        "install_manifest.json should stay < 2 KB, got {} bytes",
        raw_v220_manifest.len()
    );
    let parsed_v220 = read_install_manifest(&install_dir).expect("parse v2.2.0 manifest");
    assert_eq!(parsed_v220.schema_version, INSTALL_MANIFEST_SCHEMA_VERSION);
    assert!(!parsed_v220.app_version.is_empty());
    assert!(
        parsed_v220
            .relative_files
            .contains(&"extra_v22.dat".to_string())
    );
    assert!(
        parsed_v220
            .relative_files
            .contains(&"sub/old_only.dat".to_string())
    );
    assert!(
        !parsed_v220
            .relative_files
            .iter()
            .any(|p| p.eq_ignore_ascii_case(INSTALL_MANIFEST_FILE_NAME))
    );

    // Plant unrelated user files alongside installed payload; rollback must never touch them.
    std::fs::write(install_dir.join("user_notes.txt"), b"keep-root-note").unwrap();
    std::fs::write(
        install_dir.join("mixed_sub").join("user_keep.txt"),
        b"keep-mixed-note",
    )
    .unwrap();

    // Now roll back to mock v2.0.1 lacking extra_v22.dat, sub/old_only.dat, deep/..., mixed_sub/old_v22.dat.
    let v201_zip = build_zip_bytes([
        ("mdm.exe", b"MZ-V201-MDM".as_slice(), None, false),
        ("Uninstall.exe", b"MZ-V201-UNINST".as_slice(), None, false),
        (
            "extension/manifest.json",
            br#"{"version":"2.0.1"}"#.as_slice(),
            None,
            false,
        ),
        (
            "extension/mehedi_content.js",
            b"// content v201".as_slice(),
            None,
            false,
        ),
        (
            "extension/mehedi_page_hook.js",
            b"// hook v201".as_slice(),
            None,
            false,
        ),
        (
            "extension/shihab_background.js",
            b"// bg v201".as_slice(),
            None,
            false,
        ),
        (
            "extension/shihab_popup.html",
            b"<html>v201</html>".as_slice(),
            None,
            false,
        ),
        ("README.md", b"# v2.0.1".as_slice(), None, false),
        ("LICENSE", b"MIT".as_slice(), None, false),
    ]);

    install_from_payload_zip_reader_with_data_dir(
        Cursor::new(v201_zip),
        &install_dir,
        &opts,
        Some(&data_dir),
        &mut |_, _| {},
    )
    .expect("rollback install mock v2.0.1 payload");

    assert!(!install_dir.join("extra_v22.dat").exists());
    assert!(!install_dir.join("sub").join("old_only.dat").exists());
    assert!(
        !install_dir.join("sub").exists(),
        "now-empty sub/ directory must be pruned automatically"
    );
    assert!(
        !install_dir.join("deep").exists(),
        "now-empty nested deep/a/b/ chain must be pruned automatically"
    );
    assert!(!install_dir.join("mixed_sub").join("old_v22.dat").exists());
    assert_eq!(
        std::fs::read(install_dir.join("mixed_sub").join("user_keep.txt")).unwrap(),
        b"keep-mixed-note"
    );
    assert_eq!(
        std::fs::read(install_dir.join("user_notes.txt")).unwrap(),
        b"keep-root-note"
    );

    assert_eq!(
        std::fs::read(install_dir.join("mdm.exe")).unwrap(),
        b"MZ-V201-MDM"
    );
    assert_eq!(
        std::fs::read(install_dir.join("Uninstall.exe")).unwrap(),
        b"MZ-V201-UNINST"
    );
    assert_eq!(
        std::fs::read(install_dir.join("extension").join("manifest.json")).unwrap(),
        br#"{"version":"2.0.1"}"#
    );

    let parsed_v201 = read_install_manifest(&install_dir).expect("parse updated v2.0.1 manifest");
    assert_eq!(parsed_v201.schema_version, INSTALL_MANIFEST_SCHEMA_VERSION);
    let expected_v201 = vec![
        "extension/manifest.json".to_string(),
        "extension/mehedi_content.js".to_string(),
        "extension/mehedi_page_hook.js".to_string(),
        "extension/shihab_background.js".to_string(),
        "extension/shihab_popup.html".to_string(),
        "LICENSE".to_string(),
        "mdm.exe".to_string(),
        "README.md".to_string(),
        "Uninstall.exe".to_string(),
    ];
    assert_eq!(parsed_v201.relative_files, expected_v201);

    // Fallback uninstall must also clean install_manifest.json cleanly.
    std::fs::remove_file(install_dir.join("user_notes.txt")).unwrap();
    std::fs::remove_dir_all(install_dir.join("mixed_sub")).unwrap();
    let removed_dir = validate_and_cleanup_uninstall_fallback_dir(&install_dir, &[], None)
        .expect("fallback uninstall cleanup");
    assert!(
        removed_dir,
        "install_dir including install_manifest.json must be removed"
    );
    assert!(!install_dir.exists());
}

#[test]
fn manifest_pruning_rejects_traversal_reparse_and_handles_malformed_fail_soft() {
    assert_eq!(
        normalize_manifest_relative_path(r"sub\old_only.dat"),
        Some("sub/old_only.dat".to_string())
    );
    for invalid in [
        "",
        "   ",
        "../outside.txt",
        r"sub\..\..\outside.txt",
        "/leading.txt",
        r"\leading.txt",
        "trailing/",
        r"C:\Windows\win.ini",
        "C:rel.txt",
        "file:ads",
        "sub/./file.txt",
        "CON.txt",
        "bad.",
        "bad ",
        "has\0nul.txt",
    ] {
        assert_eq!(
            normalize_manifest_relative_path(invalid),
            None,
            "expected invalid manifest path rejection for {invalid:?}"
        );
    }

    let tmp = tempfile::tempdir().unwrap();
    let outside_secret = tmp.path().join("outside_secret.txt");
    std::fs::write(&outside_secret, b"do-not-delete-outside").unwrap();

    let external_dir = tmp.path().join("external_junc_target");
    std::fs::create_dir_all(&external_dir).unwrap();
    let external_victim = external_dir.join("victim.dat");
    std::fs::write(&external_victim, b"do-not-follow-junction").unwrap();

    let install_dir = tmp.path().join("ManifestSecurityDir");
    std::fs::create_dir_all(&install_dir).unwrap();
    std::fs::write(install_dir.join("mdm.exe"), b"OLD-MDM").unwrap();
    std::fs::write(install_dir.join("Uninstall.exe"), b"KEEP-UNINST").unwrap();
    std::fs::write(install_dir.join("legit_old.dat"), b"delete-me").unwrap();
    create_junction(&install_dir.join("junc_sub"), &external_dir);

    let crafted_manifest = format!(
        "{{\r\n  \"schema_version\": 1,\r\n  \"app_version\": \"2.2.0\",\r\n  \"relative_files\": [\r\n    \"../outside_secret.txt\",\r\n    \"sub/../../outside_secret.txt\",\r\n    \"{}\",\r\n    \"/outside_secret.txt\",\r\n    \"junc_sub/victim.dat\",\r\n    \"install_manifest.json\",\r\n    \"Uninstall.exe\",\r\n    \"legit_old.dat\"\r\n  ]\r\n}}\r\n",
        escape_json_literal(&outside_secret.to_string_lossy())
    );
    std::fs::write(
        install_dir.join(INSTALL_MANIFEST_FILE_NAME),
        &crafted_manifest,
    )
    .unwrap();

    let minimal_zip = build_zip_bytes([("mdm.exe", b"NEW-MDM".as_slice(), None, false)]);
    extract_payload_zip_safely(Cursor::new(minimal_zip), &install_dir, &mut |_, _, _| {})
        .expect("extraction with crafted manifest entries must safely reject bad entries");

    assert_eq!(
        std::fs::read(&outside_secret).unwrap(),
        b"do-not-delete-outside",
        "path traversal and absolute paths must NEVER delete files outside install_dir"
    );
    assert_eq!(
        std::fs::read(&external_victim).unwrap(),
        b"do-not-follow-junction",
        "junction ancestor must NEVER be traversed during manifest pruning"
    );
    assert_eq!(
        std::fs::read(install_dir.join("Uninstall.exe")).unwrap(),
        b"KEEP-UNINST",
        "owned Uninstall.exe must never be deleted by obsolete pruning"
    );
    assert!(
        !install_dir.join("legit_old.dat").exists(),
        "valid obsolete file must still be pruned"
    );
    let updated = read_install_manifest(&install_dir).expect("manifest rewritten cleanly");
    assert_eq!(updated.relative_files, vec!["mdm.exe".to_string()]);

    // Malformed manifests must fail soft (allowing first upgrades / recovery cleanly).
    for (idx, malformed) in [
        "{not-valid-json",
        "[]",
        r#"{"schema_version":99,"app_version":"2.2.0","relative_files":["extra.dat"]}"#,
        r#"{"schema_version":1,"app_version":"2.2.0","relative_files":"not-array"}"#,
        r#"{"schema_version":1,"app_version":"","relative_files":[]}"#,
        "",
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            parse_install_manifest_json(malformed),
            None,
            "malformed manifest should return None: {malformed:?}"
        );
        let dir = tmp.path().join(format!("MalformedRecover_{idx}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("preexisting.dat"), b"untouched").unwrap();
        std::fs::write(dir.join(INSTALL_MANIFEST_FILE_NAME), malformed).unwrap();

        assert_eq!(read_install_manifest(&dir), None);
        let ok_zip = build_zip_bytes([("mdm.exe", b"MZ-OK".as_slice(), None, false)]);
        extract_payload_zip_safely(Cursor::new(ok_zip), &dir, &mut |_, _, _| {})
            .expect("malformed manifest must fail soft and allow extraction");
        assert_eq!(
            std::fs::read(dir.join("preexisting.dat")).unwrap(),
            b"untouched"
        );
        assert_eq!(
            read_install_manifest(&dir),
            Some(InstallManifest {
                schema_version: INSTALL_MANIFEST_SCHEMA_VERSION,
                app_version: mhs_setup::install_ops::APP_VERSION.to_string(),
                relative_files: vec!["mdm.exe".to_string()],
            })
        );
    }

    // Missing manifest (first upgrade from v2.0.0-v2.1.0) must also work smoothly.
    let first_upgrade_dir = tmp.path().join("FirstUpgradeNoManifest");
    std::fs::create_dir_all(&first_upgrade_dir).unwrap();
    std::fs::write(first_upgrade_dir.join("mdm.exe"), b"OLD-V210").unwrap();
    assert_eq!(read_install_manifest(&first_upgrade_dir), None);
    let upgrade_zip = build_zip_bytes([("mdm.exe", b"NEW-V220".as_slice(), None, false)]);
    extract_payload_zip_safely(
        Cursor::new(upgrade_zip),
        &first_upgrade_dir,
        &mut |_, _, _| {},
    )
    .expect("first upgrade without prior install_manifest.json must succeed");
    assert_eq!(
        std::fs::read(first_upgrade_dir.join("mdm.exe")).unwrap(),
        b"NEW-V220"
    );
    assert_eq!(
        read_install_manifest(&first_upgrade_dir),
        Some(InstallManifest {
            schema_version: INSTALL_MANIFEST_SCHEMA_VERSION,
            app_version: mhs_setup::install_ops::APP_VERSION.to_string(),
            relative_files: vec!["mdm.exe".to_string()],
        })
    );
}

#[test]
fn stale_update_staging_cleanup_skips_active_and_self_and_rejects_reparse() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("LocalAppData").join("ShihabMehediIDM");
    let updates_dir = data_dir.join("updates");

    let stage_stale_1 = updates_dir.join("stage_old_1");
    let stage_stale_2 = updates_dir.join("stage_old_2").join("nested");
    let stage_active = updates_dir.join("stage_active_flag");
    let stage_self = updates_dir.join("stage_running_self");
    let stage_with_inner_junc = updates_dir.join("stage_inner_junc");
    let non_stage_dir = updates_dir.join("custom_notes");
    let external_secret = tmp.path().join("external_stage_secret");

    for d in [
        &stage_stale_1,
        &stage_stale_2,
        &stage_active,
        &stage_self,
        &stage_with_inner_junc,
        &non_stage_dir,
        &external_secret,
    ] {
        std::fs::create_dir_all(d).unwrap();
    }

    let secret_file = external_secret.join("keep.txt");
    std::fs::write(&secret_file, b"must-survive-stage-cleanup").unwrap();
    std::fs::write(stage_stale_1.join("Setup-old.exe"), b"old1").unwrap();
    std::fs::write(stage_stale_2.join("payload.bin"), b"old2").unwrap();
    let active_setup = stage_active.join("Setup-2.2.0-x64.exe");
    std::fs::write(&active_setup, b"active-flag-setup").unwrap();
    let self_exe = stage_self.join("Setup-running.exe");
    std::fs::write(&self_exe, b"running-setup").unwrap();
    std::fs::write(non_stage_dir.join("readme.txt"), b"keep-non-stage").unwrap();

    // Plant both a top-level reparse stage_* dir AND an inner junction inside a stale stage_* dir.
    let stage_evil_junc = updates_dir.join("stage_evil_junc");
    create_junction(&stage_evil_junc, &external_secret);
    create_junction(&stage_with_inner_junc.join("inner_junc"), &external_secret);

    let deleted =
        cleanup_stale_update_staging_dirs(&data_dir, Some(&stage_active), Some(&self_exe));
    assert_eq!(deleted, 3, "expected 3 stale stage_* dirs deleted");
    assert!(!stage_stale_1.exists());
    assert!(!updates_dir.join("stage_old_2").exists());
    assert!(!stage_with_inner_junc.exists());
    assert!(
        active_setup.exists(),
        "active --shihab-cleanup-stage dir must be preserved"
    );
    assert!(
        self_exe.exists(),
        "stage dir containing running Setup.exe must be preserved"
    );
    assert!(non_stage_dir.join("readme.txt").exists());
    assert!(
        stage_evil_junc.exists(),
        "top-level reparse stage_* directory must be rejected without traversing"
    );
    assert_eq!(
        std::fs::read(&secret_file).unwrap(),
        b"must-survive-stage-cleanup"
    );

    // End-to-end Setup execution with --shihab-cleanup-stage cleans sibling stale stage_* dirs
    // while keeping its own active stage dir, then removes empty updates/ when nothing remains.
    let e2e_data_dir = tmp.path().join("E2EDataDir");
    let e2e_updates = e2e_data_dir.join("updates");
    let e2e_active = e2e_updates.join("stage_current_e2e");
    let e2e_stale = e2e_updates.join("stage_abandoned_99");
    let e2e_install_dir = tmp.path().join("E2EInstall");
    std::fs::create_dir_all(&e2e_active).unwrap();
    std::fs::create_dir_all(&e2e_stale).unwrap();
    std::fs::write(e2e_active.join("Setup-2.2.0-x64.exe"), b"running").unwrap();
    std::fs::write(e2e_stale.join("stale.exe"), b"stale").unwrap();

    let payload_zip = build_zip_bytes([
        ("mdm.exe", b"MZ-MDM".as_slice(), None, false),
        ("Uninstall.exe", b"MZ-UNINST".as_slice(), None, false),
        ("extension/manifest.json", b"{}".as_slice(), None, false),
        (
            "extension/mehedi_content.js",
            b"// c".as_slice(),
            None,
            false,
        ),
        (
            "extension/mehedi_page_hook.js",
            b"// h".as_slice(),
            None,
            false,
        ),
        (
            "extension/shihab_background.js",
            b"// b".as_slice(),
            None,
            false,
        ),
        (
            "extension/shihab_popup.html",
            b"<html></html>".as_slice(),
            None,
            false,
        ),
    ]);
    let opts = SetupOptions {
        silent: true,
        no_registry: true,
        install_dir: Some(e2e_install_dir.clone()),
        cleanup_stage_dir: Some(e2e_active.clone()),
        ..SetupOptions::default()
    };
    install_from_payload_zip_reader_with_data_dir(
        Cursor::new(&payload_zip),
        &e2e_install_dir,
        &opts,
        Some(&e2e_data_dir),
        &mut |_, _| {},
    )
    .expect("e2e install cleans stale stage_* dirs while preserving active stage");
    assert!(!e2e_stale.exists());
    assert!(
        e2e_active.join("Setup-2.2.0-x64.exe").exists(),
        "active stage dir passed via --shihab-cleanup-stage must be preserved during Setup run"
    );

    // Without cleanup_stage_dir, a subsequent cleanup removes the now-stale folder and empty updates/.
    let opts_no_active = SetupOptions {
        silent: true,
        no_registry: true,
        install_dir: Some(e2e_install_dir.clone()),
        ..SetupOptions::default()
    };
    install_from_payload_zip_reader_with_data_dir(
        Cursor::new(&payload_zip),
        &e2e_install_dir,
        &opts_no_active,
        Some(&e2e_data_dir),
        &mut |_, _| {},
    )
    .expect("e2e install removes remaining stale stage and empty updates dir");
    assert!(!e2e_active.exists());
    assert!(
        !e2e_updates.exists(),
        "empty updates/ folder should be removed after deleting all stale stage_* dirs"
    );
}
