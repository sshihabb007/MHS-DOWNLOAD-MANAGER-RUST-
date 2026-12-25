use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{Cursor, Read, Seek, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::Duration;

use mhs_win32::{
    CHROMIUM_NATIVE_HOST_KEYS, FIREFOX_EXTENSION_ID, GECKO_NATIVE_HOST_KEYS,
    NATIVE_MESSAGING_HOST_NAME, RegHive, RegView, ShortcutSpec, UNINSTALL_REG_KEY, UninstallEntry,
    acquire_installer_mutex, build_windows_command_line, create_or_update_shortcut,
    get_long_path_no_verbatim, get_loopback_listener_pid, has_reparse_point_in_path,
    has_run_startup_entry, notify_shell_icon_cache, open_pinned_read_only_no_inherit,
    query_process_image_path, read_uninstall_install_location, reg_delete_tree, reg_read_sz,
    register_magnet_and_torrent, remove_native_host_keys, remove_run_startup_entry,
    remove_uninstall_entry, safe_delete_dir_no_follow, set_run_startup_entry,
    spawn_detached_shell_execute, strip_verbatim_prefix, try_get_shortcut_target_path,
    unregister_magnet_and_torrent, write_native_host_keys, write_uninstall_entry,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_CANCELLED, GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Networking::WinSock::{
    AF_INET, IN_ADDR, IN_ADDR_0, INVALID_SOCKET, IPPROTO_TCP, SO_RCVTIMEO, SO_SNDTIMEO,
    SOCK_STREAM, SOCKADDR, SOCKADDR_IN, SOCKET, SOCKET_ERROR, SOL_SOCKET,
    WSA_FLAG_NO_HANDLE_INHERIT, WSACleanup, WSADATA, WSASocketW, WSAStartup, closesocket, connect,
    recv, send, setsockopt,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_ALWAYS, CreateFileW, DeleteFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_DELETE_ON_CLOSE,
    GetFileAttributesW, INVALID_FILE_ATTRIBUTES, ReadFile, RemoveDirectoryW, SYNCHRONIZE,
    SetFileAttributesW,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::LibraryLoader::{
    FindResourceExW, FindResourceW, GetModuleFileNameW, LoadResource, LockResource, SizeofResource,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, INFINITE, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, QueryFullProcessImageNameW,
    TerminateProcess, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{
    FOLDERID_CommonPrograms, FOLDERID_Desktop, FOLDERID_LocalAppData, FOLDERID_Profile,
    FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86, FOLDERID_Programs, FOLDERID_PublicDesktop,
    FOLDERID_RoamingAppData, IsUserAnAdmin, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS,
    SHELLEXECUTEINFOW, SHGetKnownFolderPath, ShellExecuteExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IDYES, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK, MB_YESNO, MessageBoxW,
    SW_SHOWNORMAL,
};
use windows_sys::core::GUID;
use zip::{HasZipMetadata, ZipArchive};

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PRODUCT_NAME: &str = "MHS Download Manager";
pub const PRODUCT_TITLE: &str = concat!(
    "MHS Download Manager ",
    env!("CARGO_PKG_VERSION"),
    " (Mehedi Hasan Shihab)"
);
pub const PUBLISHER_NAME: &str = "Mehedi Hasan Shihab";
pub const URL_INFO_ABOUT: &str = "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-";
pub const INSTALL_MANIFEST_FILE_NAME: &str = "install_manifest.json";
pub const INSTALL_MANIFEST_SCHEMA_VERSION: u32 = 1;
const MAX_INSTALL_MANIFEST_BYTES: usize = 64 * 1024;
const MAX_MANIFEST_JSON_DEPTH: usize = 16;
const APP_DATA_DIR_NAME: &str = "ShihabMehediIDM";
const DEFAULT_BRIDGE_PORT: u16 = 45779;
const PAYLOAD_RESOURCE_NAME: &str = "MHS_INSTALL_PAYLOAD";
const LANG_EN_US: u16 = 1033;
const RT_RCDATA_ID: usize = 10;
const STILL_ACTIVE_CODE: u32 = 259;
/// Standard Windows Installer exit code returned when interactive confirmation is declined (`ERROR_INSTALL_USEREXIT`).
pub const ERROR_INSTALL_USEREXIT: i32 = 1602;

const MAX_PAYLOAD_BYTES: usize = 256 * 1024 * 1024;
const MAX_ZIP_ENTRIES: usize = 4096;
const MAX_ZIP_DEPTH: usize = 64;
const MAX_RATIO_GRACE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_COMPRESSION_RATIO: f64 = 200.0;

const WINDOWS_RESERVED_DEVICES: &[&str] = &[
    "CON",
    "PRN",
    "AUX",
    "NUL",
    "CLOCK$",
    "CONIN$",
    "CONOUT$",
    "COM1",
    "COM2",
    "COM3",
    "COM4",
    "COM5",
    "COM6",
    "COM7",
    "COM8",
    "COM9",
    "COM\u{00B9}",
    "COM\u{00B2}",
    "COM\u{00B3}",
    "LPT1",
    "LPT2",
    "LPT3",
    "LPT4",
    "LPT5",
    "LPT6",
    "LPT7",
    "LPT8",
    "LPT9",
    "LPT\u{00B9}",
    "LPT\u{00B2}",
    "LPT\u{00B3}",
];

/// Parsed CLI flags for `Setup.exe` maintaining 100% `v1.2.4` + `v2.0.0` parity (`Trap 10`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupOptions {
    pub silent: bool,
    pub no_registry: bool,
    pub install_dir: Option<PathBuf>,
    pub auto_install: bool,
    pub update_mode: bool,
    pub wait_pid: Option<u32>,
    pub relaunch: bool,
    pub updated_from: Option<String>,
    pub cleanup_stage_dir: Option<PathBuf>,
    pub elevated_worker: bool,
    pub uninstall_mode: bool,
    pub desktop_shortcut: bool,
    pub start_menu: bool,
    pub startup: bool,
    pub browser_host: bool,
    pub torrent_assoc: bool,
    pub interactive_startup_toggled: bool,
}

impl Default for SetupOptions {
    fn default() -> Self {
        Self {
            silent: false,
            no_registry: false,
            install_dir: None,
            auto_install: false,
            update_mode: false,
            wait_pid: None,
            relaunch: false,
            updated_from: None,
            cleanup_stage_dir: None,
            elevated_worker: false,
            uninstall_mode: false,
            desktop_shortcut: true,
            start_menu: true,
            startup: true,
            browser_host: true,
            torrent_assoc: true,
            interactive_startup_toggled: false,
        }
    }
}

/// Summary returned after installing payload and configuring integrations.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallOutcome {
    pub install_dir: PathBuf,
    pub extracted_bytes: u64,
    pub migrated_from_legacy: bool,
}

/// Parses `Setup.exe` command-line arguments case-insensitively (`v1.2.4` & `v2.0.0` parity).
#[inline(never)]
pub fn parse_setup_args(args: &[OsString]) -> Result<SetupOptions, &'static str> {
    let mut opts = SetupOptions::default();
    let mut i = 1usize;
    while i < args.len() {
        let raw = args[i].to_string_lossy();
        let trimmed = raw.trim();

        if trimmed.eq_ignore_ascii_case("--shihab-silent")
            || trimmed.eq_ignore_ascii_case("/S")
            || trimmed.eq_ignore_ascii_case("--silent")
            || trimmed.eq_ignore_ascii_case("/silent")
            || trimmed.eq_ignore_ascii_case("/verysilent")
            || trimmed.eq_ignore_ascii_case("/quiet")
        {
            opts.silent = true;
        } else if trimmed.eq_ignore_ascii_case("--shihab-no-registry") {
            opts.no_registry = true;
        } else if trimmed.eq_ignore_ascii_case("--shihab-install-dir")
            || trimmed.eq_ignore_ascii_case("/D")
        {
            if i + 1 >= args.len() {
                return Err("missing directory path after install-dir flag");
            }
            i += 1;
            let val = args[i].to_string_lossy();
            if val.trim().is_empty() {
                return Err("empty directory path after install-dir flag");
            }
            opts.install_dir = Some(PathBuf::from(&args[i]));
        } else if let Some(val) = split_flag_value_ci(trimmed, "--shihab-install-dir=")
            .or_else(|| split_flag_value_ci(trimmed, "/D="))
        {
            if val.trim().is_empty() {
                return Err("empty directory path after install-dir flag");
            }
            opts.install_dir = Some(PathBuf::from(val));
        } else if trimmed.eq_ignore_ascii_case("--shihab-auto-install") {
            opts.auto_install = true;
        } else if trimmed.eq_ignore_ascii_case("--shihab-update-mode")
            || trimmed.eq_ignore_ascii_case("--update")
            || trimmed.eq_ignore_ascii_case("/CLOSEAPPLICATIONS")
        {
            opts.update_mode = true;
        } else if trimmed.eq_ignore_ascii_case("--shihab-wait-pid") {
            if i + 1 >= args.len() {
                return Err("missing PID after --shihab-wait-pid");
            }
            i += 1;
            let pid_str = args[i].to_string_lossy();
            let pid = pid_str
                .trim()
                .parse::<u32>()
                .ok()
                .filter(|&p| p > 0)
                .ok_or("invalid PID after --shihab-wait-pid")?;
            opts.wait_pid = Some(pid);
        } else if let Some(val) = split_flag_value_ci(trimmed, "--shihab-wait-pid=") {
            let pid = val
                .trim()
                .parse::<u32>()
                .ok()
                .filter(|&p| p > 0)
                .ok_or("invalid PID after --shihab-wait-pid")?;
            opts.wait_pid = Some(pid);
        } else if trimmed.eq_ignore_ascii_case("--shihab-relaunch")
            || trimmed.eq_ignore_ascii_case("--relaunch")
            || trimmed.eq_ignore_ascii_case("/RESTARTAPPLICATIONS")
        {
            opts.relaunch = true;
        } else if trimmed.eq_ignore_ascii_case("--shihab-updated-from") {
            if i + 1 >= args.len() {
                return Err("missing version after --shihab-updated-from");
            }
            i += 1;
            let ver = args[i].to_string_lossy().trim().to_string();
            if ver.is_empty() {
                return Err("empty version after --shihab-updated-from");
            }
            opts.updated_from = Some(ver);
        } else if let Some(val) = split_flag_value_ci(trimmed, "--shihab-updated-from=") {
            let ver = val.trim();
            if ver.is_empty() {
                return Err("empty version after --shihab-updated-from");
            }
            opts.updated_from = Some(ver.to_string());
        } else if trimmed.eq_ignore_ascii_case("--shihab-cleanup-stage") {
            if i + 1 >= args.len() {
                return Err("missing directory path after --shihab-cleanup-stage");
            }
            i += 1;
            let val = args[i].to_string_lossy();
            if val.trim().is_empty() {
                return Err("empty directory path after --shihab-cleanup-stage");
            }
            opts.cleanup_stage_dir = Some(PathBuf::from(&args[i]));
        } else if let Some(val) = split_flag_value_ci(trimmed, "--shihab-cleanup-stage=") {
            if val.trim().is_empty() {
                return Err("empty directory path after --shihab-cleanup-stage");
            }
            opts.cleanup_stage_dir = Some(PathBuf::from(val));
        } else if trimmed.eq_ignore_ascii_case("--shihab-elevated-worker") {
            opts.elevated_worker = true;
        } else if trimmed.eq_ignore_ascii_case("--shihab-uninstall")
            || trimmed.eq_ignore_ascii_case("/uninstall")
        {
            opts.uninstall_mode = true;
        } else if trimmed.eq_ignore_ascii_case("--mehedi-no-desktop-shortcut")
            || trimmed.eq_ignore_ascii_case("--mehedi-no-desktop")
        {
            opts.desktop_shortcut = false;
        } else if trimmed.eq_ignore_ascii_case("--mehedi-no-start-menu")
            || trimmed.eq_ignore_ascii_case("--mehedi-no-startmenu")
        {
            opts.start_menu = false;
        } else if trimmed.eq_ignore_ascii_case("--mehedi-no-startup") {
            opts.startup = false;
        } else if trimmed.eq_ignore_ascii_case("--mehedi-no-browser-host")
            || trimmed.eq_ignore_ascii_case("--mehedi-no-nativehost")
        {
            opts.browser_host = false;
        } else if trimmed.eq_ignore_ascii_case("--mehedi-no-torrent-assoc") {
            opts.torrent_assoc = false;
        } else if trimmed.eq_ignore_ascii_case("/NORESTART")
            || trimmed.eq_ignore_ascii_case("/SUPPRESSMSGBOXES")
        {
            // Accepted for Inno-compatible auto-update invocations.
        }
        i += 1;
    }
    Ok(opts)
}

fn split_flag_value_ci<'a>(arg: &'a str, prefix: &str) -> Option<&'a str> {
    if arg.len() >= prefix.len() && arg[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&arg[prefix.len()..])
    } else {
        None
    }
}

/// Computes the 32-character Chromium unpacked extension ID (`'a'..='p'`) matching `v1.2.4`
/// `ShihabProcessAndPathSafety.ComputeChromiumUnpackedExtensionId`.
#[inline(never)]
pub fn compute_chromium_unpacked_ext_id(extension_dir: &Path) -> String {
    let raw = extension_dir.to_string_lossy();
    let stripped = strip_verbatim_str(raw.trim());
    let replaced = stripped.replace('/', "\\");

    let mut prefix_root: Option<String> = None;
    let mut stack: Vec<&str> = Vec::new();
    let mut iter = replaced.split('\\').peekable();

    if let Some(first) = iter.peek().copied() {
        let bytes = first.as_bytes();
        if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            let drive = if bytes[0].is_ascii_lowercase() {
                format!("{}:", (bytes[0] as char).to_ascii_uppercase())
            } else {
                first.to_string()
            };
            prefix_root = Some(drive);
            iter.next();
        }
    }

    for seg in iter {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            let _ = stack.pop();
        } else {
            stack.push(seg);
        }
    }

    let mut norm = match prefix_root {
        Some(drive) => {
            if stack.is_empty() {
                drive
            } else {
                format!("{drive}\\{}", stack.join("\\"))
            }
        }
        None => {
            if replaced.starts_with(r"\\") {
                format!("\\\\{}", stack.join("\\"))
            } else {
                stack.join("\\")
            }
        }
    };
    norm = norm.trim_end_matches(['\\', '/']).to_string();

    let mut utf16_le = Vec::with_capacity(norm.len() * 2);
    for unit in norm.encode_utf16() {
        utf16_le.extend_from_slice(&unit.to_le_bytes());
    }

    let digest = sha256_bytes(&utf16_le);
    let mut out = String::with_capacity(32);
    for &b in &digest[..16] {
        out.push((b'a' + (b >> 4)) as char);
        out.push((b'a' + (b & 0x0F)) as char);
    }
    out
}

fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let (blocks, _) = padded.as_chunks::<64>();
    for block in blocks {
        let mut w = [0u32; 64];
        let (words4, _) = block.as_chunks::<4>();
        for (i, chunk) in words4.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        let vals = [a, b, c, d, e, f, g, hh];
        for (slot, val) in h.iter_mut().zip(vals) {
            *slot = slot.wrapping_add(val);
        }
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn strip_verbatim_str(raw: &str) -> &str {
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        let is_unc = rest
            .get(..4)
            .is_some_and(|p| p.eq_ignore_ascii_case(r"unc\"));
        if !is_unc {
            return rest;
        }
    }
    raw
}

/// Resolves default installation directory (`HKLM Uninstall` -> `ProgramFiles(x86)\MHS Download Manager`).
#[inline(never)]
pub fn default_install_dir() -> PathBuf {
    for view in [RegView::Wow64_64, RegView::Wow64_32] {
        if let Ok(Some(loc)) = read_uninstall_install_location(RegHive::LocalMachine, view) {
            let clean = strip_verbatim_prefix(&loc);
            if is_safe_install_dir(&clean) {
                return clean;
            }
        }
    }
    if let Some(pf86) = known_folder_wide(&FOLDERID_ProgramFilesX86)
        .or_else(|| env_var_wide_norm("ProgramFiles(x86)"))
        .or_else(|| known_folder_wide(&FOLDERID_ProgramFiles))
        .or_else(|| env_var_wide_norm("ProgramFiles"))
    {
        return wide_to_pathbuf(&join_wide_no_null(&pf86, PRODUCT_NAME));
    }
    PathBuf::from(r"C:\Program Files (x86)\MHS Download Manager")
}

/// Validates that `dir` is a dedicated, non-reparse, local drive installation directory
/// and never a drive root, Windows directory, Program Files root, or user profile root.
#[inline(never)]
pub fn is_safe_install_dir(dir: &Path) -> bool {
    if dir.as_os_str().is_empty() {
        return false;
    }
    let raw_units: Vec<u16> = dir.as_os_str().encode_wide().collect();
    if raw_units.is_empty() || raw_units.iter().all(|&u| u <= b' ' as u16) || raw_units.contains(&0)
    {
        return false;
    }
    if raw_units.starts_with(&[0x5C, 0x5C]) {
        let is_verbatim_disk = raw_units.starts_with(&[0x5C, 0x5C, 0x3F, 0x5C])
            && raw_units.get(5) == Some(&(b':' as u16));
        if !is_verbatim_disk {
            return false;
        }
    }

    let stripped = strip_verbatim_prefix(dir);
    let stripped_units: Vec<u16> = stripped.as_os_str().encode_wide().collect();
    if !has_local_drive_root_and_subdir(&stripped_units) || has_reparse_point_in_path(&stripped) {
        return false;
    }

    let Ok(expanded) = get_long_path_no_verbatim(&stripped) else {
        return false;
    };
    let mut norm: Vec<u16> = expanded.as_os_str().encode_wide().collect();
    strip_trailing_seps_in_place(&mut norm);
    if !has_local_drive_root_and_subdir(&norm) {
        return false;
    }

    let win_dir = env_var_wide_norm("SystemRoot")
        .or_else(|| env_var_wide_norm("WINDIR"))
        .unwrap_or_else(|| r"C:\Windows".encode_utf16().collect());
    if wide_is_equal_or_under_ci(&norm, &win_dir) {
        return false;
    }

    for literal in [
        r"C:\Program Files",
        r"C:\Program Files (x86)",
        r"C:\ProgramData",
        r"C:\Users",
    ] {
        let lit_w: Vec<u16> = literal.encode_utf16().collect();
        if wide_is_equal_or_under_ci(&lit_w, &norm) {
            return false;
        }
    }
    for var in [
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "CommonProgramFiles",
        "CommonProgramFiles(x86)",
        "ProgramData",
        "PUBLIC",
        "USERPROFILE",
        "LOCALAPPDATA",
        "APPDATA",
        "TEMP",
        "TMP",
    ] {
        if let Some(prot) = env_var_wide_norm(var)
            && wide_is_equal_or_under_ci(&prot, &norm)
        {
            return false;
        }
    }
    for fid in [&FOLDERID_LocalAppData, &FOLDERID_Profile] {
        if let Some(p) = known_folder_wide(fid)
            && wide_is_equal_or_under_ci(&p, &norm)
        {
            return false;
        }
    }
    for exact in [
        r"C:\Recovery",
        r"C:\$Recycle.Bin",
        r"C:\System Volume Information",
    ] {
        let exact_w: Vec<u16> = exact.encode_utf16().collect();
        if wide_eq_ci(&norm, &exact_w) {
            return false;
        }
    }
    if let Some(local) = known_folder_wide(&FOLDERID_LocalAppData)
        && wide_eq_ci(&norm, &join_wide_no_null(&local, "Programs"))
    {
        return false;
    }
    if let Some(profile) = known_folder_wide(&FOLDERID_Profile) {
        for sub in [
            "Desktop",
            "Documents",
            "Downloads",
            "Pictures",
            "Videos",
            "Music",
            "OneDrive",
        ] {
            if wide_eq_ci(&norm, &join_wide_no_null(&profile, sub)) {
                return false;
            }
        }
    }
    for fid in [
        &FOLDERID_Desktop,
        &FOLDERID_PublicDesktop,
        &FOLDERID_Programs,
        &FOLDERID_CommonPrograms,
    ] {
        if let Some(p) = known_folder_wide(fid)
            && wide_eq_ci(&norm, &p)
        {
            return false;
        }
    }

    true
}

/// Reads the embedded ZIP payload from `.rsrc` `RT_RCDATA` `"MHS_INSTALL_PAYLOAD"` (LCID `1033`).
#[inline(never)]
pub fn read_embedded_payload_zip() -> Result<Vec<u8>, String> {
    let name_w = to_wide_null(OsStr::new(PAYLOAD_RESOURCE_NAME))?;
    let rt_rcdata = ptr::without_provenance::<u16>(RT_RCDATA_ID);
    // SAFETY: `FindResourceExW` searches the current module's `.rsrc` for `RT_RCDATA` `"MHS_INSTALL_PAYLOAD"` (1033).
    let mut h_res =
        unsafe { FindResourceExW(ptr::null_mut(), rt_rcdata, name_w.as_ptr(), LANG_EN_US) };
    if h_res.is_null() {
        // SAFETY: Fallback search with default language if LCID 1033 was altered by a wrapper.
        h_res = unsafe { FindResourceW(ptr::null_mut(), name_w.as_ptr(), rt_rcdata) };
    }
    if h_res.is_null() {
        return Err("Embedded installer payload (MHS_INSTALL_PAYLOAD) is missing.".to_string());
    }

    // SAFETY: `h_res` is a valid resource handle in the current module.
    let size = unsafe { SizeofResource(ptr::null_mut(), h_res) } as usize;
    if size == 0 || size > MAX_PAYLOAD_BYTES {
        return Err(format!(
            "Embedded installer payload size ({size} bytes) outside allowed bounds."
        ));
    }

    // SAFETY: Loads and locks the read-only `.rsrc` payload block in memory.
    let loaded = unsafe { LoadResource(ptr::null_mut(), h_res) };
    if loaded.is_null() {
        return Err("LoadResource failed for MHS_INSTALL_PAYLOAD.".to_string());
    }
    // SAFETY: `loaded` is valid; `LockResource` returns a pointer valid for `size` bytes.
    let locked = unsafe { LockResource(loaded) };
    if locked.is_null() {
        return Err("LockResource failed for MHS_INSTALL_PAYLOAD.".to_string());
    }
    // SAFETY: `locked` points to `size` immutable resource bytes in the current process image.
    let slice = unsafe { std::slice::from_raw_parts(locked.cast::<u8>(), size) };
    Ok(slice.to_vec())
}

fn is_reserved_device_token(token: &str) -> bool {
    let upper = token.to_ascii_uppercase();
    WINDOWS_RESERVED_DEVICES.contains(&upper.as_str())
}

fn is_windows_reserved_device_name(name: &str) -> bool {
    let trimmed = name.trim().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        return false;
    }
    if is_reserved_device_token(trimmed) {
        return true;
    }
    if let Some(first_dot) = trimmed.find('.')
        && first_dot > 0
        && is_reserved_device_token(trimmed[..first_dot].trim_end_matches(' '))
    {
        return true;
    }
    if let Some(last_dot) = trimmed.rfind('.')
        && last_dot > 0
        && is_reserved_device_token(trimmed[..last_dot].trim_end_matches(' '))
    {
        return true;
    }
    false
}

fn validate_zip_relative_segments(raw_name: &str, raw_bytes: &[u8]) -> Result<Vec<String>, String> {
    if raw_bytes.contains(&0) || raw_name.trim().is_empty() {
        return Err(format!("invalid or NUL archive entry name: {raw_name:?}"));
    }
    for ch in raw_name.chars() {
        let code = ch as u32;
        if code < 0x20 || code == 0x7F || ch == ':' {
            return Err(format!(
                "disallowed control/ADS/drive char in archive entry: {raw_name:?}"
            ));
        }
    }
    if raw_name.starts_with('/') || raw_name.starts_with('\\') {
        return Err(format!("rooted archive entry rejected: {raw_name:?}"));
    }
    let trimmed = raw_name.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    let mut parts = Vec::new();
    for seg in trimmed.split(['/', '\\']) {
        if seg.is_empty() || seg.trim().is_empty() || seg == "." || seg == ".." {
            return Err(format!("unsafe path segment {seg:?} in {raw_name:?}"));
        }
        if seg.ends_with('.') || seg.ends_with(' ') {
            return Err(format!("trailing dot/space segment rejected: {seg:?}"));
        }
        if seg
            .chars()
            .any(|c| matches!(c, '*' | '?' | '"' | '<' | '>' | '|'))
        {
            return Err(format!("invalid Windows filename char in {seg:?}"));
        }
        if is_windows_reserved_device_name(seg) {
            return Err(format!("Windows reserved device name rejected: {seg:?}"));
        }
        parts.push(seg.to_string());
    }
    if parts.len() > MAX_ZIP_DEPTH {
        return Err(format!(
            "archive entry exceeds depth {MAX_ZIP_DEPTH}: {raw_name:?}"
        ));
    }
    Ok(parts)
}

fn check_zip_bomb_bounds(
    decompressed: u64,
    compressed: u64,
    total_written: u64,
) -> Result<(), String> {
    if total_written > MAX_PAYLOAD_BYTES as u64 || decompressed > MAX_PAYLOAD_BYTES as u64 {
        return Err("archive payload exceeds 256 MiB maximum limit".to_string());
    }
    if decompressed > MAX_RATIO_GRACE_BYTES {
        if compressed == 0 {
            return Err("zero-compressed > 10 MiB archive entry rejected".to_string());
        }
        let ratio = decompressed as f64 / compressed as f64;
        if ratio > MAX_COMPRESSION_RATIO {
            return Err(format!(
                "zip bomb ratio {ratio:.1}:1 exceeds {MAX_COMPRESSION_RATIO:.0}:1 limit"
            ));
        }
    }
    Ok(())
}

/// Tracks payload-owned relative files installed under `<install_dir>` (`install_manifest.json`)
/// so upgrades and rollbacks prune obsolete files cleanly without touching user data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallManifest {
    pub schema_version: u32,
    pub app_version: String,
    pub relative_files: Vec<String>,
}

/// Validates and normalizes a manifest-relative file path to forward slashes, rejecting
/// traversal (`..`, `.`), drive prefixes, leading/trailing slashes, ADS (`:`), control chars,
/// and Windows reserved device names.
pub fn normalize_manifest_relative_path(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.trim().is_empty() {
        return None;
    }
    if raw.starts_with('/')
        || raw.starts_with('\\')
        || raw.ends_with('/')
        || raw.ends_with('\\')
        || raw.bytes().any(|b| b == 0)
    {
        return None;
    }
    for ch in raw.chars() {
        let code = ch as u32;
        if code < 0x20 || code == 0x7F || ch == ':' {
            return None;
        }
    }

    let mut parts = Vec::new();
    for seg in raw.split(['/', '\\']) {
        if seg.is_empty() || seg.trim().is_empty() || seg == "." || seg == ".." {
            return None;
        }
        if seg.ends_with('.') || seg.ends_with(' ') {
            return None;
        }
        if seg
            .chars()
            .any(|c| matches!(c, '*' | '?' | '"' | '<' | '>' | '|'))
        {
            return None;
        }
        if is_windows_reserved_device_name(seg) {
            return None;
        }
        parts.push(seg);
    }
    if parts.is_empty() || parts.len() > MAX_ZIP_DEPTH {
        return None;
    }
    Some(parts.join("/"))
}

/// Serializes an [`InstallManifest`] as compact RFC 8259 JSON (`< 2 KB` typical).
pub fn serialize_install_manifest_json(manifest: &InstallManifest) -> String {
    let mut out = String::with_capacity(256 + manifest.relative_files.len() * 32);
    out.push_str("{\r\n  \"schema_version\": ");
    out.push_str(&manifest.schema_version.to_string());
    out.push_str(",\r\n  \"app_version\": \"");
    out.push_str(&escape_json_literal(&manifest.app_version));
    out.push_str("\",\r\n  \"relative_files\": [");
    if !manifest.relative_files.is_empty() {
        out.push_str("\r\n");
        out.push_str(&format_json_string_lines(&manifest.relative_files));
        out.push_str("\r\n  ");
    }
    out.push_str("]\r\n}\r\n");
    out
}

struct ManifestJsonParser {
    chars: Vec<char>,
    pos: usize,
}

impl ManifestJsonParser {
    fn new(raw: &str) -> Self {
        let trimmed = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
        Self {
            chars: trimmed.chars().collect(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        Some(ch)
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\r' | '\n')) {
            self.pos += 1;
        }
    }

    fn expect_char(&mut self, expected: char) -> bool {
        if self.peek() == Some(expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn parse_string(&mut self) -> Option<String> {
        if !self.expect_char('"') {
            return None;
        }
        let mut out = String::new();
        while let Some(c) = self.next() {
            if c == '"' {
                return Some(out);
            }
            if (c as u32) < 0x20 {
                return None;
            }
            if c == '\\' {
                let esc = self.next()?;
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'b' => out.push('\x08'),
                    'f' => out.push('\x0C'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let code1 = parse_hex4_u16(&self.chars, self.pos)?;
                        self.pos += 4;
                        if (0xD800..=0xDBFF).contains(&code1) {
                            if self.chars.get(self.pos) != Some(&'\\')
                                || self.chars.get(self.pos + 1) != Some(&'u')
                            {
                                return None;
                            }
                            let code2 = parse_hex4_u16(&self.chars, self.pos + 2)?;
                            if !(0xDC00..=0xDFFF).contains(&code2) {
                                return None;
                            }
                            self.pos += 6;
                            let combined = 0x10000
                                + (((code1 as u32 - 0xD800) << 10) | (code2 as u32 - 0xDC00));
                            out.push(char::from_u32(combined)?);
                        } else if (0xDC00..=0xDFFF).contains(&code1) {
                            return None;
                        } else {
                            out.push(char::from_u32(code1 as u32)?);
                        }
                    }
                    _ => return None,
                }
            } else {
                out.push(c);
            }
        }
        None
    }

    fn parse_u32(&mut self) -> Option<u32> {
        let first = self.peek()?;
        if !first.is_ascii_digit() {
            return None;
        }
        let mut val: u32 = 0;
        if first == '0' {
            self.pos += 1;
            if self.peek().is_some_and(|c| c.is_ascii_digit()) {
                return None;
            }
        } else {
            while let Some(d) = self.peek().filter(|c| c.is_ascii_digit()) {
                self.pos += 1;
                val = val
                    .checked_mul(10)?
                    .checked_add((d as u32) - ('0' as u32))?;
            }
        }
        if matches!(self.peek(), Some('.' | 'e' | 'E')) {
            return None;
        }
        Some(val)
    }

    fn parse_string_array(&mut self) -> Option<Vec<String>> {
        if !self.expect_char('[') {
            return None;
        }
        self.skip_ws();
        let mut items = Vec::new();
        if self.expect_char(']') {
            return Some(items);
        }
        loop {
            if items.len() >= MAX_ZIP_ENTRIES {
                return None;
            }
            items.push(self.parse_string()?);
            self.skip_ws();
            if self.expect_char(',') {
                self.skip_ws();
                continue;
            }
            if self.expect_char(']') {
                return Some(items);
            }
            return None;
        }
    }

    fn skip_keyword(&mut self, kw: &str) -> bool {
        for expected in kw.chars() {
            if self.next() != Some(expected) {
                return false;
            }
        }
        true
    }

    fn skip_number(&mut self) -> bool {
        if self.peek() == Some('-') {
            self.pos += 1;
        }
        match self.peek() {
            Some('0') => {
                self.pos += 1;
                if self.peek().is_some_and(|c| c.is_ascii_digit()) {
                    return false;
                }
            }
            Some('1'..='9') => {
                while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                    self.pos += 1;
                }
            }
            _ => return false,
        }
        if self.peek() == Some('.') {
            self.pos += 1;
            if !self.peek().is_some_and(|c| c.is_ascii_digit()) {
                return false;
            }
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some('+' | '-')) {
                self.pos += 1;
            }
            if !self.peek().is_some_and(|c| c.is_ascii_digit()) {
                return false;
            }
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        true
    }

    fn skip_value(&mut self, depth: usize) -> bool {
        if depth > MAX_MANIFEST_JSON_DEPTH {
            return false;
        }
        self.skip_ws();
        match self.peek() {
            Some('"') => self.parse_string().is_some(),
            Some('{') => {
                self.pos += 1;
                self.skip_ws();
                if self.expect_char('}') {
                    return true;
                }
                loop {
                    if self.parse_string().is_none() {
                        return false;
                    }
                    self.skip_ws();
                    if !self.expect_char(':') || !self.skip_value(depth + 1) {
                        return false;
                    }
                    self.skip_ws();
                    if self.expect_char(',') {
                        self.skip_ws();
                        continue;
                    }
                    return self.expect_char('}');
                }
            }
            Some('[') => {
                self.pos += 1;
                self.skip_ws();
                if self.expect_char(']') {
                    return true;
                }
                loop {
                    if !self.skip_value(depth + 1) {
                        return false;
                    }
                    self.skip_ws();
                    if self.expect_char(',') {
                        self.skip_ws();
                        continue;
                    }
                    return self.expect_char(']');
                }
            }
            Some('t') => self.skip_keyword("true"),
            Some('f') => self.skip_keyword("false"),
            Some('n') => self.skip_keyword("null"),
            Some('-' | '0'..='9') => self.skip_number(),
            _ => false,
        }
    }
}

/// Strictly parses RFC 8259 JSON into an [`InstallManifest`], returning `None` fail-soft
/// on syntax errors, missing fields, wrong types, or unsupported schema versions.
pub fn parse_install_manifest_json(raw: &str) -> Option<InstallManifest> {
    if raw.len() > MAX_INSTALL_MANIFEST_BYTES {
        return None;
    }
    let mut parser = ManifestJsonParser::new(raw);
    parser.skip_ws();
    if !parser.expect_char('{') {
        return None;
    }
    parser.skip_ws();
    if parser.expect_char('}') {
        return None;
    }

    let mut schema_version: Option<u32> = None;
    let mut app_version: Option<String> = None;
    let mut relative_files: Option<Vec<String>> = None;

    loop {
        let key = parser.parse_string()?;
        parser.skip_ws();
        if !parser.expect_char(':') {
            return None;
        }
        parser.skip_ws();

        match key.as_str() {
            "schema_version" => {
                if schema_version.is_some() {
                    return None;
                }
                schema_version = Some(parser.parse_u32()?);
            }
            "app_version" => {
                if app_version.is_some() {
                    return None;
                }
                app_version = Some(parser.parse_string()?);
            }
            "relative_files" => {
                if relative_files.is_some() {
                    return None;
                }
                relative_files = Some(parser.parse_string_array()?);
            }
            _ => {
                if !parser.skip_value(0) {
                    return None;
                }
            }
        }

        parser.skip_ws();
        if parser.expect_char(',') {
            parser.skip_ws();
            continue;
        }
        if parser.expect_char('}') {
            break;
        }
        return None;
    }

    parser.skip_ws();
    if parser.peek().is_some() {
        return None;
    }

    let schema_version = schema_version.filter(|&v| v == INSTALL_MANIFEST_SCHEMA_VERSION)?;
    let app_version = app_version.filter(|v| !v.trim().is_empty())?;
    let relative_files = relative_files?;

    Some(InstallManifest {
        schema_version,
        app_version,
        relative_files,
    })
}

/// Reads `<install_dir>\install_manifest.json` fail-soft (returns `None` if missing,
/// reparse-pointed, oversized, non-UTF-8, or malformed).
#[inline(never)]
pub fn read_install_manifest(install_dir: &Path) -> Option<InstallManifest> {
    let clean_root = strip_verbatim_prefix(install_dir);
    if !is_safe_install_dir(&clean_root) || has_reparse_point_in_path(&clean_root) {
        return None;
    }
    let manifest_path = clean_root.join(INSTALL_MANIFEST_FILE_NAME);
    if has_reparse_point_in_path(&manifest_path) {
        return None;
    }
    let bytes = read_pinned_bounded_bytes(&manifest_path, MAX_INSTALL_MANIFEST_BYTES)?;
    let text = String::from_utf8(bytes).ok()?;
    parse_install_manifest_json(&text)
}

/// Atomically writes `<install_dir>\install_manifest.json` (temp file + atomic replace),
/// rejecting reparse points and invalid relative paths.
#[inline(never)]
pub fn write_install_manifest_atomic(
    install_dir: &Path,
    manifest: &InstallManifest,
) -> Result<(), String> {
    let clean_root = strip_verbatim_prefix(install_dir);
    if !is_safe_install_dir(&clean_root) || has_reparse_point_in_path(&clean_root) {
        return Err(format!(
            "Refused unsafe install directory for manifest write: {}",
            clean_root.display()
        ));
    }

    let mut normalized_files = Vec::with_capacity(manifest.relative_files.len());
    let mut seen: HashSet<String> = HashSet::with_capacity(manifest.relative_files.len());
    for raw in &manifest.relative_files {
        let norm = normalize_manifest_relative_path(raw)
            .ok_or_else(|| format!("Invalid install manifest relative path: {raw:?}"))?;
        if norm.eq_ignore_ascii_case(INSTALL_MANIFEST_FILE_NAME) {
            continue;
        }
        let key = norm.to_ascii_lowercase();
        if seen.insert(key) {
            normalized_files.push(norm);
        }
    }
    normalized_files.sort_by(|a, b| {
        a.to_ascii_lowercase()
            .cmp(&b.to_ascii_lowercase())
            .then_with(|| a.cmp(b))
    });

    let clean_manifest = InstallManifest {
        schema_version: manifest.schema_version,
        app_version: manifest.app_version.clone(),
        relative_files: normalized_files,
    };
    let json = serialize_install_manifest_json(&clean_manifest);
    if json.len() > MAX_INSTALL_MANIFEST_BYTES {
        return Err(format!(
            "Serialized install manifest exceeds maximum limit ({} bytes).",
            json.len()
        ));
    }

    let manifest_path = clean_root.join(INSTALL_MANIFEST_FILE_NAME);
    write_file_atomic_in_dir(&manifest_path, json.as_bytes())
}

/// Deletes files present in `old_manifest.relative_files` that are absent from `new_relative_files`
/// and prunes any now-empty parent subdirectories strictly beneath `install_dir`.
///
/// Strictly rejects traversal, absolute/drive paths, reparse points on any ancestor or leaf,
/// and never deletes `install_manifest.json`, `Uninstall.exe`, or `install_dir` itself.
#[inline(never)]
pub fn prune_obsolete_manifest_files(
    install_dir: &Path,
    old_manifest: &InstallManifest,
    new_relative_files: &[String],
) -> Vec<String> {
    let clean_root = strip_verbatim_prefix(install_dir);
    if !is_safe_install_dir(&clean_root)
        || !clean_root.is_dir()
        || has_reparse_point_in_path(&clean_root)
    {
        return Vec::new();
    }
    let root_norm = normalize_wide_no_trailing(&clean_root);

    let mut keep_keys: HashSet<String> = HashSet::with_capacity(new_relative_files.len());
    for raw in new_relative_files {
        if let Some(norm) = normalize_manifest_relative_path(raw) {
            keep_keys.insert(norm.to_ascii_lowercase());
        }
    }

    let mut seen_old: HashSet<String> = HashSet::new();
    let mut pruned: Vec<String> = Vec::new();
    for raw_old in &old_manifest.relative_files {
        let Some(norm_old) = normalize_manifest_relative_path(raw_old) else {
            continue;
        };
        let key = norm_old.to_ascii_lowercase();
        if !seen_old.insert(key.clone()) || keep_keys.contains(&key) {
            continue;
        }
        if key == INSTALL_MANIFEST_FILE_NAME || key == "uninstall.exe" {
            continue;
        }

        let mut candidate = clean_root.clone();
        let mut reparse_clean = !has_reparse_point_in_path(&candidate);
        if reparse_clean {
            for seg in norm_old.split('/') {
                candidate.push(seg);
                if has_reparse_point_in_path(&candidate) {
                    reparse_clean = false;
                    break;
                }
            }
        }
        if !reparse_clean {
            continue;
        }

        let cand_norm = normalize_wide_no_trailing(&candidate);
        if cand_norm.len() <= root_norm.len() || !wide_is_equal_or_under_ci(&cand_norm, &root_norm)
        {
            continue;
        }

        if delete_regular_file_no_follow(&candidate) {
            pruned.push(norm_old);
            prune_empty_ancestor_dirs_strictly_under(&candidate, &root_norm);
        }
    }

    pruned
}

fn prune_empty_ancestor_dirs_strictly_under(deleted_file: &Path, root_norm: &[u16]) {
    let mut cur = deleted_file.parent().map(Path::to_path_buf);
    while let Some(dir) = cur {
        let dir_norm = normalize_wide_no_trailing(&dir);
        if dir_norm.len() <= root_norm.len() || !wide_is_equal_or_under_ci(&dir_norm, root_norm) {
            break;
        }
        if has_reparse_point_in_path(&dir) || !remove_empty_dir_no_follow(&dir) {
            break;
        }
        cur = dir.parent().map(Path::to_path_buf);
    }
}

/// Scans `<data_dir>\updates\` and safely deletes stale `stage_*` subdirectories,
/// skipping any directory matching `active_stage_dir` or containing `current_exe`,
/// and strictly rejecting all NTFS reparse points.
#[inline(never)]
pub fn cleanup_stale_update_staging_dirs(
    data_dir: &Path,
    active_stage_dir: Option<&Path>,
    current_exe: Option<&Path>,
) -> usize {
    let clean_data = strip_verbatim_prefix(data_dir);
    if clean_data.as_os_str().is_empty()
        || !clean_data.is_dir()
        || has_reparse_point_in_path(&clean_data)
    {
        return 0;
    }
    let updates_dir = clean_data.join("updates");
    if !updates_dir.is_dir() || has_reparse_point_in_path(&updates_dir) {
        return 0;
    }

    let updates_norm = normalize_wide_no_trailing(&updates_dir);
    let active_norm = active_stage_dir
        .map(strip_verbatim_prefix)
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| normalize_wide_no_trailing(&p));
    let self_exe_norm = current_exe
        .map(strip_verbatim_prefix)
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| normalize_wide_no_trailing(&p));

    let Ok(entries) = fs::read_dir(&updates_dir) else {
        return 0;
    };

    let mut deleted = 0usize;
    for entry in entries.flatten() {
        let child = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !ascii_starts_with_ci(&name, "stage_") || name.len() <= "stage_".len() {
            continue;
        }
        if has_reparse_point_in_path(&child) {
            continue;
        }
        let Ok(child_w) = to_wide_null(child.as_os_str()) else {
            continue;
        };
        // SAFETY: `child_w` is NUL-terminated UTF-16.
        let attrs = unsafe { GetFileAttributesW(child_w.as_ptr()) };
        if attrs == INVALID_FILE_ATTRIBUTES
            || (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
            || (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0
        {
            continue;
        }

        let child_norm = normalize_wide_no_trailing(&child);
        if child_norm.len() <= updates_norm.len()
            || !wide_is_equal_or_under_ci(&child_norm, &updates_norm)
        {
            continue;
        }
        if active_norm.as_deref().is_some_and(|act| {
            wide_eq_ci(&child_norm, act) || wide_is_equal_or_under_ci(act, &child_norm)
        }) {
            continue;
        }
        if self_exe_norm
            .as_deref()
            .is_some_and(|se| wide_is_equal_or_under_ci(se, &child_norm))
        {
            continue;
        }

        if safe_delete_dir_no_follow(&child).is_ok() && !child.exists() {
            deleted += 1;
        }
    }

    let _ = remove_empty_dir_no_follow(&updates_dir);
    deleted
}

struct StageDirGuard {
    path: PathBuf,
}

impl Drop for StageDirGuard {
    fn drop(&mut self) {
        if !self.path.as_os_str().is_empty() {
            let _ = safe_delete_dir_no_follow(&self.path);
        }
    }
}

/// Safely extracts `reader` ZIP payload into `dest_root` via atomic staging + `move_file_atomic`.
///
/// Pre-scans ALL archive entries before writing anything and stages all files inside an isolated
/// staging directory on the target volume so adversarial entries (`..`, rooted paths, `:` ADS,
/// `\0`, Windows reserved names, Unix `0xA000` symlinks, Windows `0x0400` reparse attrs,
/// NTFS junctions, > 200:1 bombs above 10 MiB, > 256 MiB total) fail closed without mutating `dest_root`.
#[inline(never)]
pub fn extract_payload_zip_safely<R, F>(
    mut reader: R,
    dest_root: &Path,
    progress_cb: &mut F,
) -> Result<u64, String>
where
    R: Read + Seek,
    F: FnMut(usize, usize, &str),
{
    if !is_safe_install_dir(dest_root) {
        return Err(format!(
            "Refused unsafe installation directory path: {}",
            dest_root.display()
        ));
    }

    let archive_len = reader
        .seek(std::io::SeekFrom::End(0))
        .map_err(|e| format!("Failed sizing payload ZIP: {e}"))?;
    reader
        .seek(std::io::SeekFrom::Start(0))
        .map_err(|e| format!("Failed rewinding payload ZIP: {e}"))?;

    let mut archive = ZipArchive::new(reader).map_err(|e| format!("Invalid payload ZIP: {e}"))?;
    if archive.len() > MAX_ZIP_ENTRIES {
        return Err(format!(
            "Archive entry count ({}) exceeds limit ({MAX_ZIP_ENTRIES}).",
            archive.len()
        ));
    }

    struct PlannedEntry {
        index: usize,
        rel_display: String,
        segments: Vec<String>,
        is_dir: bool,
        compressed_size: u64,
    }

    let mut plans = Vec::with_capacity(archive.len());
    let mut total_declared = 0u64;

    for idx in 0..archive.len() {
        let entry = archive
            .by_index_raw(idx)
            .map_err(|e| format!("Corrupt ZIP entry #{idx}: {e}"))?;
        let raw_name = entry.name().to_string();
        let ext_attrs = entry.get_metadata().external_attributes;
        let unix_type = (ext_attrs >> 16) & 0xF000;
        if entry.is_symlink() || unix_type == 0xA000 {
            return Err(format!("Symlink ZIP entry rejected: {raw_name}"));
        }
        if matches!(unix_type, 0x1000 | 0x2000 | 0x6000 | 0xC000) {
            return Err(format!(
                "Special Unix device/FIFO/socket rejected: {raw_name}"
            ));
        }
        if (ext_attrs & 0x0400) != 0 {
            return Err(format!(
                "Windows reparse-point ZIP entry rejected: {raw_name}"
            ));
        }

        let segments = validate_zip_relative_segments(&raw_name, entry.name_raw())?;
        if segments.is_empty() {
            continue;
        }
        let is_dir = entry.is_dir();
        let declared_comp = entry.compressed_size();
        let comp = declared_comp.min(archive_len);
        if !is_dir {
            let uncomp = entry.size();
            total_declared = total_declared
                .checked_add(uncomp)
                .ok_or_else(|| "Archive declared size overflow".to_string())?;
            check_zip_bomb_bounds(uncomp, comp, total_declared)?;
            if declared_comp > archive_len {
                return Err(format!(
                    "Spoofed ZIP entry compressed_size ({declared_comp} > {archive_len}) for {raw_name}"
                ));
            }
        }

        plans.push(PlannedEntry {
            index: idx,
            rel_display: segments.join("\\"),
            segments,
            is_dir,
            compressed_size: comp,
        });
    }

    fs::create_dir_all(dest_root)
        .map_err(|e| format!("Failed creating install dir {}: {e}", dest_root.display()))?;
    if has_reparse_point_in_path(dest_root) {
        return Err("Refused installation directory with NTFS reparse point.".to_string());
    }

    let old_manifest = read_install_manifest(dest_root);

    let stage_name = format!(".shihab_stage_{}", std::process::id());
    let stage_root = dest_root.join(&stage_name);
    let _ = safe_delete_dir_no_follow(&stage_root);
    fs::create_dir_all(&stage_root).map_err(|e| format!("Failed creating staging dir: {e}"))?;
    let _stage_guard = StageDirGuard {
        path: stage_root.clone(),
    };

    let total_entries = plans.len().max(1);
    let mut total_written = 0u64;
    let mut staged_files: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut extracted_rel_files: Vec<String> = Vec::new();
    let mut created_dirs: Vec<Vec<String>> = Vec::new();
    let mut buf = vec![0u8; 65_536];

    for (pos, plan) in plans.iter().enumerate() {
        let mut rel = PathBuf::new();
        for seg in &plan.segments {
            rel.push(seg);
        }
        let staged_path = stage_root.join(&rel);
        let final_path = dest_root.join(&rel);

        if has_reparse_point_in_path(&final_path) || has_reparse_point_in_path(&staged_path) {
            return Err(format!(
                "NTFS reparse point encountered at extraction target: {}",
                plan.rel_display
            ));
        }

        if plan.is_dir {
            fs::create_dir_all(&staged_path)
                .map_err(|e| format!("Failed creating staged dir {}: {e}", plan.rel_display))?;
            created_dirs.push(plan.segments.clone());
            continue;
        }

        progress_cb(pos + 1, total_entries, &plan.rel_display);

        if let Some(parent) = staged_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("Failed creating parent dir: {e}"))?;
        }

        let mut zfile = archive
            .by_index(plan.index)
            .map_err(|e| format!("Failed reading ZIP entry {}: {e}", plan.rel_display))?;
        let mut out_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged_path)
            .map_err(|e| format!("Failed creating staged file {}: {e}", plan.rel_display))?;

        let mut entry_written = 0u64;
        loop {
            let n = zfile
                .read(&mut buf)
                .map_err(|e| format!("ZIP decompression error for {}: {e}", plan.rel_display))?;
            if n == 0 {
                break;
            }
            let n64 = n as u64;
            entry_written = entry_written
                .checked_add(n64)
                .ok_or_else(|| "Archive entry byte counter overflow".to_string())?;
            total_written = total_written
                .checked_add(n64)
                .ok_or_else(|| "Archive total byte counter overflow".to_string())?;
            check_zip_bomb_bounds(entry_written, plan.compressed_size, total_written)?;
            out_file
                .write_all(&buf[..n])
                .map_err(|e| format!("Write error staging {}: {e}", plan.rel_display))?;
        }
        out_file
            .sync_all()
            .map_err(|e| format!("Flush error staging {}: {e}", plan.rel_display))?;
        drop(out_file);

        let rel_norm = plan.segments.join("/");
        if !rel_norm.eq_ignore_ascii_case(INSTALL_MANIFEST_FILE_NAME) {
            extracted_rel_files.push(rel_norm);
        }
        staged_files.push((staged_path, final_path));
    }

    for segs in &created_dirs {
        let mut dir_path = dest_root.to_path_buf();
        for s in segs {
            dir_path.push(s);
        }
        if has_reparse_point_in_path(&dir_path) {
            return Err(format!("Reparse point detected at {}", dir_path.display()));
        }
        fs::create_dir_all(&dir_path)
            .map_err(|e| format!("Failed creating directory {}: {e}", dir_path.display()))?;
    }

    for (staged_path, final_path) in staged_files {
        if let Some(parent) = final_path.parent() {
            if has_reparse_point_in_path(parent) {
                return Err(format!("Reparse point detected at {}", parent.display()));
            }
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed creating destination folder: {e}"))?;
        }
        if has_reparse_point_in_path(&final_path) {
            return Err(format!(
                "Reparse point detected at destination file {}",
                final_path.display()
            ));
        }
        replace_file_atomically(&staged_path, &final_path)?;
    }

    let mut new_relative_files: Vec<String> = Vec::with_capacity(extracted_rel_files.len());
    let mut seen_new: HashSet<String> = HashSet::with_capacity(extracted_rel_files.len());
    for raw in extracted_rel_files {
        if let Some(norm) = normalize_manifest_relative_path(&raw) {
            let key = norm.to_ascii_lowercase();
            if seen_new.insert(key) {
                new_relative_files.push(norm);
            }
        }
    }
    new_relative_files.sort_by(|a, b| {
        a.to_ascii_lowercase()
            .cmp(&b.to_ascii_lowercase())
            .then_with(|| a.cmp(b))
    });

    if let Some(ref old) = old_manifest {
        let _ = prune_obsolete_manifest_files(dest_root, old, &new_relative_files);
    }

    let new_manifest = InstallManifest {
        schema_version: INSTALL_MANIFEST_SCHEMA_VERSION,
        app_version: APP_VERSION.to_string(),
        relative_files: new_relative_files,
    };
    write_install_manifest_atomic(dest_root, &new_manifest)?;

    clean_stale_install_temp_and_old_files(dest_root);
    Ok(total_written)
}

fn replace_file_atomically(staged: &Path, dest: &Path) -> Result<(), String> {
    if has_reparse_point_in_path(staged) || has_reparse_point_in_path(dest) {
        return Err(format!(
            "Refused reparse point during atomic replace for {}",
            dest.display()
        ));
    }
    if mhs_win32::move_file_atomic(staged, dest).is_ok() {
        return Ok(());
    }

    let mut old_name = dest.as_os_str().to_os_string();
    old_name.push(".old");
    let backup_old = PathBuf::from(old_name);
    if has_reparse_point_in_path(&backup_old) {
        return Err(format!(
            "Refused reparse point at backup path {}",
            backup_old.display()
        ));
    }
    if backup_old.exists() && !delete_regular_file_no_follow(&backup_old) {
        return Err(format!(
            "Failed removing stale backup file {}",
            backup_old.display()
        ));
    }
    if dest.exists() {
        if has_reparse_point_in_path(dest) {
            return Err(format!("Refused reparse point at {}", dest.display()));
        }
        let _ = fs::rename(dest, &backup_old);
    }

    if let Err(err) = mhs_win32::move_file_atomic(staged, dest) {
        // Restore old file if replacement failed before commit.
        if !dest.exists()
            && backup_old.exists()
            && !has_reparse_point_in_path(&backup_old)
            && !has_reparse_point_in_path(dest)
        {
            let _ = fs::rename(&backup_old, dest);
        }
        return Err(format!("Failed replacing {}: {err}", dest.display()));
    }

    if backup_old.exists() && !has_reparse_point_in_path(&backup_old) {
        let _ = delete_regular_file_no_follow(&backup_old);
    }
    Ok(())
}

fn clean_stale_install_temp_and_old_files(root_dir: &Path) {
    for dir in [root_dir.to_path_buf(), root_dir.join("extension")] {
        if !dir.is_dir() || has_reparse_point_in_path(&dir) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if has_reparse_point_in_path(&p) {
                continue;
            }
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let lower = name.to_ascii_lowercase();
            let is_stale = lower.ends_with(".old")
                || (lower.contains(".shihab_stage_") && lower.ends_with(".tmp"))
                || (lower.starts_with(".shihab_write_probe_") && lower.ends_with(".tmp"));
            if is_stale {
                let _ = delete_regular_file_no_follow(&p);
            }
        }
    }
}

/// Installs from a ZIP reader (without touching global registry when `opts.no_registry == true`).
#[inline(never)]
pub fn install_from_payload_zip_reader<R, F>(
    reader: R,
    install_dir: &Path,
    opts: &SetupOptions,
    progress_cb: &mut F,
) -> Result<InstallOutcome, String>
where
    R: Read + Seek,
    F: FnMut(u32, &str),
{
    install_from_payload_zip_reader_with_data_dir(reader, install_dir, opts, None, progress_cb)
}

/// Installs from a ZIP reader using an explicit `data_dir_override` (falling back to `%LOCALAPPDATA%\ShihabMehediIDM` when `None`).
#[inline(never)]
pub fn install_from_payload_zip_reader_with_data_dir<R, F>(
    reader: R,
    install_dir: &Path,
    opts: &SetupOptions,
    data_dir_override: Option<&Path>,
    progress_cb: &mut F,
) -> Result<InstallOutcome, String>
where
    R: Read + Seek,
    F: FnMut(u32, &str),
{
    let clean_dir = strip_verbatim_prefix(install_dir);
    if !is_safe_install_dir(&clean_dir) {
        return Err(format!(
            "Refused unsafe installation directory path: {}",
            clean_dir.display()
        ));
    }

    progress_cb(
        5,
        &format!("Preparing installation directory: {}", clean_dir.display()),
    );
    fs::create_dir_all(&clean_dir)
        .map_err(|e| format!("Failed creating installation directory: {e}"))?;
    if has_reparse_point_in_path(&clean_dir) {
        return Err("Refused unsafe installation directory (reparse point detected).".to_string());
    }

    let installed_exe = clean_dir.join("mdm.exe");
    let uninstaller_exe = clean_dir.join("Uninstall.exe");
    let ext_dir = clean_dir.join("extension");
    let prior_installed = installed_exe.is_file();

    if let Some(wait_pid) = opts.wait_pid {
        wait_for_owned_pid_exit(wait_pid, &installed_exe, progress_cb);
    }

    let elevated = is_process_elevated();
    let data_dir = data_dir_override
        .map(strip_verbatim_prefix)
        .or_else(|| (!elevated).then(get_app_data_dir).flatten());
    let bridge_port = resolve_configured_bridge_port(data_dir.as_deref());
    stop_running_mdm(&clean_dir, data_dir.as_deref(), bridge_port, progress_cb);

    let legacy_dirs = if !opts.no_registry && !elevated {
        find_legacy_install_dirs(&clean_dir)
    } else {
        Vec::new()
    };
    for leg in &legacy_dirs {
        stop_running_mdm(leg, data_dir.as_deref(), bridge_port, progress_cb);
    }

    progress_cb(12, "Extracting verified application payload atomically...");
    let extracted_bytes =
        extract_payload_zip_safely(reader, &clean_dir, &mut |idx, total, rel| {
            let pct = 15 + ((idx * 55) / total.max(1)) as u32;
            progress_cb(pct.min(70), &format!("Extracting: {rel}"));
        })?;

    progress_cb(75, "Verifying installed binaries and unpacked extension...");
    if !installed_exe.is_file() {
        return Err("mdm.exe missing from extracted installer payload.".to_string());
    }
    if !uninstaller_exe.is_file() {
        return Err("Uninstall.exe missing from extracted installer payload.".to_string());
    }
    for req in [
        "manifest.json",
        "mehedi_content.js",
        "mehedi_page_hook.js",
        "shihab_background.js",
        "shihab_popup.html",
    ] {
        let p = ext_dir.join(req);
        if !p.is_file() {
            return Err(format!(
                "Unpacked browser extension file missing: {}",
                p.display()
            ));
        }
    }

    let mut migrated = false;
    if !opts.no_registry {
        migrated = apply_system_integrations(
            &clean_dir,
            &installed_exe,
            &uninstaller_exe,
            &ext_dir,
            data_dir.as_deref(),
            &legacy_dirs,
            extracted_bytes,
            prior_installed,
            opts,
            progress_cb,
        );
    }

    if !opts.elevated_worker
        && let Some(ref dd) = data_dir
    {
        let self_exe = current_module_path();
        let _ = cleanup_stale_update_staging_dirs(
            dd,
            opts.cleanup_stage_dir.as_deref(),
            self_exe.as_deref(),
        );
    }

    progress_cb(
        100,
        &format!(
            "Installation complete! Browser extension ready at: {}",
            ext_dir.display()
        ),
    );

    Ok(InstallOutcome {
        install_dir: clean_dir,
        extracted_bytes,
        migrated_from_legacy: migrated,
    })
}

/// Applies Desktop/Start Menu shortcuts, Windows startup `Run`, associations, Native Messaging,
/// Installed Apps entry, and legacy AppData cleanup.
#[allow(clippy::too_many_arguments)]
pub fn apply_system_integrations<F>(
    install_dir: &Path,
    installed_exe: &Path,
    uninstaller_exe: &Path,
    ext_dir: &Path,
    data_dir: Option<&Path>,
    legacy_dirs: &[PathBuf],
    extracted_bytes: u64,
    prior_installed: bool,
    opts: &SetupOptions,
    progress_cb: &mut F,
) -> bool
where
    F: FnMut(u32, &str),
{
    let elevated = is_process_elevated();
    let per_machine = elevated && is_per_machine_location(install_dir);
    let mut updated_files: Vec<PathBuf> =
        vec![installed_exe.to_path_buf(), uninstaller_exe.to_path_buf()];
    let mut updated_dirs: Vec<PathBuf> = vec![install_dir.to_path_buf()];

    if !elevated && let Some(dd) = data_dir {
        backup_existing_registry_state(dd);
    }

    // 1. Desktop shortcut (when elevated, ONLY touch machine-scope Public Desktop)
    let target_desktop = if per_machine {
        known_folder_wide(&FOLDERID_PublicDesktop)
    } else if !elevated {
        known_folder_wide(&FOLDERID_Desktop)
    } else {
        None
    };
    let user_desktop = (!elevated)
        .then(|| known_folder_wide(&FOLDERID_Desktop))
        .flatten();

    if let Some(ref desk_w) = target_desktop {
        let desktop_dir = wide_to_pathbuf(desk_w);
        let desktop_lnk = desktop_dir.join("MHS Download Manager.lnk");
        let user_lnk = user_desktop
            .as_ref()
            .map(|u| wide_to_pathbuf(u).join("MHS Download Manager.lnk"));
        let had_any = desktop_lnk.exists() || user_lnk.as_ref().is_some_and(|p| p.exists());
        let should_create = if opts.update_mode {
            had_any
        } else {
            opts.desktop_shortcut
        };
        if should_create {
            progress_cb(82, "Creating Desktop shortcut...");
            let _ = create_or_update_shortcut(
                &desktop_lnk,
                &ShortcutSpec {
                    target_path: installed_exe,
                    arguments: "",
                    working_dir: Some(install_dir),
                    description: PRODUCT_TITLE,
                    icon_path: Some(installed_exe),
                    icon_index: 0,
                },
            );
            updated_files.push(desktop_lnk.clone());
            updated_dirs.push(desktop_dir);
        }
        if !elevated && let Some(profile_w) = known_folder_wide(&FOLDERID_Profile) {
            let od_lnk = wide_to_pathbuf(&join_wide_no_null(&profile_w, r"OneDrive\Desktop"))
                .join("MHS Download Manager.lnk");
            if !paths_eq_ci(&od_lnk, &desktop_lnk)
                && od_lnk.exists()
                && let Ok(Some(target)) = try_get_shortcut_target_path(&od_lnk)
                && paths_eq_ci(&target, installed_exe)
            {
                let _ = create_or_update_shortcut(
                    &od_lnk,
                    &ShortcutSpec {
                        target_path: installed_exe,
                        arguments: "",
                        working_dir: Some(install_dir),
                        description: PRODUCT_TITLE,
                        icon_path: Some(installed_exe),
                        icon_index: 0,
                    },
                );
                updated_files.push(od_lnk.clone());
                if let Some(p) = od_lnk.parent() {
                    updated_dirs.push(p.to_path_buf());
                }
            }
        }
    }

    // 2. Start Menu shortcuts (when elevated, ONLY touch machine-scope Common Programs)
    if opts.start_menu {
        progress_cb(87, "Creating Start Menu shortcuts...");
        let start_root_w = if per_machine {
            known_folder_wide(&FOLDERID_CommonPrograms)
        } else if !elevated {
            known_folder_wide(&FOLDERID_Programs)
        } else {
            None
        };
        if let Some(root_w) = start_root_w {
            let start_dir = wide_to_pathbuf(&join_wide_no_null(&root_w, PRODUCT_NAME));
            if !has_reparse_point_in_path(&start_dir) && fs::create_dir_all(&start_dir).is_ok() {
                let app_lnk = start_dir.join("MHS Download Manager.lnk");
                let ext_lnk = start_dir.join("MHS Browser Extension Folder.lnk");
                let uninst_lnk = start_dir.join("Uninstall MHS Download Manager.lnk");
                let _ = create_or_update_shortcut(
                    &app_lnk,
                    &ShortcutSpec {
                        target_path: installed_exe,
                        arguments: "",
                        working_dir: Some(install_dir),
                        description: PRODUCT_TITLE,
                        icon_path: Some(installed_exe),
                        icon_index: 0,
                    },
                );
                let _ = create_or_update_shortcut(
                    &ext_lnk,
                    &ShortcutSpec {
                        target_path: ext_dir,
                        arguments: "",
                        working_dir: Some(ext_dir),
                        description: "Open unpacked Chrome / Brave / Edge extension folder",
                        icon_path: Some(installed_exe),
                        icon_index: 0,
                    },
                );
                let _ = create_or_update_shortcut(
                    &uninst_lnk,
                    &ShortcutSpec {
                        target_path: uninstaller_exe,
                        arguments: "--shihab-uninstall",
                        working_dir: Some(install_dir),
                        description: "Uninstall MHS Download Manager",
                        icon_path: Some(uninstaller_exe),
                        icon_index: 0,
                    },
                );
                updated_files.extend([app_lnk, ext_lnk, uninst_lnk]);
                updated_dirs.push(start_dir);
            }
        }
    }

    // 3. Taskbar pinned shortcuts refresh (strictly un-elevated per-user profile folder)
    if !elevated {
        refresh_pinned_taskbar_shortcuts(
            installed_exe,
            install_dir,
            legacy_dirs,
            &mut updated_files,
            &mut updated_dirs,
        );
    }

    // 4. Windows Startup (`Run` key + per-user config sync — strictly un-elevated)
    if !elevated {
        let had_startup = has_run_startup_entry();
        if (opts.startup && !opts.update_mode) || (opts.update_mode && had_startup) {
            progress_cb(91, "Configuring Windows startup entry...");
            let _ = set_run_startup_entry(installed_exe);
        } else if !opts.update_mode {
            let _ = remove_run_startup_entry();
        }
        sync_startup_config_if_allowed(data_dir, opts, prior_installed);
    }

    // 5. Magnet & .torrent associations
    if opts.torrent_assoc {
        progress_cb(93, "Registering magnet: URI & .torrent associations...");
        let hive = if per_machine {
            RegHive::LocalMachine
        } else {
            RegHive::CurrentUser
        };
        let _ = register_magnet_and_torrent(hive, installed_exe);
    }

    // 6. Native Messaging manifests + 20 browser registry keys
    // Never merge unprivileged HKCU/AppData manifest entries into a per-machine HKLM manifest (AUD-P2-13).
    if opts.browser_host && ext_dir.is_dir() {
        progress_cb(95, "Registering 20-Browser Native Messaging host...");
        let (manifest_dir, legacy_manifest_dir) = if per_machine {
            (install_dir.to_path_buf(), None)
        } else {
            (
                data_dir
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| install_dir.to_path_buf()),
                data_dir,
            )
        };
        if let Ok((chrome_manifest, firefox_manifest)) =
            write_native_host_manifests(&manifest_dir, legacy_manifest_dir, installed_exe, ext_dir)
        {
            let _ =
                write_native_host_keys(&CHROMIUM_NATIVE_HOST_KEYS, &chrome_manifest, per_machine);
            let _ = write_native_host_keys(&GECKO_NATIVE_HOST_KEYS, &firefox_manifest, per_machine);
        }
    }

    // 7. Installed Apps (`Uninstall`) registry entry
    progress_cb(97, "Registering Windows Installed Apps entry...");
    let hive = if per_machine {
        RegHive::LocalMachine
    } else {
        RegHive::CurrentUser
    };
    let estimated_kb = u32::try_from((extracted_bytes / 1024).max(512)).unwrap_or(u32::MAX);
    let _ = write_uninstall_entry(
        hive,
        &UninstallEntry {
            display_name: PRODUCT_TITLE,
            display_version: APP_VERSION,
            publisher: PUBLISHER_NAME,
            install_dir,
            main_exe_path: installed_exe,
            uninstaller_exe_path: uninstaller_exe,
            url_info_about: URL_INFO_ABOUT,
            estimated_size_kb: estimated_kb,
        },
    );

    // 8. Legacy AppData installation migration (strictly un-elevated; never delete user folders as admin)
    let mut migrated = false;
    if !elevated {
        for legacy_dir in legacy_dirs {
            progress_cb(
                98,
                &format!(
                    "Cleaning up migrated legacy binaries in: {}",
                    legacy_dir.display()
                ),
            );
            cleanup_migrated_legacy_install_dir(legacy_dir);
            migrated = true;
        }
    }

    progress_cb(99, "Refreshing Windows Desktop & Taskbar icon cache...");
    let file_refs: Vec<&Path> = updated_files.iter().map(PathBuf::as_path).collect();
    let dir_refs: Vec<&Path> = updated_dirs.iter().map(PathBuf::as_path).collect();
    notify_shell_icon_cache(&file_refs, &dir_refs);

    migrated
}

/// Writes `shihab_native_host_launcher.cmd`, `com.shihab.mehedi.idm.json`, and
/// `com.shihab.mehedi.idm.firefox.json` inside `manifest_dir`, preserving existing
/// `allowed_origins` / `allowed_extensions` across upgrades (`v1.2.4 -> v2.0.0`).
#[inline(never)]
pub fn write_native_host_manifests(
    manifest_dir: &Path,
    legacy_data_dir: Option<&Path>,
    installed_exe: &Path,
    extension_dir: &Path,
) -> Result<(PathBuf, PathBuf), String> {
    if has_reparse_point_in_path(manifest_dir) {
        return Err("Refused native host manifest dir with reparse point.".to_string());
    }
    fs::create_dir_all(manifest_dir).map_err(|e| {
        format!(
            "Failed creating manifest dir {}: {e}",
            manifest_dir.display()
        )
    })?;

    let launcher_cmd = manifest_dir.join("shihab_native_host_launcher.cmd");
    if has_reparse_point_in_path(&launcher_cmd) {
        return Err("Refused launcher path with reparse point.".to_string());
    }
    let exe_clean_path = strip_verbatim_prefix(installed_exe);
    let exe_clean = exe_clean_path.to_string_lossy();
    let batch_safe_exe = format!(
        "\"{}\"",
        exe_clean
            .replace(['"', '\r', '\n', '\0'], "")
            .replace('%', "%%")
    );
    let launcher_body = format!("@echo off\r\n{batch_safe_exe} --shihab-native-messaging-host\r\n");
    write_file_atomic_in_dir(&launcher_cmd, launcher_body.as_bytes())?;

    let chrome_manifest = manifest_dir.join("com.shihab.mehedi.idm.json");
    let firefox_manifest = manifest_dir.join("com.shihab.mehedi.idm.firefox.json");

    let ext_long =
        get_long_path_no_verbatim(extension_dir).unwrap_or_else(|_| extension_dir.to_path_buf());
    let computed_ext_id = compute_chromium_unpacked_ext_id(&ext_long);
    let primary_origin = format!("chrome-extension://{computed_ext_id}/");

    // Never merge unprivileged HKCU/AppData manifest origins into per-machine HKLM manifests (AUD-P2-13).
    let effective_legacy_data_dir = if is_per_machine_location(manifest_dir) {
        None
    } else {
        legacy_data_dir
    };

    let mut origins: Vec<String> = Vec::new();
    let mut seen_origins: HashSet<String> = HashSet::new();
    push_unique_ci(&mut origins, &mut seen_origins, &primary_origin);

    let legacy_chrome_manifest =
        effective_legacy_data_dir.map(|d| d.join("com.shihab.mehedi.idm.json"));
    for existing_path in [
        Some(chrome_manifest.as_path()),
        legacy_chrome_manifest.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        for orig in collect_json_string_array(existing_path, "allowed_origins") {
            if let Some(normalized) = normalize_chrome_origin_if_valid(&orig) {
                push_unique_ci(&mut origins, &mut seen_origins, &normalized);
            }
        }
    }

    let escaped_launcher =
        escape_json_literal(&strip_verbatim_prefix(&launcher_cmd).to_string_lossy());
    let chrome_json = format!(
        "{{\r\n  \"name\": \"{NATIVE_MESSAGING_HOST_NAME}\",\r\n  \"description\": \"MHS Download Manager Native Messaging Host (mdm.exe)\",\r\n  \"path\": \"{escaped_launcher}\",\r\n  \"type\": \"stdio\",\r\n  \"allowed_origins\": [\r\n{}\r\n  ]\r\n}}\r\n",
        format_json_string_lines(&origins)
    );
    write_file_atomic_in_dir(&chrome_manifest, chrome_json.as_bytes())?;

    let mut gecko_exts: Vec<String> = Vec::new();
    let mut seen_gecko: HashSet<String> = HashSet::new();
    push_unique_ci(&mut gecko_exts, &mut seen_gecko, FIREFOX_EXTENSION_ID);

    let mut gecko_extra_origins: Vec<String> = Vec::new();
    let mut seen_gecko_origins: HashSet<String> = HashSet::new();

    let legacy_firefox_manifest =
        effective_legacy_data_dir.map(|d| d.join("com.shihab.mehedi.idm.firefox.json"));
    for existing_ff in [
        Some(firefox_manifest.as_path()),
        legacy_firefox_manifest.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        for ext in collect_json_string_array(existing_ff, "allowed_extensions") {
            if let Some(clean) = normalize_gecko_extension_id_if_valid(&ext) {
                push_unique_ci(&mut gecko_exts, &mut seen_gecko, &clean);
            }
        }
        for orig in collect_json_string_array(existing_ff, "allowed_origins") {
            if let Some(normalized) = normalize_chrome_origin_if_valid(&orig) {
                push_unique_ci(
                    &mut gecko_extra_origins,
                    &mut seen_gecko_origins,
                    &normalized,
                );
            }
        }
    }

    let mut firefox_json = format!(
        "{{\r\n  \"name\": \"{NATIVE_MESSAGING_HOST_NAME}\",\r\n  \"description\": \"MHS Download Manager Native Messaging Host (mdm.exe)\",\r\n  \"path\": \"{escaped_launcher}\",\r\n  \"type\": \"stdio\",\r\n  \"allowed_extensions\": [\r\n{}\r\n  ]",
        format_json_string_lines(&gecko_exts)
    );
    if !gecko_extra_origins.is_empty() {
        firefox_json.push_str(&format!(
            ",\r\n  \"allowed_origins\": [\r\n{}\r\n  ]",
            format_json_string_lines(&gecko_extra_origins)
        ));
    }
    firefox_json.push_str("\r\n}\r\n");
    write_file_atomic_in_dir(&firefox_manifest, firefox_json.as_bytes())?;

    Ok((chrome_manifest, firefox_manifest))
}

fn write_file_atomic_in_dir(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    if has_reparse_point_in_path(dest) {
        return Err(format!("Refused reparse point path: {}", dest.display()));
    }
    let mut stage_os = dest.as_os_str().to_os_string();
    stage_os.push(format!(".shihab_stage_{}.tmp", std::process::id()));
    let staged = PathBuf::from(stage_os);
    if has_reparse_point_in_path(&staged) {
        return Err(format!(
            "Refused reparse point at staging path: {}",
            staged.display()
        ));
    }
    if staged.exists() && !delete_regular_file_no_follow(&staged) {
        return Err(format!(
            "Failed clearing stale staging file: {}",
            staged.display()
        ));
    }
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)
            .map_err(|e| format!("Failed writing {}: {e}", staged.display()))?;
        f.write_all(bytes)
            .map_err(|e| format!("Failed writing {}: {e}", staged.display()))?;
        f.sync_all()
            .map_err(|e| format!("Failed syncing {}: {e}", staged.display()))?;
    }
    let res = replace_file_atomically(&staged, dest);
    if staged.exists() {
        let _ = delete_regular_file_no_follow(&staged);
    }
    res
}

fn normalize_gecko_extension_id_if_valid(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 255 {
        return None;
    }
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        let inner = &trimmed[1..trimmed.len() - 1];
        if inner.len() == 36
            && inner.bytes().enumerate().all(|(i, b)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            })
        {
            return Some(trimmed.to_string());
        }
        return None;
    }
    let (local, domain) = trimmed.split_once('@')?;
    if local.is_empty() || domain.is_empty() || domain.contains('@') || !domain.contains('.') {
        return None;
    }
    let valid_part = |s: &str| {
        !s.starts_with('.')
            && !s.ends_with('.')
            && !s.contains("..")
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    if valid_part(local) && valid_part(domain) {
        Some(trimmed.to_string())
    } else {
        None
    }
}

fn push_unique_ci(out: &mut Vec<String>, seen: &mut HashSet<String>, val: &str) {
    let key = val.to_ascii_lowercase();
    if seen.insert(key) {
        out.push(val.to_string());
    }
}

fn normalize_chrome_origin_if_valid(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let rest = trimmed
        .get(..19)
        .filter(|p| p.eq_ignore_ascii_case("chrome-extension://"))
        .map(|_| &trimmed[19..])?;
    if rest.len() == 32
        && rest
            .bytes()
            .all(|b| (b'a'..=b'p').contains(&b) || (b'A'..=b'P').contains(&b))
    {
        Some(format!("chrome-extension://{}/", rest.to_ascii_lowercase()))
    } else {
        None
    }
}

fn format_json_string_lines(items: &[String]) -> String {
    items
        .iter()
        .map(|s| format!("    \"{}\"", escape_json_literal(s)))
        .collect::<Vec<_>>()
        .join(",\r\n")
}

/// Escapes a string literal in strict compliance with RFC 8259 Section 7.
pub fn escape_json_literal(value: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(value.len() + 8);
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\x08' => out.push_str("\\b"),
            '\x0C' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\x7F' => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

fn parse_hex4_u16(chars: &[char], idx: usize) -> Option<u16> {
    let slice = chars.get(idx..idx + 4)?;
    let mut val = 0u16;
    for &c in slice {
        let digit = u16::try_from(c.to_digit(16)?).ok()?;
        val = (val << 4) | digit;
    }
    Some(val)
}

/// Extracts string items from a named JSON string-array field (e.g. `"allowed_origins"`)
/// without requiring `serde_json` so `Setup.exe` remains dependency-minimal.
pub fn collect_json_string_array(path: &Path, key: &str) -> Vec<String> {
    let Some(bytes) = read_pinned_bounded_bytes(path, 262_144) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let needle = format!("\"{key}\"");
    let mut results = Vec::new();
    let mut search_from = 0usize;

    while let Some(rel_idx) = text[search_from..].find(&needle) {
        let after_key = &text[search_from + rel_idx + needle.len()..];
        let trimmed = after_key.trim_start();
        let Some(after_colon) = trimmed.strip_prefix(':') else {
            search_from += rel_idx + needle.len();
            continue;
        };
        let after_ws = after_colon.trim_start();
        let Some(arr_body) = after_ws.strip_prefix('[') else {
            search_from += rel_idx + needle.len();
            continue;
        };

        let chars: Vec<char> = arr_body.chars().collect();
        let mut i = 0usize;
        while i < chars.len() {
            let ch = chars[i];
            i += 1;
            if ch == ']' {
                break;
            }
            if ch == '"' {
                let mut item = String::new();
                let mut valid = true;
                while i < chars.len() {
                    let c = chars[i];
                    i += 1;
                    if c == '\\' {
                        if i >= chars.len() {
                            valid = false;
                            break;
                        }
                        let esc = chars[i];
                        i += 1;
                        match esc {
                            '"' => item.push('"'),
                            '\\' => item.push('\\'),
                            '/' => item.push('/'),
                            'b' => item.push('\x08'),
                            'f' => item.push('\x0C'),
                            'n' => item.push('\n'),
                            'r' => item.push('\r'),
                            't' => item.push('\t'),
                            'u' => {
                                if let Some(code1) = parse_hex4_u16(&chars, i) {
                                    i += 4;
                                    if (0xD800..=0xDBFF).contains(&code1) {
                                        if chars.get(i) == Some(&'\\')
                                            && chars.get(i + 1) == Some(&'u')
                                            && let Some(code2) = parse_hex4_u16(&chars, i + 2)
                                            && (0xDC00..=0xDFFF).contains(&code2)
                                        {
                                            i += 6;
                                            let combined = 0x10000
                                                + (((code1 as u32 - 0xD800) << 10)
                                                    | (code2 as u32 - 0xDC00));
                                            if let Some(decoded) = char::from_u32(combined) {
                                                item.push(decoded);
                                            }
                                        } else {
                                            valid = false;
                                        }
                                    } else if (0xDC00..=0xDFFF).contains(&code1) {
                                        valid = false;
                                    } else if let Some(decoded) = char::from_u32(code1 as u32) {
                                        item.push(decoded);
                                    }
                                } else {
                                    valid = false;
                                }
                            }
                            other => item.push(other),
                        }
                    } else if c == '"' {
                        break;
                    } else {
                        item.push(c);
                    }
                }
                if valid && !item.is_empty() {
                    results.push(item);
                }
            }
        }
        break;
    }

    results
}

fn find_legacy_install_dirs(target_install_dir: &Path) -> Vec<PathBuf> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    let target_norm = normalize_wide_no_trailing(target_install_dir);

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(Some(hkcu_loc)) =
        read_uninstall_install_location(RegHive::CurrentUser, RegView::Default)
    {
        candidates.push(strip_verbatim_prefix(&hkcu_loc));
    }
    if let Some(local_w) = known_folder_wide(&FOLDERID_LocalAppData) {
        let programs_w = join_wide_no_null(&local_w, "Programs");
        candidates.push(wide_to_pathbuf(&join_wide_no_null(
            &programs_w,
            PRODUCT_NAME,
        )));
    }

    for cand in candidates {
        if !is_safe_install_dir(&cand) || has_reparse_point_in_path(&cand) {
            continue;
        }
        let cand_norm = normalize_wide_no_trailing(&cand);
        if wide_eq_ci(&cand_norm, &target_norm) {
            continue;
        }
        let mdm_exe = cand.join("mdm.exe");
        if mdm_exe.is_file() && !has_reparse_point_in_path(&mdm_exe) {
            let key = String::from_utf16_lossy(&cand_norm).to_ascii_lowercase();
            if seen.insert(key) {
                out.push(cand);
            }
        }
    }
    out
}

fn cleanup_migrated_legacy_install_dir(legacy_dir: &Path) {
    if !is_safe_install_dir(legacy_dir)
        || !legacy_dir.is_dir()
        || has_reparse_point_in_path(legacy_dir)
    {
        return;
    }
    if is_process_elevated() && !is_per_machine_location(legacy_dir) {
        return;
    }
    for name in [
        "mdm.exe",
        "Uninstall.exe",
        "README.md",
        "LICENSE",
        INSTALL_MANIFEST_FILE_NAME,
        "shihab_native_host_launcher.cmd",
        "com.shihab.mehedi.idm.json",
        "com.shihab.mehedi.idm.firefox.json",
    ] {
        let _ = delete_regular_file_no_follow(&legacy_dir.join(name));
    }
    clean_stale_install_temp_and_old_files(legacy_dir);
    let _ = remove_empty_dir_no_follow(legacy_dir);
}

/// Runs per-user shortcut deduplication, startup configuration, taskbar refresh, and legacy AppData
/// migration strictly inside the UN-ELEVATED parent after an elevated machine-scope install succeeds.
pub(crate) fn apply_unelevated_post_machine_install_cleanup(
    install_dir: &Path,
    opts: &SetupOptions,
) -> bool {
    if is_process_elevated() || opts.no_registry || !is_safe_install_dir(install_dir) {
        return false;
    }

    let installed_exe = install_dir.join("mdm.exe");
    let data_dir = get_app_data_dir();
    if let Some(ref dd) = data_dir {
        backup_existing_registry_state(dd);
    }

    let mut updated_files: Vec<PathBuf> = Vec::new();
    let mut updated_dirs: Vec<PathBuf> = Vec::new();

    if is_per_machine_location(install_dir) {
        if let Some(user_desk_w) = known_folder_wide(&FOLDERID_Desktop) {
            let u_lnk = wide_to_pathbuf(&user_desk_w).join("MHS Download Manager.lnk");
            remove_shortcut_if_mdm(&u_lnk, &mut updated_files, &mut updated_dirs);
        }
        if let Some(profile_w) = known_folder_wide(&FOLDERID_Profile) {
            let od_lnk = wide_to_pathbuf(&join_wide_no_null(&profile_w, r"OneDrive\Desktop"))
                .join("MHS Download Manager.lnk");
            remove_shortcut_if_mdm(&od_lnk, &mut updated_files, &mut updated_dirs);
        }
        if let Some(user_prog_w) = known_folder_wide(&FOLDERID_Programs) {
            let user_start_dir = wide_to_pathbuf(&join_wide_no_null(&user_prog_w, PRODUCT_NAME));
            if user_start_dir.is_dir() && !has_reparse_point_in_path(&user_start_dir) {
                if let Ok(entries) = fs::read_dir(&user_start_dir) {
                    for entry in entries.flatten() {
                        let p = entry.path();
                        if p.extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
                            && !has_reparse_point_in_path(&p)
                            && let Ok(Some(target)) = try_get_shortcut_target_path(&p)
                            && target
                                .file_name()
                                .and_then(|n| n.to_str())
                                .is_some_and(|n| {
                                    n.eq_ignore_ascii_case("mdm.exe")
                                        || n.eq_ignore_ascii_case("Uninstall.exe")
                                        || n.eq_ignore_ascii_case("extension")
                                })
                            && delete_regular_file_no_follow(&p)
                        {
                            updated_files.push(p);
                        }
                    }
                }
                if remove_empty_dir_no_follow(&user_start_dir) {
                    updated_dirs.push(user_start_dir);
                }
            }
        }
        let _ = remove_uninstall_entry(false);
    }

    let legacy_dirs = find_legacy_install_dirs(install_dir);
    refresh_pinned_taskbar_shortcuts(
        &installed_exe,
        install_dir,
        &legacy_dirs,
        &mut updated_files,
        &mut updated_dirs,
    );

    let had_startup = has_run_startup_entry();
    if (opts.startup && !opts.update_mode) || (opts.update_mode && had_startup) {
        let _ = set_run_startup_entry(&installed_exe);
    } else if !opts.update_mode {
        let _ = remove_run_startup_entry();
    }
    sync_startup_config_if_allowed(data_dir.as_deref(), opts, opts.update_mode);

    let mut migrated = false;
    for legacy_dir in &legacy_dirs {
        cleanup_migrated_legacy_install_dir(legacy_dir);
        migrated = true;
    }

    if let Some(ref dd) = data_dir {
        let self_exe = current_module_path();
        let _ = cleanup_stale_update_staging_dirs(
            dd,
            opts.cleanup_stage_dir.as_deref(),
            self_exe.as_deref(),
        );
    }

    if !updated_files.is_empty() || !updated_dirs.is_empty() {
        let file_refs: Vec<&Path> = updated_files.iter().map(PathBuf::as_path).collect();
        let dir_refs: Vec<&Path> = updated_dirs.iter().map(PathBuf::as_path).collect();
        notify_shell_icon_cache(&file_refs, &dir_refs);
    }

    migrated
}

fn backup_existing_registry_state(data_dir: &Path) {
    if has_reparse_point_in_path(data_dir) {
        return;
    }
    let _ = fs::create_dir_all(data_dir);
    let backup_file = data_dir.join("shihab_installer_registry_backup.txt");
    if backup_file.exists() || has_reparse_point_in_path(&backup_file) {
        return;
    }
    let run_val = reg_read_sz(
        RegHive::CurrentUser,
        RegView::Default,
        mhs_win32::RUN_REG_KEY,
        Some(mhs_win32::RUN_VALUE_NAME),
    )
    .ok()
    .flatten()
    .unwrap_or_else(|| "<none>".to_string());
    let content = format!(
        "# MHS Download Manager Installer Additive Registry Backup\r\nHKCU_RUN={run_val}\r\n"
    );
    let _ = fs::write(&backup_file, content);
}

/// Updates `ShihabLaunchOnStartup` inside existing `shihab_config.json` ONLY during an
/// interactive fresh install when user explicitly toggled startup (never during upgrades or silent installs).
pub fn sync_startup_config_if_allowed(
    data_dir: Option<&Path>,
    opts: &SetupOptions,
    prior_installed: bool,
) {
    let Some(dd) = data_dir else {
        return;
    };
    if opts.update_mode || opts.silent {
        return;
    }
    let cfg_path = dd.join("shihab_config.json");
    if cfg_path.is_file() && (prior_installed || !opts.interactive_startup_toggled) {
        return;
    }
    sync_installer_startup_config_flag(dd, opts.startup);
}

/// Rewrites `"ShihabLaunchOnStartup"` inside `data_dir\shihab_config.json` if present and <= 512 KiB.
pub fn sync_installer_startup_config_flag(data_dir: &Path, enabled: bool) {
    let cfg_path = data_dir.join("shihab_config.json");
    if !cfg_path.is_file() || has_reparse_point_in_path(&cfg_path) {
        return;
    }
    let Some(raw_bytes) = read_pinned_bounded_bytes(&cfg_path, 512 * 1024) else {
        return;
    };
    let Ok(raw) = String::from_utf8(raw_bytes) else {
        return;
    };
    let key = "\"ShihabLaunchOnStartup\"";
    let Some(pos) = raw.find(key) else {
        return;
    };
    let rest = &raw[pos + key.len()..];
    let Some(colon_rel) = rest.find(':') else {
        return;
    };
    let after_colon_idx = pos + key.len() + colon_rel + 1;
    let tail = &raw[after_colon_idx..];
    let ws_len = tail.len() - tail.trim_start().len();
    let val_start = after_colon_idx + ws_len;
    let replacement = if enabled { "true" } else { "false" };
    let old_val = if raw[val_start..].starts_with("true") {
        "true"
    } else if raw[val_start..].starts_with("false") {
        "false"
    } else {
        return;
    };
    if old_val == replacement {
        return;
    }
    let mut updated = String::with_capacity(raw.len() + 2);
    updated.push_str(&raw[..val_start]);
    updated.push_str(replacement);
    updated.push_str(&raw[val_start + old_val.len()..]);
    let _ = write_file_atomic_in_dir(&cfg_path, updated.as_bytes());
}

fn remove_shortcut_if_mdm(
    lnk_path: &Path,
    updated_files: &mut Vec<PathBuf>,
    updated_dirs: &mut Vec<PathBuf>,
) {
    if !lnk_path.exists() || has_reparse_point_in_path(lnk_path) {
        return;
    }
    if let Ok(Some(target)) = try_get_shortcut_target_path(lnk_path)
        && target
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("mdm.exe"))
        && delete_regular_file_no_follow(lnk_path)
    {
        updated_files.push(lnk_path.to_path_buf());
        if let Some(p) = lnk_path.parent() {
            updated_dirs.push(p.to_path_buf());
        }
    }
}

fn refresh_pinned_taskbar_shortcuts(
    installed_exe: &Path,
    install_dir: &Path,
    legacy_dirs: &[PathBuf],
    updated_files: &mut Vec<PathBuf>,
    updated_dirs: &mut Vec<PathBuf>,
) {
    let Some(roaming_w) = known_folder_wide(&FOLDERID_RoamingAppData) else {
        return;
    };
    let taskbar_dir = wide_to_pathbuf(&join_wide_no_null(
        &roaming_w,
        r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar",
    ));
    if !taskbar_dir.is_dir() || has_reparse_point_in_path(&taskbar_dir) {
        return;
    }
    let Ok(entries) = fs::read_dir(&taskbar_dir) else {
        return;
    };
    let mut expected_targets: Vec<PathBuf> = vec![installed_exe.to_path_buf()];
    for ldir in legacy_dirs {
        expected_targets.push(ldir.join("mdm.exe"));
    }

    let mut touched = false;
    for entry in entries.flatten() {
        let lnk = entry.path();
        if !lnk
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
        {
            continue;
        }
        let Ok(Some(target)) = try_get_shortcut_target_path(&lnk) else {
            continue;
        };
        if expected_targets.iter().any(|exp| paths_eq_ci(&target, exp))
            && create_or_update_shortcut(
                &lnk,
                &ShortcutSpec {
                    target_path: installed_exe,
                    arguments: "",
                    working_dir: Some(install_dir),
                    description: PRODUCT_TITLE,
                    icon_path: Some(installed_exe),
                    icon_index: 0,
                },
            )
            .is_ok()
        {
            updated_files.push(lnk);
            touched = true;
        }
    }
    if touched {
        updated_dirs.push(taskbar_dir);
    }
}

fn wait_for_owned_pid_exit<F>(pid: u32, expected_exe: &Path, progress_cb: &mut F)
where
    F: FnMut(u32, &str),
{
    let expected_norm = normalize_wide_no_trailing(expected_exe);
    let Ok(proc_exe) = query_process_image_path(pid) else {
        return;
    };
    if !wide_eq_ci(&normalize_wide_no_trailing(&proc_exe), &expected_norm) {
        return;
    }
    progress_cb(
        8,
        &format!("Waiting for running mdm.exe (PID {pid}) to exit..."),
    );
    if let Some(wait_h) = open_process_handle(pid, SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION)
        && query_handle_image_path(wait_h.0)
            .is_some_and(|p| wide_eq_ci(&normalize_wide_no_trailing(&p), &expected_norm))
    {
        // SAFETY: `wait_h.0` has been re-verified to belong to `<install_dir>\mdm.exe`.
        if unsafe { WaitForSingleObject(wait_h.0, 15_000) } != WAIT_TIMEOUT {
            return;
        }
    }
    if let Some(term_h) = open_process_handle(
        pid,
        PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE,
    ) && query_handle_image_path(term_h.0)
        .is_some_and(|p| wide_eq_ci(&normalize_wide_no_trailing(&p), &expected_norm))
    {
        // SAFETY: `term_h.0` has been re-verified to belong to `<install_dir>\mdm.exe`.
        unsafe {
            let _ = TerminateProcess(term_h.0, 1);
            let _ = WaitForSingleObject(term_h.0, 3_000);
        }
    }
}

#[inline(never)]
fn stop_running_mdm<F>(
    install_dir: &Path,
    data_dir: Option<&Path>,
    bridge_port: u16,
    progress_cb: &mut F,
) where
    F: FnMut(u32, &str),
{
    let expected_exe = install_dir.join("mdm.exe");
    let expected_norm = normalize_wide_no_trailing(&expected_exe);

    let Ok(Some(pid)) = get_loopback_listener_pid(bridge_port) else {
        return;
    };
    let Ok(proc_exe) = query_process_image_path(pid) else {
        return;
    };
    if !wide_eq_ci(&normalize_wide_no_trailing(&proc_exe), &expected_norm) {
        return;
    }

    progress_cb(10, "Requesting graceful shutdown of running mdm.exe...");
    let proc_wait = open_process_handle(pid, SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION)
        .filter(|h| {
            query_handle_image_path(h.0)
                .is_some_and(|p| wide_eq_ci(&normalize_wide_no_trailing(&p), &expected_norm))
        });
    let token = read_bridge_token(data_dir);
    let _ = send_graceful_exit_request(bridge_port, token.as_deref());

    if let Some(ref handle) = proc_wait {
        // SAFETY: `handle.0` is an open process handle with `SYNCHRONIZE`.
        if unsafe { WaitForSingleObject(handle.0, 4_000) } != WAIT_TIMEOUT {
            return;
        }
    } else {
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(200));
            let still_same = get_loopback_listener_pid(bridge_port)
                .ok()
                .flatten()
                .is_some_and(|p| p == pid)
                && query_process_image_path(pid)
                    .ok()
                    .is_some_and(|p| wide_eq_ci(&normalize_wide_no_trailing(&p), &expected_norm));
            if !still_same {
                return;
            }
        }
    }

    if let Some(term_handle) = open_process_handle(
        pid,
        PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE,
    ) && query_handle_image_path(term_handle.0)
        .is_some_and(|p| wide_eq_ci(&normalize_wide_no_trailing(&p), &expected_norm))
    {
        // SAFETY: `term_handle.0` has been re-verified to belong to `<install_dir>\mdm.exe`.
        unsafe {
            let _ = TerminateProcess(term_handle.0, 1);
            let _ = WaitForSingleObject(term_handle.0, 3_000);
        }
    }
}

struct WsaGuard;

impl WsaGuard {
    fn start() -> Result<Self, &'static str> {
        // SAFETY: `WSADATA` is POD zero-initialized before passing to `WSAStartup(2.2)`.
        let mut data: WSADATA = unsafe { std::mem::zeroed() };
        // SAFETY: Initializes WinSock 2.2 paired with `WSACleanup` on drop.
        if unsafe { WSAStartup(0x0202, &mut data) } != 0 {
            return Err("WSAStartup failed");
        }
        Ok(Self)
    }
}

impl Drop for WsaGuard {
    fn drop(&mut self) {
        // SAFETY: Paired 1:1 with `WSAStartup`.
        unsafe {
            WSACleanup();
        }
    }
}

struct OwnedSocket(SOCKET);

impl Drop for OwnedSocket {
    fn drop(&mut self) {
        if self.0 != INVALID_SOCKET {
            // SAFETY: `self.0` is an open WinSock socket descriptor.
            unsafe {
                closesocket(self.0);
            }
            self.0 = INVALID_SOCKET;
        }
    }
}

fn send_graceful_exit_request(port: u16, token: Option<&str>) -> Result<(), &'static str> {
    if port == 0 {
        return Err("invalid bridge port");
    }
    let clean_token = match token {
        Some(raw) => {
            if raw.bytes().any(|b| b < 0x20 || b == 0x7F) {
                return Err("control byte in bridge token");
            }
            let trimmed = raw.trim();
            (!trimmed.is_empty()).then_some(trimmed)
        }
        None => None,
    };

    let mut req = Vec::with_capacity(192);
    req.extend_from_slice(b"POST /shihab/exit HTTP/1.1\r\nHost: 127.0.0.1:");
    req.extend_from_slice(port.to_string().as_bytes());
    req.extend_from_slice(b"\r\n");
    if let Some(tok) = clean_token {
        req.extend_from_slice(b"X-MHS-Bridge-Token: ");
        req.extend_from_slice(tok.as_bytes());
        req.extend_from_slice(b"\r\n");
    }
    req.extend_from_slice(b"Content-Length: 0\r\nConnection: close\r\n\r\n");

    let _wsa = WsaGuard::start()?;
    // SAFETY: Creates non-inheritable IPv4 TCP socket.
    let raw_sock = unsafe {
        WSASocketW(
            AF_INET as i32,
            SOCK_STREAM,
            IPPROTO_TCP,
            ptr::null(),
            0,
            WSA_FLAG_NO_HANDLE_INHERIT,
        )
    };
    if raw_sock == INVALID_SOCKET {
        return Err("WSASocketW failed");
    }
    let sock = OwnedSocket(raw_sock);

    let timeout_ms: u32 = 1500;
    let timeout_bytes = timeout_ms.to_ne_bytes();
    // SAFETY: `timeout_bytes` is a 4-byte `DWORD` timeout per WinSock `SO_SNDTIMEO`/`SO_RCVTIMEO`.
    unsafe {
        let _ = setsockopt(
            sock.0,
            SOL_SOCKET,
            SO_SNDTIMEO,
            timeout_bytes.as_ptr(),
            timeout_bytes.len() as i32,
        );
        let _ = setsockopt(
            sock.0,
            SOL_SOCKET,
            SO_RCVTIMEO,
            timeout_bytes.as_ptr(),
            timeout_bytes.len() as i32,
        );
    }

    let sa = SOCKADDR_IN {
        sin_family: AF_INET,
        sin_port: port.to_be(),
        sin_addr: IN_ADDR {
            S_un: IN_ADDR_0 {
                S_addr: u32::from_ne_bytes([127, 0, 0, 1]),
            },
        },
        sin_zero: [0; 8],
    };
    // SAFETY: `sa` matches `sizeof(SOCKADDR_IN)`.
    let conn_rc = unsafe {
        connect(
            sock.0,
            (&sa as *const SOCKADDR_IN).cast::<SOCKADDR>(),
            std::mem::size_of::<SOCKADDR_IN>() as i32,
        )
    };
    if conn_rc == SOCKET_ERROR {
        return Err("connect failed");
    }

    let mut sent_total = 0usize;
    while sent_total < req.len() {
        let rem = &req[sent_total..];
        let chunk = i32::try_from(rem.len()).unwrap_or(i32::MAX);
        // SAFETY: `rem` points to `chunk` readable bytes.
        let n = unsafe { send(sock.0, rem.as_ptr(), chunk, 0) };
        if n <= 0 {
            return Err("send failed");
        }
        sent_total += n as usize;
    }
    let mut drain = [0u8; 512];
    // SAFETY: `drain` has 512 writable bytes.
    let _ = unsafe { recv(sock.0, drain.as_mut_ptr(), drain.len() as i32, 0) };
    Ok(())
}

/// Top-level `Setup.exe` runner invoked by `main.rs`.
pub fn run_setup_entry(args: &[OsString]) -> i32 {
    let Ok(mut opts) = parse_setup_args(args) else {
        return 1;
    };

    if let Some(self_exe) = current_module_path()
        && let Some(stem) = self_exe.file_stem().and_then(|s| s.to_str())
        && stem
            .get(..9)
            .is_some_and(|p| p.eq_ignore_ascii_case("Uninstall"))
    {
        opts.uninstall_mode = true;
    }

    if opts.uninstall_mode {
        return run_uninstall_dispatch(&opts);
    }

    if opts.silent {
        return run_silent_install(&opts);
    }

    if opts.install_dir.is_none() {
        opts.install_dir = Some(default_install_dir());
    }
    crate::wizard_ui::run_setup_wizard(opts)
}

fn run_uninstall_dispatch(opts: &SetupOptions) -> i32 {
    let target_dir = resolve_uninstall_target_dir(opts);
    let Some(install_dir) = target_dir else {
        if !opts.silent {
            show_message_box(
                "MHS Uninstaller",
                "MHS Download Manager installation directory was not found.",
                MB_OK | MB_ICONINFORMATION,
            );
        }
        return 0;
    };

    if !is_safe_install_dir(&install_dir) {
        if !opts.silent {
            show_message_box(
                "MHS Uninstaller",
                "Refused unsafe uninstall directory.",
                MB_OK | MB_ICONERROR,
            );
        }
        return 1;
    }

    let uninstaller_exe = install_dir.join("Uninstall.exe");
    if uninstaller_exe.is_file() && !has_reparse_point_in_path(&uninstaller_exe) {
        let dir_str = install_dir.to_string_lossy();
        let mut fwd: Vec<&str> = vec![
            "--shihab-uninstall",
            "--shihab-install-dir",
            dir_str.as_ref(),
        ];
        if opts.silent {
            fwd.push("--shihab-silent");
        }
        if opts.no_registry {
            fwd.push("--shihab-no-registry");
        }
        if opts.elevated_worker {
            fwd.push("--shihab-elevated-worker");
        }
        let cmdline = build_windows_command_line(&fwd);
        return match run_child_and_wait(&uninstaller_exe, &cmdline, false) {
            Ok(0) => {
                if !install_dir.join("mdm.exe").exists()
                    && current_module_path().is_none_or(|self_exe| {
                        !wide_is_equal_or_under_ci(
                            &normalize_wide_no_trailing(&self_exe),
                            &normalize_wide_no_trailing(&install_dir),
                        )
                    })
                    && !has_reparse_point_in_path(&install_dir)
                {
                    let _ = delete_regular_file_no_follow(&uninstaller_exe);
                    let _ = remove_empty_dir_no_follow(&install_dir);
                }
                0
            }
            Ok(code) => code,
            Err(err) => {
                if !opts.silent && !opts.elevated_worker {
                    show_message_box(
                        "MHS Uninstaller",
                        &format!("Failed to start Uninstall.exe (Win32 error {err})."),
                        MB_OK | MB_ICONERROR,
                    );
                }
                i32::try_from(err).unwrap_or(1).max(1)
            }
        };
    }

    run_uninstall_fallback(&install_dir, opts)
}

fn collect_registered_install_locations(no_registry: bool) -> Vec<PathBuf> {
    if no_registry {
        return Vec::new();
    }
    let mut locs = Vec::new();
    for (hive, view) in [
        (RegHive::LocalMachine, RegView::Wow64_64),
        (RegHive::LocalMachine, RegView::Wow64_32),
        (RegHive::CurrentUser, RegView::Default),
    ] {
        if let Ok(Some(loc)) = read_uninstall_install_location(hive, view) {
            let clean = strip_verbatim_prefix(&loc);
            if is_safe_install_dir(&clean) {
                locs.push(clean);
            }
        }
    }
    locs
}

/// Checks whether `install_dir` is a verified MHS installation directory before fallback uninstall.
pub fn is_owned_uninstall_dir_with_locations(
    install_dir: &Path,
    registered_locations: &[PathBuf],
) -> bool {
    if !is_safe_install_dir(install_dir) || has_reparse_point_in_path(install_dir) {
        return false;
    }
    let mdm_exe = install_dir.join("mdm.exe");
    if mdm_exe.is_file() && !has_reparse_point_in_path(&mdm_exe) {
        return true;
    }
    registered_locations
        .iter()
        .any(|reg_loc| paths_eq_ci(install_dir, reg_loc))
}

/// Verifies directory ownership and deletes ONLY known MHS payload entries in `install_dir`
/// (never blindly removing unrelated user files), returning `Ok(true)` if `install_dir` is now gone.
pub fn validate_and_cleanup_uninstall_fallback_dir(
    install_dir: &Path,
    registered_locations: &[PathBuf],
    self_exe_skip: Option<&Path>,
) -> Result<bool, String> {
    let clean_dir = strip_verbatim_prefix(install_dir);
    if !is_owned_uninstall_dir_with_locations(&clean_dir, registered_locations) {
        return Err(format!(
            "Refused fallback uninstall: {} does not contain mdm.exe or match a registered InstallLocation.",
            clean_dir.display()
        ));
    }

    let self_norm = self_exe_skip.map(normalize_wide_no_trailing);
    for name in [
        "mdm.exe",
        "Uninstall.exe",
        "README.md",
        "LICENSE",
        INSTALL_MANIFEST_FILE_NAME,
        "shihab_native_host_launcher.cmd",
        "com.shihab.mehedi.idm.json",
        "com.shihab.mehedi.idm.firefox.json",
    ] {
        let candidate = clean_dir.join(name);
        if self_norm
            .as_deref()
            .is_some_and(|sn| wide_eq_ci(&normalize_wide_no_trailing(&candidate), sn))
        {
            continue;
        }
        let _ = delete_regular_file_no_follow(&candidate);
    }

    clean_stale_install_temp_and_old_files(&clean_dir);

    let ext_dir = clean_dir.join("extension");
    if ext_dir.exists() {
        let _ = safe_delete_dir_no_follow(&ext_dir);
    }

    Ok(remove_empty_dir_no_follow(&clean_dir))
}

fn remove_uninstall_shortcuts(install_dir: &Path, machine_scope_only: bool) {
    let install_norm = normalize_wide_no_trailing(install_dir);
    let mut updated_files: Vec<PathBuf> = Vec::new();
    let mut updated_dirs: Vec<PathBuf> = Vec::new();

    let desktop_fids: &[&GUID] = if machine_scope_only {
        &[&FOLDERID_PublicDesktop]
    } else {
        &[&FOLDERID_Desktop]
    };
    for fid in desktop_fids {
        if let Some(dir_w) = known_folder_wide(fid) {
            let desktop_dir = wide_to_pathbuf(&dir_w);
            let lnk = desktop_dir.join("MHS Download Manager.lnk");
            if remove_shortcut_if_targeting_install_dir(&lnk, &install_norm) {
                updated_files.push(lnk);
                updated_dirs.push(desktop_dir);
            }
        }
    }
    if !machine_scope_only && let Some(profile_w) = known_folder_wide(&FOLDERID_Profile) {
        let od_dir = wide_to_pathbuf(&join_wide_no_null(&profile_w, r"OneDrive\Desktop"));
        let lnk = od_dir.join("MHS Download Manager.lnk");
        if remove_shortcut_if_targeting_install_dir(&lnk, &install_norm) {
            updated_files.push(lnk);
            updated_dirs.push(od_dir);
        }
    }

    let start_fids: &[&GUID] = if machine_scope_only {
        &[&FOLDERID_CommonPrograms]
    } else {
        &[&FOLDERID_Programs]
    };
    for fid in start_fids {
        let Some(root_w) = known_folder_wide(fid) else {
            continue;
        };
        let folder = wide_to_pathbuf(&join_wide_no_null(&root_w, PRODUCT_NAME));
        if !folder.exists() || has_reparse_point_in_path(&folder) {
            continue;
        }
        if let Ok(entries) = fs::read_dir(&folder) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
                    && remove_shortcut_if_targeting_install_dir(&p, &install_norm)
                {
                    updated_files.push(p);
                }
            }
        }
        if remove_empty_dir_no_follow(&folder) {
            updated_dirs.push(folder);
        }
    }

    let file_refs: Vec<&Path> = updated_files.iter().map(PathBuf::as_path).collect();
    let dir_refs: Vec<&Path> = updated_dirs.iter().map(PathBuf::as_path).collect();
    notify_shell_icon_cache(&file_refs, &dir_refs);
}

fn cleanup_unelevated_uninstall_fallback_user_state(install_dir: &Path, no_registry: bool) {
    if is_process_elevated() || no_registry {
        return;
    }
    remove_uninstall_shortcuts(install_dir, false);
    let _ = remove_native_host_keys(&CHROMIUM_NATIVE_HOST_KEYS, false);
    let _ = remove_native_host_keys(&GECKO_NATIVE_HOST_KEYS, false);
    let _ = unregister_magnet_and_torrent(RegHive::CurrentUser);
    let _ = remove_run_startup_entry();
    let _ = remove_uninstall_entry(false);

    if let Some(ref dd) = get_app_data_dir()
        && !has_reparse_point_in_path(dd)
    {
        for artifact in [
            "shihab_native_host_launcher.cmd",
            "com.shihab.mehedi.idm.json",
            "com.shihab.mehedi.idm.firefox.json",
        ] {
            let _ = delete_regular_file_no_follow(&dd.join(artifact));
        }
    }
}

fn remove_shortcut_if_targeting_install_dir(lnk_path: &Path, install_norm: &[u16]) -> bool {
    if !lnk_path.exists() || has_reparse_point_in_path(lnk_path) {
        return false;
    }
    let Ok(Some(target)) = try_get_shortcut_target_path(lnk_path) else {
        return false;
    };
    let target_norm = normalize_wide_no_trailing(&target);
    if wide_is_equal_or_under_ci(&target_norm, install_norm) {
        return delete_regular_file_no_follow(lnk_path);
    }
    false
}

fn needs_elevation_for_uninstall(install_dir: &Path, no_registry: bool) -> bool {
    if is_process_elevated() {
        return false;
    }
    if !can_write_directory_or_parent(install_dir) {
        return true;
    }
    if !no_registry {
        if is_per_machine_location(install_dir) {
            return true;
        }
        if read_uninstall_install_location(RegHive::LocalMachine, RegView::Wow64_64)
            .ok()
            .flatten()
            .is_some()
            || read_uninstall_install_location(RegHive::LocalMachine, RegView::Wow64_32)
                .ok()
                .flatten()
                .is_some()
        {
            return true;
        }
    }
    false
}

fn run_uninstall_fallback(install_dir: &Path, opts: &SetupOptions) -> i32 {
    if !install_dir.exists() {
        if !opts.silent && !opts.elevated_worker {
            show_message_box(
                "MHS Uninstaller",
                "MHS Download Manager installation directory was not found.",
                MB_OK | MB_ICONINFORMATION,
            );
        }
        return 0;
    }

    let reg_locs = collect_registered_install_locations(opts.no_registry);
    if !is_owned_uninstall_dir_with_locations(install_dir, &reg_locs) {
        if !opts.silent && !opts.elevated_worker {
            show_message_box(
                "MHS Uninstaller",
                "Refused uninstall: target directory does not appear to contain MHS Download Manager.",
                MB_OK | MB_ICONERROR,
            );
        }
        return 1;
    }

    if !opts.silent && !opts.elevated_worker {
        let msg = format!(
            "Are you sure you want to uninstall MHS Download Manager from:\n\n{}\n\n(Your downloaded files in your Downloads folders will NOT be deleted.)",
            install_dir.display()
        );
        if show_message_box(
            "Uninstall — MHS Download Manager",
            &msg,
            MB_YESNO | MB_ICONQUESTION,
        ) != IDYES
        {
            return ERROR_INSTALL_USEREXIT;
        }
    }

    if !opts.elevated_worker && needs_elevation_for_uninstall(install_dir, opts.no_registry) {
        let Some(self_exe) = current_module_path() else {
            return 1;
        };
        // Stop running per-user mdm.exe before elevation so elevated worker never reads `%LOCALAPPDATA%`.
        let user_data_dir = get_app_data_dir();
        let bridge_port = resolve_configured_bridge_port(user_data_dir.as_deref());
        stop_running_mdm(
            install_dir,
            user_data_dir.as_deref(),
            bridge_port,
            &mut |_, _| {},
        );

        let Ok(self_pin) = open_pinned_read_only_no_inherit(&self_exe) else {
            return 1;
        };
        let dir_str = install_dir.to_string_lossy();
        let mut worker_args: Vec<&str> = vec![
            "--shihab-elevated-worker",
            "--shihab-uninstall",
            "--shihab-silent",
            "--shihab-install-dir",
            dir_str.as_ref(),
        ];
        if opts.no_registry {
            worker_args.push("--shihab-no-registry");
        }
        let cmdline = build_windows_command_line(&worker_args);
        let child_res = run_child_and_wait(&self_exe, &cmdline, true);
        drop(self_pin);
        return match child_res {
            Ok(0) => {
                cleanup_unelevated_uninstall_fallback_user_state(install_dir, opts.no_registry);
                if !opts.silent {
                    show_message_box(
                        "Uninstall Complete",
                        "MHS Download Manager has been uninstalled cleanly.",
                        MB_OK | MB_ICONINFORMATION,
                    );
                }
                0
            }
            Ok(code) => code,
            Err(err) if err == ERROR_CANCELLED => {
                if !opts.silent {
                    show_message_box(
                        "MHS Uninstaller",
                        "Uninstall was canceled because Administrator permission was declined.",
                        MB_OK | MB_ICONINFORMATION,
                    );
                }
                ERROR_CANCELLED as i32
            }
            Err(err) => {
                if !opts.silent {
                    show_message_box(
                        "MHS Uninstaller",
                        &format!("Failed to launch elevated uninstaller (Win32 error {err})."),
                        MB_OK | MB_ICONERROR,
                    );
                }
                i32::try_from(err).unwrap_or(1).max(1)
            }
        };
    }

    let _installer_mutex = acquire_installer_mutex().ok().flatten();
    let elevated = is_process_elevated();
    let data_dir = (!elevated).then(get_app_data_dir).flatten();
    let bridge_port = resolve_configured_bridge_port(data_dir.as_deref());
    stop_running_mdm(
        install_dir,
        data_dir.as_deref(),
        bridge_port,
        &mut |_, _| {},
    );
    if !opts.no_registry {
        if elevated {
            // Machine-scope cleanup only while running elevated (never touch user profile folders or HKCU).
            remove_uninstall_shortcuts(install_dir, true);
            for &key in CHROMIUM_NATIVE_HOST_KEYS
                .iter()
                .chain(GECKO_NATIVE_HOST_KEYS.iter())
            {
                let _ = reg_delete_tree(RegHive::LocalMachine, RegView::Wow64_64, key);
                let _ = reg_delete_tree(RegHive::LocalMachine, RegView::Wow64_32, key);
            }
            let _ = unregister_magnet_and_torrent(RegHive::LocalMachine);
            let _ = reg_delete_tree(RegHive::LocalMachine, RegView::Wow64_64, UNINSTALL_REG_KEY);
            let _ = reg_delete_tree(RegHive::LocalMachine, RegView::Wow64_32, UNINSTALL_REG_KEY);
        } else {
            cleanup_unelevated_uninstall_fallback_user_state(install_dir, false);
        }
    }

    let self_exe = current_module_path();
    let _ =
        validate_and_cleanup_uninstall_fallback_dir(install_dir, &reg_locs, self_exe.as_deref());

    if !opts.silent && !opts.elevated_worker {
        show_message_box(
            "Uninstall Complete",
            "MHS Download Manager has been uninstalled cleanly.",
            MB_OK | MB_ICONINFORMATION,
        );
    }
    0
}

fn resolve_uninstall_target_dir(opts: &SetupOptions) -> Option<PathBuf> {
    if let Some(ref explicit) = opts.install_dir {
        return Some(strip_verbatim_prefix(explicit));
    }
    if let Some(self_exe) = current_module_path()
        && let Some(parent) = self_exe.parent()
        && parent.join("mdm.exe").is_file()
    {
        return Some(strip_verbatim_prefix(parent));
    }
    if !opts.no_registry {
        for (hive, view) in [
            (RegHive::LocalMachine, RegView::Wow64_64),
            (RegHive::LocalMachine, RegView::Wow64_32),
            (RegHive::CurrentUser, RegView::Default),
        ] {
            if let Ok(Some(loc)) = read_uninstall_install_location(hive, view) {
                let clean = strip_verbatim_prefix(&loc);
                if is_safe_install_dir(&clean) {
                    return Some(clean);
                }
            }
        }
    }
    None
}

fn run_silent_install(opts: &SetupOptions) -> i32 {
    let install_dir = opts.install_dir.clone().unwrap_or_else(default_install_dir);
    let clean_dir = strip_verbatim_prefix(&install_dir);
    if !is_safe_install_dir(&clean_dir) {
        log_silent_error("Refused unsafe installation directory.");
        return 1;
    }

    if !opts.elevated_worker && needs_elevation_for_install(&clean_dir, opts.no_registry) {
        let Some(self_exe) = current_module_path() else {
            return 1;
        };
        let Ok(self_pin) = open_pinned_read_only_no_inherit(&self_exe) else {
            log_silent_error("Refused unpinned Setup.exe before UAC elevation.");
            return 1;
        };
        let worker_cmd = build_elevated_worker_cmdline(&clean_dir, opts);
        let child_res = run_child_and_wait(&self_exe, &worker_cmd, true);
        drop(self_pin);
        match child_res {
            Ok(0) | Ok(2) => {
                if !opts.no_registry {
                    let _ = apply_unelevated_post_machine_install_cleanup(&clean_dir, opts);
                } else if !is_process_elevated()
                    && let Some(ref dd) = get_app_data_dir()
                {
                    let _ = cleanup_stale_update_staging_dirs(
                        dd,
                        opts.cleanup_stage_dir.as_deref(),
                        Some(&self_exe),
                    );
                }
            }
            Ok(code) => {
                log_silent_error(&format!(
                    "Elevated installation worker exited with code {code}."
                ));
                return code;
            }
            Err(err) => {
                if err == ERROR_CANCELLED && opts.relaunch && opts.update_mode {
                    let existing_exe = clean_dir.join("mdm.exe");
                    if existing_exe.is_file() && !has_reparse_point_in_path(&existing_exe) {
                        let _ = spawn_detached_shell_execute(&existing_exe, "", false);
                    }
                }
                log_silent_error(&format!(
                    "Failed launching elevated installation worker (Win32 error {err})."
                ));
                return i32::try_from(err).unwrap_or(1).max(1);
            }
        }
    } else {
        let _installer_mutex = acquire_installer_mutex().ok().flatten();
        let payload = match read_embedded_payload_zip() {
            Ok(bytes) => bytes,
            Err(err) => {
                log_silent_error(&err);
                return 1;
            }
        };
        match install_from_payload_zip_reader(
            Cursor::new(payload),
            &clean_dir,
            opts,
            &mut |_, _| {},
        ) {
            Ok(outcome) => {
                if opts.elevated_worker && outcome.migrated_from_legacy {
                    return 2;
                }
            }
            Err(err) => {
                log_silent_error(&err);
                return 1;
            }
        }
    }

    if opts.relaunch && !opts.elevated_worker {
        relaunch_installed_mdm(&clean_dir, opts.updated_from.as_deref());
    }
    0
}

pub(crate) fn relaunch_installed_mdm(install_dir: &Path, updated_from: Option<&str>) {
    let exe = install_dir.join("mdm.exe");
    if !exe.is_file() || has_reparse_point_in_path(&exe) {
        return;
    }
    let relaunch_args = match updated_from.map(str::trim).filter(|v| !v.is_empty()) {
        Some(ver) => build_windows_command_line(&["--shihab-updated-from", ver]),
        None => String::new(),
    };
    let _ = spawn_detached_shell_execute(&exe, &relaunch_args, false);
}

pub(crate) fn build_elevated_worker_cmdline(install_dir: &Path, opts: &SetupOptions) -> String {
    let dir_str = install_dir.to_string_lossy();
    let mut args: Vec<String> = vec![
        "--shihab-elevated-worker".to_string(),
        "--shihab-silent".to_string(),
        "--shihab-install-dir".to_string(),
        dir_str.into_owned(),
    ];
    if opts.no_registry {
        args.push("--shihab-no-registry".to_string());
    }
    if !opts.desktop_shortcut {
        args.push("--mehedi-no-desktop-shortcut".to_string());
    }
    if !opts.start_menu {
        args.push("--mehedi-no-start-menu".to_string());
    }
    if !opts.startup {
        args.push("--mehedi-no-startup".to_string());
    }
    if !opts.browser_host {
        args.push("--mehedi-no-browser-host".to_string());
    }
    if !opts.torrent_assoc {
        args.push("--mehedi-no-torrent-assoc".to_string());
    }
    if opts.update_mode {
        args.push("--shihab-update-mode".to_string());
    }
    if let Some(pid) = opts.wait_pid {
        args.push("--shihab-wait-pid".to_string());
        args.push(pid.to_string());
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    build_windows_command_line(&refs)
}

pub(crate) fn needs_elevation_for_install(install_dir: &Path, no_registry: bool) -> bool {
    if is_process_elevated() {
        return false;
    }
    if !can_write_directory_or_parent(install_dir) {
        return true;
    }
    if !no_registry && is_per_machine_location(install_dir) {
        return true;
    }
    false
}

pub(crate) fn run_child_and_wait(exe: &Path, args: &str, runas: bool) -> Result<i32, u32> {
    // Keep the target executable pinned read-only (`FILE_SHARE_READ`, non-inheritable) across
    // UAC elevation consent so an unprivileged process cannot swap the binary (`SEC-10` / AUD-P2-02).
    let exe_pin = if runas {
        Some(
            open_pinned_read_only_no_inherit(exe).map_err(|err| match err {
                mhs_win32::Win32Error::Win32 { code, .. } if code != 0 => code,
                _ => 5u32,
            })?,
        )
    } else {
        None
    };

    let Ok(exe_w) = to_wide_null(exe.as_os_str()) else {
        return Err(1);
    };
    let Ok(args_w) = to_wide_null(OsStr::new(args)) else {
        return Err(1);
    };
    let verb_w = runas.then(|| str_to_wide_null_ascii("runas"));
    let work_dir_w = exe
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .and_then(|p| to_wide_null(p.as_os_str()).ok());

    // SAFETY: `SHELLEXECUTEINFOW` is POD zero-initialized with `cbSize` set.
    let mut sei: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    sei.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    sei.fMask = SEE_MASK_NOASYNC | SEE_MASK_NOCLOSEPROCESS;
    sei.lpVerb = verb_w.as_ref().map_or(ptr::null(), |v| v.as_ptr());
    sei.lpFile = exe_w.as_ptr();
    sei.lpParameters = args_w.as_ptr();
    sei.lpDirectory = work_dir_w.as_ref().map_or(ptr::null(), |v| v.as_ptr());
    sei.nShow = SW_SHOWNORMAL;

    // SAFETY: Wide buffers and optional read-only pin handle remain valid across `ShellExecuteExW`.
    let ok = unsafe { ShellExecuteExW(&mut sei) };
    drop(exe_pin);
    if ok == 0 {
        // SAFETY: Captures immediate Win32 error.
        let err = unsafe { GetLastError() };
        return Err(if err != 0 { err } else { 1 });
    }
    if sei.hProcess.is_null() {
        return Ok(0);
    }
    let proc_guard = OwnedWin32Handle(sei.hProcess);
    // SAFETY: `proc_guard.0` is an open child process handle.
    unsafe {
        let _ = WaitForSingleObject(proc_guard.0, INFINITE);
    }
    let mut exit_code = 0u32;
    // SAFETY: Reads exit status of child process.
    if unsafe { GetExitCodeProcess(proc_guard.0, &mut exit_code) } != 0
        && exit_code != STILL_ACTIVE_CODE
    {
        return Ok(exit_code as i32);
    }
    Ok(0)
}

fn log_silent_error(msg: &str) {
    // Never write into user-writable `%LOCALAPPDATA%` while running elevated as admin (AUD-P2-06).
    if is_process_elevated() {
        return;
    }
    let Some(dd) = get_app_data_dir() else {
        return;
    };
    let crashes = dd.join("crashes");
    if has_reparse_point_in_path(&crashes) {
        return;
    }
    if fs::create_dir_all(&crashes).is_ok() {
        let err_file = crashes.join("update_error.log");
        if !has_reparse_point_in_path(&err_file) {
            let _ = fs::write(&err_file, format!("{msg}\r\n"));
        }
    }
}

pub(crate) fn current_module_path() -> Option<PathBuf> {
    let mut buf = vec![0u16; 1024];
    // SAFETY: `hModule = null` queries current executable path into `buf`.
    let len = unsafe { GetModuleFileNameW(ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 || (len as usize) >= buf.len() {
        return None;
    }
    Some(wide_to_pathbuf(&buf[..len as usize]))
}

pub(crate) fn is_process_elevated() -> bool {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: Queries current process token for `TokenElevation`.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } != 0 {
        let _guard = OwnedWin32Handle(token);
        let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut ret_len = 0u32;
        // SAFETY: `elev` matches `TOKEN_ELEVATION` size.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenElevation,
                (&mut elev as *mut TOKEN_ELEVATION).cast(),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut ret_len,
            )
        };
        if ok != 0 {
            return elev.TokenIsElevated != 0;
        }
    }
    // SAFETY: Standard Shell admin check fallback.
    unsafe { IsUserAnAdmin() != 0 }
}

fn is_per_machine_location(install_dir: &Path) -> bool {
    let dir_w = normalize_wide_no_trailing(install_dir);
    for var in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
        if let Some(pf) = env_var_wide_norm(var)
            && wide_is_equal_or_under_ci(&dir_w, &pf)
        {
            return true;
        }
    }
    if let Some(profile_w) = known_folder_wide(&FOLDERID_Profile) {
        let in_profile = wide_is_equal_or_under_ci(&dir_w, &profile_w);
        let in_temp =
            env_var_wide_norm("TEMP").is_some_and(|t| wide_is_equal_or_under_ci(&dir_w, &t));
        if !in_profile && !in_temp {
            return true;
        }
    }
    false
}

fn can_write_directory_or_parent(dir: &Path) -> bool {
    if has_reparse_point_in_path(dir) {
        return false;
    }
    let mut probe_dir = strip_verbatim_prefix(dir);
    while !probe_dir.is_dir() {
        let Some(parent) = probe_dir.parent() else {
            return false;
        };
        if parent == probe_dir {
            return false;
        }
        probe_dir = parent.to_path_buf();
    }
    let dir_w: Vec<u16> = probe_dir.as_os_str().encode_wide().collect();
    let mut probe = join_wide_no_null(&dir_w, ".shihab_write_probe.tmp");
    probe.push(0);
    // SAFETY: `probe` is NUL-terminated UTF-16; `FILE_FLAG_DELETE_ON_CLOSE` removes probe on close.
    let h = unsafe {
        CreateFileW(
            probe.as_ptr(),
            GENERIC_WRITE,
            0,
            ptr::null(),
            CREATE_ALWAYS,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_DELETE_ON_CLOSE,
            ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE || h.is_null() {
        return false;
    }
    // SAFETY: `h` is an open file handle.
    unsafe {
        CloseHandle(h);
    }
    true
}

/// Reads up to `max_bytes` from a non-reparse regular file, returning `None` if the file exceeds `max_bytes` or cannot be read.
pub fn read_pinned_bounded_bytes(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    let file = open_pinned_read_only_no_inherit(path).ok()?;
    let h = file.as_raw_handle() as HANDLE;
    let cap_limit = max_bytes.saturating_add(1);
    let mut buf = Vec::with_capacity(256);
    let mut chunk = [0u8; 4096];
    while buf.len() < cap_limit {
        let want = u32::try_from(chunk.len().min(cap_limit - buf.len())).unwrap_or(4096);
        let mut read_n = 0u32;
        // SAFETY: `h` is a synchronous pinned file handle and `chunk` is writable.
        let ok = unsafe { ReadFile(h, chunk.as_mut_ptr(), want, &mut read_n, ptr::null_mut()) };
        if ok == 0 {
            return None;
        }
        if read_n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..read_n as usize]);
    }
    if buf.len() > max_bytes {
        return None;
    }
    Some(buf)
}

fn read_bridge_token(data_dir: Option<&Path>) -> Option<String> {
    let dd = data_dir?;
    let tok_path = dd.join("bridge.token");
    let bytes = read_pinned_bounded_bytes(&tok_path, 4096)?;
    let text = String::from_utf8(bytes).ok()?;
    let clean = text.trim_start_matches('\u{FEFF}').trim();
    if clean.is_empty() || clean.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return None;
    }
    Some(clean.to_string())
}

fn resolve_configured_bridge_port(data_dir: Option<&Path>) -> u16 {
    let Some(dd) = data_dir else {
        return DEFAULT_BRIDGE_PORT;
    };
    let cfg_path = dd.join("shihab_config.json");
    let Some(raw) = read_pinned_bounded_bytes(&cfg_path, 262_144) else {
        return DEFAULT_BRIDGE_PORT;
    };
    let needle = br#""MehediLocalBridgePort""#;
    let Some(pos) = raw.windows(needle.len()).position(|w| w == needle) else {
        return DEFAULT_BRIDGE_PORT;
    };
    let mut rest = &raw[pos + needle.len()..];
    let Some(colon) = rest.iter().position(|&b| b == b':') else {
        return DEFAULT_BRIDGE_PORT;
    };
    rest = &rest[colon + 1..];
    while rest.first().is_some_and(|b| b.is_ascii_whitespace()) {
        rest = &rest[1..];
    }
    let mut port: u32 = 0;
    let mut has_digit = false;
    for &b in rest {
        if !b.is_ascii_digit() {
            break;
        }
        has_digit = true;
        port = port.saturating_mul(10).saturating_add((b - b'0') as u32);
        if port > 65535 {
            return DEFAULT_BRIDGE_PORT;
        }
    }
    if has_digit && (1024..=65535).contains(&port) {
        return port as u16;
    }
    DEFAULT_BRIDGE_PORT
}

fn get_app_data_dir() -> Option<PathBuf> {
    let base =
        known_folder_wide(&FOLDERID_LocalAppData).or_else(|| env_var_wide_norm("LOCALAPPDATA"))?;
    Some(wide_to_pathbuf(&join_wide_no_null(
        &base,
        APP_DATA_DIR_NAME,
    )))
}

fn delete_regular_file_no_follow(path: &Path) -> bool {
    if has_reparse_point_in_path(path) {
        return false;
    }
    let Ok(w) = to_wide_null(path.as_os_str()) else {
        return false;
    };
    // SAFETY: `w` is NUL-terminated UTF-16.
    let attrs = unsafe { GetFileAttributesW(w.as_ptr()) };
    if attrs == INVALID_FILE_ATTRIBUTES
        || (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        || (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0
    {
        return false;
    }
    if (attrs & FILE_ATTRIBUTE_READONLY) != 0 {
        // SAFETY: Clears read-only bit before deleting regular file.
        let _ = unsafe { SetFileAttributesW(w.as_ptr(), attrs & !FILE_ATTRIBUTE_READONLY) };
    }
    // SAFETY: `w` refers to a verified regular non-reparse file.
    unsafe { DeleteFileW(w.as_ptr()) != 0 }
}

fn remove_empty_dir_no_follow(dir: &Path) -> bool {
    if has_reparse_point_in_path(dir) || !dir.is_dir() {
        return false;
    }
    let is_empty = fs::read_dir(dir)
        .ok()
        .is_some_and(|mut it| it.next().is_none());
    if !is_empty {
        return false;
    }
    let Ok(w) = to_wide_null(dir.as_os_str()) else {
        return false;
    };
    // SAFETY: `dir` is verified non-reparse and empty before removing.
    unsafe { RemoveDirectoryW(w.as_ptr()) != 0 }
}

struct OwnedWin32Handle(HANDLE);

impl Drop for OwnedWin32Handle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `self.0` is an owned Win32 kernel handle.
            unsafe {
                CloseHandle(self.0);
            }
            self.0 = ptr::null_mut();
        }
    }
}

fn open_process_handle(pid: u32, access: u32) -> Option<OwnedWin32Handle> {
    if pid == 0 {
        return None;
    }
    // SAFETY: Opens `pid` with requested minimal access and non-inheritable handle.
    let raw = unsafe { OpenProcess(access, 0, pid) };
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        None
    } else {
        Some(OwnedWin32Handle(raw))
    }
}

fn query_handle_image_path(handle: HANDLE) -> Option<PathBuf> {
    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: `handle` has `PROCESS_QUERY_LIMITED_INFORMATION` and `buf` is writable.
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) };
    if ok == 0 {
        return None;
    }
    let used = (len as usize).min(buf.len());
    Some(wide_to_pathbuf(&buf[..used]))
}

struct CoTaskMemWide(*mut u16);

impl Drop for CoTaskMemWide {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `SHGetKnownFolderPath`.
            unsafe {
                CoTaskMemFree(self.0.cast());
            }
            self.0 = ptr::null_mut();
        }
    }
}

fn known_folder_wide(folder_id: &GUID) -> Option<Vec<u16>> {
    let mut raw_ptr: *mut u16 = ptr::null_mut();
    // SAFETY: `folder_id` is a static KNOWNFOLDERID; freed via `CoTaskMemFree`.
    let hr = unsafe { SHGetKnownFolderPath(folder_id, 0, ptr::null_mut(), &mut raw_ptr) };
    if hr < 0 || raw_ptr.is_null() {
        return None;
    }
    let _guard = CoTaskMemWide(raw_ptr);
    let mut len = 0usize;
    // SAFETY: `SHGetKnownFolderPath` guarantees NUL termination.
    unsafe {
        while *raw_ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(raw_ptr, len);
        let mut out = slice.to_vec();
        strip_trailing_seps_in_place(&mut out);
        Some(out)
    }
}

fn ascii_starts_with_ci(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix)
}

fn strip_trailing_seps_in_place(units: &mut Vec<u16>) {
    for u in units.iter_mut() {
        if *u == b'/' as u16 {
            *u = b'\\' as u16;
        }
    }
    while units.len() > 3 && units.last().copied() == Some(b'\\' as u16) {
        units.pop();
    }
}

fn normalize_wide_no_trailing(path: &Path) -> Vec<u16> {
    let stripped = strip_verbatim_prefix(path);
    let expanded = get_long_path_no_verbatim(&stripped).unwrap_or(stripped);
    let mut units: Vec<u16> = expanded.as_os_str().encode_wide().collect();
    strip_trailing_seps_in_place(&mut units);
    units
}

fn wide_ascii_lower(u: u16) -> u16 {
    if (b'A' as u16..=b'Z' as u16).contains(&u) {
        u + 32
    } else {
        u
    }
}

fn wide_eq_ci(a: &[u16], b: &[u16]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(&x, &y)| wide_ascii_lower(x) == wide_ascii_lower(y))
}

fn wide_is_equal_or_under_ci(candidate: &[u16], parent: &[u16]) -> bool {
    let mut plen = parent.len();
    while plen > 3 && parent[plen - 1] == b'\\' as u16 {
        plen -= 1;
    }
    let mut clen = candidate.len();
    while clen > 3 && candidate[clen - 1] == b'\\' as u16 {
        clen -= 1;
    }
    if clen < plen || !wide_eq_ci(&candidate[..plen], &parent[..plen]) {
        return false;
    }
    clen == plen || candidate[plen] == b'\\' as u16 || parent[plen - 1] == b'\\' as u16
}

fn paths_eq_ci(a: &Path, b: &Path) -> bool {
    wide_eq_ci(
        &normalize_wide_no_trailing(a),
        &normalize_wide_no_trailing(b),
    )
}

fn has_local_drive_root_and_subdir(units: &[u16]) -> bool {
    if units.len() < 4 {
        return false;
    }
    let d = units[0];
    let is_alpha =
        (b'A' as u16..=b'Z' as u16).contains(&d) || (b'a' as u16..=b'z' as u16).contains(&d);
    if !is_alpha || units[1] != b':' as u16 || (units[2] != b'\\' as u16 && units[2] != b'/' as u16)
    {
        return false;
    }
    units[3..]
        .iter()
        .any(|&u| u != b'\\' as u16 && u != b'/' as u16)
}

fn env_var_wide_norm(name: &str) -> Option<Vec<u16>> {
    let val = std::env::var_os(name)?;
    if val.is_empty() {
        return None;
    }
    Some(normalize_wide_no_trailing(Path::new(&val)))
}

fn join_wide_no_null(base: &[u16], leaf_ascii: &str) -> Vec<u16> {
    let mut out = Vec::with_capacity(base.len() + leaf_ascii.len() + 2);
    out.extend_from_slice(base);
    if !out.is_empty() && out.last().copied() != Some(b'\\' as u16) {
        out.push(b'\\' as u16);
    }
    for b in leaf_ascii.bytes() {
        out.push(b as u16);
    }
    out
}

fn wide_to_pathbuf(units: &[u16]) -> PathBuf {
    PathBuf::from(OsString::from_wide(units))
}

fn to_wide_null(s: &OsStr) -> Result<Vec<u16>, &'static str> {
    if s.is_empty() {
        return Err("empty path");
    }
    let mut w: Vec<u16> = Vec::with_capacity(s.len() + 1);
    for u in s.encode_wide() {
        if u == 0 {
            return Err("interior NUL");
        }
        w.push(u);
    }
    w.push(0);
    Ok(w)
}

pub(crate) fn str_to_wide_null_ascii(s: &str) -> Vec<u16> {
    let mut w: Vec<u16> = s.encode_utf16().collect();
    w.push(0);
    w
}

pub(crate) fn show_message_box(title: &str, text: &str, style: u32) -> i32 {
    let title_w = str_to_wide_null_ascii(title);
    let text_w = str_to_wide_null_ascii(text);
    // SAFETY: Both buffers are NUL-terminated UTF-16.
    unsafe { MessageBoxW(ptr::null_mut(), text_w.as_ptr(), title_w.as_ptr(), style) }
}
