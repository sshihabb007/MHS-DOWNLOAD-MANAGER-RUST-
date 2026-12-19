use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;

use windows_sys::Win32::System::Power::{
    PowerClearRequest, PowerCreateRequest, PowerRequestSystemRequired, PowerSetRequest,
    SetSuspendState,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CancelWaitableTimer, CreateWaitableTimerW,
    POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0, SetWaitableTimer,
};

use crate::error::{OwnedHandle, Win32Error, Win32Result, str_to_wide_null};
use crate::fs_ops::has_reparse_point_in_path;
use crate::process::spawn_detached_shell_execute;

const POWER_REQUEST_CONTEXT_VERSION: u32 = 0;

const UNIX_EPOCH_TO_WINDOWS_FILETIME_SECS: i64 = 11_644_473_600;

/// Handle-scoped Windows system sleep prevention guard (`PowerCreateRequest` +
/// `PowerSetRequest(PowerRequestSystemRequired)`).
///
/// Unlike `SetThreadExecutionState`, kernel power request handles have **zero OS-thread
/// affinity**, so acquiring on one Tokio worker thread and dropping on another never leaks
/// or drops sleep locks prematurely (Trap 3).
#[derive(Debug)]
pub struct PowerAwakeGuard {
    handle: OwnedHandle,
}

impl PowerAwakeGuard {
    /// Creates and activates a `PowerRequestSystemRequired` kernel power request.
    pub fn acquire(reason: &str) -> Win32Result<Self> {
        let mut reason_wide = str_to_wide_null(reason)?;
        let ctx = REASON_CONTEXT {
            Version: POWER_REQUEST_CONTEXT_VERSION,
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 {
                SimpleReasonString: reason_wide.as_mut_ptr(),
            },
        };

        // SAFETY: `ctx` and `reason_wide` live across `PowerCreateRequest`.
        let raw = unsafe { PowerCreateRequest(&ctx) };
        let handle = OwnedHandle::new("PowerCreateRequest", raw)?;

        // SAFETY: `handle` is a valid power request handle; if `PowerSetRequest` fails,
        // `handle` closes automatically on drop.
        if unsafe { PowerSetRequest(handle.as_raw(), PowerRequestSystemRequired) } == 0 {
            return Err(Win32Error::from_last_error("PowerSetRequest"));
        }
        Ok(Self { handle })
    }
}

impl Drop for PowerAwakeGuard {
    fn drop(&mut self) {
        // SAFETY: Clears the active `PowerRequestSystemRequired` before `OwnedHandle` closes `hRequest`.
        unsafe {
            PowerClearRequest(self.handle.as_raw(), PowerRequestSystemRequired);
        }
    }
}

/// Owned handle to a Win32 waitable resume timer created by [`schedule_wake_timer`].
#[derive(Debug)]
pub struct WakeTimerHandle {
    handle: OwnedHandle,
}

impl WakeTimerHandle {
    /// Cancels and closes the waitable timer.
    pub fn cancel(self) {
        // SAFETY: `self.handle` is a valid waitable timer handle.
        unsafe {
            CancelWaitableTimer(self.handle.as_raw());
        }
        drop(self.handle);
    }
}

/// Schedules a Windows wake-capable timer (`fResume = TRUE`) for `utc_epoch_secs`
/// (seconds since Unix epoch `1970-01-01T00:00:00Z`).
pub fn schedule_wake_timer(utc_epoch_secs: i64) -> Win32Result<WakeTimerHandle> {
    let win_secs = utc_epoch_secs
        .checked_add(UNIX_EPOCH_TO_WINDOWS_FILETIME_SECS)
        .ok_or_else(|| Win32Error::InvalidArgument("wake timestamp overflow".to_string()))?;
    if win_secs <= 0 {
        return Err(Win32Error::InvalidArgument(
            "wake timestamp precedes Windows FILETIME epoch".to_string(),
        ));
    }
    let due_time_100ns = win_secs
        .checked_mul(10_000_000)
        .ok_or_else(|| Win32Error::InvalidArgument("wake timestamp 100ns overflow".to_string()))?;

    // SAFETY: Creates an anonymous manual-reset waitable timer.
    let raw = unsafe { CreateWaitableTimerW(ptr::null(), 1, ptr::null()) };
    let handle = OwnedHandle::new("CreateWaitableTimerW", raw)?;

    // SAFETY: `due_time_100ns > 0` specifies absolute UTC FILETIME with `fResume = TRUE`.
    let ok = unsafe { SetWaitableTimer(handle.as_raw(), &due_time_100ns, 0, None, ptr::null(), 1) };
    if ok == 0 {
        return Err(Win32Error::from_last_error("SetWaitableTimer"));
    }

    Ok(WakeTimerHandle { handle })
}

/// Requests system sleep (`hibernate = false`) or hibernation (`hibernate = true`) via `SetSuspendState`.
pub fn suspend_system(hibernate: bool) -> Win32Result<()> {
    // SAFETY: Standard Win32 `SetSuspendState(bHibernate, bForce=FALSE, bWakeupEventsDisabled=FALSE)`.
    let ok = unsafe { SetSuspendState(u8::from(hibernate), 0, 0) };
    if ok == 0 {
        return Err(Win32Error::from_last_error("SetSuspendState"));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAction {
    None,
    Sleep,
    Hibernate,
    Shutdown,
    Restart,
    LogOff,
}

impl PowerAction {
    pub fn parse(raw: &str) -> Self {
        let act = raw.trim();
        if act.eq_ignore_ascii_case("Sleep") || act.eq_ignore_ascii_case("Standby") {
            Self::Sleep
        } else if act.eq_ignore_ascii_case("Hibernate") {
            Self::Hibernate
        } else if act.eq_ignore_ascii_case("Shutdown") || act.eq_ignore_ascii_case("Shut down") {
            Self::Shutdown
        } else if act.eq_ignore_ascii_case("Restart") || act.eq_ignore_ascii_case("Reboot") {
            Self::Restart
        } else if act.eq_ignore_ascii_case("LogOff") || act.eq_ignore_ascii_case("Log off") {
            Self::LogOff
        } else {
            Self::None
        }
    }
}

pub fn resolve_system32_tool_path(tool_name: &str) -> Win32Result<PathBuf> {
    let trimmed = tool_name.trim();
    if trimmed.is_empty()
        || trimmed.contains('\\')
        || trimmed.contains('/')
        || trimmed.contains("..")
        || trimmed.contains('\0')
    {
        return Err(Win32Error::InvalidArgument(format!(
            "invalid System32 tool name: {tool_name}"
        )));
    }
    let sys_root = std::env::var_os("SystemRoot")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let candidate = sys_root.join("System32").join(trimmed);
    if !candidate.is_file() {
        return Err(Win32Error::InvalidArgument(format!(
            "System32 tool not found: {}",
            candidate.display()
        )));
    }
    Ok(candidate)
}

pub fn execute_power_action(power_action: &str) -> Win32Result<()> {
    match PowerAction::parse(power_action) {
        PowerAction::None => Ok(()),
        PowerAction::Sleep => suspend_system(false),
        PowerAction::Hibernate => suspend_system(true),
        PowerAction::Shutdown => {
            let shutdown_exe = resolve_system32_tool_path("shutdown.exe")?;
            let _ = Command::new(shutdown_exe)
                .args(["/s", "/t", "15"])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .map_err(|source| Win32Error::Io {
                    op: "spawn shutdown.exe /s /t 15",
                    source,
                })?;
            Ok(())
        }
        PowerAction::Restart => {
            let shutdown_exe = resolve_system32_tool_path("shutdown.exe")?;
            let _ = Command::new(shutdown_exe)
                .args(["/r", "/t", "15"])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .map_err(|source| Win32Error::Io {
                    op: "spawn shutdown.exe /r /t 15",
                    source,
                })?;
            Ok(())
        }
        PowerAction::LogOff => {
            let shutdown_exe = resolve_system32_tool_path("shutdown.exe")?;
            let _ = Command::new(shutdown_exe)
                .arg("/l")
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .map_err(|source| Win32Error::Io {
                    op: "spawn shutdown.exe /l",
                    source,
                })?;
            Ok(())
        }
    }
}

pub fn hang_up_dialup() -> Win32Result<()> {
    let rasdial_exe = resolve_system32_tool_path("rasdial.exe")?;
    let _ = Command::new(rasdial_exe)
        .arg("/disconnect")
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|source| Win32Error::Io {
            op: "spawn rasdial.exe /disconnect",
            source,
        })?;
    Ok(())
}

pub fn run_post_queue_command(command: &str) -> Win32Result<()> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.contains('\0') || trimmed.contains('\r') || trimmed.contains('\n') {
        return Err(Win32Error::InvalidArgument(
            "post-queue command must not contain control or newline characters".to_string(),
        ));
    }
    let cmd_exe = resolve_system32_tool_path("cmd.exe")?;
    let _ = Command::new(cmd_exe)
        .raw_arg(format!("/C {trimmed}"))
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|source| Win32Error::Io {
            op: "spawn post-queue command",
            source,
        })?;
    Ok(())
}

pub fn open_file_default(path: &Path) -> Win32Result<()> {
    if path.as_os_str().is_empty() {
        return Err(Win32Error::InvalidArgument("empty file path".to_string()));
    }
    let s = path.to_string_lossy();
    if s.starts_with(r"\\") {
        return Err(Win32Error::PathUnsafe(format!(
            "refusing to open UNC path: {s}"
        )));
    }
    if has_reparse_point_in_path(path) {
        return Err(Win32Error::ReparsePointDetected(s.into_owned()));
    }
    if !path.exists() {
        return Err(Win32Error::InvalidArgument(format!(
            "file does not exist: {}",
            path.display()
        )));
    }
    spawn_detached_shell_execute(path, "", false)
}

pub fn reveal_file_in_explorer(path: &Path) -> Win32Result<()> {
    if path.as_os_str().is_empty() {
        return Err(Win32Error::InvalidArgument("empty file path".to_string()));
    }
    let s = path.to_string_lossy();
    if s.starts_with(r"\\") || s.contains('\0') || s.contains('"') {
        return Err(Win32Error::PathUnsafe(format!(
            "refusing unsafe explorer path: {s}"
        )));
    }
    let sys_root = std::env::var_os("SystemRoot")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let explorer = sys_root.join("explorer.exe");
    let target = if path.exists() {
        format!("/select,\"{}\"", path.display())
    } else if let Some(parent) = path.parent().filter(|p| p.exists()) {
        format!("\"{}\"", parent.display())
    } else {
        return Err(Win32Error::InvalidArgument(format!(
            "path does not exist: {}",
            path.display()
        )));
    };
    let _ = Command::new(explorer)
        .raw_arg(target)
        .spawn()
        .map_err(|source| Win32Error::Io {
            op: "spawn explorer.exe",
            source,
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_action_parses_all_variants() {
        assert_eq!(PowerAction::parse("Sleep"), PowerAction::Sleep);
        assert_eq!(PowerAction::parse("Standby"), PowerAction::Sleep);
        assert_eq!(PowerAction::parse("Hibernate"), PowerAction::Hibernate);
        assert_eq!(PowerAction::parse("Shutdown"), PowerAction::Shutdown);
        assert_eq!(PowerAction::parse("Shut down"), PowerAction::Shutdown);
        assert_eq!(PowerAction::parse("Restart"), PowerAction::Restart);
        assert_eq!(PowerAction::parse("LogOff"), PowerAction::LogOff);
        assert_eq!(PowerAction::parse("Log off"), PowerAction::LogOff);
        assert_eq!(PowerAction::parse("None"), PowerAction::None);
    }

    #[test]
    fn post_queue_command_rejects_crlf() {
        assert!(run_post_queue_command("echo ok\r\ncalc.exe").is_err());
        assert!(run_post_queue_command("echo ok\ncalc.exe").is_err());
        assert!(run_post_queue_command("echo ok\0calc.exe").is_err());
    }
}
