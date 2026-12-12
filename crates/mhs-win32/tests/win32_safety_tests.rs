#![allow(clippy::bool_assert_comparison)]

use std::ffi::OsStr;
use std::net::TcpListener;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawSocket;
use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(feature = "full")]
use std::sync::Arc;
use std::sync::Mutex;
#[cfg(feature = "full")]
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static SPAWN_GATE: Mutex<()> = Mutex::new(());

use mhs_win32::error::Win32Error;
use mhs_win32::fs_ops::{
    DISK_SAFETY_MARGIN_BYTES, FAT32_MAX_FILE_SIZE_BYTES, check_disk_preflight,
    get_long_path_no_verbatim, has_reparse_point_in_path, move_file_atomic, move_file_no_replace,
    open_pinned_read_only_no_inherit, safe_delete_dir_no_follow, strip_verbatim_prefix,
    write_zone_identifier,
};
use mhs_win32::mutex::{
    INSTALLER_ACTIVE_MUTEX_NAME, InstanceMutex, acquire_installer_mutex, is_installer_mutex_active,
    is_named_mutex_active,
};
use mhs_win32::process::{
    build_windows_command_line, disable_handle_inheritance, get_loopback_listener_pid,
    is_handle_inheritable, query_process_image_path, quote_windows_arg,
};
use mhs_win32::registry::{
    CHROMIUM_NATIVE_HOST_KEYS, GECKO_NATIVE_HOST_KEYS, RegHive, RegView, reg_delete_tree,
    reg_delete_value, reg_read_dword, reg_read_sz, reg_write_dword, reg_write_sz,
};

#[cfg(feature = "installer-full")]
use mhs_win32::shell_link::{
    ShortcutSpec, create_or_update_shortcut, notify_shell_icon_cache,
    refresh_shortcut_icon_location, try_get_shortcut_target_path,
};

#[cfg(feature = "full")]
use mhs_win32::acl::{
    apply_restricted_dir_acl, apply_restricted_file_acl, create_restricted_file,
    get_local_app_data_dir, get_netbios_computer_name, get_windows_user_name, inspect_file_dacl,
};
#[cfg(feature = "full")]
use mhs_win32::dpapi::{dpapi_protect, dpapi_unprotect};
#[cfg(feature = "full")]
use mhs_win32::fs_sparse::SparsePartFile;
#[cfg(feature = "full")]
use mhs_win32::job_object::ScopedJobObject;
#[cfg(feature = "full")]
use mhs_win32::power::{PowerAwakeGuard, schedule_wake_timer};
#[cfg(feature = "full")]
use mhs_win32::watchdog::{
    HEARTBEAT_MMF_SIZE_BYTES, HeartbeatMapping, current_utc_dotnet_ticks, heartbeat_mapping_name,
    run_crash_watchdog, scrub_sensitive_text,
};

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn create_junction(link_path: &Path, target_path: &Path) {
    let status = {
        let _gate = SPAWN_GATE.lock().unwrap_or_else(|e| e.into_inner());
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
        status.status.success(),
        "mklink /J failed: stdout={} stderr={}",
        String::from_utf8_lossy(&status.stdout),
        String::from_utf8_lossy(&status.stderr)
    );
}

#[cfg(feature = "full")]
#[test]
fn dpapi_roundtrip_and_zeroize_before_localfree() {
    let entropy = b"MHS.DownloadManager.ShihabSecretsVault.v2";
    assert_eq!(entropy.len(), 41);

    let cases: &[&[u8]] = &[
        b"",
        b"ascii-secret-password-123!",
        "বাংলাদেশ-মুহাম্মদ-🔐".as_bytes(),
        b"dpapi2:prefix-must-not-confuse-raw-bytes",
        &[0x00, 0x01, 0xFF, 0xFE, 0x00, 0x7F, 0x80],
    ];

    for &plain in cases {
        let cipher = dpapi_protect(plain, entropy).expect("dpapi_protect");
        assert!(!cipher.is_empty());
        assert_ne!(cipher.as_slice(), plain);

        let recovered = dpapi_unprotect(&cipher, entropy).expect("dpapi_unprotect");
        assert_eq!(recovered.as_slice(), plain);

        // Wrong entropy MUST fail closed
        let wrong_entropy_err = dpapi_unprotect(&cipher, b"wrong-entropy").unwrap_err();
        assert!(matches!(
            wrong_entropy_err,
            Win32Error::Win32 { .. } | Win32Error::Dpapi(_)
        ));
    }

    // Tampered ciphertext MUST fail closed
    let mut tampered = dpapi_protect(b"hello-world", entropy).unwrap();
    let mid = tampered.len() / 2;
    tampered[mid] ^= 0x55;
    assert!(dpapi_unprotect(&tampered, entropy).is_err());

    // Corrupted non-DPAPI blob MUST fail closed
    assert!(dpapi_unprotect(b"not-valid-dpapi-blob", entropy).is_err());
}

#[cfg(feature = "full")]
fn inspect_dacl_sids_and_control(path: &Path) -> (u16, Vec<(String, u32)>) {
    use std::ptr;
    use windows_sys::Win32::Foundation::{ERROR_SUCCESS, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, GetNamedSecurityInfoW, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
        DACL_SECURITY_INFORMATION, GetAce, GetAclInformation, GetSecurityDescriptorControl,
        PSECURITY_DESCRIPTOR, PSID,
    };

    let wide = to_wide_null(path.as_os_str());
    let mut pdacl: *mut ACL = ptr::null_mut();
    let mut psd: PSECURITY_DESCRIPTOR = ptr::null_mut();

    let status = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut pdacl,
            ptr::null_mut(),
            &mut psd,
        )
    };
    assert_eq!(status, ERROR_SUCCESS, "GetNamedSecurityInfoW failed");

    struct SdGuard(PSECURITY_DESCRIPTOR);
    impl Drop for SdGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    LocalFree(self.0);
                }
            }
        }
    }
    let _sd_guard = SdGuard(psd);

    let mut control: u16 = 0;
    let mut revision: u32 = 0;
    let ok_ctrl = unsafe { GetSecurityDescriptorControl(psd, &mut control, &mut revision) };
    assert_ne!(ok_ctrl, 0, "GetSecurityDescriptorControl failed");

    assert!(!pdacl.is_null(), "DACL must be present");
    let mut size_info = ACL_SIZE_INFORMATION {
        AceCount: 0,
        AclBytesInUse: 0,
        AclBytesFree: 0,
    };
    let ok_acl = unsafe {
        GetAclInformation(
            pdacl,
            (&mut size_info as *mut ACL_SIZE_INFORMATION).cast(),
            std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    };
    assert_ne!(ok_acl, 0, "GetAclInformation failed");

    let mut entries = Vec::new();
    for idx in 0..size_info.AceCount {
        let mut ace_ptr: *mut std::ffi::c_void = ptr::null_mut();
        let ok_ace = unsafe { GetAce(pdacl, idx, &mut ace_ptr) };
        assert_ne!(ok_ace, 0, "GetAce failed");

        let ace = unsafe { &*(ace_ptr as *const ACCESS_ALLOWED_ACE) };
        let sid_ptr = (&ace.SidStart as *const u32) as PSID;
        let mut sid_str_ptr: *mut u16 = ptr::null_mut();
        let ok_sid = unsafe { ConvertSidToStringSidW(sid_ptr, &mut sid_str_ptr) };
        assert_ne!(ok_sid, 0, "ConvertSidToStringSidW failed");

        struct SidStrGuard(*mut u16);
        impl Drop for SidStrGuard {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe {
                        LocalFree(self.0.cast());
                    }
                }
            }
        }
        let _sid_guard = SidStrGuard(sid_str_ptr);

        let mut len = 0usize;
        unsafe {
            while *sid_str_ptr.add(len) != 0 {
                len += 1;
            }
        }
        let slice = unsafe { std::slice::from_raw_parts(sid_str_ptr, len) };
        let sid_string = String::from_utf16_lossy(slice);
        entries.push((sid_string, ace.Mask));
    }

    (control, entries)
}

#[cfg(feature = "full")]
fn current_user_sid_string() -> String {
    use std::ptr;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_INSUFFICIENT_BUFFER, HANDLE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token: HANDLE = ptr::null_mut();
    let ok_open = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    assert_ne!(ok_open, 0);

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }
    let _tok = HandleGuard(token);

    let mut needed = 0u32;
    unsafe {
        GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut needed);
    }
    assert!(needed > 0);
    let mut buf = vec![
        0usize;
        (needed as usize)
            .div_ceil(std::mem::size_of::<usize>())
            .max(1)
    ];
    let byte_cap = (buf.len() * std::mem::size_of::<usize>()) as u32;
    let ok_info = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            byte_cap,
            &mut needed,
        )
    };
    assert_ne!(ok_info, 0);
    let _ = ERROR_INSUFFICIENT_BUFFER;
    let tu = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
    let mut sid_w: *mut u16 = ptr::null_mut();
    assert_ne!(
        unsafe { ConvertSidToStringSidW(tu.User.Sid, &mut sid_w) },
        0
    );
    let mut len = 0usize;
    unsafe {
        while *sid_w.add(len) != 0 {
            len += 1;
        }
    }
    let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(sid_w, len) });
    unsafe {
        LocalFree(sid_w.cast());
    }
    s
}

#[cfg(feature = "full")]
#[test]
fn restricted_file_acl_has_only_user_and_system_and_blocks_junction() {
    use std::io::Write;
    use windows_sys::Win32::Security::SE_DACL_PROTECTED;
    use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;

    let tmp = tempfile::tempdir().expect("tempdir");
    let secret_file = tmp.path().join("vault.key");

    {
        let mut f = create_restricted_file(&secret_file).expect("create_restricted_file");
        f.write_all(&[0x42u8; 32]).unwrap();
        f.sync_all().unwrap();
    }

    let (control, entries) = inspect_dacl_sids_and_control(&secret_file);
    assert_ne!(
        control & SE_DACL_PROTECTED,
        0,
        "SE_DACL_PROTECTED must be set atomically at CreateFileW time"
    );
    assert_eq!(
        entries.len(),
        2,
        "DACL must contain ONLY CurrentUser and LocalSystem ACEs, got: {entries:?}"
    );
    let user_sid = current_user_sid_string();
    let sids: Vec<&str> = entries.iter().map(|(s, _)| s.as_str()).collect();
    assert!(sids.contains(&user_sid.as_str()), "missing user SID");
    assert!(sids.contains(&"S-1-5-18"), "missing LocalSystem SID");
    for (_, mask) in &entries {
        assert_eq!(*mask, FILE_ALL_ACCESS);
    }

    // Re-applying on regular file and dir works and keeps protected 2-ACE DACL
    apply_restricted_file_acl(&secret_file).expect("apply_restricted_file_acl");
    let protected_dir = tmp.path().join("protected_dir");
    std::fs::create_dir_all(&protected_dir).unwrap();
    apply_restricted_dir_acl(&protected_dir).expect("apply_restricted_dir_acl");
    let (dir_ctrl, dir_entries) = inspect_dacl_sids_and_control(&protected_dir);
    assert_ne!(dir_ctrl & SE_DACL_PROTECTED, 0);
    assert_eq!(dir_entries.len(), 2);

    // Pre-planted NTFS junction MUST fail closed (SEC-02)
    let junc_target = tmp.path().join("real_target");
    let junc_link = tmp.path().join("evil_junction");
    std::fs::create_dir_all(&junc_target).unwrap();
    create_junction(&junc_link, &junc_target);

    let through_junction = junc_link.join("vault.key");
    assert!(has_reparse_point_in_path(&through_junction));
    let err = create_restricted_file(&through_junction).unwrap_err();
    assert!(
        matches!(err, Win32Error::ReparsePointDetected(_)),
        "expected ReparsePointDetected, got {err:?}"
    );
    assert!(
        !junc_target.join("vault.key").exists(),
        "must not write through junction"
    );
    assert!(matches!(
        apply_restricted_dir_acl(&junc_link),
        Err(Win32Error::ReparsePointDetected(_))
    ));
}

#[cfg(feature = "full")]
#[test]
fn create_restricted_file_overwrites_truncates_and_hardens_existing_file() {
    use std::io::Write;
    use windows_sys::Win32::Security::SE_DACL_PROTECTED;
    use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;

    let tmp = tempfile::tempdir().expect("tempdir");
    let existing = tmp.path().join("existing_secret.key");

    // Pre-create a regular file with default (inherited) ACL and 1024 bytes of stale content.
    std::fs::write(&existing, vec![0xAAu8; 1024]).unwrap();
    assert_eq!(std::fs::metadata(&existing).unwrap().len(), 1024);

    // Overwriting with `create_restricted_file` MUST verify non-reparse, harden DACL, and truncate to 0.
    {
        let mut f = create_restricted_file(&existing).expect("overwrite existing restricted file");
        assert_eq!(
            f.metadata().unwrap().len(),
            0,
            "existing file must be truncated to 0 bytes"
        );
        f.write_all(b"fresh-secret").unwrap();
        f.sync_all().unwrap();
    }

    assert_eq!(std::fs::read(&existing).unwrap(), b"fresh-secret");
    let (control, entries) = inspect_dacl_sids_and_control(&existing);
    assert_ne!(
        control & SE_DACL_PROTECTED,
        0,
        "SE_DACL_PROTECTED must be applied to overwritten existing file"
    );
    assert_eq!(
        entries.len(),
        2,
        "overwritten file DACL must contain ONLY CurrentUser and LocalSystem, got: {entries:?}"
    );
    let user_sid = current_user_sid_string();
    let sids: Vec<&str> = entries.iter().map(|(s, _)| s.as_str()).collect();
    assert!(sids.contains(&user_sid.as_str()));
    assert!(sids.contains(&"S-1-5-18"));
    for (_, mask) in &entries {
        assert_eq!(*mask, FILE_ALL_ACCESS);
    }
}

#[cfg(feature = "full")]
#[test]
fn power_awake_guard_safe_across_different_os_threads() {
    // Acquire on Thread A, drop on Thread B (Trap 3: no thread-affinity leak under Tokio)
    let guard = std::thread::spawn(|| {
        PowerAwakeGuard::acquire("MHS Download Manager active transfer test")
            .expect("PowerAwakeGuard::acquire")
    })
    .join()
    .expect("acquire thread panicked");

    std::thread::spawn(move || {
        drop(guard);
    })
    .join()
    .expect("drop thread panicked");

    // Wake timer in the future (2 seconds ahead)
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let timer = schedule_wake_timer(now_secs + 60).expect("schedule_wake_timer");
    timer.cancel();

    // Past/negative invalid timestamp must reject cleanly rather than underflowing
    assert!(schedule_wake_timer(-999_999_999_999).is_err());
}

#[cfg(feature = "full")]
#[test]
fn job_child_helper_noop_unless_env_set() {
    let Some(mode) = std::env::var_os("MHS_WIN32_CHILD_MODE") else {
        return;
    };
    let mode = mode.to_string_lossy();
    if mode == "grandchild_sleep" {
        std::thread::sleep(Duration::from_secs(30));
        return;
    }
    if mode == "spawn_grandchild" {
        use std::io::Write;
        let exe = std::env::current_exe().unwrap();
        let pid_file = PathBuf::from(std::env::var_os("MHS_PID_FILE").unwrap());
        let mut grandchild = Command::new(exe)
            .args([
                "--exact",
                "job_child_helper_noop_unless_env_set",
                "--nocapture",
            ])
            .env("MHS_WIN32_CHILD_MODE", "grandchild_sleep")
            .spawn()
            .expect("spawn grandchild");
        let gc_pid = grandchild.id();
        std::fs::write(&pid_file, gc_pid.to_string()).unwrap();
        println!("MHS_CHILD_READY");
        let _ = std::io::stdout().flush();
        let _ = grandchild.wait();
    } else if mode == "spawn_mixed_env_override" {
        let exe = std::env::current_exe().unwrap();
        let job = ScopedJobObject::new().unwrap();
        let mut child = job
            .spawn_command_in_job(
                &exe,
                &[
                    "--exact".to_string(),
                    "job_child_helper_noop_unless_env_set".to_string(),
                    "--nocapture".to_string(),
                ],
                &[
                    (
                        "MHS_WIN32_CHILD_MODE".to_string(),
                        "inspect_mixed_env".to_string(),
                    ),
                    ("MHS_MIXED_VAR".to_string(), "overridden-val".to_string()),
                    (
                        "HTTP_PROXY".to_string(),
                        "http://127.0.0.1:9999".to_string(),
                    ),
                    ("COMSPEC".to_string(), "overridden_comspec".to_string()),
                ],
                None,
            )
            .expect("spawn inspect_mixed_env child");
        let mut out = String::new();
        {
            use std::io::Read;
            child
                .take_stdout()
                .unwrap()
                .read_to_string(&mut out)
                .unwrap();
        }
        let code = child.wait().unwrap();
        assert_eq!(code, 0, "inspect_mixed_env failed: {out}");
        assert!(out.contains("ENV_OVERRIDE_OK"), "missing marker: {out}");
    } else if mode == "inspect_mixed_env" {
        use std::io::Write;
        let vars: Vec<(String, String)> = std::env::vars_os()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect();
        let mixed: Vec<&(String, String)> = vars
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("MHS_MIXED_VAR"))
            .collect();
        let proxy: Vec<&(String, String)> = vars
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("HTTP_PROXY"))
            .collect();
        let comspec: Vec<&(String, String)> = vars
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("COMSPEC"))
            .collect();
        assert_eq!(mixed.len(), 1, "duplicate MHS_MIXED_VAR entries: {mixed:?}");
        assert_eq!(mixed[0].1, "overridden-val");
        assert_eq!(proxy.len(), 1, "duplicate HTTP_PROXY entries: {proxy:?}");
        assert_eq!(proxy[0].1, "http://127.0.0.1:9999");
        assert_eq!(comspec.len(), 1, "duplicate COMSPEC entries: {comspec:?}");
        assert_eq!(comspec[0].1, "overridden_comspec");
        println!("ENV_OVERRIDE_OK");
        let _ = std::io::stdout().flush();
    }
}

#[cfg(feature = "full")]
#[test]
fn scoped_job_object_env_override_replaces_mixed_case_without_duplicates() {
    use std::io::Read;
    let job = ScopedJobObject::new().expect("ScopedJobObject::new");
    let exe = std::env::current_exe().unwrap();

    // Step 1: seed mixed-case `Mhs_Mixed_Var` and `http_proxy` (plus inherited Windows `ComSpec`)
    // in Child 1, which then spawns Child 2 via `ScopedJobObject` overriding uppercase keys.
    let mut child = job
        .spawn_command_in_job(
            &exe,
            &[
                "--exact".to_string(),
                "job_child_helper_noop_unless_env_set".to_string(),
                "--nocapture".to_string(),
            ],
            &[
                (
                    "MHS_WIN32_CHILD_MODE".to_string(),
                    "spawn_mixed_env_override".to_string(),
                ),
                ("Mhs_Mixed_Var".to_string(), "initial-val".to_string()),
                (
                    "http_proxy".to_string(),
                    "http://127.0.0.1:1111".to_string(),
                ),
            ],
            None,
        )
        .expect("spawn_command_in_job");

    let mut stdout_str = String::new();
    child
        .take_stdout()
        .unwrap()
        .read_to_string(&mut stdout_str)
        .unwrap();
    let code = child.wait().unwrap();
    assert_eq!(
        code, 0,
        "mixed-case env override child failed: {stdout_str}"
    );
}

#[cfg(feature = "full")]
fn is_pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h.is_null() {
        return false;
    }
    let mut exit_code: u32 = 0;
    let ok = unsafe { GetExitCodeProcess(h, &mut exit_code) };
    unsafe {
        CloseHandle(h);
    }
    ok != 0 && exit_code == STILL_ACTIVE as u32
}

#[cfg(feature = "full")]
#[test]
fn scoped_job_object_kills_child_and_grandchild_and_blocks_socket_inheritance() {
    use std::io::BufRead;
    use windows_sys::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation};

    let tmp = tempfile::tempdir().unwrap();
    let pid_file = tmp.path().join("grandchild.pid");

    // Bind a loopback listener and FORCE it inheritable to prove PROC_THREAD_ATTRIBUTE_HANDLE_LIST blocks leakage!
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral listener");
    let port = listener.local_addr().unwrap().port();
    let raw_sock = listener.as_raw_socket() as isize;

    let job = ScopedJobObject::new().expect("ScopedJobObject::new");
    let exe = std::env::current_exe().unwrap();
    let args = vec![
        "--exact".to_string(),
        "job_child_helper_noop_unless_env_set".to_string(),
        "--nocapture".to_string(),
    ];
    let envs = vec![
        (
            "MHS_WIN32_CHILD_MODE".to_string(),
            "spawn_grandchild".to_string(),
        ),
        (
            "MHS_PID_FILE".to_string(),
            pid_file.to_string_lossy().into_owned(),
        ),
    ];

    // Hold SPAWN_GATE only across the window where `raw_sock` has HANDLE_FLAG_INHERIT=1
    // so sibling test threads calling std::process::Command cannot inherit it.
    let mut child = {
        let _gate = SPAWN_GATE.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            assert_ne!(
                SetHandleInformation(raw_sock as HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT),
                0
            );
        }
        assert!(is_handle_inheritable(raw_sock).unwrap());
        let spawned = job
            .spawn_command_in_job(&exe, &args, &envs, None)
            .expect("spawn_command_in_job");
        disable_handle_inheritance(raw_sock).unwrap();
        spawned
    };
    let child_pid = child.pid();

    let stdout = child.take_stdout().expect("child stdout");
    let mut reader = std::io::BufReader::new(stdout);
    let mut all_out = String::new();
    let mut found_ready = false;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).expect("read child stdout line");
        if n == 0 {
            break;
        }
        all_out.push_str(&line);
        if line.trim() == "MHS_CHILD_READY" {
            found_ready = true;
            break;
        }
    }
    assert!(
        found_ready,
        "child did not emit MHS_CHILD_READY; captured stdout={all_out:?}"
    );

    let gc_pid: u32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(is_pid_alive(child_pid), "child must be alive");
    assert!(is_pid_alive(gc_pid), "grandchild must be alive");

    // Drop the parent listener WHILE child & grandchild are alive:
    // if either inherited `raw_sock`, the kernel TCP listener table keeps `port` bound and re-bind fails!
    drop(listener);
    assert_eq!(
        get_loopback_listener_pid(port).unwrap(),
        None,
        "child or grandchild inherited listening socket on port {port}"
    );
    let rebound = TcpListener::bind(("127.0.0.1", port))
        .expect("re-binding port while child/grandchild live proves zero socket handle leakage");
    drop(rebound);

    // Dropping ScopedJobObject MUST kill both child and grandchild immediately
    drop(job);

    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while (is_pid_alive(child_pid) || is_pid_alive(gc_pid)) && std::time::Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !is_pid_alive(child_pid),
        "child PID {child_pid} survived ScopedJobObject drop"
    );
    assert!(
        !is_pid_alive(gc_pid),
        "grandchild PID {gc_pid} survived ScopedJobObject drop"
    );

    let _ = child.wait_timeout(1000);
}

#[cfg(feature = "full")]
#[test]
fn sparse_overlapped_concurrent_writes_and_read_at_exact() {
    let tmp = tempfile::tempdir().unwrap();
    let part_path = tmp.path().join("concurrent.mhs.part");

    let total_len: u64 = 16 * 1024 * 1024; // 16 MiB sparse region
    let file = Arc::new(
        SparsePartFile::open_or_create(&part_path, Some(total_len), true)
            .expect("SparsePartFile::open_or_create"),
    );
    assert_eq!(file.len().unwrap(), total_len);

    // 8 concurrent OS threads writing non-overlapping 4 KiB blocks at staggered offsets across 16 MiB
    let mut threads = Vec::new();
    for worker_id in 0..8usize {
        let f = Arc::clone(&file);
        threads.push(std::thread::spawn(move || {
            for step in 0..32usize {
                let block_idx = step * 8 + worker_id;
                let offset = (block_idx as u64) * 65536 + 123;
                let mut payload = vec![0u8; 4096];
                for (i, b) in payload.iter_mut().enumerate() {
                    *b = ((worker_id * 31 + step * 17 + i) & 0xFF) as u8;
                }
                f.write_all_at(offset, &payload).expect("write_all_at");
            }
        }));
    }
    for t in threads {
        t.join().unwrap();
    }
    file.flush_all().expect("flush_all");

    // Verify exact 64-byte resume overlap read & full blocks across workers
    let mut check_buf = vec![0u8; 4096];
    for worker_id in 0..8usize {
        for step in 0..32usize {
            let block_idx = step * 8 + worker_id;
            let offset = (block_idx as u64) * 65536 + 123;
            let read_n = file
                .read_exact_at(offset, &mut check_buf)
                .expect("read_exact_at");
            assert_eq!(read_n, 4096);
            for (i, &b) in check_buf.iter().enumerate() {
                let expected = ((worker_id * 31 + step * 17 + i) & 0xFF) as u8;
                assert_eq!(
                    b, expected,
                    "mismatch at worker={worker_id} step={step} byte={i}"
                );
            }

            // 64-byte resume overlap check at tail of block
            let mut overlap = [0u8; 64];
            let n64 = file
                .read_exact_at(offset + 4096 - 64, &mut overlap)
                .unwrap();
            assert_eq!(n64, 64);
            assert_eq!(&overlap, &check_buf[4096 - 64..]);
        }
    }

    // EOF partial read returns exact remaining bytes
    let mut tail = [0u8; 128];
    let eof_read = file.read_exact_at(total_len - 37, &mut tail).unwrap();
    assert_eq!(eof_read, 37);
}

#[test]
fn installer_mutex_active_and_instance_mutex_exclusivity() {
    use std::ptr;
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        DENY_ACCESS, EXPLICIT_ACCESS_W, SetEntriesInAclW, TRUSTEE_IS_SID, TRUSTEE_IS_USER,
        TRUSTEE_W,
    };
    use windows_sys::Win32::Security::{
        ACL, InitializeSecurityDescriptor, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
        SECURITY_DESCRIPTOR, SetSecurityDescriptorDacl,
    };
    use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
    use windows_sys::Win32::System::Threading::{
        CreateMutexW, GetCurrentProcess, OpenProcessToken,
    };

    // 1. InstanceMutex exclusivity across threads & wait_ms behavior
    let test_port: u16 = 59_123;
    let first = InstanceMutex::try_acquire(test_port, 0)
        .expect("first try_acquire")
        .expect("must acquire free instance mutex");

    let second_same_thread = InstanceMutex::try_acquire(test_port, 0).expect("second same-thread");
    assert!(second_same_thread.is_none(), "must reject duplicate lock");

    let second_cross_thread = std::thread::spawn(move || {
        InstanceMutex::try_acquire(test_port, 50).expect("cross-thread try_acquire")
    })
    .join()
    .unwrap();
    assert!(
        second_cross_thread.is_none(),
        "cross-thread try_acquire while held must return None"
    );

    drop(first);
    let reacquired = InstanceMutex::try_acquire(test_port, 200)
        .expect("reacquire after drop")
        .expect("must acquire after previous owner dropped");
    drop(reacquired);

    // 2. Installer mutex lifecycle
    assert_eq!(
        INSTALLER_ACTIVE_MUTEX_NAME,
        r"Local\ShihabMehediIDM_InstallerActive"
    );
    if !is_installer_mutex_active() {
        let inst_guard = acquire_installer_mutex()
            .expect("acquire_installer_mutex")
            .expect("acquire fresh installer mutex");
        assert!(is_installer_mutex_active());
        drop(inst_guard);
    }

    // 3. Trap 10: Kernel ERROR_ACCESS_DENIED (5) on OpenMutexW MUST return true!
    // Create a mutex whose DACL explicitly denies SYNCHRONIZE to the current user,
    // causing OpenMutexW(SYNCHRONIZE, ...) to fail with ERROR_ACCESS_DENIED (5).
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};

    let mut tok = ptr::null_mut();
    assert_ne!(
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) },
        0
    );
    let mut needed = 0u32;
    unsafe { GetTokenInformation(tok, TokenUser, ptr::null_mut(), 0, &mut needed) };
    let mut tok_buf = vec![
        0usize;
        (needed as usize)
            .div_ceil(std::mem::size_of::<usize>())
            .max(1)
    ];
    let tok_cap = (tok_buf.len() * std::mem::size_of::<usize>()) as u32;
    assert_ne!(
        unsafe {
            GetTokenInformation(
                tok,
                TokenUser,
                tok_buf.as_mut_ptr().cast(),
                tok_cap,
                &mut needed,
            )
        },
        0
    );
    unsafe { CloseHandle(tok) };
    let tu = unsafe { &*(tok_buf.as_ptr().cast::<TOKEN_USER>()) };

    let ea = EXPLICIT_ACCESS_W {
        grfAccessPermissions: SYNCHRONIZE,
        grfAccessMode: DENY_ACCESS,
        grfInheritance: 0,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: ptr::null_mut(),
            MultipleTrusteeOperation: 0,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_USER,
            ptstrName: tu.User.Sid.cast(),
        },
    };
    let mut pacl: *mut ACL = ptr::null_mut();
    assert_eq!(
        unsafe { SetEntriesInAclW(1, &ea, ptr::null(), &mut pacl) },
        0
    );
    let mut sd: SECURITY_DESCRIPTOR = unsafe { std::mem::zeroed() };
    assert_ne!(
        unsafe {
            InitializeSecurityDescriptor(
                (&mut sd as *mut SECURITY_DESCRIPTOR).cast::<std::ffi::c_void>()
                    as PSECURITY_DESCRIPTOR,
                1,
            )
        },
        0
    );
    assert_ne!(
        unsafe {
            SetSecurityDescriptorDacl(
                (&mut sd as *mut SECURITY_DESCRIPTOR).cast::<std::ffi::c_void>()
                    as PSECURITY_DESCRIPTOR,
                1,
                pacl,
                0,
            )
        },
        0
    );
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: (&mut sd as *mut SECURITY_DESCRIPTOR).cast(),
        bInheritHandle: 0,
    };

    let denied_name = format!(r"Local\ShihabTest_AccessDenied_{}", std::process::id());
    let wide_denied = to_wide_null(OsStr::new(&denied_name));
    let h_denied = unsafe { CreateMutexW(&sa, 0, wide_denied.as_ptr()) };
    unsafe { LocalFree(pacl.cast()) };
    assert!(
        !h_denied.is_null(),
        "CreateMutexW with DENY SYNCHRONIZE failed"
    );

    // Verify OpenMutexW(SYNCHRONIZE) really hits ERROR_ACCESS_DENIED, and is_named_mutex_active returns true!
    assert!(
        is_named_mutex_active(&denied_name),
        "ERROR_ACCESS_DENIED (5) on OpenMutexW MUST be treated as active (Trap 10)"
    );
    unsafe { CloseHandle(h_denied) };
    assert!(!is_named_mutex_active(&denied_name));
}

#[cfg(feature = "full")]
#[test]
fn netbios_computer_name_is_uppercase_max_15_chars() {
    let name = get_netbios_computer_name().expect("get_netbios_computer_name");
    assert!(!name.is_empty());
    assert!(
        name.chars().count() <= 15,
        "NetBIOS name {name:?} exceeds 15 chars"
    );
    assert_eq!(
        name,
        name.to_uppercase(),
        "NetBIOS name {name:?} must be UPPERCASE matching .NET Environment.MachineName"
    );

    let user = get_windows_user_name().expect("get_windows_user_name");
    assert!(!user.is_empty());

    let local_app = get_local_app_data_dir().expect("get_local_app_data_dir");
    assert!(local_app.is_absolute());
    let s = local_app.to_string_lossy();
    assert!(!s.ends_with('\\') && !s.ends_with('/'));
}

#[test]
fn long_path_expands_short_names_and_strips_verbatim() {
    // 1. Strip non-UNC `\\?\`, preserve `\\?\UNC\`
    assert_eq!(
        strip_verbatim_prefix(Path::new(r"\\?\C:\Users\Test")),
        Path::new(r"C:\Users\Test")
    );
    assert_eq!(
        strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share\dir")),
        Path::new(r"\\?\UNC\server\share\dir")
    );

    // 2. Expand 8.3 short name on longest existing prefix + append non-existent tail
    if Path::new(r"C:\PROGRA~1").exists() {
        let expanded =
            get_long_path_no_verbatim(Path::new(r"\\?\C:\PROGRA~1\MhsNonExistent\sub\app.exe"))
                .expect("get_long_path_no_verbatim");
        let s = expanded.to_string_lossy();
        assert!(!s.starts_with(r"\\?\"), "must strip verbatim prefix: {s}");
        assert!(
            s.eq_ignore_ascii_case(r"C:\Program Files\MhsNonExistent\sub\app.exe"),
            "expected expanded Program Files path, got: {s}"
        );
    }

    // 3. Real temp path with Unicode characters + non-existent nested suffix
    let tmp = tempfile::tempdir().unwrap();
    let probe = tmp.path().join("বাংলা_folder").join("future_file.bin");
    let raw_verbatim = PathBuf::from(format!(r"\\?\{}", probe.display()));
    let normalized = get_long_path_no_verbatim(&raw_verbatim).expect("unicode long path");
    assert!(!normalized.to_string_lossy().starts_with(r"\\?\"));
    assert!(normalized.ends_with(Path::new("বাংলা_folder").join("future_file.bin")));
}

#[test]
fn zone_identifier_writes_motw_ads_and_skips_reparse() {
    let tmp = tempfile::tempdir().unwrap();
    let dl_file = tmp.path().join("archive.zip");
    std::fs::write(&dl_file, b"PK\x03\x04test").unwrap();

    write_zone_identifier(
        &dl_file,
        "https://alice:topsecret@cdn.example.com/archive.zip",
        "https://user:pwd@portal.example.com/page\r\nInjected=1",
    )
    .expect("write_zone_identifier");

    let ads_path = format!("{}:Zone.Identifier", dl_file.display());
    let ads_content = std::fs::read_to_string(&ads_path).expect("read :Zone.Identifier ADS");
    assert!(ads_content.contains("[ZoneTransfer]\r\nZoneId=3\r\n"));
    assert!(ads_content.contains("HostUrl=https://cdn.example.com/archive.zip\r\n"));
    assert!(
        !ads_content.contains("topsecret"),
        "credentials leaked in MotW"
    );
    assert!(
        !ads_content.contains("pwd"),
        "referrer credentials leaked in MotW"
    );
    assert!(
        !ads_content.contains("Injected=1\r\nInjected"),
        "CRLF injection in MotW"
    );

    // Reparse point (junction) MUST be skipped without writing ADS into target
    let target_dir = tmp.path().join("motw_target");
    let junc_dir = tmp.path().join("motw_junc");
    std::fs::create_dir_all(&target_dir).unwrap();
    create_junction(&junc_dir, &target_dir);

    write_zone_identifier(&junc_dir, "https://example.com/a", "")
        .expect("skip reparse point cleanly");
    let target_ads = format!("{}:Zone.Identifier", target_dir.display());
    assert!(
        std::fs::read(&target_ads).is_err(),
        "must not write Zone.Identifier onto junction target"
    );
}

#[test]
fn fs_ops_atomic_move_safe_delete_no_follow_and_disk_preflight() {
    let tmp = tempfile::tempdir().unwrap();

    // move_file_atomic replaces existing destination
    let src = tmp.path().join("staged.tmp");
    let dst = tmp.path().join("final.dat");
    std::fs::write(&src, b"new-content").unwrap();
    std::fs::write(&dst, b"old-content").unwrap();
    move_file_atomic(&src, &dst).expect("move_file_atomic");
    assert!(!src.exists());
    assert_eq!(std::fs::read(&dst).unwrap(), b"new-content");

    // move_file_no_replace refuses to overwrite existing file and preserves both
    let src2 = tmp.path().join("staged2.tmp");
    std::fs::write(&src2, b"should-not-overwrite").unwrap();
    let err = move_file_no_replace(&src2, &dst).unwrap_err();
    assert!(
        matches!(err, Win32Error::Io { ref source, .. } if source.kind() == std::io::ErrorKind::AlreadyExists),
        "expected AlreadyExists Io error, got {err:?}"
    );
    assert!(src2.exists());
    assert_eq!(std::fs::read(&dst).unwrap(), b"new-content");
    let dst2 = tmp.path().join("final2.dat");
    move_file_no_replace(&src2, &dst2).expect("move_file_no_replace to fresh dst");
    assert!(!src2.exists());
    assert_eq!(std::fs::read(&dst2).unwrap(), b"should-not-overwrite");

    // move_file_no_replace also moves directories non-replacingly on same volume
    let dir_src = tmp.path().join("dir_src");
    let dir_dst = tmp.path().join("dir_dst");
    std::fs::create_dir_all(&dir_src).unwrap();
    std::fs::write(dir_src.join("inner.txt"), b"ok").unwrap();
    move_file_no_replace(&dir_src, &dir_dst).expect("move_file_no_replace dir");
    assert!(!dir_src.exists());
    assert_eq!(std::fs::read(dir_dst.join("inner.txt")).unwrap(), b"ok");
    let dir_src2 = tmp.path().join("dir_src2");
    std::fs::create_dir_all(&dir_src2).unwrap();
    let dir_err = move_file_no_replace(&dir_src2, &dir_dst).unwrap_err();
    assert!(
        matches!(dir_err, Win32Error::Io { ref source, .. } if source.kind() == std::io::ErrorKind::AlreadyExists),
        "expected AlreadyExists on existing dir, got {dir_err:?}"
    );

    // safe_delete_dir_no_follow deletes junction WITHOUT deleting target contents!
    let protected_target = tmp.path().join("protected_target");
    std::fs::create_dir_all(&protected_target).unwrap();
    let sentinel = protected_target.join("sentinel.txt");
    std::fs::write(&sentinel, b"must-survive").unwrap();

    let staging = tmp.path().join("staging_dir");
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::write(staging.join("regular.txt"), b"bye").unwrap();
    let inner_junc = staging.join("evil_link");
    create_junction(&inner_junc, &protected_target);

    assert!(has_reparse_point_in_path(&inner_junc));
    assert!(has_reparse_point_in_path(&inner_junc.join("sentinel.txt")));
    assert!(has_reparse_point_in_path(Path::new("")));
    assert!(has_reparse_point_in_path(Path::new("bad\0path")));

    safe_delete_dir_no_follow(&staging).expect("safe_delete_dir_no_follow");
    assert!(!staging.exists(), "staging dir must be removed");
    assert!(
        sentinel.exists() && std::fs::read(&sentinel).unwrap() == b"must-survive",
        "junction target contents MUST NOT be traversed or deleted"
    );

    // check_disk_preflight succeeds for 1 MiB and fails for absurd exabyte request (margin check)
    let info = check_disk_preflight(tmp.path(), 1024 * 1024).expect("disk preflight 1 MiB");
    assert!(!info.filesystem.is_empty());
    assert!(info.available_bytes > DISK_SAFETY_MARGIN_BYTES);
    assert_eq!(FAT32_MAX_FILE_SIZE_BYTES, 4_294_967_295);

    let absurd_err = check_disk_preflight(tmp.path(), u64::MAX / 2).unwrap_err();
    assert!(matches!(
        absurd_err,
        Win32Error::InsufficientDiskSpace { .. }
    ));
}

#[test]
fn process_handle_inheritance_loopback_pid_and_quoting() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();

    let found_pid = get_loopback_listener_pid(port)
        .expect("get_loopback_listener_pid")
        .expect("must find current process listening");
    assert_eq!(found_pid, std::process::id());

    let exe_path = query_process_image_path(std::process::id()).expect("query_process_image_path");
    assert_eq!(
        exe_path.file_name().unwrap().to_ascii_lowercase(),
        std::env::current_exe()
            .unwrap()
            .file_name()
            .unwrap()
            .to_ascii_lowercase()
    );

    let raw = listener.as_raw_socket() as isize;
    disable_handle_inheritance(raw).expect("disable_handle_inheritance");
    assert!(!is_handle_inheritable(raw).expect("is_handle_inheritable"));

    assert_eq!(quote_windows_arg("simple"), "simple");
    assert_eq!(quote_windows_arg(""), "\"\"");
    assert_eq!(quote_windows_arg(r#"a b"c\"#), r#""a b\"c\\""#);
    assert_eq!(
        build_windows_command_line(&["--url", "https://example.com/a b"]),
        "--url \"https://example.com/a b\""
    );
}

#[test]
fn registry_20_native_host_keys_and_hkcu_roundtrip() {
    assert_eq!(CHROMIUM_NATIVE_HOST_KEYS.len(), 15);
    assert_eq!(GECKO_NATIVE_HOST_KEYS.len(), 5);
    for key in CHROMIUM_NATIVE_HOST_KEYS
        .iter()
        .chain(GECKO_NATIVE_HOST_KEYS.iter())
    {
        assert!(key.ends_with(r"\NativeMessagingHosts\com.shihab.mehedi.idm"));
    }

    let test_subkey = format!(
        r"Software\ShihabMehediIDM_Win32UnitTest_{}",
        std::process::id()
    );
    struct RegCleanup(String);
    impl Drop for RegCleanup {
        fn drop(&mut self) {
            let _ = reg_delete_tree(RegHive::CurrentUser, RegView::Default, &self.0);
        }
    }
    let _cleanup = RegCleanup(test_subkey.clone());

    reg_write_sz(
        RegHive::CurrentUser,
        RegView::Default,
        &test_subkey,
        None,
        r"C:\Test\manifest.json",
    )
    .expect("reg_write_sz default");
    reg_write_sz(
        RegHive::CurrentUser,
        RegView::Default,
        &test_subkey,
        Some("UnicodeVal"),
        "বাংলা-value",
    )
    .expect("reg_write_sz named");
    reg_write_dword(
        RegHive::CurrentUser,
        RegView::Default,
        &test_subkey,
        "NoModify",
        1,
    )
    .expect("reg_write_dword");

    assert_eq!(
        reg_read_sz(RegHive::CurrentUser, RegView::Default, &test_subkey, None).unwrap(),
        Some(r"C:\Test\manifest.json".to_string())
    );
    assert_eq!(
        reg_read_sz(
            RegHive::CurrentUser,
            RegView::Default,
            &test_subkey,
            Some("UnicodeVal")
        )
        .unwrap(),
        Some("বাংলা-value".to_string())
    );
    assert_eq!(
        reg_read_dword(
            RegHive::CurrentUser,
            RegView::Default,
            &test_subkey,
            "NoModify"
        )
        .unwrap(),
        Some(1)
    );

    reg_delete_value(
        RegHive::CurrentUser,
        RegView::Default,
        &test_subkey,
        Some("UnicodeVal"),
    )
    .unwrap();
    assert_eq!(
        reg_read_sz(
            RegHive::CurrentUser,
            RegView::Default,
            &test_subkey,
            Some("UnicodeVal")
        )
        .unwrap(),
        None
    );

    reg_delete_tree(RegHive::CurrentUser, RegView::Default, &test_subkey).unwrap();
    assert_eq!(
        reg_read_sz(RegHive::CurrentUser, RegView::Default, &test_subkey, None).unwrap(),
        None
    );
}

#[cfg(feature = "installer-full")]
#[test]
fn shell_link_creates_reads_and_refreshes_shortcut() {
    let tmp = tempfile::tempdir().unwrap();
    let fake_exe = tmp.path().join("mdm.exe");
    std::fs::write(&fake_exe, b"MZ").unwrap();

    let lnk = tmp.path().join("MHS Download Manager.lnk");
    create_or_update_shortcut(
        &lnk,
        &ShortcutSpec {
            target_path: &fake_exe,
            arguments: "--shihab-minimized",
            working_dir: Some(tmp.path()),
            description: "MHS Download Manager Test Shortcut",
            icon_path: Some(&fake_exe),
            icon_index: 0,
        },
    )
    .expect("create_or_update_shortcut");

    assert!(lnk.exists());
    let resolved = try_get_shortcut_target_path(&lnk)
        .expect("try_get_shortcut_target_path")
        .expect("target must exist");
    let expected_fake_exe =
        get_long_path_no_verbatim(&fake_exe).unwrap_or_else(|_| fake_exe.clone());
    assert!(
        resolved
            .to_string_lossy()
            .eq_ignore_ascii_case(&expected_fake_exe.to_string_lossy()),
        "resolved={resolved:?}, expected={expected_fake_exe:?}"
    );

    let refreshed = refresh_shortcut_icon_location(&lnk, &fake_exe, 1).expect("refresh icon");
    assert!(refreshed);
    notify_shell_icon_cache(&[&lnk], &[tmp.path()]);

    // Junction blocking
    let junc_dir = tmp.path().join("lnk_junc");
    let junc_target = tmp.path().join("lnk_target");
    std::fs::create_dir_all(&junc_target).unwrap();
    create_junction(&junc_dir, &junc_target);
    assert!(matches!(
        create_or_update_shortcut(
            &junc_dir.join("bad.lnk"),
            &ShortcutSpec {
                target_path: &fake_exe,
                arguments: "",
                working_dir: None,
                description: "",
                icon_path: None,
                icon_index: 0,
            }
        ),
        Err(Win32Error::ReparsePointDetected(_))
    ));
}

#[cfg(feature = "full")]
#[test]
fn watchdog_heartbeat_mapping_scrubber_and_dirty_exit() {
    assert_eq!(HEARTBEAT_MMF_SIZE_BYTES, 4096);
    let pid = std::process::id();
    assert_eq!(
        heartbeat_mapping_name(pid),
        format!(r"Local\ShihabMehediIDM_HB_{pid}")
    );

    let mmf = HeartbeatMapping::create(pid).expect("HeartbeatMapping::create");
    let ticks = current_utc_dotnet_ticks();
    assert!(ticks > 621_355_968_000_000_000);
    mmf.write_ticks(ticks).expect("write_ticks");

    let reader = HeartbeatMapping::open_readonly(pid).expect("open_readonly");
    assert_eq!(reader.read_ticks(), ticks);
    let updated = mmf.write_now().expect("write_now");
    assert!(reader.read_ticks() >= updated);

    // Scrubber tests including non-ASCII Unicode safety
    let sample = format!(
        "Path={}\\secret\\বাংলা.txt Auth: Authorization: Bearer tok123 X-MHS-Bridge-Token: br999 \
         https://alice:myPass@cdn.example.com/f?token=abc&sig=xyz&keep=1 C:\\Users\\Alice\\file",
        std::env::var("USERPROFILE").unwrap_or_else(|_| r"C:\Users\Fallback".to_string())
    );
    let scrubbed = scrub_sensitive_text(&sample);
    assert!(scrubbed.contains("<USERPROFILE>"));
    assert!(scrubbed.contains("Authorization: Bearer <REDACTED>"));
    assert!(scrubbed.contains("X-MHS-Bridge-Token: <REDACTED>"));
    assert!(scrubbed.contains(
        "https://alice:<REDACTED>@cdn.example.com/f?token=<REDACTED>&sig=<REDACTED>&keep=1"
    ));
    assert!(!scrubbed.contains("tok123"));
    assert!(!scrubbed.contains("br999"));
    assert!(!scrubbed.contains("myPass"));
    assert!(!scrubbed.contains("=abc"));
    assert!(!scrubbed.contains("=xyz"));

    // Out-of-process crash watchdog detects non-clean exit with session.running marker
    let tmp = tempfile::tempdir().unwrap();
    let crashes_dir = tmp.path().join("crashes");
    std::fs::create_dir_all(&crashes_dir).unwrap();
    let child = {
        let _gate = SPAWN_GATE.lock().unwrap_or_else(|e| e.into_inner());
        Command::new("cmd.exe")
            .args(["/C", "exit /B 7"])
            .spawn()
            .expect("spawn short-lived exiting child")
    };
    let child_pid = child.id();
    std::fs::write(crashes_dir.join("session.running"), child_pid.to_string()).unwrap();

    let rc = run_crash_watchdog(child_pid, tmp.path());
    assert_eq!(rc, 0);
    drop(child);

    assert!(!crashes_dir.join("session.running").exists());
    let marker = crashes_dir.join("dirty_shutdown.marker");
    assert!(marker.exists(), "dirty_shutdown.marker must be written");
    let log_path = PathBuf::from(std::fs::read_to_string(&marker).unwrap().trim());
    assert!(log_path.exists());
    let log_text = std::fs::read_to_string(&log_path).unwrap();
    assert!(log_text.contains("0x00000007"));
}

#[test]
fn open_pinned_read_only_no_inherit_blocks_write_delete_and_junctions() {
    use std::io::Read as _;
    use std::os::windows::io::AsRawHandle as _;

    let tmp = tempfile::tempdir().unwrap();
    let payload_path = tmp.path().join("pinned.exe");
    std::fs::write(&payload_path, b"MZ-PINNED-PAYLOAD").unwrap();

    let mut pinned = open_pinned_read_only_no_inherit(&payload_path).expect("pin regular file");
    let raw = pinned.as_raw_handle() as isize;
    assert!(
        !is_handle_inheritable(raw).expect("is_handle_inheritable"),
        "pinned handle MUST be non-inheritable"
    );

    let mut read_back = Vec::new();
    pinned.read_to_end(&mut read_back).unwrap();
    assert_eq!(read_back, b"MZ-PINNED-PAYLOAD");

    // Write, rename, and delete MUST all fail while pinned read-only handle is held.
    assert!(
        std::fs::OpenOptions::new()
            .write(true)
            .open(&payload_path)
            .is_err()
    );
    assert!(std::fs::rename(&payload_path, tmp.path().join("renamed.exe")).is_err());
    assert!(std::fs::remove_file(&payload_path).is_err());

    drop(pinned);
    std::fs::remove_file(&payload_path).expect("delete succeeds once pin handle drops");

    // Directory & junction rejection
    let dir = tmp.path().join("subdir");
    std::fs::create_dir_all(&dir).unwrap();
    assert!(matches!(
        open_pinned_read_only_no_inherit(&dir),
        Err(Win32Error::PathUnsafe(_))
    ));

    let junc = tmp.path().join("pinned_junc");
    create_junction(&junc, &dir);
    let target_in_dir = dir.join("secret.bin");
    std::fs::write(&target_in_dir, b"abc").unwrap();
    assert!(matches!(
        open_pinned_read_only_no_inherit(&junc.join("secret.bin")),
        Err(Win32Error::ReparsePointDetected(_))
    ));
}

#[test]
fn reg_delete_tree_rejects_empty_and_trailing_backslash_without_deleting_parent() {
    let parent_subkey = format!(
        r"Software\ShihabMehediIDM_Win32EmptyLeafTest_{}",
        std::process::id()
    );
    let child_subkey = format!(r"{parent_subkey}\Child");
    struct RegCleanup(String);
    impl Drop for RegCleanup {
        fn drop(&mut self) {
            let _ = reg_delete_tree(RegHive::CurrentUser, RegView::Default, &self.0);
        }
    }
    let _cleanup = RegCleanup(parent_subkey.clone());

    reg_write_sz(
        RegHive::CurrentUser,
        RegView::Default,
        &parent_subkey,
        None,
        "keep-parent-default",
    )
    .expect("seed parent key");
    reg_write_sz(
        RegHive::CurrentUser,
        RegView::Default,
        &child_subkey,
        Some("Leaf"),
        "keep-child-val",
    )
    .expect("seed child key");

    for invalid in [
        String::new(),
        "   ".to_string(),
        r"\".to_string(),
        format!(r"{parent_subkey}\"),
        format!(r"\{parent_subkey}"),
    ] {
        let err = reg_delete_tree(RegHive::CurrentUser, RegView::Default, &invalid).unwrap_err();
        assert!(
            matches!(err, Win32Error::InvalidArgument(_)),
            "expected InvalidArgument for {invalid:?}, got {err:?}"
        );
    }

    assert_eq!(
        reg_read_sz(RegHive::CurrentUser, RegView::Default, &parent_subkey, None).unwrap(),
        Some("keep-parent-default".to_string())
    );
    assert_eq!(
        reg_read_sz(
            RegHive::CurrentUser,
            RegView::Default,
            &child_subkey,
            Some("Leaf")
        )
        .unwrap(),
        Some("keep-child-val".to_string())
    );
}

#[cfg(feature = "full")]
#[test]
fn scoped_process_try_wait_distinguishes_exit_code_259_still_active() {
    let job = ScopedJobObject::new().expect("ScopedJobObject::new");

    // 1. A child that actually exits with status 259 (STILL_ACTIVE) MUST report Ok(Some(259)), not None.
    let mut proc_259 = job
        .spawn_command_in_job(
            Path::new(r"C:\Windows\System32\cmd.exe"),
            &["/C".to_string(), "exit /B 259".to_string()],
            &[],
            None,
        )
        .expect("spawn cmd exit 259");
    let waited = proc_259.wait_timeout(5000).expect("wait_timeout 259");
    assert_eq!(waited, Some(259));
    assert_eq!(
        proc_259.try_wait().expect("try_wait after exit 259"),
        Some(259)
    );

    // 2. A running child MUST still report Ok(None) while running, then Ok(Some(_)) after kill.
    let exe = std::env::current_exe().unwrap();
    let mut sleeper = job
        .spawn_command_in_job(
            &exe,
            &[
                "--exact".to_string(),
                "job_child_helper_noop_unless_env_set".to_string(),
                "--nocapture".to_string(),
            ],
            &[(
                "MHS_WIN32_CHILD_MODE".to_string(),
                "grandchild_sleep".to_string(),
            )],
            None,
        )
        .expect("spawn sleeping child");
    assert_eq!(sleeper.try_wait().expect("try_wait while alive"), None);
    sleeper.kill().expect("kill sleeper");
    let killed_code = sleeper.wait().expect("wait sleeper");
    assert_ne!(killed_code, 0);
}

#[cfg(feature = "full")]
#[test]
fn inspect_file_dacl_distinguishes_allow_and_deny_ace_types() {
    use std::ptr;
    use windows_sys::Win32::Foundation::{ERROR_SUCCESS, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        DENY_ACCESS, EXPLICIT_ACCESS_W, GetNamedSecurityInfoW, SE_FILE_OBJECT, SetEntriesInAclW,
        SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_WELL_KNOWN_GROUP, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::{
        ACL, CreateWellKnownSid, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR, SECURITY_MAX_SID_SIZE, WinBuiltinGuestsSid,
    };
    use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;

    let tmp = tempfile::tempdir().expect("tempdir");
    let target = tmp.path().join("deny_ace_check.dat");
    {
        let _f = create_restricted_file(&target).expect("create_restricted_file");
    }

    let before = inspect_file_dacl(&target).expect("inspect initial DACL");
    assert!(before.is_protected);
    assert_eq!(before.aces.len(), 2);
    assert!(before.denied_aces.is_empty());

    // Add an explicit ACCESS_DENIED_ACE for Builtin Guests (S-1-5-32-546) to the DACL.
    let mut guest_sid_size = SECURITY_MAX_SID_SIZE;
    let mut guest_sid = vec![0u32; (guest_sid_size as usize).div_ceil(std::mem::size_of::<u32>())];
    assert_ne!(
        unsafe {
            CreateWellKnownSid(
                WinBuiltinGuestsSid,
                ptr::null_mut(),
                guest_sid.as_mut_ptr().cast(),
                &mut guest_sid_size,
            )
        },
        0,
        "CreateWellKnownSid(WinBuiltinGuestsSid)"
    );

    let wide = to_wide_null(target.as_os_str());
    let mut old_dacl: *mut ACL = ptr::null_mut();
    let mut psd: PSECURITY_DESCRIPTOR = ptr::null_mut();
    assert_eq!(
        unsafe {
            GetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut old_dacl,
                ptr::null_mut(),
                &mut psd,
            )
        },
        ERROR_SUCCESS
    );

    let deny_ea = EXPLICIT_ACCESS_W {
        grfAccessPermissions: FILE_ALL_ACCESS,
        grfAccessMode: DENY_ACCESS,
        grfInheritance: 0,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: ptr::null_mut(),
            MultipleTrusteeOperation: 0,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_WELL_KNOWN_GROUP,
            ptstrName: guest_sid.as_mut_ptr().cast(),
        },
    };
    let mut new_dacl: *mut ACL = ptr::null_mut();
    let acl_status = unsafe { SetEntriesInAclW(1, &deny_ea, old_dacl, &mut new_dacl) };
    if !psd.is_null() {
        unsafe {
            LocalFree(psd);
        }
    }
    assert_eq!(acl_status, ERROR_SUCCESS, "SetEntriesInAclW(DENY_ACCESS)");
    assert!(!new_dacl.is_null());

    let set_status = unsafe {
        SetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            new_dacl,
            ptr::null_mut(),
        )
    };
    unsafe {
        LocalFree(new_dacl.cast());
    }
    assert_eq!(set_status, ERROR_SUCCESS, "SetNamedSecurityInfoW");

    let after = inspect_file_dacl(&target).expect("inspect DACL with deny ACE");
    assert!(after.is_protected);
    assert_eq!(
        after.aces.len(),
        2,
        "ACCESS_DENIED_ACE must NOT be misclassified into allow aces: {:?}",
        after.aces
    );
    assert!(
        !after.aces.iter().any(|(sid, _)| sid == "S-1-5-32-546"),
        "denied SID must not appear in allow aces"
    );
    assert_eq!(
        after.denied_aces,
        vec![("S-1-5-32-546".to_string(), FILE_ALL_ACCESS)],
        "denied SID must be captured in denied_aces"
    );
}
