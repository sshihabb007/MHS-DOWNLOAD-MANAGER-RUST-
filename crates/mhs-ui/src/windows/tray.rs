use std::path::PathBuf;

use mhs_app::UiSnapshot;
use mhs_core::error::{MhsError, MhsResult};
use mhs_core::format::format_speed;
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_ERROR, NIIF_INFO, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, HICON, MF_CHECKED, MF_SEPARATOR, MF_STRING,
    RegisterWindowMessageW, SetForegroundWindow, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenuEx,
};
use windows::core::PCWSTR;

use crate::d2d_device::load_shared_app_hicon;
use crate::font_cache::to_wide_null;
use crate::widgets::SpeedUnit;

use super::WM_APP_TRAY;

/// Win32 Shell notification `lParam` value fired when the user clicks a tray balloon toast.
pub const NIN_BALLOONUSERCLICK: u32 = 0x0405;

/// Semantic action associated with the most recently shown tray balloon notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayBalloonAction {
    RestoreMainWindow,
    OpenUpdater,
    OpenCrashRecovery,
    OpenQueueCountdown,
    OpenDownloadFolder(PathBuf),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum TrayMenuCommand {
    ShowHide = 1001,
    AddUrl = 1002,
    ToggleDropTarget = 1003,
    StartMainQueue = 1004,
    StopAll = 1005,
    TellAFriend = 1006,
    CheckUpdates = 1007,
    About = 1008,
    Exit = 1009,
}

impl TrayMenuCommand {
    pub fn from_menu_id(id: usize) -> Option<Self> {
        match id {
            1001 => Some(Self::ShowHide),
            1002 => Some(Self::AddUrl),
            1003 => Some(Self::ToggleDropTarget),
            1004 => Some(Self::StartMainQueue),
            1005 => Some(Self::StopAll),
            1006 => Some(Self::TellAFriend),
            1007 => Some(Self::CheckUpdates),
            1008 => Some(Self::About),
            1009 => Some(Self::Exit),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TrayIconState {
    pub visible: bool,
    pub main_window_visible: bool,
    pub drop_target_visible: bool,
    pub speed_limit_enabled: bool,
    pub speed_limit_kbps: i32,
    pub active_count: usize,
    pub active_socket_count: usize,
    pub global_speed_bps: f64,
    pub tooltip: String,
    pub notification_count: u64,
    pub last_balloon_title: String,
    pub last_balloon_body: String,
    pub last_balloon_action: Option<TrayBalloonAction>,
}

impl TrayIconState {
    pub fn new(main_window_visible: bool) -> Self {
        Self {
            visible: true,
            main_window_visible,
            drop_target_visible: false,
            speed_limit_enabled: false,
            speed_limit_kbps: 0,
            active_count: 0,
            active_socket_count: 0,
            global_speed_bps: 0.0,
            tooltip: "MHS Download Manager".to_string(),
            notification_count: 0,
            last_balloon_title: String::new(),
            last_balloon_body: String::new(),
            last_balloon_action: None,
        }
    }

    pub fn set_drop_target_visible(&mut self, visible: bool) {
        self.drop_target_visible = visible;
    }

    pub fn update_from_snapshot(&mut self, snapshot: &UiSnapshot, unit: SpeedUnit) -> bool {
        self.active_count = snapshot.active_count;
        self.active_socket_count = snapshot.active_socket_count;
        self.global_speed_bps = snapshot.global_speed_bps;
        self.speed_limit_enabled = snapshot.speed_limit_enabled;
        self.speed_limit_kbps = snapshot.speed_limit_kbps;

        let lim_suffix = if snapshot.speed_limit_enabled && snapshot.speed_limit_kbps > 0 {
            let cap = if unit == SpeedUnit::MegaBitsPerSec {
                let kbps_bits = f64::from(snapshot.speed_limit_kbps) * 8.0;
                if kbps_bits >= 1000.0 {
                    format!("{:.1} Mbps", kbps_bits / 1000.0)
                } else {
                    format!("{:.0} Kbps", kbps_bits)
                }
            } else {
                format!("{} KB/s", snapshot.speed_limit_kbps)
            };
            format!(" (Lim: {cap})")
        } else {
            String::new()
        };

        let next_tip = if snapshot.active_count > 0 {
            let spd = format_speed(snapshot.global_speed_bps, unit.as_mhs_unit_str());
            let spd_str = if spd.is_empty() { "0 B/s" } else { &spd };
            format!(
                "MHS DM — {} active ({}, {} sock){}",
                snapshot.active_count, spd_str, snapshot.active_socket_count, lim_suffix
            )
        } else {
            format!("MHS Download Manager — Idle{lim_suffix}")
        };

        let clamped: String = next_tip.chars().take(120).collect();
        if clamped != self.tooltip {
            self.tooltip = clamped;
            true
        } else {
            false
        }
    }

    pub fn record_balloon(&mut self, title: &str, body: &str) {
        self.record_balloon_with_action(title, body, Some(TrayBalloonAction::RestoreMainWindow));
    }

    pub fn record_balloon_with_action(
        &mut self,
        title: &str,
        body: &str,
        action: Option<TrayBalloonAction>,
    ) {
        self.notification_count = self.notification_count.saturating_add(1);
        self.last_balloon_title = title.to_string();
        self.last_balloon_body = body.to_string();
        self.last_balloon_action = action;
    }

    pub fn take_last_balloon_action(&mut self) -> Option<TrayBalloonAction> {
        self.last_balloon_action.take()
    }

    pub fn menu_entries(&self) -> Vec<(TrayMenuCommand, String, bool)> {
        let show_label = if self.main_window_visible {
            "Hide to Tray".to_string()
        } else {
            "Restore MHS Download Manager".to_string()
        };
        let stop_label = if self.active_count > 0 {
            format!("Stop All Downloads ({} active)", self.active_count)
        } else {
            "Stop All Downloads".to_string()
        };
        vec![
            (TrayMenuCommand::ShowHide, show_label, false),
            (
                TrayMenuCommand::AddUrl,
                "Add new download...".to_string(),
                false,
            ),
            (
                TrayMenuCommand::ToggleDropTarget,
                "Show drop target".to_string(),
                self.drop_target_visible,
            ),
            (
                TrayMenuCommand::StartMainQueue,
                "Start Main Queue".to_string(),
                false,
            ),
            (TrayMenuCommand::StopAll, stop_label, false),
            (
                TrayMenuCommand::TellAFriend,
                "Tell a Friend...".to_string(),
                false,
            ),
            (
                TrayMenuCommand::CheckUpdates,
                "Check for Updates... (Ctrl+U)".to_string(),
                false,
            ),
            (
                TrayMenuCommand::About,
                "About MHS Download Manager...".to_string(),
                false,
            ),
            (TrayMenuCommand::Exit, "Exit".to_string(), false),
        ]
    }
}

#[derive(Debug, Clone)]
pub struct TrayIconSnapshot {
    pub hwnd: HWND,
    pub icon_id: u32,
    pub hicon: HICON,
    pub added: bool,
    pub tooltip: String,
    pub entries: Vec<(TrayMenuCommand, String, bool)>,
}

pub struct TrayIconController {
    hwnd: HWND,
    icon_id: u32,
    taskbar_created_msg: u32,
    added: bool,
    hicon: HICON,
    pub state: TrayIconState,
}

impl TrayIconController {
    pub fn new(hwnd: HWND, add_now: bool, main_window_visible: bool) -> MhsResult<Self> {
        let hicon = load_shared_app_hicon(true);
        if hicon.is_invalid() {
            return Err(MhsError::Internal(
                "load_shared_app_hicon(small) returned invalid HICON".into(),
            ));
        }
        let msg_name = to_wide_null("TaskbarCreated");
        let taskbar_created_msg = unsafe { RegisterWindowMessageW(PCWSTR(msg_name.as_ptr())) };
        let mut ctrl = Self {
            hwnd,
            icon_id: 0x5301,
            taskbar_created_msg,
            added: false,
            hicon,
            state: TrayIconState::new(main_window_visible),
        };
        if add_now {
            ctrl.ensure_added()?;
        }
        Ok(ctrl)
    }

    pub fn snapshot(&self) -> TrayIconSnapshot {
        TrayIconSnapshot {
            hwnd: self.hwnd,
            icon_id: self.icon_id,
            hicon: self.hicon,
            added: self.added,
            tooltip: self.state.tooltip.clone(),
            entries: self.state.menu_entries(),
        }
    }

    pub fn taskbar_created_msg(&self) -> u32 {
        self.taskbar_created_msg
    }

    pub fn mark_added(&mut self, added: bool) {
        self.added = added;
    }

    pub fn ensure_added(&mut self) -> MhsResult<()> {
        if self.added || self.hwnd.is_invalid() {
            return Ok(());
        }
        let snap = self.snapshot();
        if ensure_tray_added_unlocked(&snap) {
            self.added = true;
        }
        Ok(())
    }

    pub fn remove(&mut self) {
        if self.added && !self.hwnd.is_invalid() {
            let nid = make_base_nid(self.hwnd, self.icon_id, self.hicon);
            let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &nid) };
            self.added = false;
        }
    }

    pub fn handle_taskbar_created(&mut self, msg: u32) -> bool {
        if self.taskbar_created_msg != 0 && msg == self.taskbar_created_msg {
            self.added = false;
            true
        } else {
            false
        }
    }

    pub fn prepare_tooltip_update(
        &mut self,
        snapshot: &UiSnapshot,
        unit: SpeedUnit,
    ) -> Option<TrayIconSnapshot> {
        if self.state.update_from_snapshot(snapshot, unit) && self.added {
            Some(self.snapshot())
        } else {
            None
        }
    }

    pub fn update_from_snapshot(&mut self, snapshot: &UiSnapshot, unit: SpeedUnit) {
        if let Some(snap) = self.prepare_tooltip_update(snapshot, unit) {
            apply_tray_tooltip_unlocked(&snap);
        }
    }

    pub fn prepare_balloon(&mut self, title: &str, body: &str) -> Option<TrayIconSnapshot> {
        self.prepare_balloon_with_action(title, body, Some(TrayBalloonAction::RestoreMainWindow))
    }

    pub fn prepare_balloon_with_action(
        &mut self,
        title: &str,
        body: &str,
        action: Option<TrayBalloonAction>,
    ) -> Option<TrayIconSnapshot> {
        self.state.record_balloon_with_action(title, body, action);
        self.added.then(|| self.snapshot())
    }

    pub fn show_balloon(&mut self, title: &str, body: &str, is_error: bool) {
        self.show_balloon_with_action(
            title,
            body,
            is_error,
            Some(TrayBalloonAction::RestoreMainWindow),
        );
    }

    pub fn show_balloon_with_action(
        &mut self,
        title: &str,
        body: &str,
        is_error: bool,
        action: Option<TrayBalloonAction>,
    ) {
        if let Some(snap) = self.prepare_balloon_with_action(title, body, action) {
            show_tray_balloon_unlocked(&snap, title, body, is_error);
        }
    }

    pub fn show_update_available_balloon(&mut self, latest_version: &str) {
        let title = "MHS Download Manager Update Available";
        let body = format!(
            "Version v{latest_version} is ready to install. Click here to view release notes and update."
        );
        self.show_balloon_with_action(title, &body, false, Some(TrayBalloonAction::OpenUpdater));
    }

    pub fn show_post_update_welcome_balloon(&mut self, from_version: &str, to_version: &str) {
        let title = "MHS Download Manager Updated";
        let body = if from_version.trim().is_empty() {
            format!("Successfully updated to v{to_version}.")
        } else {
            format!("Updated from v{from_version} to v{to_version}.")
        };
        self.show_balloon_with_action(
            title,
            &body,
            false,
            Some(TrayBalloonAction::RestoreMainWindow),
        );
    }

    pub fn show_prior_crash_balloon(&mut self, summary: &str) {
        let title = "Previous Session Interrupted";
        let body = if summary.trim().is_empty() {
            "Click here to review and resume unfinished downloads."
        } else {
            summary
        };
        self.show_balloon_with_action(
            title,
            body,
            false,
            Some(TrayBalloonAction::OpenCrashRecovery),
        );
    }

    pub fn show_queue_countdown_balloon(&mut self, action_label: &str, secs: u32) {
        let title = "Queue Completed — Scheduled Power Action";
        let body = format!("{action_label} in {secs}s. Click here to review or cancel.");
        self.show_balloon_with_action(
            title,
            &body,
            false,
            Some(TrayBalloonAction::OpenQueueCountdown),
        );
    }

    pub fn take_last_balloon_action(&mut self) -> Option<TrayBalloonAction> {
        self.state.take_last_balloon_action()
    }

    pub fn show_context_menu(&self, pt: Option<POINT>) -> Option<TrayMenuCommand> {
        show_tray_context_menu_unlocked(self.hwnd, &self.state.menu_entries(), pt)
    }
}

pub fn ensure_tray_added_unlocked(snap: &TrayIconSnapshot) -> bool {
    if snap.added || snap.hwnd.is_invalid() {
        return snap.added;
    }
    let mut nid = make_base_nid(snap.hwnd, snap.icon_id, snap.hicon);
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_APP_TRAY;
    write_wide_buf(&snap.tooltip, &mut nid.szTip);
    unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.as_bool()
}

pub fn apply_tray_tooltip_unlocked(snap: &TrayIconSnapshot) {
    if !snap.added || snap.hwnd.is_invalid() {
        return;
    }
    let mut nid = make_base_nid(snap.hwnd, snap.icon_id, snap.hicon);
    nid.uFlags = NIF_TIP;
    write_wide_buf(&snap.tooltip, &mut nid.szTip);
    let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
}

pub fn show_tray_balloon_unlocked(
    snap: &TrayIconSnapshot,
    title: &str,
    body: &str,
    is_error: bool,
) {
    if !snap.added || snap.hwnd.is_invalid() {
        return;
    }
    let mut nid = make_base_nid(snap.hwnd, snap.icon_id, snap.hicon);
    nid.uFlags = NIF_INFO;
    nid.dwInfoFlags = if is_error { NIIF_ERROR } else { NIIF_INFO };
    write_wide_buf(title, &mut nid.szInfoTitle);
    write_wide_buf(body, &mut nid.szInfo);
    let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
}

pub fn show_tray_context_menu_unlocked(
    hwnd: HWND,
    entries: &[(TrayMenuCommand, String, bool)],
    pt: Option<POINT>,
) -> Option<TrayMenuCommand> {
    if hwnd.is_invalid() {
        return None;
    }
    let hmenu = unsafe { CreatePopupMenu() }.ok()?;
    for (cmd, label, checked) in entries.iter() {
        if *cmd == TrayMenuCommand::TellAFriend {
            let _ = unsafe { AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null()) };
        }
        let wide = to_wide_null(label);
        let flags = if *checked {
            MF_STRING | MF_CHECKED
        } else {
            MF_STRING
        };
        let _ = unsafe { AppendMenuW(hmenu, flags, *cmd as usize, PCWSTR(wide.as_ptr())) };
    }

    let cursor = pt.unwrap_or_else(|| {
        let mut p = POINT::default();
        let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut p) };
        p
    });
    unsafe {
        let _ = SetForegroundWindow(hwnd);
    }
    let selected = unsafe {
        TrackPopupMenuEx(
            hmenu,
            (TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON).0,
            cursor.x,
            cursor.y,
            hwnd,
            None,
        )
    };
    let _ = unsafe { DestroyMenu(hmenu) };
    if selected.0 > 0 {
        TrayMenuCommand::from_menu_id(selected.0 as usize)
    } else {
        None
    }
}

fn make_base_nid(hwnd: HWND, icon_id: u32, hicon: HICON) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: icon_id,
        hIcon: hicon,
        ..Default::default()
    }
}

impl Drop for TrayIconController {
    fn drop(&mut self) {
        self.remove();
    }
}

fn write_wide_buf(text: &str, buf: &mut [u16]) {
    if buf.is_empty() {
        return;
    }
    buf.fill(0);
    let max_chars = buf.len() - 1;
    for (dst, ch) in buf.iter_mut().take(max_chars).zip(text.encode_utf16()) {
        *dst = ch;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_tooltip_shows_sockets_and_speed_cap_and_tracks_balloon_actions() {
        let mut st = TrayIconState::new(true);
        let snap = UiSnapshot {
            active_count: 2,
            active_socket_count: 8,
            global_speed_bps: 1_048_576.0,
            speed_limit_enabled: true,
            speed_limit_kbps: 512,
            ..Default::default()
        };
        st.update_from_snapshot(&snap, SpeedUnit::MegaBytesPerSec);
        assert!(st.tooltip.contains("2 active"), "tooltip={}", st.tooltip);
        assert!(st.tooltip.contains("8 sock"), "tooltip={}", st.tooltip);
        assert!(
            st.tooltip.contains("Lim: 512 KB/s"),
            "tooltip={}",
            st.tooltip
        );

        st.set_drop_target_visible(true);
        assert!(st.drop_target_visible);

        st.record_balloon_with_action(
            "Update Ready",
            "v2.1.0",
            Some(TrayBalloonAction::OpenUpdater),
        );
        assert_eq!(
            st.take_last_balloon_action(),
            Some(TrayBalloonAction::OpenUpdater)
        );
        assert_eq!(st.take_last_balloon_action(), None);
        assert_eq!(NIN_BALLOONUSERCLICK, 0x0405);
    }
}
