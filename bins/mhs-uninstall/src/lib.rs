use std::ffi::{OsStr, OsString, c_void};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::Duration;

use mhs_win32::{
    CHROMIUM_NATIVE_HOST_KEYS, GECKO_NATIVE_HOST_KEYS, RegHive, RegView, UNINSTALL_REG_KEY,
    acquire_installer_mutex, build_windows_command_line, get_long_path_no_verbatim,
    get_loopback_listener_pid, has_reparse_point_in_path, open_pinned_read_only_no_inherit,
    query_process_image_path, read_uninstall_install_location, reg_delete_tree,
    remove_native_host_keys, remove_run_startup_entry, remove_uninstall_entry,
    safe_delete_dir_no_follow, schedule_delete_on_reboot, strip_verbatim_prefix,
    unregister_magnet_and_torrent,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_CANCELLED, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, GENERIC_WRITE,
    GetLastError, HANDLE, INVALID_HANDLE_VALUE, RPC_E_CHANGED_MODE, WAIT_TIMEOUT,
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
use windows_sys::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx, CoTaskMemFree, CoUninitialize, STGM_READ,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, INFINITE, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, QueryFullProcessImageNameW,
    TerminateProcess, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{
    FOLDERID_CommonPrograms, FOLDERID_Desktop, FOLDERID_LocalAppData, FOLDERID_Profile,
    FOLDERID_Programs, FOLDERID_PublicDesktop, IsUserAnAdmin, SEE_MASK_NOASYNC,
    SEE_MASK_NOCLOSEPROCESS, SHCNE_ASSOCCHANGED, SHCNE_UPDATEDIR, SHCNE_UPDATEITEM, SHCNF_FLUSH,
    SHCNF_IDLIST, SHCNF_PATHW, SHChangeNotify, SHELLEXECUTEINFOW, SHGetKnownFolderPath,
    SLGP_RAWPATH, ShellExecuteExW, ShellLink,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IDYES, MB_DEFBUTTON2, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK, MB_YESNO,
    MessageBoxW, SW_SHOWNORMAL,
};
use windows_sys::core::{GUID, HRESULT};

const DEFAULT_BRIDGE_PORT: u16 = 45779;
const APP_DATA_DIR_NAME: &str = "ShihabMehediIDM";
const PRODUCT_NAME: &str = "MHS Download Manager";
const STILL_ACTIVE_CODE: u32 = 259;
const ERROR_INSTALL_USEREXIT: i32 = 1602;

/// Parsed CLI options for `Uninstall.exe`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UninstallOptions {
    pub silent: bool,
    pub remove_data: bool,
    pub elevated_worker: bool,
    pub install_dir: Option<PathBuf>,
    pub no_registry: bool,
}

/// Parses command-line arguments using case-insensitive flags matching v1.2.4 parity.
#[inline(never)]
pub fn parse_args(args: &[OsString]) -> Result<UninstallOptions, &'static str> {
    let mut opts = UninstallOptions::default();
    let mut i = 1usize;
    while i < args.len() {
        let s = args[i].to_string_lossy();
        if s.eq_ignore_ascii_case("--shihab-silent")
            || s.eq_ignore_ascii_case("/S")
            || s.eq_ignore_ascii_case("--silent")
            || s.eq_ignore_ascii_case("/silent")
            || s.eq_ignore_ascii_case("/verysilent")
            || s.eq_ignore_ascii_case("/quiet")
        {
            opts.silent = true;
        } else if s.eq_ignore_ascii_case("--shihab-remove-data") {
            opts.remove_data = true;
        } else if s.eq_ignore_ascii_case("--shihab-elevated-worker") {
            opts.elevated_worker = true;
        } else if s.eq_ignore_ascii_case("--shihab-no-registry") {
            opts.no_registry = true;
        } else if s.eq_ignore_ascii_case("--shihab-uninstall")
            || s.eq_ignore_ascii_case("/uninstall")
        {
            // Dedicated uninstaller is always in uninstall mode.
        } else if s.eq_ignore_ascii_case("--shihab-install-dir") || s.eq_ignore_ascii_case("/D") {
            if i + 1 >= args.len() {
                return Err("missing directory path after install-dir flag");
            }
            i += 1;
            if args[i].to_string_lossy().trim().is_empty() {
                return Err("empty directory path after install-dir flag");
            }
            opts.install_dir = Some(PathBuf::from(&args[i]));
        }
        i += 1;
    }
    Ok(opts)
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

#[inline(never)]
fn env_var_wide_norm(name: &str) -> Option<Vec<u16>> {
    let val = std::env::var_os(name)?;
    if val.is_empty() {
        return None;
    }
    Some(normalize_wide_no_trailing(Path::new(&val)))
}

fn normalize_wide_slice(units: &[u16]) -> Vec<u16> {
    use std::os::windows::ffi::OsStringExt;
    let path_buf = PathBuf::from(OsString::from_wide(units));
    normalize_wide_no_trailing(&path_buf)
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
    use std::os::windows::ffi::OsStringExt;
    PathBuf::from(OsString::from_wide(units))
}

/// Validates that `dir` is a dedicated, non-reparse, local drive installation folder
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
        // SAFETY: Paired 1:1 with successful `WSAStartup`.
        unsafe {
            WSACleanup();
        }
    }
}

struct OwnedSocket(SOCKET);

impl Drop for OwnedSocket {
    fn drop(&mut self) {
        if self.0 != INVALID_SOCKET {
            // SAFETY: `self.0` is a live WinSock socket descriptor.
            unsafe {
                closesocket(self.0);
            }
            self.0 = INVALID_SOCKET;
        }
    }
}

/// Sends a raw HTTP `POST /shihab/exit` request to `127.0.0.1:<port>` via tiny WinSock TCP
/// with 1.5 s send/recv timeouts (zero `std::net` or `reqwest` bloat).
#[inline(never)]
pub fn send_graceful_exit_request(port: u16, token: Option<&str>) -> Result<(), &'static str> {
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
    push_u32_decimal_bytes(&mut req, port as u32);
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
    // SAFETY: `sa` is a valid `SOCKADDR_IN` matching `sizeof(SOCKADDR_IN)`.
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
        // SAFETY: `rem` points to `chunk` readable bytes for `send`.
        let n = unsafe { send(sock.0, rem.as_ptr(), chunk, 0) };
        if n <= 0 {
            return Err("send failed");
        }
        sent_total += n as usize;
    }

    let mut drain = [0u8; 512];
    // SAFETY: `drain` has 512 writable bytes for optional server reply drain.
    let _ = unsafe { recv(sock.0, drain.as_mut_ptr(), drain.len() as i32, 0) };
    Ok(())
}

fn push_u32_decimal_bytes(out: &mut Vec<u8>, mut val: u32) {
    if val == 0 {
        out.push(b'0');
        return;
    }
    let mut digits = [0u8; 10];
    let mut len = 0usize;
    while val > 0 {
        digits[len] = b'0' + (val % 10) as u8;
        val /= 10;
        len += 1;
    }
    while len > 0 {
        len -= 1;
        out.push(digits[len]);
    }
}

/// Result summary returned by [`cleanup_install_directory`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CleanupOutcome {
    pub skipped_self: bool,
    pub scheduled_reboot: bool,
    pub failures: usize,
}

fn is_regular_non_reparse_file(path: &Path) -> bool {
    if has_reparse_point_in_path(path) {
        return false;
    }
    let Ok(w) = to_wide_null(path.as_os_str()) else {
        return false;
    };
    // SAFETY: `w` is NUL-terminated UTF-16.
    let attrs = unsafe { GetFileAttributesW(w.as_ptr()) };
    attrs != INVALID_FILE_ATTRIBUTES
        && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) == 0
        && (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0
}

/// Verifies `install_dir` is safe (`is_safe_install_dir`) and authentically owned by MHS Download
/// Manager: either contains a non-reparse regular `mdm.exe` or matches a safe registered
/// `InstallLocation` entry (AUD-P2-06).
#[inline(never)]
pub fn is_owned_uninstall_dir_with_locations(
    install_dir: &Path,
    registered_locations: &[PathBuf],
) -> bool {
    if !is_safe_install_dir(install_dir) || has_reparse_point_in_path(install_dir) {
        return false;
    }
    let dir_w: Vec<u16> = install_dir.as_os_str().encode_wide().collect();
    let mdm_exe = wide_to_pathbuf(&join_wide_no_null(&dir_w, "mdm.exe"));
    if is_regular_non_reparse_file(&mdm_exe) {
        return true;
    }
    let target_norm = normalize_wide_no_trailing(install_dir);
    registered_locations.iter().any(|loc| {
        is_safe_install_dir(loc) && wide_eq_ci(&normalize_wide_no_trailing(loc), &target_norm)
    })
}

#[inline(never)]
fn collect_registered_install_locations(no_registry: bool) -> Vec<PathBuf> {
    if no_registry {
        return Vec::new();
    }
    let mut out = Vec::new();
    let hives: &[(RegHive, RegView)] = if is_process_elevated() {
        // When elevated, never trust unprivileged HKCU InstallLocation entries.
        &[
            (RegHive::LocalMachine, RegView::Wow64_64),
            (RegHive::LocalMachine, RegView::Wow64_32),
        ]
    } else {
        &[
            (RegHive::LocalMachine, RegView::Wow64_64),
            (RegHive::LocalMachine, RegView::Wow64_32),
            (RegHive::CurrentUser, RegView::Default),
        ]
    };
    for &(hive, view) in hives {
        if let Ok(Some(loc)) = read_uninstall_install_location(hive, view) {
            let stripped = strip_verbatim_prefix(&loc);
            if is_safe_install_dir(&stripped) {
                out.push(stripped);
            }
        }
    }
    out
}

/// Returns `true` only when `path` is a non-reparse path strictly inside a machine-owned Program
/// Files root and outside user-writable profile/temp folders, preventing an elevated uninstaller
/// from scheduling `MOVEFILE_DELAY_UNTIL_REBOOT` (which executes as `NT AUTHORITY\SYSTEM`) on
/// attacker-writable paths (AUD-P2-06).
#[inline(never)]
pub fn is_safe_for_elevated_reboot_delete(path: &Path) -> bool {
    if path.as_os_str().is_empty()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        || has_reparse_point_in_path(path)
    {
        return false;
    }
    let stripped = strip_verbatim_prefix(path);
    let Ok(expanded) = get_long_path_no_verbatim(&stripped) else {
        return false;
    };
    let mut norm: Vec<u16> = expanded.as_os_str().encode_wide().collect();
    strip_trailing_seps_in_place(&mut norm);
    if !has_local_drive_root_and_subdir(&norm) {
        return false;
    }
    for var in [
        "USERPROFILE",
        "LOCALAPPDATA",
        "APPDATA",
        "TEMP",
        "TMP",
        "PUBLIC",
    ] {
        if let Some(user_root) = env_var_wide_norm(var)
            && wide_is_equal_or_under_ci(&norm, &user_root)
        {
            return false;
        }
    }
    for fid in [&FOLDERID_Profile, &FOLDERID_LocalAppData] {
        if let Some(user_root) = known_folder_wide(fid)
            && wide_is_equal_or_under_ci(&norm, &user_root)
        {
            return false;
        }
    }
    for var in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
        if let Some(pf) = env_var_wide_norm(var)
            && norm.len() > pf.len()
            && wide_is_equal_or_under_ci(&norm, &pf)
        {
            return true;
        }
    }
    false
}

fn schedule_delete_on_reboot_if_safe(path: &Path) -> bool {
    if is_process_elevated() && !is_safe_for_elevated_reboot_delete(path) {
        return false;
    }
    schedule_delete_on_reboot(path).is_ok()
}

fn ascii_starts_with_ci(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix)
}

fn ascii_ends_with_ci(s: &str, suffix: &str) -> bool {
    s.len() >= suffix.len() && s[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

pub fn is_allowlisted_mhs_root_entry(name: &str, is_dir: bool) -> bool {
    if is_dir {
        name.eq_ignore_ascii_case("extension") || ascii_starts_with_ci(name, ".shihab_stage_")
    } else {
        name.eq_ignore_ascii_case("mdm.exe")
            || name.eq_ignore_ascii_case("uninstall.exe")
            || name.eq_ignore_ascii_case("readme.md")
            || name.eq_ignore_ascii_case("license")
            || name.eq_ignore_ascii_case("install_manifest.json")
            || name.eq_ignore_ascii_case("shihab_native_host_launcher.cmd")
            || name.eq_ignore_ascii_case("com.shihab.mehedi.idm.json")
            || name.eq_ignore_ascii_case("com.shihab.mehedi.idm.firefox.json")
            || ascii_ends_with_ci(name, ".old")
            || (ascii_starts_with_ci(name, ".shihab_write_probe")
                && ascii_ends_with_ci(name, ".tmp"))
            || (ascii_ends_with_ci(name, ".tmp")
                && name
                    .as_bytes()
                    .windows(14)
                    .any(|w| w.eq_ignore_ascii_case(b".shihab_stage_")))
    }
}

/// Safely cleans allowlisted MHS payload files & subdirectories inside an owned `install_dir`
/// without following NTFS junctions or deleting unrelated user files.
///
/// When `self_exe_skip` lies inside `install_dir`, that executable is left untouched and scheduled
/// strictly before `install_dir` via `schedule_delete_on_reboot_if_safe`.
#[inline(never)]
pub fn cleanup_install_directory(
    install_dir: &Path,
    self_exe_skip: Option<&Path>,
) -> Result<CleanupOutcome, &'static str> {
    cleanup_install_directory_with_locations_and_scheduler(
        install_dir,
        &[],
        self_exe_skip,
        schedule_delete_on_reboot_if_safe,
    )
}

/// Allowlisted no-follow cleanup of `install_dir` accepting a reboot-scheduling closure for
/// deterministic testing (requires `mdm.exe` ownership marker in `install_dir`).
#[inline(never)]
pub fn cleanup_install_directory_with_scheduler<F>(
    install_dir: &Path,
    self_exe_skip: Option<&Path>,
    schedule_reboot: F,
) -> Result<CleanupOutcome, &'static str>
where
    F: FnMut(&Path) -> bool,
{
    cleanup_install_directory_with_locations_and_scheduler(
        install_dir,
        &[],
        self_exe_skip,
        schedule_reboot,
    )
}

/// Allowlisted no-follow cleanup of `install_dir` verified against `registered_locations`.
///
/// Refuses unowned directories, preserves non-MHS user files & folders, never traverses
/// `FILE_ATTRIBUTE_REPARSE_POINT`, deletes allowlisted files and empty subdirectories immediately,
/// schedules locked leaf files strictly before their parent directories, and schedules
/// `self_exe_skip` strictly before `install_dir` whenever skipped and no user files remain.
#[inline(never)]
pub fn cleanup_install_directory_with_locations_and_scheduler<F>(
    install_dir: &Path,
    registered_locations: &[PathBuf],
    self_exe_skip: Option<&Path>,
    mut schedule_reboot: F,
) -> Result<CleanupOutcome, &'static str>
where
    F: FnMut(&Path) -> bool,
{
    if !is_safe_install_dir(install_dir) {
        return Err("refused unsafe install directory");
    }

    let dir_wide = to_wide_null(install_dir.as_os_str())?;
    // SAFETY: `dir_wide` is NUL-terminated UTF-16.
    let attrs = unsafe { GetFileAttributesW(dir_wide.as_ptr()) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        // SAFETY: Reads error set by `GetFileAttributesW`.
        let err = unsafe { GetLastError() };
        if err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND {
            return Ok(CleanupOutcome::default());
        }
        return Err("GetFileAttributesW failed");
    }
    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0 {
        return Err("refused non-directory or reparse install directory");
    }
    if !is_owned_uninstall_dir_with_locations(install_dir, registered_locations) {
        return Err("refused unowned install directory");
    }

    let entries = std::fs::read_dir(install_dir).map_err(|_| "read_dir failed")?;
    let self_norm = self_exe_skip.map(normalize_wide_no_trailing);

    let mut outcome = CleanupOutcome::default();
    let mut deferred_self: Option<PathBuf> = None;
    let mut all_children_deleted = true;
    let mut preserved_non_mhs = false;

    for entry_res in entries {
        let Ok(entry) = entry_res else {
            outcome.failures += 1;
            all_children_deleted = false;
            continue;
        };
        let child = entry.path();
        let is_self = self_norm
            .as_deref()
            .is_some_and(|sn| wide_eq_ci(&normalize_wide_no_trailing(&child), sn));
        if !is_self {
            let Ok(child_w) = to_wide_null(child.as_os_str()) else {
                preserved_non_mhs = true;
                all_children_deleted = false;
                continue;
            };
            // SAFETY: `child_w` is NUL-terminated UTF-16.
            let child_attrs = unsafe { GetFileAttributesW(child_w.as_ptr()) };
            if child_attrs == INVALID_FILE_ATTRIBUTES {
                continue;
            }
            let is_dir = (child_attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;
            let file_name = entry.file_name();
            let allowlisted = file_name
                .to_str()
                .is_some_and(|name| is_allowlisted_mhs_root_entry(name, is_dir));
            if !allowlisted {
                preserved_non_mhs = true;
                all_children_deleted = false;
                continue;
            }
        }
        if !delete_or_schedule_no_follow(
            &child,
            self_norm.as_deref(),
            &mut outcome,
            &mut deferred_self,
            &mut schedule_reboot,
        ) {
            all_children_deleted = false;
        }
    }

    if let Some(ref self_path) = deferred_self {
        if schedule_reboot(self_path) {
            outcome.scheduled_reboot = true;
        }
        if !preserved_non_mhs && schedule_reboot(install_dir) {
            outcome.scheduled_reboot = true;
        }
        return Ok(outcome);
    }

    if preserved_non_mhs {
        return Ok(outcome);
    }

    // SAFETY: `dir_wide` has been checked non-reparse and all removable children were processed.
    if !all_children_deleted || unsafe { RemoveDirectoryW(dir_wide.as_ptr()) } == 0 {
        if all_children_deleted {
            outcome.failures += 1;
        }
        if schedule_reboot(install_dir) {
            outcome.scheduled_reboot = true;
        }
    }

    Ok(outcome)
}

fn delete_or_schedule_no_follow<F>(
    path: &Path,
    self_norm: Option<&[u16]>,
    outcome: &mut CleanupOutcome,
    deferred_self: &mut Option<PathBuf>,
    schedule_reboot: &mut F,
) -> bool
where
    F: FnMut(&Path) -> bool,
{
    if self_norm.is_some_and(|sn| wide_eq_ci(&normalize_wide_no_trailing(path), sn)) {
        outcome.skipped_self = true;
        *deferred_self = Some(path.to_path_buf());
        return false;
    }

    let Ok(w) = to_wide_null(path.as_os_str()) else {
        outcome.failures += 1;
        return false;
    };
    // SAFETY: `w` is NUL-terminated UTF-16.
    let attrs = unsafe { GetFileAttributesW(w.as_ptr()) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        // SAFETY: Reads error set by `GetFileAttributesW`.
        let err = unsafe { GetLastError() };
        if err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND {
            return true;
        }
        outcome.failures += 1;
        return false;
    }

    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        // Never traverse junctions/symlinks: remove the link entry itself.
        let removed = if (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
            // SAFETY: `w` is a directory junction/symlink removed without traversing target.
            unsafe { RemoveDirectoryW(w.as_ptr()) != 0 }
        } else {
            // SAFETY: `w` is a file symlink removed without traversing target.
            unsafe { DeleteFileW(w.as_ptr()) != 0 }
        };
        if removed {
            return true;
        }
        outcome.failures += 1;
        if schedule_reboot(path) {
            outcome.scheduled_reboot = true;
        }
        return false;
    }

    if (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0 {
        if (attrs & FILE_ATTRIBUTE_READONLY) != 0 {
            // SAFETY: Clears read-only bit before deleting regular file.
            let _ = unsafe { SetFileAttributesW(w.as_ptr(), attrs & !FILE_ATTRIBUTE_READONLY) };
        }
        // SAFETY: `w` refers to a verified regular non-reparse file.
        if unsafe { DeleteFileW(w.as_ptr()) } != 0 {
            return true;
        }
        outcome.failures += 1;
        if schedule_reboot(path) {
            outcome.scheduled_reboot = true;
        }
        return false;
    }

    let mut all_children_deleted = true;
    match std::fs::read_dir(path) {
        Ok(entries) => {
            for entry_res in entries {
                let Ok(entry) = entry_res else {
                    outcome.failures += 1;
                    all_children_deleted = false;
                    continue;
                };
                if !delete_or_schedule_no_follow(
                    &entry.path(),
                    self_norm,
                    outcome,
                    deferred_self,
                    schedule_reboot,
                ) {
                    all_children_deleted = false;
                }
            }
        }
        Err(_) => {
            outcome.failures += 1;
            if schedule_reboot(path) {
                outcome.scheduled_reboot = true;
            }
            return false;
        }
    }

    // Bottom-up: parent directory is only removed or scheduled after all children.
    if all_children_deleted {
        // SAFETY: `w` is an emptied real directory.
        if unsafe { RemoveDirectoryW(w.as_ptr()) } != 0 {
            return true;
        }
        outcome.failures += 1;
    }
    if schedule_reboot(path) {
        outcome.scheduled_reboot = true;
    }
    false
}

/// Safely removes `data_dir` (`%LOCALAPPDATA%\ShihabMehediIDM`) without following junctions.
#[inline(never)]
pub fn cleanup_user_data_directory(data_dir: &Path) -> Result<(), &'static str> {
    if data_dir.as_os_str().is_empty() {
        return Ok(());
    }
    if has_reparse_point_in_path(data_dir) {
        return Err("refused data directory with reparse point");
    }
    safe_delete_dir_no_follow(data_dir).map_err(|_| "cleanup data dir failed")
}

/// Main uninstaller entrypoint invoked by `main.rs`.
pub fn run_uninstaller(args: &[OsString]) -> i32 {
    let Ok(mut opts) = parse_args(args) else {
        return 1;
    };

    let Some(install_dir) = resolve_install_dir(&opts) else {
        if !opts.silent && !opts.elevated_worker {
            show_message_box(
                "MHS Uninstaller",
                "MHS Download Manager installation directory was not found.",
                MB_OK | MB_ICONINFORMATION,
            );
        }
        return 0;
    };

    if !is_safe_install_dir(&install_dir) {
        if !opts.silent && !opts.elevated_worker {
            show_message_box(
                "MHS Uninstaller",
                "Refused unsafe uninstall directory.",
                MB_OK | MB_ICONERROR,
            );
        }
        return 1;
    }

    let Ok(install_w) = to_wide_null(install_dir.as_os_str()) else {
        return 1;
    };
    // SAFETY: `install_w` is NUL-terminated UTF-16.
    let install_attrs = unsafe { GetFileAttributesW(install_w.as_ptr()) };
    if install_attrs == INVALID_FILE_ATTRIBUTES {
        if !opts.silent && !opts.elevated_worker {
            show_message_box(
                "MHS Uninstaller",
                "MHS Download Manager installation directory was not found.",
                MB_OK | MB_ICONINFORMATION,
            );
        }
        return 0;
    }
    if (install_attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        || (install_attrs & FILE_ATTRIBUTE_DIRECTORY) == 0
    {
        if !opts.silent && !opts.elevated_worker {
            show_message_box(
                "MHS Uninstaller",
                "Refused unsafe or non-directory uninstall target.",
                MB_OK | MB_ICONERROR,
            );
        }
        return 1;
    }

    let registered_locations = collect_registered_install_locations(opts.no_registry);
    if !is_owned_uninstall_dir_with_locations(&install_dir, &registered_locations) {
        if !opts.silent && !opts.elevated_worker {
            show_message_box(
                "MHS Uninstaller",
                "Refused uninstall directory that does not appear to contain MHS Download Manager.",
                MB_OK | MB_ICONERROR,
            );
        }
        return 1;
    }

    // Never inspect or mutate per-user %LOCALAPPDATA% paths while running elevated (AUD-P2-06).
    let data_dir = if is_process_elevated() {
        None
    } else {
        get_app_data_dir()
    };

    if !opts.silent && !opts.elevated_worker {
        let mut msg = Vec::<u16>::with_capacity(256);
        push_utf16_ascii(
            &mut msg,
            "Are you sure you want to uninstall MHS Download Manager from:\n\n",
        );
        msg.extend(install_dir.as_os_str().encode_wide());
        push_utf16_ascii(
            &mut msg,
            "\n\n(Your downloaded files in your Downloads folders will NOT be deleted.)",
        );
        msg.push(0);

        let title = str_to_wide_null_ascii("Uninstall — MHS Download Manager");
        if show_message_box_w(&title, &msg, MB_YESNO | MB_ICONQUESTION) != IDYES {
            return ERROR_INSTALL_USEREXIT;
        }

        if !opts.remove_data
            && let Some(ref dd) = data_dir
            && path_exists(dd)
            && !has_reparse_point_in_path(dd)
        {
            let mut dmsg = Vec::<u16>::with_capacity(256);
            push_utf16_ascii(
                &mut dmsg,
                "Do you also want to remove saved settings and download history in:\n\n",
            );
            dmsg.extend(dd.as_os_str().encode_wide());
            dmsg.push(b'?' as u16);
            dmsg.push(0);
            let dtitle = str_to_wide_null_ascii("Remove Saved Data — MHS Download Manager");
            if show_message_box_w(&dtitle, &dmsg, MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2)
                == IDYES
            {
                opts.remove_data = true;
            }
        }
    }

    if !opts.elevated_worker && needs_elevation(&install_dir, opts.no_registry) {
        let Some(self_exe) = current_module_path() else {
            return 1;
        };
        // Stop user-session mdm.exe safely in the un-elevated parent before invoking admin worker.
        let bridge_port = resolve_configured_bridge_port(data_dir.as_deref());
        stop_running_mdm(&install_dir, data_dir.as_deref(), bridge_port);

        let dir_str = install_dir.to_string_lossy();
        // Elevated worker performs machine-scope cleanup ONLY; per-user cleanup runs un-elevated below.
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
        let code = run_elevated_worker_and_wait(&self_exe, &cmdline);
        if code == ERROR_CANCELLED as i32 {
            if !opts.silent {
                show_message_box(
                    "MHS Uninstaller",
                    "Uninstall was canceled because Administrator permission was declined.",
                    MB_OK | MB_ICONINFORMATION,
                );
            }
            return code;
        }
        if code != 0 {
            return code;
        }
        if let Err(err) = cleanup_per_user_state(&install_dir, data_dir.as_deref(), &opts) {
            if !opts.silent {
                show_message_box(
                    "MHS Uninstaller",
                    &format!("Uninstall did not complete cleanly: {err}"),
                    MB_OK | MB_ICONERROR,
                );
            }
            return 1;
        }
        if !opts.silent {
            show_message_box(
                "Uninstall Complete",
                "MHS Download Manager has been uninstalled cleanly.",
                MB_OK | MB_ICONINFORMATION,
            );
        }
        return 0;
    }

    if let Err(err) = execute_uninstall(&install_dir, data_dir.as_deref(), &opts) {
        if !opts.silent && !opts.elevated_worker {
            show_message_box(
                "MHS Uninstaller",
                &format!("Uninstall did not complete cleanly: {err}"),
                MB_OK | MB_ICONERROR,
            );
        }
        return 1;
    }

    if !opts.silent && !opts.elevated_worker {
        show_message_box(
            "Uninstall Complete",
            "MHS Download Manager has been uninstalled cleanly.",
            MB_OK | MB_ICONINFORMATION,
        );
    }

    0
}

fn current_module_path() -> Option<PathBuf> {
    let mut buf = vec![0u16; 1024];
    // SAFETY: `hModule = null` queries current executable path into `buf`.
    let len = unsafe { GetModuleFileNameW(ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 || (len as usize) >= buf.len() {
        return None;
    }
    Some(wide_to_pathbuf(&buf[..len as usize]))
}

#[inline(never)]
fn resolve_install_dir(opts: &UninstallOptions) -> Option<PathBuf> {
    if let Some(ref explicit) = opts.install_dir {
        return Some(strip_verbatim_prefix(explicit));
    }
    if let Some(self_exe) = current_module_path()
        && let Some(parent) = self_exe.parent()
    {
        let stripped = strip_verbatim_prefix(parent);
        let dir_w: Vec<u16> = stripped.as_os_str().encode_wide().collect();
        let mdm_path = wide_to_pathbuf(&join_wide_no_null(&dir_w, "mdm.exe"));
        if is_safe_install_dir(&stripped) && is_regular_non_reparse_file(&mdm_path) {
            return Some(stripped);
        }
    }
    if !opts.no_registry {
        let hives: &[(RegHive, RegView)] = if is_process_elevated() {
            &[
                (RegHive::LocalMachine, RegView::Wow64_64),
                (RegHive::LocalMachine, RegView::Wow64_32),
            ]
        } else {
            &[
                (RegHive::LocalMachine, RegView::Wow64_64),
                (RegHive::LocalMachine, RegView::Wow64_32),
                (RegHive::CurrentUser, RegView::Default),
            ]
        };
        for &(hive, view) in hives {
            if let Ok(Some(loc)) = read_uninstall_install_location(hive, view) {
                let stripped = strip_verbatim_prefix(&loc);
                if is_safe_install_dir(&stripped) {
                    return Some(stripped);
                }
            }
        }
    }
    None
}

#[inline(never)]
fn cleanup_machine_registry() {
    for &key in &CHROMIUM_NATIVE_HOST_KEYS {
        let _ = reg_delete_tree(RegHive::LocalMachine, RegView::Wow64_64, key);
        let _ = reg_delete_tree(RegHive::LocalMachine, RegView::Wow64_32, key);
    }
    for &key in &GECKO_NATIVE_HOST_KEYS {
        let _ = reg_delete_tree(RegHive::LocalMachine, RegView::Wow64_64, key);
        let _ = reg_delete_tree(RegHive::LocalMachine, RegView::Wow64_32, key);
    }
    let _ = unregister_magnet_and_torrent(RegHive::LocalMachine);
    let _ = reg_delete_tree(RegHive::LocalMachine, RegView::Wow64_64, UNINSTALL_REG_KEY);
    let _ = reg_delete_tree(RegHive::LocalMachine, RegView::Wow64_32, UNINSTALL_REG_KEY);
}

#[inline(never)]
fn cleanup_per_user_state(
    install_dir: &Path,
    data_dir: Option<&Path>,
    opts: &UninstallOptions,
) -> Result<(), &'static str> {
    if is_process_elevated() {
        // Elevated workers must never touch user-writable profile directories or HKCU state.
        return Ok(());
    }
    if !opts.no_registry {
        remove_user_shortcuts(install_dir);
        let _ = remove_native_host_keys(&CHROMIUM_NATIVE_HOST_KEYS, false);
        let _ = remove_native_host_keys(&GECKO_NATIVE_HOST_KEYS, false);
        let _ = unregister_magnet_and_torrent(RegHive::CurrentUser);
        let _ = remove_run_startup_entry();
        let _ = remove_uninstall_entry(false);

        if let Some(dd) = data_dir
            && !has_reparse_point_in_path(dd)
        {
            let dd_w: Vec<u16> = dd.as_os_str().encode_wide().collect();
            for artifact in [
                "shihab_native_host_launcher.cmd",
                "com.shihab.mehedi.idm.json",
                "com.shihab.mehedi.idm.firefox.json",
            ] {
                let p = wide_to_pathbuf(&join_wide_no_null(&dd_w, artifact));
                let _ = delete_regular_file_no_follow(&p);
            }
        }
    }

    if opts.remove_data
        && let Some(dd) = data_dir
    {
        cleanup_user_data_directory(dd)?;
    }
    Ok(())
}

#[inline(never)]
pub fn execute_uninstall(
    install_dir: &Path,
    data_dir: Option<&Path>,
    opts: &UninstallOptions,
) -> Result<(), &'static str> {
    let _installer_mutex = acquire_installer_mutex().ok().flatten();

    if !is_safe_install_dir(install_dir) {
        return Err("refused unsafe install directory");
    }
    let registered_locations = collect_registered_install_locations(opts.no_registry);
    let dir_wide = to_wide_null(install_dir.as_os_str())?;
    // SAFETY: `dir_wide` is NUL-terminated UTF-16.
    let attrs = unsafe { GetFileAttributesW(dir_wide.as_ptr()) };
    if attrs != INVALID_FILE_ATTRIBUTES
        && ((attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0)
    {
        return Err("refused non-directory or reparse install directory");
    }
    if attrs != INVALID_FILE_ATTRIBUTES
        && !is_owned_uninstall_dir_with_locations(install_dir, &registered_locations)
    {
        return Err("refused unowned install directory");
    }

    let elevated = is_process_elevated();
    if elevated {
        // Elevated machine-scope uninstall: never read or delete user-writable %LOCALAPPDATA% or HKCU.
        stop_running_mdm(install_dir, None, DEFAULT_BRIDGE_PORT);
        if !opts.no_registry {
            remove_machine_shortcuts(install_dir);
            cleanup_machine_registry();
        }
    } else {
        let bridge_port = resolve_configured_bridge_port(data_dir);
        stop_running_mdm(install_dir, data_dir, bridge_port);
        if !opts.no_registry {
            remove_user_shortcuts(install_dir);
            let _ = remove_native_host_keys(&CHROMIUM_NATIVE_HOST_KEYS, false);
            let _ = remove_native_host_keys(&GECKO_NATIVE_HOST_KEYS, false);
            let _ = unregister_magnet_and_torrent(RegHive::CurrentUser);
            let _ = remove_run_startup_entry();
            let _ = remove_uninstall_entry(false);

            if let Some(dd) = data_dir
                && !has_reparse_point_in_path(dd)
            {
                let dd_w: Vec<u16> = dd.as_os_str().encode_wide().collect();
                for artifact in [
                    "shihab_native_host_launcher.cmd",
                    "com.shihab.mehedi.idm.json",
                    "com.shihab.mehedi.idm.firefox.json",
                ] {
                    let p = wide_to_pathbuf(&join_wide_no_null(&dd_w, artifact));
                    let _ = delete_regular_file_no_follow(&p);
                }
            }
        }
    }

    let self_exe = current_module_path();
    let cleanup_res = cleanup_install_directory_with_locations_and_scheduler(
        install_dir,
        &registered_locations,
        self_exe.as_deref(),
        schedule_delete_on_reboot_if_safe,
    );

    let data_res = if !elevated
        && opts.remove_data
        && let Some(dd) = data_dir
    {
        cleanup_user_data_directory(dd)
    } else {
        Ok(())
    };

    if cleanup_res.is_err()
        && let Some(ref exe) = self_exe
        && wide_is_equal_or_under_ci(
            &normalize_wide_no_trailing(exe),
            &normalize_wide_no_trailing(install_dir),
        )
        && schedule_delete_on_reboot_if_safe(exe)
    {
        let _ = schedule_delete_on_reboot_if_safe(install_dir);
    }

    let outcome = cleanup_res?;
    if outcome.failures > 0 && !outcome.scheduled_reboot {
        return Err("failed to remove one or more installed files");
    }
    data_res?;
    Ok(())
}

#[inline(never)]
fn stop_running_mdm(install_dir: &Path, data_dir: Option<&Path>, bridge_port: u16) {
    let dir_w: Vec<u16> = install_dir.as_os_str().encode_wide().collect();
    let expected_exe = wide_to_pathbuf(&join_wide_no_null(&dir_w, "mdm.exe"));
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

    let proc_wait = open_process_handle(pid, SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION)
        .filter(|h| {
            query_handle_image_path(h.0)
                .is_some_and(|p| wide_eq_ci(&normalize_wide_no_trailing(&p), &expected_norm))
        });
    let token = read_bridge_token(data_dir);
    let _ = send_graceful_exit_request(bridge_port, token.as_deref());

    if let Some(ref handle) = proc_wait {
        // SAFETY: `handle.0` is an open process handle with `SYNCHRONIZE` right.
        if unsafe { WaitForSingleObject(handle.0, 4000) } != WAIT_TIMEOUT {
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
            let _ = WaitForSingleObject(term_handle.0, 3000);
        }
    }
}

fn read_pinned_bounded_bytes(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    let file = open_pinned_read_only_no_inherit(path).ok()?;
    let h = file.as_raw_handle() as HANDLE;
    let cap_limit = max_bytes.saturating_add(1);
    let mut buf = Vec::with_capacity(256);
    let mut chunk = [0u8; 4096];
    while buf.len() < cap_limit {
        let want = u32::try_from(chunk.len().min(cap_limit - buf.len())).unwrap_or(4096);
        let mut read_n = 0u32;
        // SAFETY: `h` is an open synchronous pinned file handle and `chunk` is writable.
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
    let dd_w: Vec<u16> = dd.as_os_str().encode_wide().collect();
    let tok_path = wide_to_pathbuf(&join_wide_no_null(&dd_w, "bridge.token"));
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
    let dd_w: Vec<u16> = dd.as_os_str().encode_wide().collect();
    let cfg_path = wide_to_pathbuf(&join_wide_no_null(&dd_w, "shihab_config.json"));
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

#[inline(never)]
fn remove_shortcuts_in_folders(
    install_norm: &[u16],
    desktop_fids: &[&GUID],
    programs_fids: &[&GUID],
    include_onedrive_desktop: bool,
) {
    for fid in desktop_fids {
        if let Some(dir_w) = known_folder_wide(fid) {
            let lnk = wide_to_pathbuf(&join_wide_no_null(&dir_w, "MHS Download Manager.lnk"));
            if remove_shortcut_if_targeting(&lnk, install_norm) {
                notify_shell_path(SHCNE_UPDATEITEM, &lnk);
                notify_shell_path(SHCNE_UPDATEDIR, &wide_to_pathbuf(&dir_w));
            }
        }
    }
    if include_onedrive_desktop && let Some(profile_w) = known_folder_wide(&FOLDERID_Profile) {
        let dir_w = join_wide_no_null(&profile_w, r"OneDrive\Desktop");
        let lnk = wide_to_pathbuf(&join_wide_no_null(&dir_w, "MHS Download Manager.lnk"));
        if remove_shortcut_if_targeting(&lnk, install_norm) {
            notify_shell_path(SHCNE_UPDATEITEM, &lnk);
            notify_shell_path(SHCNE_UPDATEDIR, &wide_to_pathbuf(&dir_w));
        }
    }

    for fid in programs_fids {
        let Some(root_w) = known_folder_wide(fid) else {
            continue;
        };
        let folder = wide_to_pathbuf(&join_wide_no_null(&root_w, PRODUCT_NAME));
        if !path_exists(&folder) || has_reparse_point_in_path(&folder) {
            continue;
        }
        if let Ok(entries) = std::fs::read_dir(&folder) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
                    && remove_shortcut_if_targeting(&p, install_norm)
                {
                    notify_shell_path(SHCNE_UPDATEITEM, &p);
                }
            }
        }
        let is_empty = std::fs::read_dir(&folder)
            .ok()
            .is_some_and(|mut it| it.next().is_none());
        if is_empty && let Ok(w) = to_wide_null(folder.as_os_str()) {
            // SAFETY: `folder` is empty and non-reparse.
            if unsafe { RemoveDirectoryW(w.as_ptr()) } != 0 {
                notify_shell_path(SHCNE_UPDATEDIR, &folder);
            }
        }
    }

    // SAFETY: Standard Windows shell notification for removed associations & shortcuts.
    unsafe {
        SHChangeNotify(
            SHCNE_ASSOCCHANGED as i32,
            SHCNF_IDLIST | SHCNF_FLUSH,
            ptr::null(),
            ptr::null(),
        );
    }
}

fn remove_machine_shortcuts(install_dir: &Path) {
    let install_norm = normalize_wide_no_trailing(install_dir);
    remove_shortcuts_in_folders(
        &install_norm,
        &[&FOLDERID_PublicDesktop],
        &[&FOLDERID_CommonPrograms],
        false,
    );
}

fn remove_user_shortcuts(install_dir: &Path) {
    let install_norm = normalize_wide_no_trailing(install_dir);
    remove_shortcuts_in_folders(
        &install_norm,
        &[&FOLDERID_Desktop],
        &[&FOLDERID_Programs],
        true,
    );
}

fn remove_shortcut_if_targeting(lnk_path: &Path, install_norm: &[u16]) -> bool {
    if !path_exists(lnk_path) || has_reparse_point_in_path(lnk_path) {
        return false;
    }
    let Some(target) = try_get_shortcut_target_path(lnk_path) else {
        return false;
    };
    if wide_is_equal_or_under_ci(&target, install_norm) {
        return delete_regular_file_no_follow(lnk_path);
    }
    false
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

fn notify_shell_path(event_id: u32, path: &Path) {
    if let Ok(w) = to_wide_null(path.as_os_str()) {
        // SAFETY: `w` is NUL-terminated UTF-16 matching `SHCNF_PATHW`.
        unsafe {
            SHChangeNotify(
                event_id as i32,
                SHCNF_PATHW | SHCNF_FLUSH,
                w.as_ptr().cast(),
                ptr::null(),
            );
        }
    }
}

const IID_ISHELL_LINK_W: GUID = GUID::from_u128(0x000214f9_0000_0000_c000_000000000046);
const IID_IPERSIST_FILE: GUID = GUID::from_u128(0x0000010b_0000_0000_c000_000000000046);

#[repr(C)]
struct RawUnknownVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

#[repr(C)]
struct RawPersistFileVtbl {
    base: RawUnknownVtbl,
    _get_class_id: unsafe extern "system" fn(*mut c_void, *mut GUID) -> HRESULT,
    _is_dirty: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    load: unsafe extern "system" fn(*mut c_void, *const u16, u32) -> HRESULT,
}

#[repr(C)]
struct RawShellLinkWVtbl {
    base: RawUnknownVtbl,
    get_path: unsafe extern "system" fn(*mut c_void, *mut u16, i32, *mut c_void, u32) -> HRESULT,
}

struct ComPtr(*mut c_void);

impl Drop for ComPtr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Valid COM interface pointer whose vtable begins with `RawUnknownVtbl`.
            unsafe {
                let vtbl = *(self.0 as *const *const RawUnknownVtbl);
                ((*vtbl).release)(self.0);
            }
            self.0 = ptr::null_mut();
        }
    }
}

struct ComApartmentGuard {
    should_uninit: bool,
}

impl ComApartmentGuard {
    fn init() -> Option<Self> {
        // SAFETY: Initializes STA COM apartment on calling thread.
        let hr = unsafe {
            CoInitializeEx(
                ptr::null(),
                (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
            )
        };
        if hr >= 0 {
            Some(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Some(Self {
                should_uninit: false,
            })
        } else {
            None
        }
    }
}

impl Drop for ComApartmentGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Paired 1:1 with successful `CoInitializeEx`.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

#[inline(never)]
fn try_get_shortcut_target_path(lnk_path: &Path) -> Option<Vec<u16>> {
    let lnk_w = to_wide_null(lnk_path.as_os_str()).ok()?;
    let _com = ComApartmentGuard::init()?;

    let mut link_raw: *mut c_void = ptr::null_mut();
    // SAFETY: Creates `ShellLink` COM object requesting `IShellLinkW`.
    let hr = unsafe {
        CoCreateInstance(
            &ShellLink,
            ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_ISHELL_LINK_W,
            &mut link_raw,
        )
    };
    if hr < 0 || link_raw.is_null() {
        return None;
    }
    let link = ComPtr(link_raw);

    let mut persist_raw: *mut c_void = ptr::null_mut();
    // SAFETY: Queries `IPersistFile` from `IShellLinkW`.
    let qi_hr = unsafe {
        let vtbl = *(link.0 as *const *const RawUnknownVtbl);
        ((*vtbl).query_interface)(link.0, &IID_IPERSIST_FILE, &mut persist_raw)
    };
    if qi_hr < 0 || persist_raw.is_null() {
        return None;
    }
    let persist = ComPtr(persist_raw);

    // SAFETY: Loads `.lnk` read-only via `IPersistFile::Load`.
    let load_hr = unsafe {
        let vtbl = *(persist.0 as *const *const RawPersistFileVtbl);
        ((*vtbl).load)(persist.0, lnk_w.as_ptr(), STGM_READ)
    };
    if load_hr < 0 {
        return None;
    }

    let mut buf = vec![0u16; 1024];
    // SAFETY: Reads raw stored link target path via `IShellLinkW::GetPath(SLGP_RAWPATH)`.
    let get_hr = unsafe {
        let vtbl = *(link.0 as *const *const RawShellLinkWVtbl);
        ((*vtbl).get_path)(
            link.0,
            buf.as_mut_ptr(),
            buf.len() as i32,
            ptr::null_mut(),
            SLGP_RAWPATH as u32,
        )
    };
    if get_hr < 0 {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let mut slice = &buf[..end];
    while slice.first().is_some_and(|&u| u <= b' ' as u16) {
        slice = &slice[1..];
    }
    while slice.last().is_some_and(|&u| u <= b' ' as u16) {
        slice = &slice[..slice.len() - 1];
    }
    if slice.is_empty() {
        return None;
    }
    Some(normalize_wide_slice(slice))
}

#[inline(never)]
fn needs_elevation(install_dir: &Path, no_registry: bool) -> bool {
    if is_process_elevated() {
        return false;
    }
    if !can_write_directory(install_dir) {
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

fn can_write_directory(dir: &Path) -> bool {
    if has_reparse_point_in_path(dir) {
        return false;
    }
    let dir_w: Vec<u16> = dir.as_os_str().encode_wide().collect();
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
    // SAFETY: `h` is an open handle from `CreateFileW`.
    unsafe {
        CloseHandle(h);
    }
    true
}

fn is_process_elevated() -> bool {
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
    // SAFETY: Standard Shell admin fallback.
    unsafe { IsUserAnAdmin() != 0 }
}

fn run_elevated_worker_and_wait(exe: &Path, args: &str) -> i32 {
    // Pin `Uninstall.exe` read-only (no write/delete sharing) across UAC consent so an
    // unprivileged process cannot swap the binary before the elevated worker launches (AUD-P2-02).
    let Ok(exe_pin) = open_pinned_read_only_no_inherit(exe) else {
        return 1;
    };
    let Ok(exe_w) = to_wide_null(exe.as_os_str()) else {
        return 1;
    };
    let Ok(args_w) = to_wide_null(OsStr::new(args)) else {
        return 1;
    };
    let verb_w = str_to_wide_null_ascii("runas");
    let work_dir_w = exe
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .and_then(|p| to_wide_null(p.as_os_str()).ok());

    // SAFETY: `SHELLEXECUTEINFOW` is POD zero-initialized with `cbSize` populated.
    let mut sei: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    sei.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    sei.fMask = SEE_MASK_NOASYNC | SEE_MASK_NOCLOSEPROCESS;
    sei.lpVerb = verb_w.as_ptr();
    sei.lpFile = exe_w.as_ptr();
    sei.lpParameters = args_w.as_ptr();
    sei.lpDirectory = work_dir_w.as_ref().map_or(ptr::null(), |v| v.as_ptr());
    sei.nShow = SW_SHOWNORMAL;

    // SAFETY: All referenced wide strings outlive `ShellExecuteExW`.
    let ok = unsafe { ShellExecuteExW(&mut sei) };
    drop(exe_pin);
    if ok == 0 {
        // SAFETY: Captures Win32 error immediately after `ShellExecuteExW`.
        let err = unsafe { GetLastError() };
        return if err != 0 { err as i32 } else { 1 };
    }
    if sei.hProcess.is_null() {
        return 0;
    }
    let proc_guard = OwnedWin32Handle(sei.hProcess);
    // SAFETY: `proc_guard.0` is an active child process handle.
    unsafe {
        let _ = WaitForSingleObject(proc_guard.0, INFINITE);
    }
    let mut exit_code = 0u32;
    // SAFETY: Reads exit status of the waited child process.
    if unsafe { GetExitCodeProcess(proc_guard.0, &mut exit_code) } != 0
        && exit_code != STILL_ACTIVE_CODE
    {
        return exit_code as i32;
    }
    0
}

fn path_exists(path: &Path) -> bool {
    let Ok(w) = to_wide_null(path.as_os_str()) else {
        return false;
    };
    // SAFETY: `w` is NUL-terminated UTF-16.
    unsafe { GetFileAttributesW(w.as_ptr()) != INVALID_FILE_ATTRIBUTES }
}

fn get_app_data_dir() -> Option<PathBuf> {
    let base =
        known_folder_wide(&FOLDERID_LocalAppData).or_else(|| env_var_wide_norm("LOCALAPPDATA"))?;
    Some(wide_to_pathbuf(&join_wide_no_null(
        &base,
        APP_DATA_DIR_NAME,
    )))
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
    // SAFETY: `folder_id` is a static KNOWNFOLDERID; `raw_ptr` is freed via `CoTaskMemFree`.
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
    // SAFETY: Opens target PID with minimal requested access and non-inheritable handle.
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

fn show_message_box(title: &str, text: &str, style: u32) -> i32 {
    let title_w = str_to_wide_null_ascii(title);
    let text_w = str_to_wide_null_ascii(text);
    show_message_box_w(&title_w, &text_w, style)
}

fn show_message_box_w(title_w: &[u16], text_w: &[u16], style: u32) -> i32 {
    // SAFETY: Both pointers are NUL-terminated UTF-16 strings.
    unsafe { MessageBoxW(ptr::null_mut(), text_w.as_ptr(), title_w.as_ptr(), style) }
}

fn push_utf16_ascii(out: &mut Vec<u16>, s: &str) {
    out.extend(s.encode_utf16());
}

fn str_to_wide_null_ascii(s: &str) -> Vec<u16> {
    let mut w: Vec<u16> = s.encode_utf16().collect();
    w.push(0);
    w
}

fn to_wide_null(s: &OsStr) -> Result<Vec<u16>, &'static str> {
    let mut wide: Vec<u16> = Vec::with_capacity(s.len() + 1);
    for unit in s.encode_wide() {
        if unit == 0 {
            return Err("interior NUL in string");
        }
        wide.push(unit);
    }
    wide.push(0);
    Ok(wide)
}
