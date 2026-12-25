use std::ffi::OsString;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

use mhs_uninstall::{
    CleanupOutcome, UninstallOptions, cleanup_install_directory,
    cleanup_install_directory_with_locations_and_scheduler,
    cleanup_install_directory_with_scheduler, cleanup_user_data_directory, execute_uninstall,
    is_allowlisted_mhs_root_entry, is_owned_uninstall_dir_with_locations,
    is_safe_for_elevated_reboot_delete, is_safe_install_dir, parse_args, run_uninstaller,
    send_graceful_exit_request,
};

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

#[test]
fn cli_parses_all_uninstall_flags_and_rejects_missing_dir_value() {
    let args: Vec<OsString> = vec![
        "Uninstall.exe",
        "--shihab-uninstall",
        "--shihab-silent",
        "--shihab-remove-data",
        "--shihab-elevated-worker",
        "--shihab-no-registry",
        "--shihab-install-dir",
        r"C:\Custom\MHS Download Manager",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();

    let parsed = parse_args(&args).expect("parse valid full flag set");
    assert_ne!(parsed, UninstallOptions::default());
    assert!(parsed.silent);
    assert!(parsed.remove_data);
    assert!(parsed.elevated_worker);
    assert!(parsed.no_registry);
    assert_eq!(
        parsed.install_dir.as_deref(),
        Some(Path::new(r"C:\Custom\MHS Download Manager"))
    );

    // Case-insensitive `/S` and `/D` compatibility
    let short_args: Vec<OsString> = vec!["Uninstall.exe", "/s", "/d", r"D:\Portable\MHS"]
        .into_iter()
        .map(OsString::from)
        .collect();
    let parsed_short = parse_args(&short_args).expect("parse /s and /d");
    assert!(parsed_short.silent);
    assert!(!parsed_short.remove_data);
    assert!(!parsed_short.elevated_worker);
    assert!(!parsed_short.no_registry);
    assert_eq!(
        parsed_short.install_dir.as_deref(),
        Some(Path::new(r"D:\Portable\MHS"))
    );

    // Missing value after `--shihab-install-dir` must fail cleanly
    let bad_args: Vec<OsString> = vec!["Uninstall.exe", "--shihab-install-dir"]
        .into_iter()
        .map(OsString::from)
        .collect();
    assert!(parse_args(&bad_args).is_err());
}

#[test]
fn refuses_unsafe_root_system_and_junction_install_directories() {
    assert!(!is_safe_install_dir(Path::new("")));
    assert!(!is_safe_install_dir(Path::new("   ")));
    assert!(!is_safe_install_dir(Path::new(r"C:\")));
    assert!(!is_safe_install_dir(Path::new(r"D:\")));
    assert!(!is_safe_install_dir(Path::new(r"C:\Windows")));
    assert!(!is_safe_install_dir(Path::new(r"C:\Windows\System32")));
    assert!(!is_safe_install_dir(Path::new(r"C:\Program Files")));
    assert!(!is_safe_install_dir(Path::new(r"C:\Program Files (x86)")));
    assert!(!is_safe_install_dir(Path::new(r"C:\Temp\..\Windows")));
    assert!(!is_safe_install_dir(Path::new(r"C:\Temp\..\")));
    assert!(!is_safe_install_dir(Path::new(r"\\server\share\MHS")));
    assert!(!is_safe_install_dir(Path::new(r"\\?\UNC\server\share\MHS")));

    if Path::new(r"C:\PROGRA~1").exists() {
        assert!(!is_safe_install_dir(Path::new(r"C:\PROGRA~1")));
    }
    if let Some(userprofile) = std::env::var_os("USERPROFILE") {
        assert!(!is_safe_install_dir(Path::new(&userprofile)));
    }
    if let Some(localapp) = std::env::var_os("LOCALAPPDATA") {
        assert!(!is_safe_install_dir(Path::new(&localapp)));
    }
    assert!(!is_safe_install_dir(&std::env::temp_dir()));

    // A dedicated install subfolder is allowed
    let tmp = tempfile::tempdir().unwrap();
    let app_dir = tmp.path().join("MHS Download Manager");
    std::fs::create_dir_all(&app_dir).unwrap();
    assert!(is_safe_install_dir(&app_dir));

    // Any NTFS junction along or at the install dir must be refused
    let junc_dir = tmp.path().join("junc_install");
    create_junction(&junc_dir, &app_dir);
    assert!(!is_safe_install_dir(&junc_dir));
    assert!(!is_safe_install_dir(&junc_dir.join("nested")));
}

#[test]
fn isolated_cleanup_removes_payload_without_following_junction() {
    let tmp = tempfile::tempdir().unwrap();
    let external_secret = tmp.path().join("external_secret_do_not_touch");
    std::fs::create_dir_all(&external_secret).unwrap();
    let sentinel_file = external_secret.join("keep.txt");
    std::fs::write(&sentinel_file, b"must-survive-uninstall").unwrap();

    let install_dir = tmp.path().join("MHS Download Manager");
    let ext_dir = install_dir.join("extension");
    let images_dir = ext_dir.join("images");
    std::fs::create_dir_all(&images_dir).unwrap();

    std::fs::write(install_dir.join("mdm.exe"), b"MZ-FAKE-MDM").unwrap();
    std::fs::write(install_dir.join("README.md"), b"readme").unwrap();
    std::fs::write(install_dir.join("LICENSE"), b"mit").unwrap();
    std::fs::write(
        install_dir.join("shihab_native_host_launcher.cmd"),
        b"@echo off\r\n",
    )
    .unwrap();
    std::fs::write(install_dir.join("com.shihab.mehedi.idm.json"), b"{}").unwrap();
    std::fs::write(install_dir.join("mdm.exe.old"), b"old").unwrap();
    std::fs::write(ext_dir.join("manifest.json"), b"{}").unwrap();
    std::fs::write(images_dir.join("shihab_logo128.png"), b"png").unwrap();

    // Plant an NTFS junction inside allowlisted `extension/` pointing outside
    let ext_junc = ext_dir.join("evil_ext_junction");
    create_junction(&ext_junc, &external_secret);

    let outcome = cleanup_install_directory(&install_dir, None).expect("cleanup_install_directory");
    assert_eq!(
        outcome,
        CleanupOutcome {
            skipped_self: false,
            scheduled_reboot: false,
            failures: 0,
        }
    );

    assert!(
        !install_dir.exists(),
        "install_dir must be cleanly removed after payload cleanup"
    );
    assert!(
        sentinel_file.exists()
            && std::fs::read(&sentinel_file).unwrap() == b"must-survive-uninstall",
        "junction target files outside install_dir MUST survive untouched"
    );

    // Verify self-skipping behavior when Uninstall.exe resides inside `<install_dir>`
    let self_dir = tmp.path().join("self_hosted_install");
    std::fs::create_dir_all(self_dir.join("extension")).unwrap();
    let self_exe = self_dir.join("Uninstall.exe");
    std::fs::write(&self_exe, b"MZ-SELF").unwrap();
    std::fs::write(self_dir.join("mdm.exe"), b"MZ-MDM").unwrap();
    std::fs::write(self_dir.join("extension").join("manifest.json"), b"{}").unwrap();

    let self_outcome = cleanup_install_directory(&self_dir, Some(&self_exe))
        .expect("cleanup_install_directory skipping self");
    assert!(
        self_outcome.skipped_self,
        "expected skipped_self == true when running inside install_dir"
    );
    assert_eq!(self_outcome.failures, 0);
    assert!(
        self_exe.exists(),
        "running Uninstall.exe itself must be skipped during in-place delete"
    );
    assert!(!self_dir.join("mdm.exe").exists());
    assert!(!self_dir.join("extension").exists());

    // Verify data directory cleanup refuses junctions too
    let data_dir = tmp.path().join("ShihabMehediIDM_Data");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::write(data_dir.join("shihab_config.json"), b"{}").unwrap();
    let data_junc = data_dir.join("evil_data_junc");
    create_junction(&data_junc, &external_secret);

    cleanup_user_data_directory(&data_dir).expect("cleanup_user_data_directory");
    assert!(!data_dir.exists());
    assert!(
        sentinel_file.exists()
            && std::fs::read(&sentinel_file).unwrap() == b"must-survive-uninstall"
    );
}

#[test]
fn locked_leaf_and_skipped_self_schedule_bottom_up_reboot_cleanup() {
    use std::os::windows::fs::OpenOptionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let external_secret = tmp.path().join("external_locked_test_secret");
    std::fs::create_dir_all(&external_secret).unwrap();
    let sentinel = external_secret.join("keep.txt");
    std::fs::write(&sentinel, b"untouched").unwrap();

    let install_dir = tmp.path().join("MHS_Locked_Install");
    let sub_dir = install_dir.join("extension");
    std::fs::create_dir_all(&sub_dir).unwrap();

    let self_exe = install_dir.join("Uninstall.exe");
    let deletable = install_dir.join("mdm.exe");
    let sub_deletable = sub_dir.join("ok.txt");
    let locked_leaf = sub_dir.join("locked.bin");
    let junc = sub_dir.join("junc");

    std::fs::write(&self_exe, b"MZ-SELF").unwrap();
    std::fs::write(&deletable, b"MZ-MDM").unwrap();
    std::fs::write(&sub_deletable, b"bye").unwrap();
    create_junction(&junc, &external_secret);

    // Hold an exclusive-sharing handle on `sub\locked.bin` so `DeleteFileW` fails with sharing violation.
    let lock_handle = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .share_mode(0)
        .open(&locked_leaf)
        .expect("lock sub\\locked.bin");

    let mut scheduled: Vec<PathBuf> = Vec::new();
    let outcome = cleanup_install_directory_with_scheduler(&install_dir, Some(&self_exe), |p| {
        scheduled.push(p.to_path_buf());
        true
    })
    .expect("cleanup_install_directory_with_scheduler");

    drop(lock_handle);

    assert!(outcome.skipped_self, "self Uninstall.exe must be skipped");
    assert!(
        outcome.scheduled_reboot,
        "expected scheduled reboot entries"
    );
    assert_eq!(
        outcome.failures, 1,
        "only locked.bin should fail immediate delete"
    );

    assert!(
        !deletable.exists(),
        "unlocked sibling mdm.exe must be removed"
    );
    assert!(
        !sub_deletable.exists(),
        "unlocked sub/ok.txt must be removed"
    );
    assert!(!junc.exists(), "junction entry itself must be unlinked");
    assert!(
        sentinel.exists() && std::fs::read(&sentinel).unwrap() == b"untouched",
        "junction target outside install_dir MUST NOT be touched"
    );
    assert!(
        self_exe.exists(),
        "skipped Uninstall.exe remains until reboot"
    );
    assert!(locked_leaf.exists(), "locked leaf remains until reboot");

    let pos = |target: &Path| -> usize {
        scheduled
            .iter()
            .position(|p| p == target)
            .unwrap_or_else(|| {
                panic!(
                    "expected {} in scheduled list: {scheduled:?}",
                    target.display()
                )
            })
    };
    let locked_idx = pos(&locked_leaf);
    let sub_idx = pos(&sub_dir);
    let self_idx = pos(&self_exe);
    let root_idx = pos(&install_dir);

    assert!(
        locked_idx < sub_idx,
        "locked leaf ({locked_idx}) must be scheduled strictly BEFORE parent sub ({sub_idx}): {scheduled:?}"
    );
    assert!(
        self_idx < root_idx,
        "self_exe ({self_idx}) must be scheduled strictly BEFORE install_dir ({root_idx}): {scheduled:?}"
    );
    assert!(
        sub_idx < root_idx,
        "child sub ({sub_idx}) must be scheduled strictly BEFORE install_dir ({root_idx}): {scheduled:?}"
    );

    // Non-directory file passed as install_dir must be rejected before read_dir
    let file_not_dir = tmp.path().join("not_a_dir.txt");
    std::fs::write(&file_not_dir, b"keep-me").unwrap();
    assert!(cleanup_install_directory(&file_not_dir, None).is_err());
    assert!(file_not_dir.exists());
}

#[test]
fn graceful_bridge_exit_sends_exact_http_request_and_rejects_crlf_token() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock bridge");
    let port = listener.local_addr().unwrap().port();
    let token = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept bridge client");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut buf = [0u8; 2048];
        let mut collected = Vec::new();
        loop {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    collected.extend_from_slice(&buf[..n]);
                    if collected.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                Err(e) => panic!("mock bridge read failed: {e}"),
            }
        }
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
        let _ = stream.flush();
        String::from_utf8_lossy(&collected).into_owned()
    });

    send_graceful_exit_request(port, Some(token)).expect("send_graceful_exit_request");
    let req = handle.join().expect("mock bridge thread");
    let expected_host = format!("Host: 127.0.0.1:{port}\r\n");
    let expected_tok = format!("X-MHS-Bridge-Token: {token}\r\n");

    assert!(
        req.starts_with("POST /shihab/exit HTTP/1.1\r\n"),
        "req={req:?}"
    );
    assert!(req.contains(&expected_host), "req={req:?}");
    assert!(req.contains(&expected_tok), "req={req:?}");
    assert!(req.contains("Content-Length: 0\r\n"), "req={req:?}");
    assert!(req.contains("Connection: close\r\n"), "req={req:?}");
    assert!(req.ends_with("\r\n\r\n"), "req={req:?}");

    // Header injection / control bytes in token must be rejected without sending
    let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
    let port2 = listener2.local_addr().unwrap().port();
    assert!(send_graceful_exit_request(port2, Some("bad\r\nInjected: 1")).is_err());
}

fn contains_ascii_or_utf16le_ci(haystack: &[u8], needle: &str) -> bool {
    let needle_lower: Vec<u8> = needle.bytes().map(|b| b.to_ascii_lowercase()).collect();
    if !needle_lower.is_empty()
        && haystack.windows(needle_lower.len()).any(|w| {
            w.iter()
                .zip(&needle_lower)
                .all(|(a, b)| a.to_ascii_lowercase() == *b)
        })
    {
        return true;
    }

    let utf16_units: Vec<u16> = needle.encode_utf16().collect();
    let mut needle_u16_lower = Vec::with_capacity(utf16_units.len() * 2);
    for u in utf16_units {
        let ch = char::from_u32(u as u32)
            .map(|c| c.to_ascii_lowercase() as u16)
            .unwrap_or(u);
        needle_u16_lower.extend_from_slice(&ch.to_le_bytes());
    }
    !needle_u16_lower.is_empty()
        && haystack.windows(needle_u16_lower.len()).any(|w| {
            w.as_chunks::<2>()
                .0
                .iter()
                .zip(needle_u16_lower.as_chunks::<2>().0.iter())
                .all(|(a, b)| {
                    let va = u16::from_le_bytes(*a);
                    let vb = u16::from_le_bytes(*b);
                    let va_low = char::from_u32(va as u32)
                        .map(|c| c.to_ascii_lowercase() as u16)
                        .unwrap_or(va);
                    va_low == vb
                })
        })
}

fn find_pe_sections(pe: &[u8]) -> Vec<(String, u32, u32)> {
    assert!(pe.len() > 0x100 && &pe[0..2] == b"MZ");
    let pe_off = u32::from_le_bytes(pe[0x3C..0x40].try_into().unwrap()) as usize;
    assert_eq!(&pe[pe_off..pe_off + 4], b"PE\0\0");
    let num_sections = u16::from_le_bytes(pe[pe_off + 6..pe_off + 8].try_into().unwrap()) as usize;
    let opt_size = u16::from_le_bytes(pe[pe_off + 20..pe_off + 22].try_into().unwrap()) as usize;
    let sec_table = pe_off + 24 + opt_size;

    let mut sections = Vec::with_capacity(num_sections);
    for i in 0..num_sections {
        let off = sec_table + i * 40;
        let name = String::from_utf8_lossy(&pe[off..off + 8])
            .trim_end_matches('\0')
            .to_string();
        let raw_size = u32::from_le_bytes(pe[off + 16..off + 20].try_into().unwrap());
        let raw_ptr = u32::from_le_bytes(pe[off + 20..off + 24].try_into().unwrap());
        sections.push((name, raw_ptr, raw_size));
    }
    sections
}

#[test]
fn uninstall_binary_pe_manifest_and_sec11_hygiene() {
    let exe_path = Path::new(env!("CARGO_BIN_EXE_Uninstall"));
    let bytes = std::fs::read(exe_path).expect("read compiled Uninstall.exe");

    // PE header hardening checks
    let pe_off = u32::from_le_bytes(bytes[0x3C..0x40].try_into().unwrap()) as usize;
    let opt_off = pe_off + 24;
    let magic = u16::from_le_bytes(bytes[opt_off..opt_off + 2].try_into().unwrap());
    assert_eq!(magic, 0x020B, "must be PE32+ x64 binary");
    let major_subsys = u16::from_le_bytes(bytes[opt_off + 48..opt_off + 50].try_into().unwrap());
    let subsystem = u16::from_le_bytes(bytes[opt_off + 68..opt_off + 70].try_into().unwrap());
    let dll_chars = u16::from_le_bytes(bytes[opt_off + 70..opt_off + 72].try_into().unwrap());
    assert_eq!(subsystem, 2, "must use WINDOWS GUI subsystem (2)");
    assert!(major_subsys >= 6, "subsystem major version must be >= 6");
    assert_ne!(
        dll_chars & 0x0040,
        0,
        "IMAGE_DLLCHARACTERISTICS_DYNAMIC_BASE required"
    );
    assert_ne!(
        dll_chars & 0x0100,
        0,
        "IMAGE_DLLCHARACTERISTICS_NX_COMPAT required"
    );
    assert_ne!(
        dll_chars & 0x0020,
        0,
        "IMAGE_DLLCHARACTERISTICS_HIGH_ENTROPY_VA required"
    );

    let sections = find_pe_sections(&bytes);
    let rsrc = sections
        .iter()
        .find(|(n, _, _)| n == ".rsrc")
        .expect("Uninstall.exe must embed .rsrc resources (manifest, version, icon)");
    let rsrc_slice = &bytes[rsrc.1 as usize..(rsrc.1 + rsrc.2) as usize];
    assert!(
        contains_ascii_or_utf16le_ci(rsrc_slice, r#"level="asInvoker""#),
        ".rsrc must embed asInvoker manifest"
    );
    assert!(
        contains_ascii_or_utf16le_ci(rsrc_slice, "PerMonitorV2"),
        ".rsrc manifest must declare PerMonitorV2 DPI awareness"
    );
    assert!(
        contains_ascii_or_utf16le_ci(rsrc_slice, "MHS Download Manager Uninstaller"),
        ".rsrc must embed VS_VERSION_INFO FileDescription"
    );

    // SEC-11 forbidden strings anywhere in binary
    for forbidden in [
        "cmd.exe /c",
        "cmd.exe",
        "powershell",
        ".bat",
        "WScript.Shell",
        "VirtualAllocEx",
        "CreateProcessWithTokenW",
    ] {
        assert!(
            !contains_ascii_or_utf16le_ci(&bytes, forbidden),
            "forbidden SEC-11 string {forbidden:?} found in {}",
            exe_path.display()
        );
    }

    // `.text` section must also contain zero IsDebuggerPresent references
    let text_sec = sections
        .iter()
        .find(|(n, _, _)| n == ".text")
        .expect(".text section");
    let text_slice = &bytes[text_sec.1 as usize..(text_sec.1 + text_sec.2) as usize];
    assert!(!contains_ascii_or_utf16le_ci(
        text_slice,
        "IsDebuggerPresent"
    ));

    // End-to-end execution of the real compiled Uninstall.exe in silent no-registry mode
    let tmp = tempfile::tempdir().unwrap();
    let external = tmp.path().join("external_safe");
    std::fs::create_dir_all(&external).unwrap();
    std::fs::write(external.join("keep.txt"), b"safe").unwrap();

    let target = tmp.path().join("TargetInstall");
    std::fs::create_dir_all(target.join("extension")).unwrap();
    std::fs::write(target.join("mdm.exe"), b"MZ").unwrap();
    std::fs::write(target.join("extension").join("manifest.json"), b"{}").unwrap();
    create_junction(&target.join("extension").join("junc"), &external);

    let status = Command::new(exe_path)
        .args([
            "--shihab-silent",
            "--shihab-no-registry",
            "--shihab-install-dir",
        ])
        .arg(&target)
        .status()
        .expect("run Uninstall.exe");
    assert!(status.success(), "Uninstall.exe failed: {status}");
    assert!(!target.exists(), "target install dir should be removed");
    assert_eq!(std::fs::read(external.join("keep.txt")).unwrap(), b"safe");

    // Check release-small size budget & hygiene if built
    let release_small_exe = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("release-small")
        .join("Uninstall.exe");
    if release_small_exe.exists() {
        let rel_bytes = std::fs::read(&release_small_exe).unwrap();
        assert!(
            rel_bytes.len() < 450 * 1024,
            "Uninstall.exe release-small size {} bytes exceeds 450 KB (460800 bytes)",
            rel_bytes.len()
        );
        for forbidden in [
            "cmd.exe /c",
            "cmd.exe",
            "powershell",
            ".bat",
            "WScript.Shell",
            "VirtualAllocEx",
            "CreateProcessWithTokenW",
        ] {
            assert!(
                !contains_ascii_or_utf16le_ci(&rel_bytes, forbidden),
                "forbidden SEC-11 string {forbidden:?} found in release-small Uninstall.exe"
            );
        }
        let rel_sections = find_pe_sections(&rel_bytes);
        let rel_text = rel_sections
            .iter()
            .find(|(n, _, _)| n == ".text")
            .expect(".text in release-small");
        let rel_text_slice = &rel_bytes[rel_text.1 as usize..(rel_text.1 + rel_text.2) as usize];
        assert!(!contains_ascii_or_utf16le_ci(
            rel_text_slice,
            "IsDebuggerPresent"
        ));
    }

    // Hard cleanup failure (non-directory install target) MUST fail closed with Err & non-zero exit code
    let not_a_dir = tmp.path().join("regular_file_not_dir.txt");
    std::fs::write(&not_a_dir, b"preserve-file").unwrap();
    let fail_opts = UninstallOptions {
        silent: true,
        no_registry: true,
        install_dir: Some(not_a_dir.clone()),
        ..UninstallOptions::default()
    };
    assert!(
        execute_uninstall(&not_a_dir, None, &fail_opts).is_err(),
        "execute_uninstall must return Err on hard cleanup failure"
    );
    let rc_direct = run_uninstaller(&[
        OsString::from("Uninstall.exe"),
        OsString::from("--shihab-silent"),
        OsString::from("--shihab-no-registry"),
        OsString::from("--shihab-install-dir"),
        not_a_dir.as_os_str().to_os_string(),
    ]);
    assert_eq!(
        rc_direct, 1,
        "run_uninstaller must return 1 on hard cleanup failure"
    );
    let fail_proc = Command::new(exe_path)
        .args([
            "--shihab-silent",
            "--shihab-no-registry",
            "--shihab-install-dir",
        ])
        .arg(&not_a_dir)
        .status()
        .expect("run Uninstall.exe on non-dir failure");
    assert_eq!(
        fail_proc.code(),
        Some(1),
        "Uninstall.exe must exit 1 when cleanup fails"
    );
    assert!(not_a_dir.exists(), "regular file must remain intact");
}

#[test]
fn ownership_allowlist_and_elevated_reboot_delete_guards_hold() {
    let tmp = tempfile::tempdir().unwrap();

    // 1. Unowned directory (no mdm.exe and not in registered InstallLocation) MUST be refused.
    let unowned = tmp.path().join("PersonalDocs");
    std::fs::create_dir_all(&unowned).unwrap();
    let user_pdf = unowned.join("taxes.pdf");
    std::fs::write(&user_pdf, b"%PDF-1.7").unwrap();
    assert!(!is_owned_uninstall_dir_with_locations(&unowned, &[]));
    assert!(cleanup_install_directory(&unowned, None).is_err());
    assert_eq!(std::fs::read(&user_pdf).unwrap(), b"%PDF-1.7");

    // 2. Owned directory with mixed MHS + unrelated user files deletes ONLY allowlisted MHS entries.
    let mixed = tmp.path().join("MixedInstallDir");
    let ext = mixed.join("extension");
    let custom_sub = mixed.join("my_custom_work");
    std::fs::create_dir_all(&ext).unwrap();
    std::fs::create_dir_all(&custom_sub).unwrap();
    std::fs::write(mixed.join("mdm.exe"), b"MZ-MDM").unwrap();
    std::fs::write(mixed.join("README.md"), b"readme").unwrap();
    std::fs::write(ext.join("manifest.json"), b"{}").unwrap();
    std::fs::write(mixed.join("notes.txt"), b"keep-notes").unwrap();
    std::fs::write(custom_sub.join("data.bin"), b"keep-data").unwrap();

    assert!(is_owned_uninstall_dir_with_locations(&mixed, &[]));
    let outcome = cleanup_install_directory(&mixed, None).expect("allowlisted cleanup");
    assert_eq!(outcome.failures, 0);
    assert!(!mixed.join("mdm.exe").exists());
    assert!(!mixed.join("README.md").exists());
    assert!(!ext.exists());
    assert!(mixed.exists(), "install dir with user files must remain");
    assert_eq!(
        std::fs::read(mixed.join("notes.txt")).unwrap(),
        b"keep-notes"
    );
    assert_eq!(
        std::fs::read(custom_sub.join("data.bin")).unwrap(),
        b"keep-data"
    );

    // 3. Registered InstallLocation without mdm.exe on disk is recognized as owned.
    let reg_dir = tmp.path().join("RegisteredMhsDir");
    std::fs::create_dir_all(reg_dir.join("extension")).unwrap();
    std::fs::write(reg_dir.join("README.md"), b"readme").unwrap();
    std::fs::write(reg_dir.join("extension").join("manifest.json"), b"{}").unwrap();
    assert!(is_owned_uninstall_dir_with_locations(
        &reg_dir,
        std::slice::from_ref(&reg_dir)
    ));
    let reg_outcome = cleanup_install_directory_with_locations_and_scheduler(
        &reg_dir,
        std::slice::from_ref(&reg_dir),
        None,
        |_| false,
    )
    .expect("registered location cleanup");
    assert_eq!(reg_outcome.failures, 0);
    assert!(!reg_dir.exists());

    // 4. Elevated MOVEFILE_DELAY_UNTIL_REBOOT guard rejects user-writable paths and accepts Program Files subdirs.
    assert!(!is_safe_for_elevated_reboot_delete(&tmp.path().join("MHS")));
    if let Some(localapp) = std::env::var_os("LOCALAPPDATA") {
        assert!(!is_safe_for_elevated_reboot_delete(
            &PathBuf::from(localapp)
                .join("Programs")
                .join("MHS Download Manager")
        ));
    }
    if let Some(pf) = std::env::var_os("ProgramFiles") {
        assert!(!is_safe_for_elevated_reboot_delete(Path::new(&pf)));
        assert!(is_safe_for_elevated_reboot_delete(
            &PathBuf::from(pf)
                .join("MHS Download Manager")
                .join("Uninstall.exe")
        ));
    }
}

#[test]
fn install_manifest_json_is_allowlisted_and_cleanly_removed_on_uninstall() {
    assert!(is_allowlisted_mhs_root_entry(
        "install_manifest.json",
        false
    ));
    assert!(is_allowlisted_mhs_root_entry(
        "INSTALL_MANIFEST.JSON",
        false
    ));
    assert!(!is_allowlisted_mhs_root_entry(
        "install_manifest.json",
        true
    ));

    let tmp = tempfile::tempdir().unwrap();
    let install_dir = tmp.path().join("MHS_With_Manifest");
    std::fs::create_dir_all(install_dir.join("extension")).unwrap();
    std::fs::write(install_dir.join("mdm.exe"), b"MZ-MDM").unwrap();
    std::fs::write(install_dir.join("README.md"), b"readme").unwrap();
    std::fs::write(install_dir.join("LICENSE"), b"mit").unwrap();
    std::fs::write(
        install_dir.join("install_manifest.json"),
        br#"{"schema_version":1,"app_version":"2.2.0","relative_files":["mdm.exe"]}"#,
    )
    .unwrap();
    std::fs::write(install_dir.join("extension").join("manifest.json"), b"{}").unwrap();

    let outcome = cleanup_install_directory(&install_dir, None)
        .expect("cleanup_install_directory removes install_manifest.json");
    assert_eq!(
        outcome,
        CleanupOutcome {
            skipped_self: false,
            scheduled_reboot: false,
            failures: 0,
        }
    );
    assert!(!install_dir.join("install_manifest.json").exists());
    assert!(
        !install_dir.exists(),
        "install_dir must be completely removed with zero leftovers"
    );

    // End-to-end check with the compiled Uninstall.exe binary.
    let exe_path = Path::new(env!("CARGO_BIN_EXE_Uninstall"));
    let target = tmp.path().join("BinUninstallWithManifest");
    std::fs::create_dir_all(target.join("extension")).unwrap();
    std::fs::write(target.join("mdm.exe"), b"MZ-MDM").unwrap();
    std::fs::write(
        target.join("install_manifest.json"),
        br#"{"schema_version":1,"app_version":"2.2.0","relative_files":["mdm.exe"]}"#,
    )
    .unwrap();
    std::fs::write(target.join("extension").join("manifest.json"), b"{}").unwrap();

    let status = Command::new(exe_path)
        .args([
            "--shihab-silent",
            "--shihab-no-registry",
            "--shihab-install-dir",
        ])
        .arg(&target)
        .status()
        .expect("run Uninstall.exe with install_manifest.json");
    assert!(status.success(), "Uninstall.exe failed: {status}");
    assert!(
        !target.exists(),
        "target install dir with install_manifest.json must be removed"
    );
}
