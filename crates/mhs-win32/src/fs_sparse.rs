use std::cell::RefCell;
use std::ffi::c_void;
use std::path::Path;
use std::ptr;

use windows_sys::Win32::Foundation::{
    ERROR_HANDLE_EOF, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, GetLastError,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_END_OF_FILE_INFO, FILE_FLAG_OVERLAPPED,
    FILE_SHARE_READ, FileEndOfFileInfo, FlushFileBuffers, GetFileSizeEx, OPEN_ALWAYS, ReadFile,
    SetFileInformationByHandle, WriteFile,
};
use windows_sys::Win32::System::IO::{DeviceIoControl, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;
use windows_sys::Win32::System::Threading::CreateEventW;

use crate::error::{OwnedHandle, Win32Error, Win32Result, path_to_wide_null};
use crate::fs_ops::has_reparse_point_in_path;

/// Thread-safe positioned Win32 file opened with `FILE_FLAG_OVERLAPPED` and optional
/// NTFS sparse allocation (`FSCTL_SET_SPARSE`).
///
/// Every `write_all_at` and `read_exact_at` call allocates its own stack `OVERLAPPED` and
/// manual-reset kernel event so concurrent segment workers never share a seek cursor or event.
#[derive(Debug)]
pub struct SparsePartFile {
    handle: OwnedHandle,
    sparse: bool,
}

fn create_manual_reset_event() -> Win32Result<OwnedHandle> {
    // SAFETY: Creates an unnamed manual-reset initially non-signaled Win32 event.
    let raw = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    OwnedHandle::new("CreateEventW", raw)
}

thread_local! {
    static THREAD_OVERLAPPED_EVENT: RefCell<Option<OwnedHandle>> = const { RefCell::new(None) };
}

fn with_thread_overlapped_event<T>(
    f: impl FnOnce(windows_sys::Win32::Foundation::HANDLE) -> Win32Result<T>,
) -> Win32Result<T> {
    THREAD_OVERLAPPED_EVENT.with(|slot| {
        if let Ok(mut guard) = slot.try_borrow_mut() {
            if guard.is_none() {
                *guard = Some(create_manual_reset_event()?);
            }
            let raw = guard.as_ref().expect("event initialized").as_raw();
            f(raw)
        } else {
            let ev = create_manual_reset_event()?;
            f(ev.as_raw())
        }
    })
}

fn make_overlapped_raw(offset: u64, event: windows_sys::Win32::Foundation::HANDLE) -> OVERLAPPED {
    // SAFETY: `OVERLAPPED` is a C POD struct whose union fields are set explicitly below.
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.Anonymous.Anonymous.Offset = (offset & 0xFFFF_FFFF) as u32;
    ov.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
    ov.hEvent = event;
    ov
}

fn make_overlapped(offset: u64, event: &OwnedHandle) -> OVERLAPPED {
    make_overlapped_raw(offset, event.as_raw())
}

impl SparsePartFile {
    /// Opens or creates `path` with `FILE_FLAG_OVERLAPPED`, marks it sparse via
    /// `FSCTL_SET_SPARSE` when `enable_sparse` is `true` (falling back silently on filesystems
    /// like FAT32/exFAT that don't support sparse streams), and optionally sets initial length.
    ///
    /// Refuses paths containing NTFS reparse points or junctions.
    pub fn open_or_create(
        path: &Path,
        total_len: Option<u64>,
        enable_sparse: bool,
    ) -> Win32Result<Self> {
        if has_reparse_point_in_path(path) {
            return Err(Win32Error::ReparsePointDetected(
                path.to_string_lossy().into_owned(),
            ));
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
            if has_reparse_point_in_path(path) {
                return Err(Win32Error::ReparsePointDetected(
                    path.to_string_lossy().into_owned(),
                ));
            }
        }

        let path_wide = path_to_wide_null(path)?;
        // SAFETY: `path_wide` is NUL-terminated UTF-16; handle is immediately wrapped in `OwnedHandle`.
        let raw = unsafe {
            CreateFileW(
                path_wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ,
                ptr::null(),
                OPEN_ALWAYS,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        let handle = OwnedHandle::new("CreateFileW(SparsePartFile)", raw)?;

        let mut sparse = false;
        if enable_sparse {
            let ev = create_manual_reset_event()?;
            let mut ov = make_overlapped(0, &ev);
            let mut bytes_returned = 0u32;
            // SAFETY: `FILE_FLAG_OVERLAPPED` handle receives a valid stack `OVERLAPPED` with event.
            let ok = unsafe {
                DeviceIoControl(
                    handle.as_raw(),
                    FSCTL_SET_SPARSE,
                    ptr::null(),
                    0,
                    ptr::null_mut(),
                    0,
                    &mut bytes_returned,
                    &mut ov,
                )
            };
            if ok != 0 {
                let mut transferred = 0u32;
                // SAFETY: Waits for completion if needed; `ov` and `ev` remain alive on stack.
                if unsafe { GetOverlappedResult(handle.as_raw(), &ov, &mut transferred, 1) } != 0 {
                    sparse = true;
                }
            } else if unsafe { GetLastError() } == ERROR_IO_PENDING {
                let mut transferred = 0u32;
                // SAFETY: Waits for pending overlapped ioctl completion.
                if unsafe { GetOverlappedResult(handle.as_raw(), &ov, &mut transferred, 1) } != 0 {
                    sparse = true;
                }
            }
        }

        let file = Self { handle, sparse };
        if let Some(len) = total_len
            && file.len()? != len
        {
            file.set_len(len)?;
        }
        Ok(file)
    }

    /// Returns `true` if `FSCTL_SET_SPARSE` succeeded on this file handle.
    pub fn is_sparse(&self) -> bool {
        self.sparse
    }

    /// Returns the current logical file size via `GetFileSizeEx`.
    pub fn len(&self) -> Win32Result<u64> {
        let mut size = 0i64;
        // SAFETY: `self.handle` is an open file handle and `size` is writable.
        if unsafe { GetFileSizeEx(self.handle.as_raw(), &mut size) } == 0 {
            return Err(Win32Error::from_last_error("GetFileSizeEx"));
        }
        Ok(size.max(0) as u64)
    }

    /// Returns `true` if the file size is 0 bytes.
    pub fn is_empty(&self) -> Win32Result<bool> {
        Ok(self.len()? == 0)
    }

    /// Sets the file's logical end-of-file length atomically without altering any shared file pointer.
    pub fn set_len(&self, len: u64) -> Win32Result<()> {
        let eof = i64::try_from(len)
            .map_err(|_| Win32Error::InvalidArgument("file length exceeds i64::MAX".to_string()))?;
        let info = FILE_END_OF_FILE_INFO { EndOfFile: eof };
        // SAFETY: `info` is `FILE_END_OF_FILE_INFO` matching `FileEndOfFileInfo`.
        let ok = unsafe {
            SetFileInformationByHandle(
                self.handle.as_raw(),
                FileEndOfFileInfo,
                (&info as *const FILE_END_OF_FILE_INFO).cast::<c_void>(),
                std::mem::size_of::<FILE_END_OF_FILE_INFO>() as u32,
            )
        };
        if ok == 0 {
            return Err(Win32Error::from_last_error("SetFileInformationByHandle"));
        }
        Ok(())
    }

    /// Writes the entire `data` slice at byte `offset` using per-call `OVERLAPPED` I/O.
    ///
    /// Safe to invoke concurrently from multiple OS threads on the same `SparsePartFile`.
    pub fn write_all_at(&self, offset: u64, data: &[u8]) -> Win32Result<()> {
        if data.is_empty() {
            return Ok(());
        }

        with_thread_overlapped_event(|ev_raw| {
            let mut written_total = 0usize;

            while written_total < data.len() {
                let cur_off = offset.checked_add(written_total as u64).ok_or_else(|| {
                    Win32Error::InvalidArgument("write offset overflow".to_string())
                })?;
                let chunk = &data[written_total..];
                let chunk_len =
                    u32::try_from(chunk.len().min(64 * 1024 * 1024)).unwrap_or(u32::MAX);

                let mut ov = make_overlapped_raw(cur_off, ev_raw);
                let mut immediate_written = 0u32;

                // SAFETY: `chunk` and `ov` (with thread-cached event) stay alive until completion finishes.
                let ok = unsafe {
                    WriteFile(
                        self.handle.as_raw(),
                        chunk.as_ptr(),
                        chunk_len,
                        &mut immediate_written,
                        &mut ov,
                    )
                };
                let transferred = if ok != 0 && immediate_written > 0 {
                    immediate_written
                } else {
                    if ok == 0 {
                        // SAFETY: Reads error set by `WriteFile`.
                        let err = unsafe { GetLastError() };
                        if err != ERROR_IO_PENDING {
                            return Err(Win32Error::from_win32_code("WriteFile(overlapped)", err));
                        }
                    }

                    let mut completed = 0u32;
                    // SAFETY: Waits synchronously (`bWait = 1`) for this call's `OVERLAPPED` completion.
                    if unsafe { GetOverlappedResult(self.handle.as_raw(), &ov, &mut completed, 1) }
                        == 0
                    {
                        return Err(Win32Error::from_last_error("GetOverlappedResult(write)"));
                    }
                    completed
                };
                if transferred == 0 {
                    return Err(Win32Error::Io {
                        op: "WriteFile(overlapped)",
                        source: std::io::Error::new(
                            std::io::ErrorKind::WriteZero,
                            "overlapped WriteFile transferred 0 bytes",
                        ),
                    });
                }
                written_total += transferred as usize;
            }

            Ok(())
        })
    }

    /// Reads up to `buf.len()` bytes starting at `offset` using per-call `OVERLAPPED` I/O,
    /// returning the actual byte count read (which is `< buf.len()` only when EOF is reached).
    pub fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Win32Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }

        with_thread_overlapped_event(|ev_raw| {
            let mut read_total = 0usize;

            while read_total < buf.len() {
                let cur_off = offset.checked_add(read_total as u64).ok_or_else(|| {
                    Win32Error::InvalidArgument("read offset overflow".to_string())
                })?;
                let dst = &mut buf[read_total..];
                let chunk_len = u32::try_from(dst.len().min(64 * 1024 * 1024)).unwrap_or(u32::MAX);

                let mut ov = make_overlapped_raw(cur_off, ev_raw);
                let mut immediate_read = 0u32;

                // SAFETY: `dst` and `ov` stay pinned/alive until completion finishes.
                let ok = unsafe {
                    ReadFile(
                        self.handle.as_raw(),
                        dst.as_mut_ptr(),
                        chunk_len,
                        &mut immediate_read,
                        &mut ov,
                    )
                };
                let transferred = if ok != 0 && immediate_read > 0 {
                    immediate_read
                } else {
                    if ok == 0 {
                        // SAFETY: Reads error code set by `ReadFile`.
                        let err = unsafe { GetLastError() };
                        if err == ERROR_HANDLE_EOF {
                            break;
                        }
                        if err != ERROR_IO_PENDING {
                            return Err(Win32Error::from_win32_code("ReadFile(overlapped)", err));
                        }
                    }

                    let mut completed = 0u32;
                    // SAFETY: Waits synchronously (`bWait = 1`) for this call's `OVERLAPPED` completion.
                    if unsafe { GetOverlappedResult(self.handle.as_raw(), &ov, &mut completed, 1) }
                        == 0
                    {
                        // SAFETY: Reads error set by `GetOverlappedResult`.
                        let err = unsafe { GetLastError() };
                        if err == ERROR_HANDLE_EOF {
                            read_total += completed as usize;
                            break;
                        }
                        return Err(Win32Error::from_win32_code(
                            "GetOverlappedResult(read)",
                            err,
                        ));
                    }
                    completed
                };
                if transferred == 0 {
                    break;
                }
                read_total += transferred as usize;
            }

            Ok(read_total)
        })
    }

    /// Flushes all buffered file metadata and data to disk via `FlushFileBuffers`.
    pub fn flush_all(&self) -> Win32Result<()> {
        // SAFETY: `self.handle` is a valid open file handle with write access.
        if unsafe { FlushFileBuffers(self.handle.as_raw()) } == 0 {
            return Err(Win32Error::from_last_error("FlushFileBuffers"));
        }
        Ok(())
    }
}
