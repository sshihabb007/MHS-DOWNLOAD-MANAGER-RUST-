use std::ffi::OsString;
use std::fs::File;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{FromRawHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, ERROR_FILE_NOT_FOUND,
    ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION, GENERIC_READ, GENERIC_WRITE, GetLastError,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_ALWAYS, CreateFileW, DeleteFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FileAttributeTagInfo, GetDiskFreeSpaceExW,
    GetFileAttributesW, GetFileInformationByHandleEx, GetFullPathNameW, GetLongPathNameW,
    GetVolumeInformationW, INVALID_FILE_ATTRIBUTES, MOVEFILE_DELAY_UNTIL_REBOOT,
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW, OPEN_EXISTING,
    RemoveDirectoryW, SetFileAttributesW, WriteFile,
};
use windows_sys::Win32::UI::Shell::{
    FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, SHFILEOPSTRUCTW,
    SHFileOperationW,
};

use crate::error::{
    OwnedHandle, Win32Error, Win32Result, path_to_wide_null, strip_non_unc_verbatim_str,
    wide_slice_to_string,
};
use crate::process::disable_handle_inheritance;

/// Minimum free disk margin required after allocating `required_bytes` (128 MiB).
pub const DISK_SAFETY_MARGIN_BYTES: u64 = 128 * 1024 * 1024;

/// Maximum single file size on FAT/FAT16/FAT32 volumes (`4 GiB - 1`).
pub const FAT32_MAX_FILE_SIZE_BYTES: u64 = 4_294_967_295;

/// Volume filesystem and capacity snapshot from [`check_disk_preflight`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskInfo {
    pub root_path: PathBuf,
    pub filesystem: String,
    pub available_bytes: u64,
    pub total_bytes: u64,
    pub free_bytes: u64,
}

fn full_path_wide_lexical(wide_in: &[u16]) -> Win32Result<Vec<u16>> {
    let mut buf = vec![0u16; 512];
    loop {
        // SAFETY: `wide_in` is NUL-terminated UTF-16 and `buf` has `buf.len()` writable elements.
        let len = unsafe {
            GetFullPathNameW(
                wide_in.as_ptr(),
                buf.len() as u32,
                buf.as_mut_ptr(),
                ptr::null_mut(),
            )
        };
        if len == 0 {
            return Err(Win32Error::from_last_error("GetFullPathNameW"));
        }
        let needed = len as usize;
        if needed < buf.len() {
            buf.truncate(needed + 1);
            return Ok(buf);
        }
        buf.resize(needed + 1, 0);
    }
}

fn long_path_wide_existing(wide_in: &[u16]) -> Win32Result<Vec<u16>> {
    let mut buf = vec![0u16; 512];
    loop {
        // SAFETY: `wide_in` is NUL-terminated UTF-16 and `buf` has `buf.len()` writable elements.
        let len = unsafe { GetLongPathNameW(wide_in.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
        if len == 0 {
            return Err(Win32Error::from_last_error("GetLongPathNameW"));
        }
        let needed = len as usize;
        if needed < buf.len() {
            buf.truncate(needed + 1);
            return Ok(buf);
        }
        buf.resize(needed + 1, 0);
    }
}

/// Strips `\\?\` from non-UNC Windows paths while preserving `\\?\UNC\...`.
pub fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    if let Some(s) = path.to_str() {
        return PathBuf::from(strip_non_unc_verbatim_str(s));
    }
    let units: Vec<u16> = path.as_os_str().encode_wide().collect();
    // UTF-16 code units for `\\?\` = [0x5C, 0x5C, 0x3F, 0x5C]
    if units.starts_with(&[0x5C, 0x5C, 0x3F, 0x5C]) {
        let rest = &units[4..];
        let is_unc = rest.len() >= 4
            && (rest[0] == b'U' as u16 || rest[0] == b'u' as u16)
            && (rest[1] == b'N' as u16 || rest[1] == b'n' as u16)
            && (rest[2] == b'C' as u16 || rest[2] == b'c' as u16)
            && rest[3] == 0x5C;
        if !is_unc {
            return PathBuf::from(OsString::from_wide(rest));
        }
    }
    path.to_path_buf()
}

/// Walks every existing path component up to the drive/UNC root checking `FILE_ATTRIBUTE_REPARSE_POINT`.
///
/// **Fail-closed:** returns `true` on empty paths, NUL code units, or unexpected Win32 errors.
pub fn has_reparse_point_in_path(path: &Path) -> bool {
    let raw = path.as_os_str();
    if raw.is_empty() {
        return true;
    }
    // Check whitespace-only paths for UTF-8 inputs as well.
    if path.to_str().is_some_and(|s| s.trim().is_empty()) {
        return true;
    }

    let stripped = strip_verbatim_prefix(path);
    let Ok(wide_in) = path_to_wide_null(&stripped) else {
        return true;
    };
    let Ok(full_wide) = full_path_wide_lexical(&wide_in) else {
        return true;
    };

    let full_no_nul_len = full_wide.iter().position(|&c| c == 0).unwrap_or(0);
    let full_os = OsString::from_wide(&full_wide[..full_no_nul_len]);
    let full_path = PathBuf::from(full_os);

    let mut cursor = full_path.as_path();
    // Stop at volume/UNC root (e.g., `C:\` or `\\server\share\`), matching C# `cursor != root`.
    while let Some(parent) = cursor.parent() {
        let Ok(cur_wide) = path_to_wide_null(cursor) else {
            return true;
        };
        // SAFETY: `cur_wide` is NUL-terminated UTF-16.
        let attrs = unsafe { GetFileAttributesW(cur_wide.as_ptr()) };
        if attrs != INVALID_FILE_ATTRIBUTES {
            if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                return true;
            }
        } else {
            // SAFETY: `GetLastError` reads the error set by `GetFileAttributesW`.
            let err = unsafe { GetLastError() };
            if err != ERROR_FILE_NOT_FOUND && err != ERROR_PATH_NOT_FOUND {
                return true;
            }
        }

        if parent == cursor || parent.as_os_str().is_empty() {
            break;
        }
        cursor = parent;
    }

    false
}

/// Expands 8.3 short names (e.g., `C:\PROGRA~1`) via `GetLongPathNameW` on the longest
/// existing prefix, appends any non-existent trailing components, and strips non-UNC `\\?\`.
pub fn get_long_path_no_verbatim(path: &Path) -> Win32Result<PathBuf> {
    if path.as_os_str().is_empty() || path.to_str().is_some_and(|s| s.trim().is_empty()) {
        return Err(Win32Error::PathUnsafe("empty path".to_string()));
    }

    let stripped = strip_verbatim_prefix(path);
    let wide_in = path_to_wide_null(&stripped)?;
    let full_wide = full_path_wide_lexical(&wide_in)?;
    let full_len = full_wide.iter().position(|&c| c == 0).unwrap_or(0);
    let full_path = PathBuf::from(OsString::from_wide(&full_wide[..full_len]));

    let mut tail_components: Vec<OsString> = Vec::new();
    let mut existing_prefix = full_path.as_path();

    loop {
        let cur_wide = path_to_wide_null(existing_prefix)?;
        // SAFETY: `cur_wide` is NUL-terminated UTF-16.
        let attrs = unsafe { GetFileAttributesW(cur_wide.as_ptr()) };
        if attrs != INVALID_FILE_ATTRIBUTES {
            let expanded_wide = long_path_wide_existing(&cur_wide)?;
            let exp_len = expanded_wide.iter().position(|&c| c == 0).unwrap_or(0);
            let mut result = PathBuf::from(OsString::from_wide(&expanded_wide[..exp_len]));
            for comp in tail_components.iter().rev() {
                result.push(comp);
            }
            return Ok(strip_verbatim_prefix(&result));
        }

        let Some(file_name) = existing_prefix.file_name() else {
            break;
        };
        let Some(parent) = existing_prefix.parent() else {
            break;
        };
        tail_components.push(file_name.to_os_string());
        if parent == existing_prefix {
            break;
        }
        existing_prefix = parent;
    }

    Ok(strip_verbatim_prefix(&full_path))
}

/// Atomically replaces `dst` with `src` using `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)`,
/// retrying up to 3 attempts spaced by 60ms on transient locks.
pub fn move_file_atomic(src: &Path, dst: &Path) -> Win32Result<()> {
    let src_wide = path_to_wide_null(src)?;
    let dst_wide = path_to_wide_null(dst)?;
    let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;

    for attempt in 0..3 {
        // SAFETY: Both paths are valid NUL-terminated UTF-16 strings.
        let ok = unsafe { MoveFileExW(src_wide.as_ptr(), dst_wide.as_ptr(), flags) };
        if ok != 0 {
            return Ok(());
        }
        let err = Win32Error::from_last_error("MoveFileExW");
        if attempt == 2 {
            return Err(err);
        }
        std::thread::sleep(Duration::from_millis(60));
    }

    unreachable!("loop always returns on attempt 2")
}

/// Atomically moves `src` to `dst` using `MoveFileExW(MOVEFILE_WRITE_THROUGH)` without replacing
/// an existing destination, immediately returning `Win32Error::Io` (`ErrorKind::AlreadyExists`)
/// on `ERROR_ALREADY_EXISTS`/`ERROR_FILE_EXISTS` and retrying up to 3 attempts on transient locks.
pub fn move_file_no_replace(src: &Path, dst: &Path) -> Win32Result<()> {
    let src_wide = path_to_wide_null(src)?;
    let dst_wide = path_to_wide_null(dst)?;
    let flags = MOVEFILE_WRITE_THROUGH;

    for attempt in 0..3 {
        // SAFETY: Both paths are valid NUL-terminated UTF-16 strings.
        let ok = unsafe { MoveFileExW(src_wide.as_ptr(), dst_wide.as_ptr(), flags) };
        if ok != 0 {
            return Ok(());
        }
        // SAFETY: `GetLastError` reads the error set by `MoveFileExW`.
        let code = unsafe { GetLastError() };
        if code == ERROR_ALREADY_EXISTS || code == ERROR_FILE_EXISTS {
            return Err(Win32Error::Io {
                op: "MoveFileExW",
                source: std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    std::io::Error::from_raw_os_error(code as i32),
                ),
            });
        }
        if attempt == 2 || (code != ERROR_SHARING_VIOLATION && code != ERROR_ACCESS_DENIED) {
            return Err(Win32Error::from_win32_code("MoveFileExW", code));
        }
        std::thread::sleep(Duration::from_millis(60));
    }

    unreachable!("loop always returns on attempt 2")
}

/// Schedules `path` for deletion on next Windows reboot (`MoveFileExW(path, NULL, MOVEFILE_DELAY_UNTIL_REBOOT)`).
pub fn schedule_delete_on_reboot(path: &Path) -> Win32Result<()> {
    let path_wide = path_to_wide_null(path)?;
    // SAFETY: `path_wide` is NUL-terminated UTF-16 and `lpNewFileName` is NULL per Win32 contract.
    let ok = unsafe { MoveFileExW(path_wide.as_ptr(), ptr::null(), MOVEFILE_DELAY_UNTIL_REBOOT) };
    if ok == 0 {
        return Err(Win32Error::from_last_error(
            "MoveFileExW(MOVEFILE_DELAY_UNTIL_REBOOT)",
        ));
    }
    Ok(())
}

/// Recursively deletes a directory tree without following NTFS junctions or symlinks.
///
/// If `dir` (or any child directory) has `FILE_ATTRIBUTE_REPARSE_POINT`, only the link/junction
/// entry itself is removed; its target is never traversed or modified.
pub fn safe_delete_dir_no_follow(dir: &Path) -> Win32Result<()> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    let dir_wide = path_to_wide_null(dir)?;
    // SAFETY: `dir_wide` is NUL-terminated UTF-16.
    let attrs = unsafe { GetFileAttributesW(dir_wide.as_ptr()) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        // SAFETY: Reads thread last error from `GetFileAttributesW`.
        let err = unsafe { GetLastError() };
        if err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND {
            return Ok(());
        }
        return Err(Win32Error::from_win32_code("GetFileAttributesW", err));
    }

    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return delete_entry_no_traverse(&dir_wide, attrs);
    }

    if (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0 {
        return delete_entry_no_traverse(&dir_wide, attrs);
    }

    let entries = std::fs::read_dir(dir).map_err(|source| Win32Error::Io {
        op: "read_dir",
        source,
    })?;
    for entry_res in entries {
        let entry = entry_res.map_err(|source| Win32Error::Io {
            op: "read_dir_entry",
            source,
        })?;
        let child_path = entry.path();
        let child_wide = path_to_wide_null(&child_path)?;
        // SAFETY: `child_wide` is NUL-terminated UTF-16.
        let child_attrs = unsafe { GetFileAttributesW(child_wide.as_ptr()) };
        if child_attrs == INVALID_FILE_ATTRIBUTES {
            // SAFETY: Reads error from `GetFileAttributesW`.
            let err = unsafe { GetLastError() };
            if err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND {
                continue;
            }
            return Err(Win32Error::from_win32_code("GetFileAttributesW", err));
        }
        if (child_attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            delete_entry_no_traverse(&child_wide, child_attrs)?;
        } else if (child_attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
            safe_delete_dir_no_follow(&child_path)?;
        } else {
            delete_entry_no_traverse(&child_wide, child_attrs)?;
        }
    }

    // SAFETY: `dir_wide` is an empty real directory (not a reparse point).
    if unsafe { RemoveDirectoryW(dir_wide.as_ptr()) } == 0 {
        return Err(Win32Error::from_last_error("RemoveDirectoryW"));
    }
    Ok(())
}

fn delete_entry_no_traverse(wide_path: &[u16], attrs: u32) -> Win32Result<()> {
    if (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
        // SAFETY: `RemoveDirectoryW` removes a directory or directory junction/symlink directly.
        if unsafe { RemoveDirectoryW(wide_path.as_ptr()) } == 0 {
            return Err(Win32Error::from_last_error("RemoveDirectoryW"));
        }
        return Ok(());
    }
    if (attrs & FILE_ATTRIBUTE_READONLY) != 0 {
        // SAFETY: Clears read-only attribute on regular file before deletion.
        let _ = unsafe { SetFileAttributesW(wide_path.as_ptr(), attrs & !FILE_ATTRIBUTE_READONLY) };
    }
    // SAFETY: `DeleteFileW` removes regular files or file symlinks without touching targets.
    if unsafe { DeleteFileW(wide_path.as_ptr()) } == 0 {
        return Err(Win32Error::from_last_error("DeleteFileW"));
    }
    Ok(())
}

/// Strips `\r`, `\n`, `\0` and any URL `userinfo@` credentials before writing `:Zone.Identifier`.
fn sanitize_zone_url(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&c| c != '\r' && c != '\n' && c != '\0')
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    if let Some(scheme_end) = trimmed.find("://") {
        let after_scheme_idx = scheme_end + 3;
        if let Some(after_scheme) = trimmed.get(after_scheme_idx..) {
            let auth_end = after_scheme
                .find(['/', '?', '#'])
                .unwrap_or(after_scheme.len());
            if let Some(authority) = after_scheme.get(..auth_end)
                && let Some(at_pos) = authority.rfind('@')
                && let Some(host_and_rest) = after_scheme.get(at_pos + 1..)
                && let Some(scheme_prefix) = trimmed.get(..after_scheme_idx)
            {
                return format!("{scheme_prefix}{host_and_rest}");
            }
        }
    }
    trimmed.to_string()
}

/// Writes the Windows Mark-of-the-Web NTFS Alternate Data Stream (`<path>:Zone.Identifier`)
/// with `[ZoneTransfer]\r\nZoneId=3\r\n`, skipping reparse points without writing.
pub fn write_zone_identifier(path: &Path, host_url: &str, referrer_url: &str) -> Win32Result<()> {
    let path_wide = path_to_wide_null(path)?;
    // SAFETY: `path_wide` is NUL-terminated UTF-16.
    let attrs = unsafe { GetFileAttributesW(path_wide.as_ptr()) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        return Err(Win32Error::from_last_error("GetFileAttributesW"));
    }
    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || has_reparse_point_in_path(path) {
        return Ok(());
    }

    let mut ads_units: Vec<u16> = path.as_os_str().encode_wide().collect();
    if ads_units.contains(&0) {
        return Err(Win32Error::PathUnsafe(
            "interior NUL code unit in path".to_string(),
        ));
    }
    ads_units.extend(":Zone.Identifier".encode_utf16());
    ads_units.push(0);

    // SAFETY: `ads_units` is NUL-terminated UTF-16 naming the `:Zone.Identifier` ADS.
    let raw_handle = unsafe {
        CreateFileW(
            ads_units.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_READ,
            ptr::null(),
            CREATE_ALWAYS,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        )
    };
    let handle = OwnedHandle::new("CreateFileW(:Zone.Identifier)", raw_handle)?;

    let mut content = String::from("[ZoneTransfer]\r\nZoneId=3\r\n");
    let clean_ref = sanitize_zone_url(referrer_url);
    if !clean_ref.is_empty() {
        content.push_str("ReferrerUrl=");
        content.push_str(&clean_ref);
        content.push_str("\r\n");
    }
    let clean_host = sanitize_zone_url(host_url);
    if !clean_host.is_empty() {
        content.push_str("HostUrl=");
        content.push_str(&clean_host);
        content.push_str("\r\n");
    }

    let bytes = content.as_bytes();
    let mut written_total = 0usize;
    while written_total < bytes.len() {
        let remaining = &bytes[written_total..];
        let to_write = u32::try_from(remaining.len()).unwrap_or(u32::MAX);
        let mut written_chunk = 0u32;
        // SAFETY: `handle` is an open synchronous `GENERIC_WRITE` file handle and `remaining` is valid.
        let ok = unsafe {
            WriteFile(
                handle.as_raw(),
                remaining.as_ptr(),
                to_write,
                &mut written_chunk,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(Win32Error::from_last_error("WriteFile(:Zone.Identifier)"));
        }
        if written_chunk == 0 {
            return Err(Win32Error::Io {
                op: "WriteFile(:Zone.Identifier)",
                source: std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "WriteFile wrote 0 bytes",
                ),
            });
        }
        written_total += written_chunk as usize;
    }

    Ok(())
}

fn find_longest_existing_dir(dir: &Path) -> Win32Result<PathBuf> {
    let abs = std::path::absolute(strip_verbatim_prefix(dir))?;
    let mut cur = abs.as_path();
    loop {
        let wide = path_to_wide_null(cur)?;
        // SAFETY: `wide` is NUL-terminated UTF-16.
        let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
        if attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
            return Ok(cur.to_path_buf());
        }
        match cur.parent() {
            Some(p) if p != cur => cur = p,
            _ => return Ok(abs),
        }
    }
}

fn volume_root_with_backslash(path: &Path) -> PathBuf {
    let root = path.ancestors().last().unwrap_or(path);
    let mut units: Vec<u16> = root.as_os_str().encode_wide().collect();
    if units.last().copied() != Some(b'\\' as u16) {
        units.push(b'\\' as u16);
    }
    PathBuf::from(OsString::from_wide(&units))
}

/// Checks volume filesystem (rejecting `> 4 GiB - 1` on FAT/FAT16/FAT32) and verifies
/// `available_bytes >= required_bytes + 128 MiB`.
pub fn check_disk_preflight(dir: &Path, required_bytes: u64) -> Win32Result<DiskInfo> {
    let existing_dir = find_longest_existing_dir(dir)?;
    let root_path = volume_root_with_backslash(&existing_dir);
    let root_wide = path_to_wide_null(&root_path)?;

    let mut vol_name = [0u16; 261];
    let mut fs_name = [0u16; 261];
    let mut serial = 0u32;
    let mut max_comp = 0u32;
    let mut fs_flags = 0u32;

    // SAFETY: All output buffers and pointers match `GetVolumeInformationW` sizes.
    let vol_ok = unsafe {
        GetVolumeInformationW(
            root_wide.as_ptr(),
            vol_name.as_mut_ptr(),
            vol_name.len() as u32,
            &mut serial,
            &mut max_comp,
            &mut fs_flags,
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    };
    let filesystem = if vol_ok != 0 {
        wide_slice_to_string(&fs_name).trim().to_ascii_uppercase()
    } else {
        String::new()
    };

    if required_bytes > FAT32_MAX_FILE_SIZE_BYTES
        && matches!(filesystem.as_str(), "FAT" | "FAT16" | "FAT32")
    {
        return Err(Win32Error::Fat32FileTooLarge {
            filesystem,
            root: root_path.to_string_lossy().into_owned(),
            required_bytes,
        });
    }

    let query_wide = path_to_wide_null(&existing_dir)?;
    let mut available_bytes = 0u64;
    let mut total_bytes = 0u64;
    let mut free_bytes = 0u64;
    // SAFETY: `query_wide` is NUL-terminated UTF-16 and output pointers are valid `u64`s.
    let space_ok = unsafe {
        GetDiskFreeSpaceExW(
            query_wide.as_ptr(),
            &mut available_bytes,
            &mut total_bytes,
            &mut free_bytes,
        )
    };
    if space_ok == 0 {
        return Err(Win32Error::from_last_error("GetDiskFreeSpaceExW"));
    }

    if required_bytes > 0 {
        let needed_with_margin = required_bytes.saturating_add(DISK_SAFETY_MARGIN_BYTES);
        if available_bytes < needed_with_margin {
            return Err(Win32Error::InsufficientDiskSpace {
                root: root_path.to_string_lossy().into_owned(),
                available_bytes,
                required_with_margin_bytes: needed_with_margin,
            });
        }
    }

    Ok(DiskInfo {
        root_path,
        filesystem,
        available_bytes,
        total_bytes,
        free_bytes,
    })
}

/// Opens an existing regular file read-only with `FILE_SHARE_READ` ONLY (denying concurrent
/// writes, renames, and deletes) and `bInheritHandle = FALSE` / cleared `HANDLE_FLAG_INHERIT`,
/// refusing any reparse point or directory along the path or at the leaf (`SEC-10` TOCTOU pinning).
pub fn open_pinned_read_only_no_inherit(path: &Path) -> Win32Result<File> {
    if has_reparse_point_in_path(path) {
        return Err(Win32Error::ReparsePointDetected(
            path.to_string_lossy().into_owned(),
        ));
    }
    let path_wide = path_to_wide_null(path)?;

    // SAFETY: `path_wide` is NUL-terminated UTF-16. `lpSecurityAttributes` is NULL (non-inheritable),
    // `dwShareMode` is strictly `FILE_SHARE_READ` (denies concurrent write/rename/delete), and
    // `FILE_FLAG_OPEN_REPARSE_POINT` prevents following a leaf symlink/reparse point.
    let raw = unsafe {
        CreateFileW(
            path_wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ,
            ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    let owned = match OwnedHandle::new("CreateFileW(pinned_read_only)", raw) {
        Ok(h) => h,
        Err(err) => {
            // Without `FILE_FLAG_BACKUP_SEMANTICS`, opening a directory fails with `ERROR_ACCESS_DENIED`.
            // Report a clear `PathUnsafe` error when the path resolves to a directory.
            // SAFETY: `path_wide` is NUL-terminated UTF-16.
            let attrs = unsafe { GetFileAttributesW(path_wide.as_ptr()) };
            if attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                return Err(Win32Error::PathUnsafe(format!(
                    "pinned path is a directory, not a regular file: {}",
                    path.display()
                )));
            }
            return Err(err);
        }
    };

    let mut tag_info = FILE_ATTRIBUTE_TAG_INFO {
        FileAttributes: 0,
        ReparseTag: 0,
    };
    // SAFETY: `tag_info` matches `FileAttributeTagInfo` for `GetFileInformationByHandleEx`.
    let info_ok = unsafe {
        GetFileInformationByHandleEx(
            owned.as_raw(),
            FileAttributeTagInfo,
            (&mut tag_info as *mut FILE_ATTRIBUTE_TAG_INFO).cast(),
            std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    };
    if info_ok == 0 {
        return Err(Win32Error::from_last_error(
            "GetFileInformationByHandleEx(FileAttributeTagInfo)",
        ));
    }
    if (tag_info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(Win32Error::ReparsePointDetected(
            path.to_string_lossy().into_owned(),
        ));
    }
    if (tag_info.FileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
        return Err(Win32Error::PathUnsafe(format!(
            "pinned path is a directory, not a regular file: {}",
            path.display()
        )));
    }

    disable_handle_inheritance(owned.as_raw() as isize)?;

    // SAFETY: `owned.into_raw()` transfers unique ownership of a verified, non-inheritable,
    // read-only pinned file handle into `std::fs::File`.
    Ok(unsafe { File::from_raw_handle(owned.into_raw() as RawHandle) })
}

/// Queries available free bytes for the calling user on `dir`'s volume.
pub fn get_available_disk_bytes(dir: &Path) -> Win32Result<u64> {
    let info = check_disk_preflight(dir, 0)?;
    Ok(info.available_bytes)
}

/// Moves a file or directory to the Windows Recycle Bin via `SHFileOperationW` without UI prompts.
///
/// Refuses paths containing NTFS reparse points or junctions.
pub fn move_to_recycle_bin(path: &Path) -> Win32Result<()> {
    if has_reparse_point_in_path(path) {
        return Err(Win32Error::ReparsePointDetected(
            path.to_string_lossy().into_owned(),
        ));
    }
    let normalized = get_long_path_no_verbatim(path)?;
    let mut double_null = path_to_wide_null(&normalized)?;
    double_null.push(0);

    let mut op = SHFILEOPSTRUCTW {
        hwnd: ptr::null_mut(),
        wFunc: FO_DELETE,
        pFrom: double_null.as_ptr(),
        pTo: ptr::null(),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT) as u16,
        fAnyOperationsAborted: 0,
        hNameMappings: ptr::null_mut(),
        lpszProgressTitle: ptr::null(),
    };

    // SAFETY: `pFrom` is double-NUL-terminated UTF-16 and lives across `SHFileOperationW`.
    let rc = unsafe { SHFileOperationW(&mut op) };
    if rc != 0 || op.fAnyOperationsAborted != 0 {
        return Err(Win32Error::from_win32_code(
            "SHFileOperationW(FO_DELETE)",
            rc as u32,
        ));
    }
    Ok(())
}
