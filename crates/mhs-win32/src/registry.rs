use std::path::{Path, PathBuf};
use std::ptr;

use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS,
};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_ALL_ACCESS, KEY_READ,
    KEY_WOW64_32KEY, KEY_WOW64_64KEY, KEY_WRITE, REG_DWORD, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE,
    REG_SAM_FLAGS, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteTreeW,
    RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};

use crate::error::{Win32Error, Win32Result, str_to_wide_null, wide_slice_to_string};
use crate::process::quote_windows_arg;

/// Native Messaging host identifier shared across Chromium & Gecko browsers.
pub const NATIVE_MESSAGING_HOST_NAME: &str = "com.shihab.mehedi.idm";

/// Allowed Firefox / Gecko WebExtension ID in the Native Messaging manifest.
pub const FIREFOX_EXTENSION_ID: &str = "idm@shihab.mehedi";

/// All 15 Chromium-family Native Messaging Host registry keys (`v1.2.4` parity).
pub const CHROMIUM_NATIVE_HOST_KEYS: [&str; 15] = [
    r"Software\Google\Chrome\NativeMessagingHosts\com.shihab.mehedi.idm",
    r"Software\Google\Chrome Beta\NativeMessagingHosts\com.shihab.mehedi.idm",
    r"Software\Google\Chrome Dev\NativeMessagingHosts\com.shihab.mehedi.idm",
    r"Software\Google\Chrome SxS\NativeMessagingHosts\com.shihab.mehedi.idm",
    r"Software\Chromium\NativeMessagingHosts\com.shihab.mehedi.idm",
    r"Software\Microsoft\Edge\NativeMessagingHosts\com.shihab.mehedi.idm",
    r"Software\Microsoft\Edge Beta\NativeMessagingHosts\com.shihab.mehedi.idm",
    r"Software\Microsoft\Edge Dev\NativeMessagingHosts\com.shihab.mehedi.idm",
    r"Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\com.shihab.mehedi.idm",
    r"Software\Vivaldi\NativeMessagingHosts\com.shihab.mehedi.idm",
    r"Software\Opera Software\NativeMessagingHosts\com.shihab.mehedi.idm",
    r"Software\Opera Software\Opera GX Stable\NativeMessagingHosts\com.shihab.mehedi.idm",
    r"Software\Helium\NativeMessagingHosts\com.shihab.mehedi.idm",
    r"Software\Thorium\NativeMessagingHosts\com.shihab.mehedi.idm",
    r"Software\Arc\NativeMessagingHosts\com.shihab.mehedi.idm",
];

/// All 5 Gecko-family Native Messaging Host registry keys (`v1.2.4` parity).
pub const GECKO_NATIVE_HOST_KEYS: [&str; 5] = [
    r"Software\Mozilla\NativeMessagingHosts\com.shihab.mehedi.idm",
    r"Software\Zen\NativeMessagingHosts\com.shihab.mehedi.idm",
    r"Software\LibreWolf\NativeMessagingHosts\com.shihab.mehedi.idm",
    r"Software\Floorp\NativeMessagingHosts\com.shihab.mehedi.idm",
    r"Software\Waterfox\NativeMessagingHosts\com.shihab.mehedi.idm",
];

/// Per-user Windows startup `Run` key and value names.
pub const RUN_REG_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub const RUN_VALUE_NAME: &str = "MHSDownloadManager";
pub const LEGACY_RUN_VALUE_NAME: &str = "MHS_Download_Manager";

/// Windows Installed Apps (`Uninstall`) subkey.
pub const UNINSTALL_REG_KEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Uninstall\MHSDownloadManager";

/// `magnet:` protocol and `.torrent` file association subkeys under `Software\Classes`.
pub const CLASSES_MAGNET_KEY: &str = r"Software\Classes\magnet";
pub const CLASSES_TORRENT_EXT_KEY: &str = r"Software\Classes\.torrent";
pub const CLASSES_TORRENT_PROGID: &str = "MHSDownloadManager.Torrent";
pub const CLASSES_TORRENT_PROGID_KEY: &str = r"Software\Classes\MHSDownloadManager.Torrent";

/// Windows Registry hive selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegHive {
    CurrentUser,
    LocalMachine,
    ClassesRoot,
}

impl RegHive {
    fn as_raw(self) -> HKEY {
        match self {
            Self::CurrentUser => HKEY_CURRENT_USER,
            Self::LocalMachine => HKEY_LOCAL_MACHINE,
            Self::ClassesRoot => HKEY_CLASSES_ROOT,
        }
    }
}

/// Windows Registry WOW64 view selector (`KEY_WOW64_64KEY` vs `KEY_WOW64_32KEY`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegView {
    Default,
    Wow64_64,
    Wow64_32,
}

impl RegView {
    fn sam_flag(self) -> REG_SAM_FLAGS {
        match self {
            Self::Default => 0,
            Self::Wow64_64 => KEY_WOW64_64KEY,
            Self::Wow64_32 => KEY_WOW64_32KEY,
        }
    }
}

/// Metadata written under [`UNINSTALL_REG_KEY`].
#[derive(Debug, Clone)]
pub struct UninstallEntry<'a> {
    pub display_name: &'a str,
    pub display_version: &'a str,
    pub publisher: &'a str,
    pub install_dir: &'a Path,
    pub main_exe_path: &'a Path,
    pub uninstaller_exe_path: &'a Path,
    pub url_info_about: &'a str,
    pub estimated_size_kb: u32,
}

struct OwnedHKey(HKEY);

impl Drop for OwnedHKey {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was opened/created via `RegOpenKeyExW` or `RegCreateKeyExW`.
            unsafe {
                RegCloseKey(self.0);
            }
            self.0 = ptr::null_mut();
        }
    }
}

fn create_subkey(
    hive: RegHive,
    view: RegView,
    subkey: &str,
    sam: REG_SAM_FLAGS,
) -> Win32Result<OwnedHKey> {
    let subkey_w = str_to_wide_null(subkey)?;
    let mut hkey: HKEY = ptr::null_mut();
    // SAFETY: `subkey_w` is NUL-terminated UTF-16; `hkey` receives the opened registry key.
    let status = unsafe {
        RegCreateKeyExW(
            hive.as_raw(),
            subkey_w.as_ptr(),
            0,
            ptr::null(),
            REG_OPTION_NON_VOLATILE,
            sam | view.sam_flag(),
            ptr::null(),
            &mut hkey,
            ptr::null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(Win32Error::from_win32_code("RegCreateKeyExW", status));
    }
    Ok(OwnedHKey(hkey))
}

fn open_subkey(
    hive: RegHive,
    view: RegView,
    subkey: &str,
    sam: REG_SAM_FLAGS,
) -> Win32Result<Option<OwnedHKey>> {
    let subkey_w = str_to_wide_null(subkey)?;
    let mut hkey: HKEY = ptr::null_mut();
    // SAFETY: `subkey_w` is NUL-terminated UTF-16; `hkey` receives handle on `ERROR_SUCCESS`.
    let status = unsafe {
        RegOpenKeyExW(
            hive.as_raw(),
            subkey_w.as_ptr(),
            0,
            sam | view.sam_flag(),
            &mut hkey,
        )
    };
    if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
        return Ok(None);
    }
    if status != ERROR_SUCCESS {
        return Err(Win32Error::from_win32_code("RegOpenKeyExW", status));
    }
    Ok(Some(OwnedHKey(hkey)))
}

/// Creates/opens `subkey` and writes a `REG_SZ` string value (`value_name == None` or `Some("")`
/// sets the key's `(Default)` value).
pub fn reg_write_sz(
    hive: RegHive,
    view: RegView,
    subkey: &str,
    value_name: Option<&str>,
    value: &str,
) -> Win32Result<()> {
    let key = create_subkey(hive, view, subkey, KEY_WRITE)?;
    let name_w = value_name
        .filter(|n| !n.is_empty())
        .map(str_to_wide_null)
        .transpose()?;
    let val_w = str_to_wide_null(value)?;
    let byte_len = u32::try_from(val_w.len() * 2).map_err(|_| {
        Win32Error::InvalidArgument("registry string exceeds u32 bytes".to_string())
    })?;

    // SAFETY: `val_w` is NUL-terminated UTF-16 spanning `byte_len` bytes.
    let status = unsafe {
        RegSetValueExW(
            key.0,
            name_w.as_ref().map_or(ptr::null(), |n| n.as_ptr()),
            0,
            REG_SZ,
            val_w.as_ptr().cast(),
            byte_len,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(Win32Error::from_win32_code(
            "RegSetValueExW(REG_SZ)",
            status,
        ));
    }
    Ok(())
}

/// Creates/opens `subkey` and writes a `REG_DWORD` value.
pub fn reg_write_dword(
    hive: RegHive,
    view: RegView,
    subkey: &str,
    value_name: &str,
    value: u32,
) -> Win32Result<()> {
    let key = create_subkey(hive, view, subkey, KEY_WRITE)?;
    let name_w = str_to_wide_null(value_name)?;
    let le_bytes = value.to_le_bytes();

    // SAFETY: `le_bytes` is a 4-byte `REG_DWORD` value.
    let status =
        unsafe { RegSetValueExW(key.0, name_w.as_ptr(), 0, REG_DWORD, le_bytes.as_ptr(), 4) };
    if status != ERROR_SUCCESS {
        return Err(Win32Error::from_win32_code(
            "RegSetValueExW(REG_DWORD)",
            status,
        ));
    }
    Ok(())
}

/// Reads a `REG_SZ` or `REG_EXPAND_SZ` registry value, returning `Ok(None)` if key or value is absent.
pub fn reg_read_sz(
    hive: RegHive,
    view: RegView,
    subkey: &str,
    value_name: Option<&str>,
) -> Win32Result<Option<String>> {
    let Some(key) = open_subkey(hive, view, subkey, KEY_READ)? else {
        return Ok(None);
    };
    let name_w = value_name
        .filter(|n| !n.is_empty())
        .map(str_to_wide_null)
        .transpose()?;
    let name_ptr = name_w.as_ref().map_or(ptr::null(), |n| n.as_ptr());

    let mut buf = vec![0u16; 256];
    loop {
        let mut reg_type: REG_VALUE_TYPE = 0;
        let mut cb_data = u32::try_from(buf.len() * 2).unwrap_or(u32::MAX);
        // SAFETY: `buf` is 2-byte aligned and spans `cb_data` writable bytes.
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                name_ptr,
                ptr::null(),
                &mut reg_type,
                buf.as_mut_ptr().cast(),
                &mut cb_data,
            )
        };
        if status == ERROR_MORE_DATA {
            let needed_units = (cb_data as usize).div_ceil(2).max(buf.len() * 2);
            buf.resize(needed_units, 0);
            continue;
        }
        if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
            return Ok(None);
        }
        if status != ERROR_SUCCESS {
            return Err(Win32Error::from_win32_code(
                "RegQueryValueExW(REG_SZ)",
                status,
            ));
        }
        if reg_type != REG_SZ && reg_type != REG_EXPAND_SZ {
            return Ok(None);
        }
        let units = ((cb_data as usize) / 2).min(buf.len());
        return Ok(Some(wide_slice_to_string(&buf[..units])));
    }
}

/// Reads a `REG_DWORD` registry value, returning `Ok(None)` if key or value is absent.
pub fn reg_read_dword(
    hive: RegHive,
    view: RegView,
    subkey: &str,
    value_name: &str,
) -> Win32Result<Option<u32>> {
    let Some(key) = open_subkey(hive, view, subkey, KEY_READ)? else {
        return Ok(None);
    };
    let name_w = str_to_wide_null(value_name)?;
    let mut reg_type: REG_VALUE_TYPE = 0;
    let mut bytes = [0u8; 4];
    let mut cb_data: u32 = 4;

    // SAFETY: `bytes` holds 4 writable bytes for `REG_DWORD`.
    let status = unsafe {
        RegQueryValueExW(
            key.0,
            name_w.as_ptr(),
            ptr::null(),
            &mut reg_type,
            bytes.as_mut_ptr(),
            &mut cb_data,
        )
    };
    if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
        return Ok(None);
    }
    if status != ERROR_SUCCESS {
        return Err(Win32Error::from_win32_code(
            "RegQueryValueExW(REG_DWORD)",
            status,
        ));
    }
    if reg_type != REG_DWORD || cb_data != 4 {
        return Ok(None);
    }
    Ok(Some(u32::from_le_bytes(bytes)))
}

/// Deletes a single named value (or `(Default)` when `None`) under `subkey`, ignoring missing keys/values.
pub fn reg_delete_value(
    hive: RegHive,
    view: RegView,
    subkey: &str,
    value_name: Option<&str>,
) -> Win32Result<()> {
    let Some(key) = open_subkey(hive, view, subkey, KEY_WRITE)? else {
        return Ok(());
    };
    let name_w = value_name
        .filter(|n| !n.is_empty())
        .map(str_to_wide_null)
        .transpose()?;
    // SAFETY: `key.0` is opened with `KEY_WRITE` in `view`.
    let status =
        unsafe { RegDeleteValueW(key.0, name_w.as_ref().map_or(ptr::null(), |n| n.as_ptr())) };
    if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
        return Ok(());
    }
    Err(Win32Error::from_win32_code("RegDeleteValueW", status))
}

/// Recursively deletes `subkey` and all descendants under `hive` in `view`, ignoring missing keys.
pub fn reg_delete_tree(hive: RegHive, view: RegView, subkey: &str) -> Win32Result<()> {
    let trimmed = subkey.trim();
    if trimmed.is_empty() || trimmed.starts_with('\\') || trimmed.ends_with('\\') {
        return Err(Win32Error::InvalidArgument(
            "registry subkey must be non-empty without leading or trailing backslash".into(),
        ));
    }
    if let Some((parent_path, leaf)) = trimmed.rsplit_once('\\') {
        if parent_path.is_empty() || leaf.is_empty() {
            return Err(Win32Error::InvalidArgument(
                "registry subkey must not have empty parent or leaf".into(),
            ));
        }
        let Some(parent_key) = open_subkey(hive, view, parent_path, KEY_ALL_ACCESS)? else {
            return Ok(());
        };
        let leaf_w = str_to_wide_null(leaf)?;
        // SAFETY: `parent_key` was opened with `view` so `RegDeleteTreeW` targets the exact 32/64 view.
        let status = unsafe { RegDeleteTreeW(parent_key.0, leaf_w.as_ptr()) };
        if status == ERROR_SUCCESS
            || status == ERROR_FILE_NOT_FOUND
            || status == ERROR_PATH_NOT_FOUND
        {
            return Ok(());
        }
        return Err(Win32Error::from_win32_code("RegDeleteTreeW", status));
    }

    let subkey_w = str_to_wide_null(trimmed)?;
    if view == RegView::Default {
        // SAFETY: `hive.as_raw()` is a valid predefined root key and `subkey_w` is NUL-terminated.
        let status = unsafe { RegDeleteTreeW(hive.as_raw(), subkey_w.as_ptr()) };
        if status == ERROR_SUCCESS
            || status == ERROR_FILE_NOT_FOUND
            || status == ERROR_PATH_NOT_FOUND
        {
            return Ok(());
        }
        return Err(Win32Error::from_win32_code("RegDeleteTreeW", status));
    }

    let mut view_root: HKEY = ptr::null_mut();
    // SAFETY: Opens root hive with explicit WOW64 view flag.
    let open_status = unsafe {
        RegOpenKeyExW(
            hive.as_raw(),
            ptr::null(),
            0,
            KEY_ALL_ACCESS | view.sam_flag(),
            &mut view_root,
        )
    };
    if open_status != ERROR_SUCCESS {
        return Err(Win32Error::from_win32_code(
            "RegOpenKeyExW(root)",
            open_status,
        ));
    }
    let root_guard = OwnedHKey(view_root);
    // SAFETY: `root_guard` carries `view.sam_flag()`.
    let status = unsafe { RegDeleteTreeW(root_guard.0, subkey_w.as_ptr()) };
    if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
        return Ok(());
    }
    Err(Win32Error::from_win32_code("RegDeleteTreeW", status))
}

/// Writes Native Messaging manifest paths across `keys`.
///
/// When `per_machine` is `true`, writes BOTH `KEY_WOW64_64KEY` and `KEY_WOW64_32KEY` under
/// `HKLM` (Chromium on x64 reads `WOW6432Node` while Gecko reads native 64-bit) and removes
/// stale `HKCU` entries pointing inside `ShihabMehediIDM` so they cannot shadow `HKLM`.
pub fn write_native_host_keys(
    keys: &[&str],
    manifest_path: &Path,
    per_machine: bool,
) -> Win32Result<()> {
    let manifest_str = manifest_path.to_str().ok_or_else(|| {
        Win32Error::PathUnsafe("non-UTF-8 native messaging manifest path".to_string())
    })?;

    if per_machine {
        for view in [RegView::Wow64_64, RegView::Wow64_32] {
            for &key in keys {
                reg_write_sz(RegHive::LocalMachine, view, key, None, manifest_str)?;
            }
        }
        for &key in keys {
            if let Ok(Some(existing)) =
                reg_read_sz(RegHive::CurrentUser, RegView::Default, key, None)
                && existing.to_ascii_lowercase().contains("shihabmehediidm")
            {
                let _ = reg_delete_tree(RegHive::CurrentUser, RegView::Default, key);
            }
        }
        return Ok(());
    }

    for &key in keys {
        reg_write_sz(
            RegHive::CurrentUser,
            RegView::Default,
            key,
            None,
            manifest_str,
        )?;
    }
    Ok(())
}

/// Removes Native Messaging Host registry keys from `HKCU` (and optionally both `HKLM` views).
pub fn remove_native_host_keys(keys: &[&str], include_hklm: bool) -> Win32Result<()> {
    for &key in keys {
        reg_delete_tree(RegHive::CurrentUser, RegView::Default, key)?;
        if include_hklm {
            let _ = reg_delete_tree(RegHive::LocalMachine, RegView::Wow64_64, key);
            let _ = reg_delete_tree(RegHive::LocalMachine, RegView::Wow64_32, key);
        }
    }
    Ok(())
}

/// Registers `HKCU\...\Run\MHSDownloadManager` = `"<exe_path>" --shihab-minimized`.
pub fn set_run_startup_entry(exe_path: &Path) -> Win32Result<()> {
    let exe_str = exe_path
        .to_str()
        .ok_or_else(|| Win32Error::PathUnsafe("non-UTF-8 exe path".to_string()))?;
    let cmd = format!("{} --shihab-minimized", quote_windows_arg(exe_str));
    let _ = reg_delete_value(
        RegHive::CurrentUser,
        RegView::Default,
        RUN_REG_KEY,
        Some(LEGACY_RUN_VALUE_NAME),
    );
    reg_write_sz(
        RegHive::CurrentUser,
        RegView::Default,
        RUN_REG_KEY,
        Some(RUN_VALUE_NAME),
        &cmd,
    )
}

/// Removes `MHSDownloadManager` and legacy `MHS_Download_Manager` from `HKCU\...\Run`.
pub fn remove_run_startup_entry() -> Win32Result<()> {
    reg_delete_value(
        RegHive::CurrentUser,
        RegView::Default,
        RUN_REG_KEY,
        Some(RUN_VALUE_NAME),
    )?;
    reg_delete_value(
        RegHive::CurrentUser,
        RegView::Default,
        RUN_REG_KEY,
        Some(LEGACY_RUN_VALUE_NAME),
    )?;
    Ok(())
}

/// Returns `true` if either `MHSDownloadManager` or `MHS_Download_Manager` exists under `HKCU\...\Run`.
pub fn has_run_startup_entry() -> bool {
    reg_read_sz(
        RegHive::CurrentUser,
        RegView::Default,
        RUN_REG_KEY,
        Some(RUN_VALUE_NAME),
    )
    .ok()
    .flatten()
    .is_some()
        || reg_read_sz(
            RegHive::CurrentUser,
            RegView::Default,
            RUN_REG_KEY,
            Some(LEGACY_RUN_VALUE_NAME),
        )
        .ok()
        .flatten()
        .is_some()
}

/// Writes the Windows Installed Apps (`Uninstall`) registry entry under `HKCU` or 64-bit `HKLM`.
pub fn write_uninstall_entry(hive: RegHive, entry: &UninstallEntry<'_>) -> Win32Result<()> {
    let view = match hive {
        RegHive::LocalMachine => RegView::Wow64_64,
        RegHive::CurrentUser | RegHive::ClassesRoot => RegView::Default,
    };
    let install_str = entry
        .install_dir
        .to_str()
        .ok_or_else(|| Win32Error::PathUnsafe("non-UTF-8 install_dir".to_string()))?;
    let exe_str = entry
        .main_exe_path
        .to_str()
        .ok_or_else(|| Win32Error::PathUnsafe("non-UTF-8 main_exe_path".to_string()))?;
    let uninst_str = entry
        .uninstaller_exe_path
        .to_str()
        .ok_or_else(|| Win32Error::PathUnsafe("non-UTF-8 uninstaller_exe_path".to_string()))?;

    let display_icon = format!("{},0", quote_windows_arg(exe_str));
    let uninstall_cmd = format!("{} --shihab-uninstall", quote_windows_arg(uninst_str));
    let quiet_cmd = format!(
        "{} --shihab-uninstall --shihab-silent",
        quote_windows_arg(uninst_str)
    );

    reg_write_sz(
        hive,
        view,
        UNINSTALL_REG_KEY,
        Some("DisplayName"),
        entry.display_name,
    )?;
    reg_write_sz(
        hive,
        view,
        UNINSTALL_REG_KEY,
        Some("DisplayVersion"),
        entry.display_version,
    )?;
    reg_write_sz(
        hive,
        view,
        UNINSTALL_REG_KEY,
        Some("Publisher"),
        entry.publisher,
    )?;
    reg_write_sz(
        hive,
        view,
        UNINSTALL_REG_KEY,
        Some("DisplayIcon"),
        &display_icon,
    )?;
    reg_write_sz(
        hive,
        view,
        UNINSTALL_REG_KEY,
        Some("InstallLocation"),
        install_str,
    )?;
    reg_write_sz(
        hive,
        view,
        UNINSTALL_REG_KEY,
        Some("UninstallString"),
        &uninstall_cmd,
    )?;
    reg_write_sz(
        hive,
        view,
        UNINSTALL_REG_KEY,
        Some("QuietUninstallString"),
        &quiet_cmd,
    )?;
    reg_write_sz(
        hive,
        view,
        UNINSTALL_REG_KEY,
        Some("URLInfoAbout"),
        entry.url_info_about,
    )?;
    reg_write_dword(hive, view, UNINSTALL_REG_KEY, "NoModify", 1)?;
    reg_write_dword(hive, view, UNINSTALL_REG_KEY, "NoRepair", 1)?;
    reg_write_dword(
        hive,
        view,
        UNINSTALL_REG_KEY,
        "EstimatedSize",
        entry.estimated_size_kb.max(512),
    )?;

    if hive == RegHive::LocalMachine {
        let _ = reg_delete_tree(RegHive::CurrentUser, RegView::Default, UNINSTALL_REG_KEY);
    }
    Ok(())
}

/// Reads `InstallLocation` from the Uninstall key under `(hive, view)`.
pub fn read_uninstall_install_location(
    hive: RegHive,
    view: RegView,
) -> Win32Result<Option<PathBuf>> {
    let raw = reg_read_sz(hive, view, UNINSTALL_REG_KEY, Some("InstallLocation"))?;
    Ok(raw.and_then(|s| {
        let trimmed = s.trim();
        (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
    }))
}

/// Removes the Installed Apps (`Uninstall`) registry entry from `HKCU` (and optionally both `HKLM` views).
pub fn remove_uninstall_entry(include_hklm: bool) -> Win32Result<()> {
    reg_delete_tree(RegHive::CurrentUser, RegView::Default, UNINSTALL_REG_KEY)?;
    if include_hklm {
        let _ = reg_delete_tree(RegHive::LocalMachine, RegView::Wow64_64, UNINSTALL_REG_KEY);
        let _ = reg_delete_tree(RegHive::LocalMachine, RegView::Wow64_32, UNINSTALL_REG_KEY);
    }
    Ok(())
}

/// Registers `magnet:` URI scheme and `.torrent` file association under `hive`.
pub fn register_magnet_and_torrent(hive: RegHive, exe_path: &Path) -> Win32Result<()> {
    let exe_str = exe_path
        .to_str()
        .ok_or_else(|| Win32Error::PathUnsafe("non-UTF-8 exe_path".to_string()))?;
    let quoted = quote_windows_arg(exe_str);
    let icon = format!("{quoted},0");
    let open_cmd = format!("{quoted} \"%1\"");

    reg_write_sz(
        hive,
        RegView::Default,
        CLASSES_MAGNET_KEY,
        None,
        "URL:Magnet Protocol (MHS Download Manager)",
    )?;
    reg_write_sz(
        hive,
        RegView::Default,
        CLASSES_MAGNET_KEY,
        Some("URL Protocol"),
        "",
    )?;
    reg_write_sz(
        hive,
        RegView::Default,
        &format!(r"{CLASSES_MAGNET_KEY}\DefaultIcon"),
        None,
        &icon,
    )?;
    reg_write_sz(
        hive,
        RegView::Default,
        &format!(r"{CLASSES_MAGNET_KEY}\shell\open\command"),
        None,
        &open_cmd,
    )?;

    reg_write_sz(
        hive,
        RegView::Default,
        CLASSES_TORRENT_EXT_KEY,
        None,
        CLASSES_TORRENT_PROGID,
    )?;
    reg_write_sz(
        hive,
        RegView::Default,
        CLASSES_TORRENT_EXT_KEY,
        Some("Content Type"),
        "application/x-bittorrent",
    )?;
    reg_write_sz(
        hive,
        RegView::Default,
        CLASSES_TORRENT_PROGID_KEY,
        None,
        "BitTorrent Metadata File (MHS Download Manager)",
    )?;
    reg_write_sz(
        hive,
        RegView::Default,
        &format!(r"{CLASSES_TORRENT_PROGID_KEY}\DefaultIcon"),
        None,
        &icon,
    )?;
    reg_write_sz(
        hive,
        RegView::Default,
        &format!(r"{CLASSES_TORRENT_PROGID_KEY}\shell\open\command"),
        None,
        &open_cmd,
    )?;

    if hive == RegHive::LocalMachine {
        let _ = unregister_magnet_and_torrent(RegHive::CurrentUser);
    }
    Ok(())
}

/// Unregisters `magnet:` (only if pointing to `mdm.exe`) and `.torrent` / `MHSDownloadManager.Torrent`.
pub fn unregister_magnet_and_torrent(hive: RegHive) -> Win32Result<()> {
    if let Ok(Some(cmd)) = reg_read_sz(
        hive,
        RegView::Default,
        &format!(r"{CLASSES_MAGNET_KEY}\shell\open\command"),
        None,
    ) && cmd.to_ascii_lowercase().contains("mdm.exe")
    {
        let _ = reg_delete_tree(hive, RegView::Default, CLASSES_MAGNET_KEY);
    }

    if let Ok(Some(progid)) = reg_read_sz(hive, RegView::Default, CLASSES_TORRENT_EXT_KEY, None)
        && progid.eq_ignore_ascii_case(CLASSES_TORRENT_PROGID)
    {
        let _ = reg_delete_value(hive, RegView::Default, CLASSES_TORRENT_EXT_KEY, None);
    }

    let _ = reg_delete_tree(hive, RegView::Default, CLASSES_TORRENT_PROGID_KEY);
    Ok(())
}
