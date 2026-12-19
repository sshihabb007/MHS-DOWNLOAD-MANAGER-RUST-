use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::ptr;

use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, GetHandleInformation, GetLastError, HANDLE, HANDLE_FLAG_INHERIT,
    INVALID_HANDLE_VALUE, SetHandleInformation,
};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
};
use windows_sys::Win32::Networking::WinSock::AF_INET;
use windows_sys::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows_sys::Win32::UI::Shell::{
    SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::error::{OwnedHandle, Win32Error, Win32Result, path_to_wide_null, str_to_wide_null};

fn validate_raw_handle(raw_handle: isize, op: &'static str) -> Win32Result<HANDLE> {
    if raw_handle == 0 || raw_handle == -1 {
        return Err(Win32Error::InvalidHandle(op));
    }
    Ok(raw_handle as HANDLE)
}

/// Clears `HANDLE_FLAG_INHERIT` on `raw_handle` (`SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0)`).
pub fn disable_handle_inheritance(raw_handle: isize) -> Win32Result<()> {
    let h = validate_raw_handle(raw_handle, "disable_handle_inheritance")?;
    // SAFETY: Caller supplies a live process handle or socket; clears only `HANDLE_FLAG_INHERIT`.
    if unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0) } == 0 {
        return Err(Win32Error::from_last_error("SetHandleInformation"));
    }
    Ok(())
}

/// Queries whether `HANDLE_FLAG_INHERIT` is currently set on `raw_handle`.
pub fn is_handle_inheritable(raw_handle: isize) -> Win32Result<bool> {
    let h = validate_raw_handle(raw_handle, "is_handle_inheritable")?;
    let mut flags = 0u32;
    // SAFETY: `flags` is writable; `h` is validated non-null / non-invalid.
    if unsafe { GetHandleInformation(h, &mut flags) } == 0 {
        return Err(Win32Error::from_last_error("GetHandleInformation"));
    }
    Ok((flags & HANDLE_FLAG_INHERIT) != 0)
}

/// Queries the full Win32 executable path of `pid` using `PROCESS_QUERY_LIMITED_INFORMATION`.
pub fn query_process_image_path(pid: u32) -> Win32Result<PathBuf> {
    if pid == 0 {
        return Err(Win32Error::InvalidArgument(
            "PID 0 (System Idle Process) has no user-mode image".to_string(),
        ));
    }
    // SAFETY: Opens `pid` with minimal `PROCESS_QUERY_LIMITED_INFORMATION` right.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    let handle = OwnedHandle::new("OpenProcess", raw)?;

    let mut cap = 1024usize;
    loop {
        let mut buf = vec![0u16; cap];
        let mut size = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        // SAFETY: `buf` has `size` writable UTF-16 code units.
        let ok =
            unsafe { QueryFullProcessImageNameW(handle.as_raw(), 0, buf.as_mut_ptr(), &mut size) };
        if ok != 0 {
            let len = (size as usize).min(buf.len());
            return Ok(PathBuf::from(OsString::from_wide(&buf[..len])));
        }
        // SAFETY: Reads error from `QueryFullProcessImageNameW`.
        let err = unsafe { GetLastError() };
        if err == ERROR_INSUFFICIENT_BUFFER && cap < 65_536 {
            cap *= 2;
            continue;
        }
        return Err(Win32Error::from_win32_code(
            "QueryFullProcessImageNameW",
            err,
        ));
    }
}

/// Finds the owning PID of an IPv4 TCP listener bound to `127.0.0.1:<port>` or `0.0.0.0:<port>`
/// via `GetExtendedTcpTable(AF_INET, TCP_TABLE_OWNER_PID_LISTENER)`.
pub fn get_loopback_listener_pid(port: u16) -> Win32Result<Option<u32>> {
    if port == 0 {
        return Ok(None);
    }
    const ERROR_INSUFFICIENT_BUFFER_U32: u32 = 122;
    const MAX_TABLE_BYTES: usize = 16 * 1024 * 1024;
    const LOOPBACK_NET_LE: u32 = 0x0100_007F; // 127.0.0.1 in network byte order read as little-endian u32

    for _attempt in 0..4 {
        let mut buf_size: u32 = 0;
        // SAFETY: Querying required buffer size for IPv4 listener table.
        let res = unsafe {
            GetExtendedTcpTable(
                ptr::null_mut(),
                &mut buf_size,
                0,
                AF_INET as u32,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if res != ERROR_INSUFFICIENT_BUFFER_U32 && res != 0 {
            return Err(Win32Error::from_win32_code(
                "GetExtendedTcpTable(size)",
                res,
            ));
        }
        let byte_len = buf_size as usize;
        if !(4..=MAX_TABLE_BYTES).contains(&byte_len) {
            return Ok(None);
        }

        // Allocate `Vec<u32>` so the buffer is strictly 4-byte aligned for `MIB_TCPTABLE_OWNER_PID`.
        let word_len = byte_len.div_ceil(std::mem::size_of::<u32>());
        let mut words = vec![0u32; word_len];
        let mut out_len = (words.len() * std::mem::size_of::<u32>()) as u32;

        // SAFETY: `words` is 4-byte aligned and spans `out_len` writable bytes.
        let res2 = unsafe {
            GetExtendedTcpTable(
                words.as_mut_ptr().cast(),
                &mut out_len,
                0,
                AF_INET as u32,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if res2 == ERROR_INSUFFICIENT_BUFFER_U32 {
            continue;
        }
        if res2 != 0 {
            return Err(Win32Error::from_win32_code("GetExtendedTcpTable", res2));
        }

        let actual_bytes = (out_len as usize).min(words.len() * std::mem::size_of::<u32>());
        if actual_bytes < 4 {
            return Ok(None);
        }
        let num_entries = words[0] as usize;
        let row_size = std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
        let max_rows = (actual_bytes - 4) / row_size;
        let count = num_entries.min(max_rows);

        // SAFETY: `words.as_ptr().cast::<u8>().add(4)` points to `count` contiguous `MIB_TCPROW_OWNER_PID`
        // structs within `words` (`4 + count * row_size <= actual_bytes`), and `words` is 4-byte aligned.
        let rows_base = unsafe { words.as_ptr().cast::<u8>().add(4) };
        for i in 0..count {
            // SAFETY: Bounded by `i < count <= max_rows`; `read_unaligned` prevents alignment UB.
            let row = unsafe {
                ptr::read_unaligned(rows_base.add(i * row_size).cast::<MIB_TCPROW_OWNER_PID>())
            };
            let host_port = u16::from_be((row.dwLocalPort & 0xFFFF) as u16);
            if host_port == port
                && (row.dwLocalAddr == LOOPBACK_NET_LE || row.dwLocalAddr == 0)
                && row.dwOwningPid > 0
            {
                return Ok(Some(row.dwOwningPid));
            }
        }
        return Ok(None);
    }

    Ok(None)
}

/// Launches `exe` detached via `ShellExecuteExW` (zero handle/pipe/Job inheritance; optional UAC `runas`).
pub fn spawn_detached_shell_execute(exe: &Path, args: &str, runas: bool) -> Win32Result<()> {
    let exe_wide = path_to_wide_null(exe)?;
    let args_wide = (!args.is_empty())
        .then(|| str_to_wide_null(args))
        .transpose()?;
    let verb_wide = runas.then(|| str_to_wide_null("runas")).transpose()?;
    let work_dir_wide = exe
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(path_to_wide_null)
        .transpose()?;

    // SAFETY: `SHELLEXECUTEINFOW` is POD zero-initialized with `cbSize` set below.
    let mut sei: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    sei.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    sei.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
    sei.lpVerb = verb_wide.as_ref().map_or(ptr::null(), |v| v.as_ptr());
    sei.lpFile = exe_wide.as_ptr();
    sei.lpParameters = args_wide.as_ref().map_or(ptr::null(), |v| v.as_ptr());
    sei.lpDirectory = work_dir_wide.as_ref().map_or(ptr::null(), |v| v.as_ptr());
    sei.nShow = SW_SHOWNORMAL;

    // SAFETY: All referenced wide strings outlive `ShellExecuteExW`; `sei.hProcess` is wrapped & closed.
    let ok = unsafe { ShellExecuteExW(&mut sei) };
    let _proc_guard = OwnedHandle::from_non_null(sei.hProcess);
    if ok == 0 {
        return Err(Win32Error::from_last_error("ShellExecuteExW"));
    }
    Ok(())
}

/// Attaches to the parent console ONLY when `STD_OUTPUT_HANDLE` is not already redirected.
///
/// Never invoke this in `--shihab-native-messaging-host`, positional extension ID, or `--mcp` modes.
pub fn attach_parent_console_if_not_redirected() {
    // SAFETY: Reads standard output handle; only attaches parent console when unredirected.
    unsafe {
        let std_out = GetStdHandle(STD_OUTPUT_HANDLE);
        if std_out.is_null() || std_out == INVALID_HANDLE_VALUE {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

/// Quotes a single Windows command-line argument according to `CommandLineToArgvW` rules
/// (matching `ShihabProcessAndPathSafety.QuoteWindowsArgument`).
pub fn quote_windows_arg(arg: &str) -> String {
    let cleaned: String = arg.chars().filter(|&c| c != '\0').collect();
    if cleaned.is_empty() {
        return "\"\"".to_string();
    }
    let needs_quotes = cleaned
        .chars()
        .any(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '"'));
    if !needs_quotes {
        return cleaned;
    }

    let mut out = String::with_capacity(cleaned.len() + 8);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in cleaned.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Builds a Win32 command-line argument string by quoting each argument via [`quote_windows_arg`].
pub fn build_windows_command_line(args: &[&str]) -> String {
    let mut out = String::new();
    for (idx, arg) in args.iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        out.push_str(&quote_windows_arg(arg));
    }
    out
}

#[repr(C)]
struct VsFixedFileInfo {
    dw_signature: u32,
    dw_struc_version: u32,
    dw_file_version_ms: u32,
    dw_file_version_ls: u32,
    dw_product_version_ms: u32,
    dw_product_version_ls: u32,
    dw_file_flags_mask: u32,
    dw_file_flags: u32,
    dw_file_os: u32,
    dw_file_type: u32,
    dw_file_subtype: u32,
    dw_file_date_ms: u32,
    dw_file_date_ls: u32,
}

#[link(name = "version")]
unsafe extern "system" {
    fn GetFileVersionInfoSizeW(lptstr_filename: *const u16, lpdw_handle: *mut u32) -> u32;
    fn GetFileVersionInfoW(
        lptstr_filename: *const u16,
        dw_handle: u32,
        dw_len: u32,
        lp_data: *mut core::ffi::c_void,
    ) -> i32;
    fn VerQueryValueW(
        p_block: *const core::ffi::c_void,
        lp_sub_block: *const u16,
        lplp_buffer: *mut *mut core::ffi::c_void,
        pu_len: *mut u32,
    ) -> i32;
}

pub fn get_file_major_version(exe_path: &Path) -> Option<u32> {
    if !exe_path.is_file() {
        return None;
    }
    let wide = path_to_wide_null(exe_path).ok()?;
    let mut handle: u32 = 0;
    let size = unsafe { GetFileVersionInfoSizeW(wide.as_ptr(), &mut handle) };
    if size == 0 || size > 4 * 1024 * 1024 {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    let ok = unsafe { GetFileVersionInfoW(wide.as_ptr(), handle, size, buf.as_mut_ptr().cast()) };
    if ok == 0 {
        return None;
    }
    let root_wide = str_to_wide_null(r"\").ok()?;
    let mut info_ptr: *mut core::ffi::c_void = ptr::null_mut();
    let mut info_len: u32 = 0;
    let q_ok = unsafe {
        VerQueryValueW(
            buf.as_ptr().cast(),
            root_wide.as_ptr(),
            &mut info_ptr,
            &mut info_len,
        )
    };
    if q_ok == 0
        || info_ptr.is_null()
        || (info_len as usize) < std::mem::size_of::<VsFixedFileInfo>()
    {
        return None;
    }
    let fixed = unsafe { ptr::read_unaligned(info_ptr.cast::<VsFixedFileInfo>()) };
    if fixed.dw_signature != 0xFEEF_04BD {
        return None;
    }
    let prod_major = fixed.dw_product_version_ms >> 16;
    if prod_major > 0 {
        Some(prod_major)
    } else {
        let file_major = fixed.dw_file_version_ms >> 16;
        (file_major > 0).then_some(file_major)
    }
}
