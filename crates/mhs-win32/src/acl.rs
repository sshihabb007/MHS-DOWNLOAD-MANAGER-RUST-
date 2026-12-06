use std::ffi::OsString;
use std::fs::File;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{FromRawHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::ptr;

use windows_sys::Win32::Foundation::{
    ERROR_BUFFER_OVERFLOW, ERROR_FILE_EXISTS, ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS,
    GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW, SE_FILE_OBJECT,
    SetEntriesInAclW, SetNamedSecurityInfoW, SetSecurityInfo, TRUSTEE_IS_SID, TRUSTEE_IS_USER,
    TRUSTEE_IS_WELL_KNOWN_GROUP, TRUSTEE_W,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACCESS_DENIED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION,
    AclSizeInformation, CONTAINER_INHERIT_ACE, CreateWellKnownSid, DACL_SECURITY_INFORMATION,
    GetAce, GetAclInformation, GetLengthSid, GetSecurityDescriptorControl, GetTokenInformation,
    InitializeSecurityDescriptor, IsValidSid, OBJECT_INHERIT_ACE,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
    SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SECURITY_MAX_SID_SIZE, SetSecurityDescriptorControl,
    SetSecurityDescriptorDacl, TOKEN_QUERY, TOKEN_USER, TokenUser, WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateFileW, FILE_ALL_ACCESS, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FileAttributeTagInfo,
    GetFileInformationByHandleEx, OPEN_EXISTING, SetEndOfFile, WRITE_DAC,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::System::WindowsProgramming::{GetComputerNameW, GetUserNameW};
use windows_sys::Win32::UI::Shell::{FOLDERID_LocalAppData, SHGetKnownFolderPath};

use crate::error::{OwnedHandle, Win32Error, Win32Result, path_to_wide_null, wide_slice_to_string};
use crate::fs_ops::{has_reparse_point_in_path, strip_verbatim_prefix};

struct LocalFreeAcl(*mut ACL);

impl Drop for LocalFreeAcl {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `SetEntriesInAclW` via `LocalAlloc`.
            unsafe {
                LocalFree(self.0.cast());
            }
            self.0 = ptr::null_mut();
        }
    }
}

struct CoTaskMemWide(*mut u16);

impl Drop for CoTaskMemWide {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `SHGetKnownFolderPath` via `CoTaskMemAlloc`.
            unsafe {
                CoTaskMemFree(self.0.cast());
            }
            self.0 = ptr::null_mut();
        }
    }
}

fn current_process_user_sid() -> Win32Result<Vec<u32>> {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: `GetCurrentProcess()` returns a valid pseudo-handle; `token` receives the token handle.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(Win32Error::from_last_error("OpenProcessToken"));
    }
    let token_guard = OwnedHandle::new("OpenProcessToken", token)?;

    let mut needed = 0u32;
    // SAFETY: Querying required buffer length with null output buffer.
    let _ = unsafe {
        GetTokenInformation(
            token_guard.as_raw(),
            TokenUser,
            ptr::null_mut(),
            0,
            &mut needed,
        )
    };
    let err = unsafe { GetLastError() };
    if err != ERROR_INSUFFICIENT_BUFFER && needed == 0 {
        return Err(Win32Error::from_win32_code(
            "GetTokenInformation(size)",
            err,
        ));
    }

    // `Vec<usize>` guarantees 8-byte alignment on x64 for `TOKEN_USER`.
    let word_count = (needed as usize)
        .div_ceil(std::mem::size_of::<usize>())
        .max(1);
    let mut buf = vec![0usize; word_count];
    let byte_cap = u32::try_from(buf.len() * std::mem::size_of::<usize>()).unwrap_or(u32::MAX);
    // SAFETY: `buf` is pointer-aligned (`usize`) and spans `byte_cap` writable bytes for `TOKEN_USER`.
    let ok = unsafe {
        GetTokenInformation(
            token_guard.as_raw(),
            TokenUser,
            buf.as_mut_ptr().cast(),
            byte_cap,
            &mut needed,
        )
    };
    if ok == 0 {
        return Err(Win32Error::from_last_error(
            "GetTokenInformation(TokenUser)",
        ));
    }

    if (needed as usize) < std::mem::size_of::<TOKEN_USER>()
        || buf.len() * std::mem::size_of::<usize>() < std::mem::size_of::<TOKEN_USER>()
    {
        return Err(Win32Error::InvalidArgument(
            "TOKEN_USER buffer smaller than struct".to_string(),
        ));
    }
    // SAFETY: `buf` is `usize`-aligned and populated by `GetTokenInformation`.
    let token_user = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
    let sid = token_user.User.Sid;
    // SAFETY: Checks validity and byte length of returned SID.
    if sid.is_null() || unsafe { IsValidSid(sid) } == 0 {
        return Err(Win32Error::InvalidArgument("invalid user SID".to_string()));
    }
    // SAFETY: `sid` was validated by `IsValidSid`.
    let sid_len = unsafe { GetLengthSid(sid) } as usize;
    let mut sid_words = vec![0u32; sid_len.div_ceil(std::mem::size_of::<u32>()).max(1)];
    // SAFETY: `sid` points to `sid_len` readable bytes inside `buf`, and `sid_words` is `u32`-aligned
    // with `sid_words.len() * 4 >= sid_len` writable bytes.
    unsafe {
        ptr::copy_nonoverlapping(
            sid.cast::<u8>(),
            sid_words.as_mut_ptr().cast::<u8>(),
            sid_len,
        );
    }
    Ok(sid_words)
}

fn local_system_sid() -> Win32Result<Vec<u32>> {
    let mut size = SECURITY_MAX_SID_SIZE;
    // `Vec<u32>` guarantees 4-byte `SID` alignment for `PSID`.
    let mut buf = vec![0u32; (size as usize).div_ceil(std::mem::size_of::<u32>())];
    // SAFETY: `buf` is 4-byte aligned with `size` writable bytes for `CreateWellKnownSid`.
    let ok = unsafe {
        CreateWellKnownSid(
            WinLocalSystemSid,
            ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if ok == 0 {
        return Err(Win32Error::from_last_error(
            "CreateWellKnownSid(LocalSystem)",
        ));
    }
    buf.truncate((size as usize).div_ceil(std::mem::size_of::<u32>()));
    Ok(buf)
}

fn build_restricted_dacl(inheritance_flags: u32) -> Win32Result<LocalFreeAcl> {
    let mut user_sid = current_process_user_sid()?;
    let mut sys_sid = local_system_sid()?;

    let eas = [
        EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_ALL_ACCESS,
            grfAccessMode: GRANT_ACCESS,
            grfInheritance: inheritance_flags,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: ptr::null_mut(),
                MultipleTrusteeOperation: 0,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_USER,
                ptstrName: user_sid.as_mut_ptr().cast(),
            },
        },
        EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_ALL_ACCESS,
            grfAccessMode: GRANT_ACCESS,
            grfInheritance: inheritance_flags,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: ptr::null_mut(),
                MultipleTrusteeOperation: 0,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_WELL_KNOWN_GROUP,
                ptstrName: sys_sid.as_mut_ptr().cast(),
            },
        },
    ];

    let mut pacl: *mut ACL = ptr::null_mut();
    // SAFETY: `eas` references valid SID buffers; `pacl` receives a `LocalAlloc` ACL.
    let status =
        unsafe { SetEntriesInAclW(eas.len() as u32, eas.as_ptr(), ptr::null(), &mut pacl) };
    if status != ERROR_SUCCESS {
        return Err(Win32Error::from_win32_code("SetEntriesInAclW", status));
    }
    if pacl.is_null() {
        return Err(Win32Error::InvalidHandle("SetEntriesInAclW"));
    }
    Ok(LocalFreeAcl(pacl))
}

/// Creates (or truncates) `path` with a protected DACL granting `FILE_ALL_ACCESS` **ONLY** to
/// the current user SID and `LocalSystem` (`S-1-5-18`), passed directly via `SECURITY_ATTRIBUTES`
/// into `CreateFileW` (zero post-creation ACL race window).
///
/// Refuses any path containing an NTFS reparse point or junction (`SEC-02`).
pub fn create_restricted_file(path: &Path) -> Win32Result<File> {
    if has_reparse_point_in_path(path) {
        return Err(Win32Error::ReparsePointDetected(
            path.to_string_lossy().into_owned(),
        ));
    }

    let path_wide = path_to_wide_null(path)?;
    let dacl_guard = build_restricted_dacl(0)?;

    // SAFETY: Zeroed `SECURITY_DESCRIPTOR` initialized immediately below.
    let mut sd: SECURITY_DESCRIPTOR = unsafe { std::mem::zeroed() };
    let sd_ptr =
        (&mut sd as *mut SECURITY_DESCRIPTOR).cast::<std::ffi::c_void>() as PSECURITY_DESCRIPTOR;

    // SAFETY: `sd_ptr` points to valid descriptor storage; `dacl_guard.0` stays alive across `CreateFileW`.
    if unsafe { InitializeSecurityDescriptor(sd_ptr, 1) } == 0 {
        return Err(Win32Error::from_last_error("InitializeSecurityDescriptor"));
    }
    // SAFETY: Attaches non-defaulted explicit DACL to `sd_ptr`.
    if unsafe { SetSecurityDescriptorDacl(sd_ptr, 1, dacl_guard.0, 0) } == 0 {
        return Err(Win32Error::from_last_error("SetSecurityDescriptorDacl"));
    }
    // SAFETY: Marks DACL protected (`SE_DACL_PROTECTED`) so parent inheritance is blocked atomically.
    if unsafe { SetSecurityDescriptorControl(sd_ptr, SE_DACL_PROTECTED, SE_DACL_PROTECTED) } == 0 {
        return Err(Win32Error::from_last_error("SetSecurityDescriptorControl"));
    }

    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd_ptr,
        bInheritHandle: 0,
    };

    // SAFETY: Try `CREATE_NEW` first so `SECURITY_ATTRIBUTES` takes effect atomically at creation.
    let raw_new = unsafe {
        CreateFileW(
            path_wide.as_ptr(),
            GENERIC_READ | GENERIC_WRITE | WRITE_DAC,
            FILE_SHARE_READ,
            &sa,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        )
    };
    if let Some(owned) = OwnedHandle::from_non_null(raw_new) {
        // SAFETY: `owned.into_raw()` transfers unique ownership of a newly created file handle into `File`.
        return Ok(unsafe { File::from_raw_handle(owned.into_raw() as RawHandle) });
    }

    let create_err = unsafe { GetLastError() };
    if create_err != ERROR_FILE_EXISTS {
        return Err(Win32Error::from_win32_code(
            "CreateFileW(restricted, CREATE_NEW)",
            create_err,
        ));
    }

    // File already existed (or raced): open WITH `FILE_FLAG_OPEN_REPARSE_POINT` so we never follow
    // a leaf symlink, verify the handle itself is not a reparse point, harden DACL, then truncate.
    // SAFETY: `path_wide` is NUL-terminated UTF-16; `FILE_FLAG_OPEN_REPARSE_POINT` avoids target traversal.
    let raw_existing = unsafe {
        CreateFileW(
            path_wide.as_ptr(),
            GENERIC_READ | GENERIC_WRITE | WRITE_DAC,
            FILE_SHARE_READ,
            ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    let owned = OwnedHandle::new("CreateFileW(restricted, OPEN_EXISTING)", raw_existing)?;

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

    // SAFETY: Sets protected DACL directly on the verified non-reparse file handle.
    let sec_status = unsafe {
        SetSecurityInfo(
            owned.as_raw(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            dacl_guard.0,
            ptr::null_mut(),
        )
    };
    if sec_status != ERROR_SUCCESS {
        return Err(Win32Error::from_win32_code("SetSecurityInfo", sec_status));
    }

    // SAFETY: File pointer is at offset 0 on freshly opened handle; truncates existing content safely.
    if unsafe { SetEndOfFile(owned.as_raw()) } == 0 {
        return Err(Win32Error::from_last_error("SetEndOfFile"));
    }

    // SAFETY: `owned.into_raw()` transfers unique ownership of a verified regular file handle into `File`.
    Ok(unsafe { File::from_raw_handle(owned.into_raw() as RawHandle) })
}

fn apply_restricted_acl_with_flags(path: &Path, inheritance_flags: u32) -> Win32Result<()> {
    if has_reparse_point_in_path(path) {
        return Err(Win32Error::ReparsePointDetected(
            path.to_string_lossy().into_owned(),
        ));
    }
    let path_wide = path_to_wide_null(path)?;
    let dacl_guard = build_restricted_dacl(inheritance_flags)?;

    // SAFETY: `path_wide` is NUL-terminated UTF-16 and `dacl_guard.0` is a valid ACL.
    let status = unsafe {
        SetNamedSecurityInfoW(
            path_wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            dacl_guard.0,
            ptr::null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(Win32Error::from_win32_code("SetNamedSecurityInfoW", status));
    }
    Ok(())
}

/// Applies a protected DACL (`SE_DACL_PROTECTED`) granting `FILE_ALL_ACCESS` only to the
/// current user and `LocalSystem` (`S-1-5-18`) onto an existing file (refusing reparse points).
pub fn apply_restricted_file_acl(path: &Path) -> Win32Result<()> {
    apply_restricted_acl_with_flags(path, 0)
}

/// Applies a protected inheritable DACL (`SE_DACL_PROTECTED`, `CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE`)
/// granting `FILE_ALL_ACCESS` only to the current user and `LocalSystem` (`S-1-5-18`) onto an
/// existing directory (refusing reparse points).
pub fn apply_restricted_dir_acl(path: &Path) -> Win32Result<()> {
    apply_restricted_acl_with_flags(path, CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE)
}

/// Returns the UPPERCASE <= 15-char NetBIOS computer name via `GetComputerNameW`
/// matching .NET `Environment.MachineName` (Trap 2).
pub fn get_netbios_computer_name() -> Win32Result<String> {
    let mut cap = 32u32;
    loop {
        let mut buf = vec![0u16; cap as usize];
        let mut len = cap;
        // SAFETY: `buf` has `len` writable UTF-16 code units.
        let ok = unsafe { GetComputerNameW(buf.as_mut_ptr(), &mut len) };
        if ok != 0 {
            let slice_len = (len as usize).min(buf.len());
            let raw = wide_slice_to_string(&buf[..slice_len]);
            return Ok(raw.to_uppercase());
        }
        // SAFETY: Reads error from `GetComputerNameW`.
        let err = unsafe { GetLastError() };
        if err == ERROR_BUFFER_OVERFLOW && len > cap {
            cap = len;
            continue;
        }
        return Err(Win32Error::from_win32_code("GetComputerNameW", err));
    }
}

/// Returns the current Windows user name via `GetUserNameW`.
pub fn get_windows_user_name() -> Win32Result<String> {
    let mut cap = 257u32;
    loop {
        let mut buf = vec![0u16; cap as usize];
        let mut len = cap;
        // SAFETY: `buf` has `len` writable UTF-16 code units.
        let ok = unsafe { GetUserNameW(buf.as_mut_ptr(), &mut len) };
        if ok != 0 {
            // `GetUserNameW` includes the NUL terminator in `len` on success.
            let slice_len = (len as usize).min(buf.len());
            return Ok(wide_slice_to_string(&buf[..slice_len]));
        }
        // SAFETY: Reads error from `GetUserNameW`.
        let err = unsafe { GetLastError() };
        if err == ERROR_INSUFFICIENT_BUFFER && len > cap {
            cap = len;
            continue;
        }
        return Err(Win32Error::from_win32_code("GetUserNameW", err));
    }
}

struct LocalFreeSd(PSECURITY_DESCRIPTOR);

impl Drop for LocalFreeSd {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `GetNamedSecurityInfoW` via `LocalAlloc`.
            unsafe {
                LocalFree(self.0);
            }
            self.0 = ptr::null_mut();
        }
    }
}

struct LocalFreeWide(*mut u16);

impl Drop for LocalFreeWide {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `ConvertSidToStringSidW` via `LocalAlloc`.
            unsafe {
                LocalFree(self.0.cast());
            }
            self.0 = ptr::null_mut();
        }
    }
}

// WinNT.h `ACE_HEADER.AceType` constants (`Win32_System_SystemServices` is not enabled in workspace `windows-sys`).
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const ACCESS_DENIED_ACE_TYPE: u8 = 1;

/// Snapshot of a filesystem object's protected DACL state and ACE SID/mask lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaclInspection {
    pub is_protected: bool,
    /// `ACCESS_ALLOWED_ACE_TYPE` entries (`(sid_string, access_mask)`).
    pub aces: Vec<(String, u32)>,
    /// `ACCESS_DENIED_ACE_TYPE` entries (`(sid_string, access_mask)`).
    pub denied_aces: Vec<(String, u32)>,
    pub current_user_sid: String,
}

fn sid_ptr_to_string(sid: PSID) -> Win32Result<String> {
    let mut sid_str_ptr: *mut u16 = ptr::null_mut();
    // SAFETY: `sid` is a valid Win32 SID pointer; output is freed via `LocalFreeWide`.
    if unsafe { ConvertSidToStringSidW(sid, &mut sid_str_ptr) } == 0 {
        return Err(Win32Error::from_last_error("ConvertSidToStringSidW"));
    }
    let _guard = LocalFreeWide(sid_str_ptr);
    if sid_str_ptr.is_null() {
        return Err(Win32Error::InvalidHandle("ConvertSidToStringSidW"));
    }
    let mut len = 0usize;
    // SAFETY: `ConvertSidToStringSidW` guarantees NUL termination.
    unsafe {
        while *sid_str_ptr.add(len) != 0 {
            len += 1;
        }
    }
    // SAFETY: `sid_str_ptr` contains `len` readable UTF-16 code units.
    let slice = unsafe { std::slice::from_raw_parts(sid_str_ptr, len) };
    Ok(String::from_utf16_lossy(slice))
}

/// Inspects the DACL control flag (`SE_DACL_PROTECTED`) and allowed SID/access-mask entries of `path`.
pub fn inspect_file_dacl(path: &Path) -> Win32Result<DaclInspection> {
    let user_sid_words = current_process_user_sid()?;
    let current_user_sid = sid_ptr_to_string(user_sid_words.as_ptr() as PSID)?;

    let path_wide = path_to_wide_null(path)?;
    let mut pdacl: *mut ACL = ptr::null_mut();
    let mut psd: PSECURITY_DESCRIPTOR = ptr::null_mut();

    // SAFETY: `path_wide` is NUL-terminated UTF-16; `psd` is wrapped in `LocalFreeSd`.
    let status = unsafe {
        GetNamedSecurityInfoW(
            path_wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut pdacl,
            ptr::null_mut(),
            &mut psd,
        )
    };
    let _sd_guard = LocalFreeSd(psd);
    if status != ERROR_SUCCESS {
        return Err(Win32Error::from_win32_code("GetNamedSecurityInfoW", status));
    }

    let mut control: u16 = 0;
    let mut revision: u32 = 0;
    // SAFETY: `psd` is valid for reading its security descriptor control bits.
    if unsafe { GetSecurityDescriptorControl(psd, &mut control, &mut revision) } == 0 {
        return Err(Win32Error::from_last_error("GetSecurityDescriptorControl"));
    }
    if pdacl.is_null() {
        return Err(Win32Error::InvalidHandle("GetNamedSecurityInfoW(DACL)"));
    }

    let mut size_info = ACL_SIZE_INFORMATION {
        AceCount: 0,
        AclBytesInUse: 0,
        AclBytesFree: 0,
    };
    // SAFETY: `size_info` matches `AclSizeInformation`.
    let ok_acl = unsafe {
        GetAclInformation(
            pdacl,
            (&mut size_info as *mut ACL_SIZE_INFORMATION).cast(),
            std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    };
    if ok_acl == 0 {
        return Err(Win32Error::from_last_error("GetAclInformation"));
    }

    let mut aces = Vec::with_capacity(size_info.AceCount as usize);
    let mut denied_aces = Vec::new();
    for idx in 0..size_info.AceCount {
        let mut ace_ptr: *mut std::ffi::c_void = ptr::null_mut();
        // SAFETY: `idx < size_info.AceCount` within valid `pdacl`.
        if unsafe { GetAce(pdacl, idx, &mut ace_ptr) } == 0 {
            return Err(Win32Error::from_last_error("GetAce"));
        }
        if ace_ptr.is_null() {
            return Err(Win32Error::InvalidHandle("GetAce"));
        }
        // SAFETY: Every Win32 ACE begins with `ACE_HEADER` within valid ACL bounds.
        let header = unsafe { &*(ace_ptr as *const ACE_HEADER) };
        match header.AceType {
            ACCESS_ALLOWED_ACE_TYPE => {
                if (header.AceSize as usize) < std::mem::size_of::<ACCESS_ALLOWED_ACE>() {
                    return Err(Win32Error::InvalidArgument(
                        "truncated ACCESS_ALLOWED_ACE".to_string(),
                    ));
                }
                // SAFETY: `header.AceType == ACCESS_ALLOWED_ACE_TYPE` and `AceSize` covers `ACCESS_ALLOWED_ACE`.
                let ace = unsafe { &*(ace_ptr as *const ACCESS_ALLOWED_ACE) };
                let sid_ptr = (&ace.SidStart as *const u32) as PSID;
                let sid_string = sid_ptr_to_string(sid_ptr)?;
                aces.push((sid_string, ace.Mask));
            }
            ACCESS_DENIED_ACE_TYPE => {
                if (header.AceSize as usize) < std::mem::size_of::<ACCESS_DENIED_ACE>() {
                    return Err(Win32Error::InvalidArgument(
                        "truncated ACCESS_DENIED_ACE".to_string(),
                    ));
                }
                // SAFETY: `header.AceType == ACCESS_DENIED_ACE_TYPE` and `AceSize` covers `ACCESS_DENIED_ACE`.
                let ace = unsafe { &*(ace_ptr as *const ACCESS_DENIED_ACE) };
                let sid_ptr = (&ace.SidStart as *const u32) as PSID;
                let sid_string = sid_ptr_to_string(sid_ptr)?;
                denied_aces.push((sid_string, ace.Mask));
            }
            _ => {
                // Skip non-standard/object/audit ACE types rather than misinterpreting their layout as `ACCESS_ALLOWED_ACE`.
            }
        }
    }

    Ok(DaclInspection {
        is_protected: (control & SE_DACL_PROTECTED) != 0,
        aces,
        denied_aces,
        current_user_sid,
    })
}

/// Returns `%LOCALAPPDATA%` via `SHGetKnownFolderPath(FOLDERID_LocalAppData)` with no trailing backslash.
pub fn get_local_app_data_dir() -> Win32Result<PathBuf> {
    let mut raw_ptr: *mut u16 = ptr::null_mut();
    // SAFETY: `FOLDERID_LocalAppData` is static; `raw_ptr` receives a `CoTaskMem` string freed on drop.
    let hr =
        unsafe { SHGetKnownFolderPath(&FOLDERID_LocalAppData, 0, ptr::null_mut(), &mut raw_ptr) };
    if hr < 0 {
        return Err(Win32Error::from_hresult(
            "SHGetKnownFolderPath(FOLDERID_LocalAppData)",
            hr,
        ));
    }
    let _guard = CoTaskMemWide(raw_ptr);
    if raw_ptr.is_null() {
        return Err(Win32Error::InvalidHandle("SHGetKnownFolderPath"));
    }

    let mut len = 0usize;
    // SAFETY: `SHGetKnownFolderPath` returns a NUL-terminated UTF-16 string.
    unsafe {
        while *raw_ptr.add(len) != 0 {
            len += 1;
        }
    }
    // SAFETY: `raw_ptr` has `len` readable UTF-16 units.
    let slice = unsafe { std::slice::from_raw_parts(raw_ptr, len) };
    let trimmed_slice = if matches!(slice.last().copied(), Some(0x5C | 0x2F))
        && !(slice.len() == 3 && slice.get(1).copied() == Some(b':' as u16))
    {
        &slice[..slice.len() - 1]
    } else {
        slice
    };
    Ok(strip_verbatim_prefix(&PathBuf::from(OsString::from_wide(
        trimmed_slice,
    ))))
}
