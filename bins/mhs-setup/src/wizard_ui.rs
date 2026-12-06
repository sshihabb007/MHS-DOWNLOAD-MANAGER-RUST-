use std::cell::RefCell;
use std::ffi::OsStr;
use std::io::Cursor;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mhs_win32::{
    acquire_installer_mutex, open_pinned_read_only_no_inherit, spawn_detached_shell_execute,
};
use windows_sys::Win32::Foundation::{
    ERROR_CANCELLED, GlobalFree, HWND, LPARAM, LRESULT, RECT, S_FALSE, S_OK, WPARAM,
};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_WINDOW_CORNER_PREFERENCE, DwmSetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, COLOR_WINDOW, CreateFontW, DEFAULT_CHARSET,
    DEFAULT_PITCH, DeleteObject, FF_DONTCARE, FW_NORMAL, FW_SEMIBOLD, HBRUSH, HFONT,
    OUT_DEFAULT_PRECIS,
};
use windows_sys::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows_sys::Win32::UI::Shell::BIF_NEWDIALOGSTYLE;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BM_SETCHECK, BN_CLICKED, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_PUSHBUTTON,
    CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    ES_AUTOHSCROLL, ES_AUTOVSCROLL, ES_MULTILINE, ES_READONLY, GWLP_USERDATA, GetMessageW,
    GetSystemMetrics, GetWindowLongPtrW, GetWindowTextLengthW, GetWindowTextW, ICON_BIG,
    ICON_SMALL, IDC_ARROW, LoadCursorW, LoadIconW, MB_ICONERROR, MB_ICONWARNING, MB_OK, MSG,
    MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN,
    SW_HIDE, SW_SHOW, SendMessageW, SetWindowLongPtrW, SetWindowTextW, ShowWindow,
    TranslateMessage, WM_APP, WM_CLOSE, WM_COMMAND, WM_CREATE, WM_DESTROY, WM_NCCREATE,
    WM_NCDESTROY, WM_SETFONT, WM_SETICON, WNDCLASSEXW, WS_BORDER, WS_CAPTION, WS_CHILD,
    WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};

use crate::install_ops::{
    PRODUCT_TITLE, SetupOptions, apply_unelevated_post_machine_install_cleanup,
    build_elevated_worker_cmdline, current_module_path, default_install_dir,
    install_from_payload_zip_reader, is_safe_install_dir, needs_elevation_for_install,
    read_embedded_payload_zip, relaunch_installed_mdm, run_child_and_wait, str_to_wide_null_ascii,
};

#[repr(C)]
struct InitCommonControlsExData {
    dw_size: u32,
    dw_icc: u32,
}

#[repr(C)]
struct BrowseInfoW {
    hwnd_owner: HWND,
    pidl_root: *const core::ffi::c_void,
    psz_display_name: *mut u16,
    lpsz_title: *const u16,
    ul_flags: u32,
    lpfn: Option<unsafe extern "system" fn(HWND, u32, LPARAM, LPARAM) -> i32>,
    l_param: LPARAM,
    i_image: i32,
}

#[link(name = "comctl32")]
unsafe extern "system" {
    fn InitCommonControlsEx(picce: *const InitCommonControlsExData) -> i32;
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn SHBrowseForFolderW(lpbi: *const BrowseInfoW) -> *mut core::ffi::c_void;
    fn SHGetPathFromIDListW(pidl: *const core::ffi::c_void, psz_path: *mut u16) -> i32;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn EnableWindow(hwnd: HWND, enable: i32) -> i32;
    fn SetFocus(hwnd: HWND) -> HWND;
    fn UpdateWindow(hwnd: HWND) -> i32;
    fn OpenClipboard(hwnd_new_owner: HWND) -> i32;
    fn EmptyClipboard() -> i32;
    fn SetClipboardData(u_format: u32, h_mem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
    fn CloseClipboard() -> i32;
}

const ICC_PROGRESS_CLASS: u32 = 0x0000_0020;
const PBM_SETRANGE32: u32 = 0x0406;
const PBM_SETPOS: u32 = 0x0402;
const EM_SETSEL: u32 = 0x00B1;
const EM_SCROLLCARET: u32 = 0x00B7;
const EM_REPLACESEL: u32 = 0x00C2;
const CF_UNICODETEXT: u32 = 13;
const BIF_RETURNONLYFSDIRS: u32 = 0x0000_0001;
const BST_CHECKED_VAL: usize = 1;
const BST_UNCHECKED_VAL: usize = 0;

const WM_APP_PROGRESS: u32 = WM_APP + 1;
const WM_APP_INSTALL_DONE: u32 = WM_APP + 2;
const WM_APP_AUTO_INSTALL: u32 = WM_APP + 3;

const ID_BTN_BACK: u16 = 1001;
const ID_BTN_NEXT: u16 = 1002;
const ID_BTN_CANCEL: u16 = 1003;
const ID_EDIT_DIR: u16 = 1010;
const ID_BTN_BROWSE: u16 = 1011;
const ID_CHK_DESKTOP: u16 = 1012;
const ID_CHK_START_MENU: u16 = 1013;
const ID_CHK_STARTUP: u16 = 1014;
const ID_CHK_BROWSER_HOST: u16 = 1015;
const ID_CHK_TORRENT: u16 = 1016;
const ID_BTN_COPY_EXT: u16 = 1020;
const ID_BTN_OPEN_EXT: u16 = 1021;
const ID_CHK_LAUNCH: u16 = 1022;

struct ProgressUpdateMsg {
    pct: u32,
    text: String,
}

struct InstallDoneMsg {
    result: Result<(PathBuf, bool), (i32, String)>,
}

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init_sta() -> Self {
        // SAFETY: Initializes STA COM apartment on GUI thread (for `SHBrowseForFolderW` & Shell).
        let hr = unsafe {
            CoInitializeEx(
                ptr::null(),
                (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
            )
        };
        // Only pair `CoUninitialize` when `CoInitializeEx` succeeded with `S_OK` or `S_FALSE`
        // (never on `RPC_E_CHANGED_MODE` or other error HRESULTs).
        Self {
            should_uninit: hr == S_OK || hr == S_FALSE,
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Paired 1:1 with `CoInitializeEx` returning `S_OK` or `S_FALSE`.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

struct WizardUserData {
    state: Rc<RefCell<WizardState>>,
    reclaimed: Arc<AtomicBool>,
}

struct WizardCreateParams {
    user_data: *mut WizardUserData,
    attached_to_hwnd: Arc<AtomicBool>,
}

enum DeferredWizardOp {
    SetFocus(HWND),
    ShowMessage {
        title: &'static str,
        text: String,
        style: u32,
    },
    ShowStep(u8),
    CopyToClipboard {
        text: String,
        btn_feedback: Option<HWND>,
    },
    BrowseForFolder {
        edit_dir: HWND,
    },
    OpenDir(PathBuf),
    RelaunchMdm {
        install_dir: PathBuf,
        updated_from: Option<String>,
    },
    DestroyWindow,
}

struct WizardState {
    opts: SetupOptions,
    step: u8,
    installing: bool,
    destroyed: bool,
    hwnd_main: HWND,
    font_regular: HFONT,
    font_bold: HFONT,

    // Header
    lbl_title: HWND,
    lbl_subtitle: HWND,

    // Step 0: Welcome
    wel_heading: HWND,
    wel_desc: HWND,
    wel_box: HWND,

    // Step 1: Location & Options
    loc_heading: HWND,
    loc_dir_lbl: HWND,
    edit_dir: HWND,
    btn_browse: HWND,
    chk_desktop: HWND,
    chk_start_menu: HWND,
    chk_startup: HWND,
    chk_browser_host: HWND,
    chk_torrent: HWND,

    // Step 2: Progress
    prog_heading: HWND,
    prog_bar: HWND,
    prog_status: HWND,
    prog_log: HWND,

    // Step 3: Finish
    fin_heading: HWND,
    fin_guide: HWND,
    edit_ext_path: HWND,
    btn_copy_ext: HWND,
    btn_open_ext: HWND,
    chk_launch: HWND,
    fin_note: HWND,

    // Footer
    btn_back: HWND,
    btn_next: HWND,
    btn_cancel: HWND,
}

impl WizardState {
    fn new(opts: SetupOptions) -> Self {
        Self {
            opts,
            step: 0,
            installing: false,
            destroyed: false,
            hwnd_main: ptr::null_mut(),
            font_regular: ptr::null_mut(),
            font_bold: ptr::null_mut(),
            lbl_title: ptr::null_mut(),
            lbl_subtitle: ptr::null_mut(),
            wel_heading: ptr::null_mut(),
            wel_desc: ptr::null_mut(),
            wel_box: ptr::null_mut(),
            loc_heading: ptr::null_mut(),
            loc_dir_lbl: ptr::null_mut(),
            edit_dir: ptr::null_mut(),
            btn_browse: ptr::null_mut(),
            chk_desktop: ptr::null_mut(),
            chk_start_menu: ptr::null_mut(),
            chk_startup: ptr::null_mut(),
            chk_browser_host: ptr::null_mut(),
            chk_torrent: ptr::null_mut(),
            prog_heading: ptr::null_mut(),
            prog_bar: ptr::null_mut(),
            prog_status: ptr::null_mut(),
            prog_log: ptr::null_mut(),
            fin_heading: ptr::null_mut(),
            fin_guide: ptr::null_mut(),
            edit_ext_path: ptr::null_mut(),
            btn_copy_ext: ptr::null_mut(),
            btn_open_ext: ptr::null_mut(),
            chk_launch: ptr::null_mut(),
            fin_note: ptr::null_mut(),
            btn_back: ptr::null_mut(),
            btn_next: ptr::null_mut(),
            btn_cancel: ptr::null_mut(),
        }
    }

    fn destroy_fonts(&mut self) {
        // SAFETY: Deletes owned GDI fonts at most once and clears their handles.
        unsafe {
            if !self.font_regular.is_null() {
                let _ = DeleteObject(self.font_regular);
                self.font_regular = ptr::null_mut();
            }
            if !self.font_bold.is_null() {
                let _ = DeleteObject(self.font_bold);
                self.font_bold = ptr::null_mut();
            }
        }
    }

    fn show_step(&mut self, step: u8) {
        self.step = step;
        let show = |h: HWND, vis: bool| {
            if !h.is_null() {
                // SAFETY: `h` is a valid child control HWND belonging to `self.hwnd_main`.
                unsafe {
                    ShowWindow(h, if vis { SW_SHOW } else { SW_HIDE });
                }
            }
        };

        let s0 = step == 0;
        show(self.wel_heading, s0);
        show(self.wel_desc, s0);
        show(self.wel_box, s0);

        let s1 = step == 1;
        show(self.loc_heading, s1);
        show(self.loc_dir_lbl, s1);
        show(self.edit_dir, s1);
        show(self.btn_browse, s1);
        show(self.chk_desktop, s1);
        show(self.chk_start_menu, s1);
        show(self.chk_startup, s1);
        show(self.chk_browser_host, s1);
        show(self.chk_torrent, s1);

        let s2 = step == 2;
        show(self.prog_heading, s2);
        show(self.prog_bar, s2);
        show(self.prog_status, s2);
        show(self.prog_log, s2);

        let s3 = step == 3;
        show(self.fin_heading, s3);
        show(self.fin_guide, s3);
        show(self.edit_ext_path, s3);
        show(self.btn_copy_ext, s3);
        show(self.btn_open_ext, s3);
        show(self.chk_launch, s3);
        show(self.fin_note, s3);

        show(self.btn_back, s1);
        show(self.btn_cancel, !s3);

        // SAFETY: Updates footer button enabled state and labels.
        unsafe {
            EnableWindow(self.btn_cancel, i32::from(step < 2));
            EnableWindow(self.btn_next, i32::from(!s2));
            let next_label = match step {
                0 => "Next >",
                1 => "Install",
                2 => "Installing...",
                _ => "Finish",
            };
            set_window_text(self.btn_next, next_label);
        }
    }

    fn append_log(&self, line: &str) {
        if self.prog_log.is_null() {
            return;
        }
        let mut msg = String::with_capacity(line.len() + 2);
        msg.push_str(line);
        msg.push_str("\r\n");
        let wide = str_to_wide_null_ascii(&msg);
        // SAFETY: `self.prog_log` is a valid Win32 `EDIT` control.
        unsafe {
            let len = GetWindowTextLengthW(self.prog_log) as usize;
            SendMessageW(self.prog_log, EM_SETSEL, len, len as isize);
            SendMessageW(self.prog_log, EM_REPLACESEL, 0, wide.as_ptr() as isize);
            SendMessageW(self.prog_log, EM_SCROLLCARET, 0, 0);
        }
    }

    fn start_install(&mut self) {
        self.installing = true;
        self.show_step(2);
        // SAFETY: Resets Win32 progress bar to 5% and clears status.
        unsafe {
            SendMessageW(self.prog_bar, PBM_SETPOS, 5, 0);
        }
        set_window_text(self.prog_status, "Preparing installation...");
        set_window_text(self.prog_log, "");

        let hwnd_raw = self.hwnd_main as usize;
        let opts = self.opts.clone();
        let install_dir = opts.install_dir.clone().unwrap_or_else(default_install_dir);

        std::thread::spawn(move || {
            let post_progress = |pct: u32, text: &str| {
                let boxed = Box::new(ProgressUpdateMsg {
                    pct,
                    text: text.to_string(),
                });
                let ptr_raw = Box::into_raw(boxed);
                // SAFETY: `hwnd_raw` is the wizard window; ownership of `boxed` transfers to `WM_APP_PROGRESS`.
                let ok =
                    unsafe { PostMessageW(hwnd_raw as HWND, WM_APP_PROGRESS, 0, ptr_raw as isize) };
                if ok == 0 {
                    // SAFETY: Reclaims allocation if posting failed after window closed.
                    unsafe {
                        drop(Box::from_raw(ptr_raw));
                    }
                }
            };

            let result = execute_wizard_install_worker(&install_dir, &opts, &post_progress);
            let done_box = Box::new(InstallDoneMsg { result });
            let done_ptr = Box::into_raw(done_box);
            // SAFETY: Transfers `InstallDoneMsg` to UI thread via `WM_APP_INSTALL_DONE`.
            let ok = unsafe {
                PostMessageW(hwnd_raw as HWND, WM_APP_INSTALL_DONE, 0, done_ptr as isize)
            };
            if ok == 0 {
                // SAFETY: Reclaims allocation if window already destroyed.
                unsafe {
                    drop(Box::from_raw(done_ptr));
                }
            }
        });
    }
}

fn execute_wizard_install_worker(
    install_dir: &Path,
    opts: &SetupOptions,
    post_progress: &dyn Fn(u32, &str),
) -> Result<(PathBuf, bool), (i32, String)> {
    if !is_safe_install_dir(install_dir) {
        return Err((
            1,
            format!(
                "Refused unsafe installation directory path: {}",
                install_dir.display()
            ),
        ));
    }

    if !opts.elevated_worker && needs_elevation_for_install(install_dir, opts.no_registry) {
        post_progress(15, "Requesting Administrator approval...");
        let self_exe =
            current_module_path().ok_or((1, "Unable to locate Setup.exe".to_string()))?;
        let self_pin = open_pinned_read_only_no_inherit(&self_exe).map_err(|e| {
            (
                1,
                format!("Unable to lock Setup.exe before elevation ({e})."),
            )
        })?;
        let worker_cmd = build_elevated_worker_cmdline(install_dir, opts);
        let child_res = run_child_and_wait(&self_exe, &worker_cmd, true);
        drop(self_pin);
        match child_res {
            Ok(code @ (0 | 2)) => {
                let post_migrated = if !opts.no_registry {
                    apply_unelevated_post_machine_install_cleanup(install_dir, opts)
                } else {
                    false
                };
                return Ok((install_dir.to_path_buf(), code == 2 || post_migrated));
            }
            Ok(code) => {
                return Err((
                    code,
                    format!("Elevated installation worker exited with code {code}."),
                ));
            }
            Err(err) if err == ERROR_CANCELLED => {
                return Err((
                    err as i32,
                    "Administrator permission was canceled. You can retry or choose a user-writable folder."
                        .to_string(),
                ));
            }
            Err(err) => {
                return Err((
                    i32::try_from(err).unwrap_or(1).max(1),
                    format!("Unable to launch elevated installation worker (Win32 error {err})."),
                ));
            }
        }
    }

    let _mutex = acquire_installer_mutex().ok().flatten();
    let payload = read_embedded_payload_zip().map_err(|e| (1, e))?;
    let outcome = install_from_payload_zip_reader(
        Cursor::new(payload),
        install_dir,
        opts,
        &mut |pct, msg| post_progress(pct, msg),
    )
    .map_err(|e| (1, e))?;
    Ok((outcome.install_dir, outcome.migrated_from_legacy))
}

/// Runs the native Win32 graphical Setup wizard and returns process exit code.
pub fn run_setup_wizard(opts: SetupOptions) -> i32 {
    let _com = ComGuard::init_sta();

    let icc = InitCommonControlsExData {
        dw_size: std::mem::size_of::<InitCommonControlsExData>() as u32,
        dw_icc: ICC_PROGRESS_CLASS,
    };
    // SAFETY: Registers native `msctls_progress32` window class.
    unsafe {
        InitCommonControlsEx(&icc);
    }

    // SAFETY: Queries current executable module handle.
    let h_instance = unsafe { GetModuleHandleW(ptr::null()) };
    let class_name = str_to_wide_null_ascii("MhsSetupWizardWndClass");
    // SAFETY: Loads embedded application cursor & icon (resource ID 1).
    let cursor = unsafe { LoadCursorW(ptr::null_mut(), IDC_ARROW) };
    // SAFETY: Loads embedded icon ID 1 (`MAKEINTRESOURCEW(1)`) from current executable module.
    let icon = unsafe { LoadIconW(h_instance, ptr::without_provenance::<u16>(1)) };

    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfnWndProc: Some(wizard_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: h_instance,
        hIcon: icon,
        hCursor: cursor,
        hbrBackground: (COLOR_WINDOW + 1) as isize as HBRUSH,
        lpszMenuName: ptr::null(),
        lpszClassName: class_name.as_ptr(),
        hIconSm: icon,
    };

    // SAFETY: `wc` holds valid NUL-terminated class name and `WndProc`.
    if unsafe { RegisterClassExW(&wc) } == 0 {
        return 1;
    }

    let win_w = 640i32;
    let win_h = 460i32;
    // SAFETY: Queries primary display metrics to center wizard window.
    let (screen_w, screen_h) =
        unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    let pos_x = ((screen_w - win_w) / 2).max(0);
    let pos_y = ((screen_h - win_h) / 2).max(0);

    let title_w = str_to_wide_null_ascii(concat!(
        "MHS Download Manager ",
        env!("CARGO_PKG_VERSION"),
        " — Setup"
    ));
    let auto_install = opts.auto_install;
    let attached_to_hwnd = Arc::new(AtomicBool::new(false));
    let reclaimed = Arc::new(AtomicBool::new(false));
    let state_rc = Rc::new(RefCell::new(WizardState::new(opts)));
    let user_data_ptr = Box::into_raw(Box::new(WizardUserData {
        state: Rc::clone(&state_rc),
        reclaimed: Arc::clone(&reclaimed),
    }));
    let create_params = WizardCreateParams {
        user_data: user_data_ptr,
        attached_to_hwnd: Arc::clone(&attached_to_hwnd),
    };

    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
    // SAFETY: `create_params` lives on this stack frame for the synchronous duration of `CreateWindowExW`.
    // Ownership of `user_data_ptr` transfers to `GWLP_USERDATA` in `WM_NCCREATE` and is reclaimed once in `WM_NCDESTROY`.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            title_w.as_ptr(),
            style,
            pos_x,
            pos_y,
            win_w,
            win_h,
            ptr::null_mut(),
            ptr::null_mut(),
            h_instance,
            (&raw const create_params).cast(),
        )
    };
    if hwnd.is_null() {
        // Reclaim `user_data_ptr` ONLY if `WM_NCCREATE` never attached it to `GWLP_USERDATA`
        // (and `WM_NCDESTROY` therefore did not already reclaim it).
        if !attached_to_hwnd.load(Ordering::Acquire) && !reclaimed.load(Ordering::Acquire) {
            // SAFETY: Unattached `user_data_ptr` is still uniquely owned here.
            unsafe {
                drop(Box::from_raw(user_data_ptr));
            }
        }
        return 1;
    }

    // Apply Windows 11 rounded corners when supported.
    let corner_round: i32 = 2;
    // SAFETY: `corner_round` is a 4-byte `DWM_WINDOW_CORNER_PREFERENCE`.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            (&raw const corner_round).cast(),
            std::mem::size_of::<i32>() as u32,
        );
        if !icon.is_null() {
            SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, icon as isize);
            SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, icon as isize);
        }
        ShowWindow(hwnd, SW_SHOW);
        UpdateWindow(hwnd);
        if auto_install {
            PostMessageW(hwnd, WM_APP_AUTO_INSTALL, 0, 0);
        }
    }

    // SAFETY: Standard Win32 message pump.
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: Waits for next message in thread queue.
        let r = unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) };
        if r <= 0 {
            break;
        }
        // SAFETY: Translates & dispatches Win32 message to `wizard_wnd_proc`.
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    0
}

unsafe extern "system" fn wizard_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        wizard_wnd_proc_inner(hwnd, msg, wparam, lparam)
    }));
    match caught {
        Ok(res) => res,
        // SAFETY: Never unwind across an FFI boundary.
        Err(_) => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe fn wizard_wnd_proc_inner(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            // SAFETY: Standard Win32 non-client creation must run `DefWindowProcW` first.
            let def = unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            if def != 0 && lparam != 0 {
                // SAFETY: `lparam` points to `CREATESTRUCTW` during `WM_NCCREATE`.
                let cs = unsafe { &*(lparam as *const CREATESTRUCTW) };
                if !cs.lpCreateParams.is_null() {
                    // SAFETY: `lpCreateParams` points to live stack `WizardCreateParams` in `run_setup_wizard`.
                    let params = unsafe { &*(cs.lpCreateParams as *const WizardCreateParams) };
                    // SAFETY: Attaches `WizardUserData` pointer to `GWLP_USERDATA` until `WM_NCDESTROY`.
                    unsafe {
                        SetWindowLongPtrW(hwnd, GWLP_USERDATA, params.user_data as isize);
                    }
                    params.attached_to_hwnd.store(true, Ordering::Release);
                }
            }
            def
        }
        WM_CREATE => {
            if let Some(state_rc) = unsafe { clone_state_rc(hwnd) }
                && let Ok(mut state) = state_rc.try_borrow_mut()
            {
                state.hwnd_main = hwnd;
                create_wizard_controls(hwnd, &mut state);
                state.show_step(0);
            }
            0
        }
        WM_COMMAND => {
            let id = (wparam & 0xFFFF) as u16;
            let code = ((wparam >> 16) & 0xFFFF) as u16;
            if code == BN_CLICKED as u16
                && let Some(state_rc) = unsafe { clone_state_rc(hwnd) }
            {
                let ops = {
                    let Ok(mut state) = state_rc.try_borrow_mut() else {
                        return 0;
                    };
                    if state.destroyed {
                        return 0;
                    }
                    collect_button_click_ops(&mut state, id)
                };
                // `RefMut<WizardState>` is dropped BEFORE executing any modal/destroy/shell ops!
                execute_deferred_ops(hwnd, &state_rc, ops);
            }
            0
        }
        WM_APP_AUTO_INSTALL => {
            if let Some(state_rc) = unsafe { clone_state_rc(hwnd) }
                && let Ok(mut state) = state_rc.try_borrow_mut()
                && !state.installing
                && !state.destroyed
            {
                state.start_install();
            }
            0
        }
        WM_APP_PROGRESS => {
            let raw = lparam as *mut ProgressUpdateMsg;
            if !raw.is_null() {
                // SAFETY: Reclaims `ProgressUpdateMsg` posted by worker thread.
                let upd = unsafe { Box::from_raw(raw) };
                if let Some(state_rc) = unsafe { clone_state_rc(hwnd) }
                    && let Ok(state) = state_rc.try_borrow_mut()
                    && !state.destroyed
                {
                    // SAFETY: Sets Win32 progress bar position.
                    unsafe {
                        SendMessageW(state.prog_bar, PBM_SETPOS, upd.pct.min(100) as usize, 0);
                    }
                    set_window_text(state.prog_status, &upd.text);
                    state.append_log(&upd.text);
                }
            }
            0
        }
        WM_APP_INSTALL_DONE => {
            let raw = lparam as *mut InstallDoneMsg;
            if !raw.is_null() {
                // SAFETY: Reclaims `InstallDoneMsg` posted by worker thread.
                let done = unsafe { Box::from_raw(raw) };
                if let Some(state_rc) = unsafe { clone_state_rc(hwnd) } {
                    let ops = {
                        let Ok(mut state) = state_rc.try_borrow_mut() else {
                            return 0;
                        };
                        state.installing = false;
                        if state.destroyed {
                            return 0;
                        }
                        let mut ops = Vec::new();
                        match done.result {
                            Ok((install_dir, migrated)) => {
                                // SAFETY: Sets progress bar to 100%.
                                unsafe {
                                    SendMessageW(state.prog_bar, PBM_SETPOS, 100, 0);
                                }
                                let ext_dir = install_dir.join("extension");
                                let ext_str = ext_dir.to_string_lossy().into_owned();
                                set_window_text(state.edit_ext_path, &ext_str);
                                ops.push(DeferredWizardOp::CopyToClipboard {
                                    text: ext_str,
                                    btn_feedback: None,
                                });
                                if migrated {
                                    set_window_text(
                                        state.fin_note,
                                        "Migrated from legacy AppData install. Your settings & downloads were preserved.",
                                    );
                                }
                                state.show_step(3);
                            }
                            Err((_code, err_msg)) => {
                                ops.push(DeferredWizardOp::ShowMessage {
                                    title: "MHS Setup Error",
                                    text: err_msg,
                                    style: MB_OK | MB_ICONERROR,
                                });
                                ops.push(DeferredWizardOp::ShowStep(1));
                            }
                        }
                        ops
                    };
                    execute_deferred_ops(hwnd, &state_rc, ops);
                }
            }
            0
        }
        WM_CLOSE => {
            let is_installing = unsafe { clone_state_rc(hwnd) }
                .and_then(|rc| rc.try_borrow().ok().map(|s| s.installing))
                .unwrap_or(false);
            if is_installing {
                return 0;
            }
            // SAFETY: No `WizardState` borrow is held across `DestroyWindow`.
            unsafe {
                DestroyWindow(hwnd);
            }
            0
        }
        WM_DESTROY => {
            if let Some(state_rc) = unsafe { clone_state_rc(hwnd) }
                && let Ok(mut state) = state_rc.try_borrow_mut()
            {
                state.destroyed = true;
                state.destroy_fonts();
            }
            // SAFETY: Exits Win32 message loop cleanly; `GWLP_USERDATA` is reclaimed in `WM_NCDESTROY`.
            unsafe {
                PostQuitMessage(0);
            }
            0
        }
        WM_NCDESTROY => {
            // SAFETY: Reclaims `WizardUserData` stored in `GWLP_USERDATA` exactly once.
            let raw = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) } as *mut WizardUserData;
            if !raw.is_null() {
                let user_data = unsafe { Box::from_raw(raw) };
                user_data.reclaimed.store(true, Ordering::Release);
                if let Ok(mut state) = user_data.state.try_borrow_mut() {
                    state.destroyed = true;
                    state.destroy_fonts();
                }
            }
            // SAFETY: Completes non-client destruction cleanly.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe fn clone_state_rc(hwnd: HWND) -> Option<Rc<RefCell<WizardState>>> {
    // SAFETY: `GWLP_USERDATA` holds `*mut WizardUserData` from `WM_NCCREATE` until `WM_NCDESTROY` on the UI thread.
    let raw = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const WizardUserData;
    if raw.is_null() {
        None
    } else {
        Some(Rc::clone(unsafe { &(*raw).state }))
    }
}

fn collect_button_click_ops(state: &mut WizardState, id: u16) -> Vec<DeferredWizardOp> {
    let mut ops = Vec::new();
    match id {
        ID_BTN_BACK => {
            if state.step == 1 && !state.installing {
                state.show_step(0);
            }
        }
        ID_BTN_NEXT => {
            if state.installing {
                return ops;
            }
            match state.step {
                0 => {
                    state.show_step(1);
                    ops.push(DeferredWizardOp::SetFocus(state.edit_dir));
                }
                1 => {
                    let chosen = get_window_text(state.edit_dir).trim().to_string();
                    if chosen.is_empty() || !is_safe_install_dir(Path::new(&chosen)) {
                        ops.push(DeferredWizardOp::ShowMessage {
                            title: "MHS Setup",
                            text: "Please select a dedicated local installation folder (never a drive root, Windows, Program Files root, or junction)."
                                .to_string(),
                            style: MB_OK | MB_ICONWARNING,
                        });
                        return ops;
                    }
                    state.opts.install_dir = Some(PathBuf::from(chosen));
                    state.opts.desktop_shortcut = is_checked(state.chk_desktop);
                    state.opts.start_menu = is_checked(state.chk_start_menu);
                    state.opts.startup = is_checked(state.chk_startup);
                    state.opts.browser_host = is_checked(state.chk_browser_host);
                    state.opts.torrent_assoc = is_checked(state.chk_torrent);
                    state.start_install();
                }
                3 => {
                    let install_dir = state
                        .opts
                        .install_dir
                        .clone()
                        .unwrap_or_else(default_install_dir);
                    if is_checked(state.chk_launch) {
                        ops.push(DeferredWizardOp::RelaunchMdm {
                            install_dir,
                            updated_from: state.opts.updated_from.clone(),
                        });
                    }
                    ops.push(DeferredWizardOp::DestroyWindow);
                }
                _ => {}
            }
        }
        ID_BTN_CANCEL => {
            if !state.installing {
                ops.push(DeferredWizardOp::DestroyWindow);
            }
        }
        ID_CHK_STARTUP => {
            state.opts.interactive_startup_toggled = true;
        }
        ID_BTN_BROWSE => {
            ops.push(DeferredWizardOp::BrowseForFolder {
                edit_dir: state.edit_dir,
            });
        }
        ID_BTN_COPY_EXT => {
            let ext_text = get_window_text(state.edit_ext_path);
            ops.push(DeferredWizardOp::CopyToClipboard {
                text: ext_text,
                btn_feedback: Some(state.btn_copy_ext),
            });
        }
        ID_BTN_OPEN_EXT => {
            let ext_text = get_window_text(state.edit_ext_path);
            let trimmed = ext_text.trim();
            if !trimmed.is_empty() {
                ops.push(DeferredWizardOp::OpenDir(PathBuf::from(trimmed)));
            }
        }
        _ => {}
    }
    ops
}

fn execute_deferred_ops(
    hwnd: HWND,
    state_rc: &Rc<RefCell<WizardState>>,
    ops: Vec<DeferredWizardOp>,
) {
    for op in ops {
        match op {
            DeferredWizardOp::SetFocus(target) => {
                if !target.is_null() {
                    // SAFETY: `target` is a valid child HWND; no `WizardState` borrow is held.
                    unsafe {
                        SetFocus(target);
                    }
                }
            }
            DeferredWizardOp::ShowMessage { title, text, style } => {
                show_msg(hwnd, title, &text, style);
            }
            DeferredWizardOp::ShowStep(step) => {
                if let Ok(mut state) = state_rc.try_borrow_mut()
                    && !state.destroyed
                {
                    state.show_step(step);
                }
            }
            DeferredWizardOp::CopyToClipboard { text, btn_feedback } => {
                if copy_text_to_clipboard(&text)
                    && let Some(btn) = btn_feedback
                {
                    set_window_text(btn, "Copied!");
                }
            }
            DeferredWizardOp::BrowseForFolder { edit_dir } => {
                if let Some(picked) = browse_for_folder(hwnd) {
                    let still_alive = state_rc.try_borrow().map(|s| !s.destroyed).unwrap_or(false);
                    if still_alive {
                        let mut final_dir = picked;
                        if !final_dir
                            .file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.eq_ignore_ascii_case("MHS Download Manager"))
                        {
                            final_dir = final_dir.join("MHS Download Manager");
                        }
                        set_window_text(edit_dir, &final_dir.to_string_lossy());
                    }
                }
            }
            DeferredWizardOp::OpenDir(ext_path) => {
                if ext_path.is_dir() {
                    let _ = spawn_detached_shell_execute(&ext_path, "", false);
                }
            }
            DeferredWizardOp::RelaunchMdm {
                install_dir,
                updated_from,
            } => {
                relaunch_installed_mdm(&install_dir, updated_from.as_deref());
            }
            DeferredWizardOp::DestroyWindow => {
                // SAFETY: `RefMut<WizardState>` is not held; `WM_DESTROY`/`WM_NCDESTROY` run safely.
                unsafe {
                    DestroyWindow(hwnd);
                }
                break;
            }
        }
    }
}

fn create_wizard_controls(hwnd: HWND, state: &mut WizardState) {
    let font_name = str_to_wide_null_ascii("Segoe UI");
    // SAFETY: Creates standard CleanType Segoe UI fonts for wizard controls.
    unsafe {
        state.font_regular = CreateFontW(
            -13,
            0,
            0,
            0,
            FW_NORMAL as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            (DEFAULT_PITCH | FF_DONTCARE) as u32,
            font_name.as_ptr(),
        );
        state.font_bold = CreateFontW(
            -16,
            0,
            0,
            0,
            FW_SEMIBOLD as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            (DEFAULT_PITCH | FF_DONTCARE) as u32,
            font_name.as_ptr(),
        );
    }

    let mut rc = RECT {
        left: 0,
        top: 0,
        right: 624,
        bottom: 420,
    };
    // SAFETY: Reads actual client area dimensions.
    unsafe {
        let _ = windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut rc);
    }
    let cw = (rc.right - rc.left).max(580);
    let ch = (rc.bottom - rc.top).max(380);

    // Header
    state.lbl_title = create_ctrl(
        hwnd,
        "STATIC",
        PRODUCT_TITLE,
        WS_CHILD | WS_VISIBLE,
        20,
        14,
        cw - 40,
        24,
        0,
        state.font_bold,
    );
    state.lbl_subtitle = create_ctrl(
        hwnd,
        "STATIC",
        "Native Windows x64 Download Engine + Unpacked MV3 Browser Extension",
        WS_CHILD | WS_VISIBLE,
        20,
        40,
        cw - 40,
        18,
        0,
        state.font_regular,
    );

    // Step 0: Welcome
    state.wel_heading = create_ctrl(
        hwnd,
        "STATIC",
        concat!(
            "Welcome to MHS Download Manager ",
            env!("CARGO_PKG_VERSION"),
            " Setup"
        ),
        WS_CHILD,
        20,
        78,
        cw - 40,
        22,
        0,
        state.font_bold,
    );
    state.wel_desc = create_ctrl(
        hwnd,
        "STATIC",
        "This wizard installs native Rust mdm.exe, payload-free Uninstall.exe, and the unpacked MV3 browser extension ready for Chrome, Brave, Edge, Opera, and Firefox.",
        WS_CHILD,
        20,
        106,
        cw - 40,
        36,
        0,
        state.font_regular,
    );
    let default_dir = state
        .opts
        .install_dir
        .clone()
        .unwrap_or_else(default_install_dir);
    let summary = format!(
        "Installation Destination:\r\n  {}\r\n\r\nComponents Included:\r\n  - mdm.exe          Native Rust x64 Desktop App, CLI & MCP Server\r\n  - Uninstall.exe    Dedicated Payload-Free Windows Uninstaller\r\n  - extension\\       Unpacked MV3 Browser Extension (Chromium & Firefox)\r\n  - README.md        Documentation & Quick Start\r\n  - LICENSE          MIT License (Copyright (c) 2026 Mehedi Hasan Shihab)\r\n\r\nExisting v1.2.4 settings, vault secrets, and .mhs.part downloads are preserved automatically.",
        default_dir.display()
    );
    state.wel_box = create_ctrl(
        hwnd,
        "EDIT",
        &summary,
        WS_CHILD | WS_BORDER | WS_VSCROLL | (ES_MULTILINE as u32) | (ES_READONLY as u32),
        20,
        150,
        cw - 40,
        ch - 220,
        0,
        state.font_regular,
    );

    // Step 1: Install Directory & Integration Checkboxes
    state.loc_heading = create_ctrl(
        hwnd,
        "STATIC",
        "Choose Installation Location & Integration Options",
        WS_CHILD,
        20,
        78,
        cw - 40,
        22,
        0,
        state.font_bold,
    );
    state.loc_dir_lbl = create_ctrl(
        hwnd,
        "STATIC",
        "Destination Folder:",
        WS_CHILD,
        20,
        108,
        cw - 40,
        18,
        0,
        state.font_regular,
    );
    state.edit_dir = create_ctrl(
        hwnd,
        "EDIT",
        &default_dir.to_string_lossy(),
        WS_CHILD | WS_BORDER | WS_TABSTOP | (ES_AUTOHSCROLL as u32),
        20,
        130,
        cw - 140,
        25,
        ID_EDIT_DIR,
        state.font_regular,
    );
    state.btn_browse = create_ctrl(
        hwnd,
        "BUTTON",
        "Browse...",
        WS_CHILD | WS_TABSTOP | (BS_PUSHBUTTON as u32),
        cw - 110,
        129,
        90,
        27,
        ID_BTN_BROWSE,
        state.font_regular,
    );

    state.chk_desktop = create_checkbox(
        hwnd,
        "Create Desktop shortcut (MHS Download Manager)",
        22,
        172,
        cw - 44,
        ID_CHK_DESKTOP,
        state.font_regular,
        state.opts.desktop_shortcut,
    );
    state.chk_start_menu = create_checkbox(
        hwnd,
        "Create Start Menu shortcuts (App + Extension Folder + Uninstaller)",
        22,
        202,
        cw - 44,
        ID_CHK_START_MENU,
        state.font_regular,
        state.opts.start_menu,
    );
    state.chk_startup = create_checkbox(
        hwnd,
        "Launch MHS Download Manager automatically when Windows starts",
        22,
        232,
        cw - 44,
        ID_CHK_STARTUP,
        state.font_regular,
        state.opts.startup,
    );
    state.chk_browser_host = create_checkbox(
        hwnd,
        "Register Chrome, Brave, Edge & Firefox Native Messaging host",
        22,
        262,
        cw - 44,
        ID_CHK_BROWSER_HOST,
        state.font_regular,
        state.opts.browser_host,
    );
    state.chk_torrent = create_checkbox(
        hwnd,
        "Register magnet: URI & .torrent file associations",
        22,
        292,
        cw - 44,
        ID_CHK_TORRENT,
        state.font_regular,
        state.opts.torrent_assoc,
    );

    // Step 2: Progress
    state.prog_heading = create_ctrl(
        hwnd,
        "STATIC",
        concat!(
            "Installing MHS Download Manager ",
            env!("CARGO_PKG_VERSION"),
            "..."
        ),
        WS_CHILD,
        20,
        78,
        cw - 40,
        22,
        0,
        state.font_bold,
    );
    state.prog_bar = create_ctrl(
        hwnd,
        "msctls_progress32",
        "",
        WS_CHILD,
        20,
        112,
        cw - 40,
        24,
        0,
        state.font_regular,
    );
    // SAFETY: Configures Win32 progress bar 0..=100 range.
    unsafe {
        SendMessageW(state.prog_bar, PBM_SETRANGE32, 0, 100);
    }
    state.prog_status = create_ctrl(
        hwnd,
        "STATIC",
        "Preparing...",
        WS_CHILD,
        20,
        144,
        cw - 40,
        18,
        0,
        state.font_regular,
    );
    state.prog_log = create_ctrl(
        hwnd,
        "EDIT",
        "",
        WS_CHILD
            | WS_BORDER
            | WS_VSCROLL
            | (ES_MULTILINE as u32)
            | (ES_READONLY as u32)
            | (ES_AUTOVSCROLL as u32),
        20,
        168,
        cw - 40,
        ch - 236,
        0,
        state.font_regular,
    );

    // Step 3: Finish
    state.fin_heading = create_ctrl(
        hwnd,
        "STATIC",
        "Installation Complete!",
        WS_CHILD,
        20,
        78,
        cw - 40,
        24,
        0,
        state.font_bold,
    );
    state.fin_guide = create_ctrl(
        hwnd,
        "STATIC",
        "Unpacked Browser Extension folder (copied to clipboard — select via Developer Mode -> Load unpacked in Chrome/Brave/Edge):",
        WS_CHILD,
        20,
        108,
        cw - 40,
        34,
        0,
        state.font_regular,
    );
    state.edit_ext_path = create_ctrl(
        hwnd,
        "EDIT",
        "",
        WS_CHILD | WS_BORDER | (ES_READONLY as u32) | (ES_AUTOHSCROLL as u32),
        20,
        148,
        cw - 245,
        25,
        0,
        state.font_regular,
    );
    state.btn_copy_ext = create_ctrl(
        hwnd,
        "BUTTON",
        "Copy Path",
        WS_CHILD | WS_TABSTOP | (BS_PUSHBUTTON as u32),
        cw - 216,
        147,
        92,
        27,
        ID_BTN_COPY_EXT,
        state.font_regular,
    );
    state.btn_open_ext = create_ctrl(
        hwnd,
        "BUTTON",
        "Open Folder",
        WS_CHILD | WS_TABSTOP | (BS_PUSHBUTTON as u32),
        cw - 116,
        147,
        96,
        27,
        ID_BTN_OPEN_EXT,
        state.font_regular,
    );
    state.chk_launch = create_checkbox(
        hwnd,
        concat!(
            "Launch MHS Download Manager ",
            env!("CARGO_PKG_VERSION"),
            " now"
        ),
        22,
        192,
        cw - 44,
        ID_CHK_LAUNCH,
        state.font_regular,
        true,
    );
    state.fin_note = create_ctrl(
        hwnd,
        "STATIC",
        "Also accessible anytime inside mdm.exe via Help -> Open Browser Extension Folder.",
        WS_CHILD,
        20,
        228,
        cw - 40,
        36,
        0,
        state.font_regular,
    );

    // Footer buttons
    let btn_y = ch - 46;
    state.btn_back = create_ctrl(
        hwnd,
        "BUTTON",
        "< Back",
        WS_CHILD | WS_TABSTOP | (BS_PUSHBUTTON as u32),
        cw - 320,
        btn_y,
        94,
        30,
        ID_BTN_BACK,
        state.font_regular,
    );
    state.btn_next = create_ctrl(
        hwnd,
        "BUTTON",
        "Next >",
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | (BS_DEFPUSHBUTTON as u32),
        cw - 216,
        btn_y,
        98,
        30,
        ID_BTN_NEXT,
        state.font_regular,
    );
    state.btn_cancel = create_ctrl(
        hwnd,
        "BUTTON",
        "Cancel",
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | (BS_PUSHBUTTON as u32),
        cw - 108,
        btn_y,
        88,
        30,
        ID_BTN_CANCEL,
        state.font_regular,
    );
}

#[allow(clippy::too_many_arguments)]
fn create_ctrl(
    parent: HWND,
    class_name: &str,
    text: &str,
    style: u32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    id: u16,
    font: HFONT,
) -> HWND {
    let class_w = str_to_wide_null_ascii(class_name);
    let text_w = str_to_wide_null_ascii(text);
    // SAFETY: Creates standard child control owned by `parent`.
    let ctrl = unsafe {
        CreateWindowExW(
            0,
            class_w.as_ptr(),
            text_w.as_ptr(),
            style,
            x,
            y,
            w,
            h,
            parent,
            id as usize as *mut core::ffi::c_void,
            ptr::null_mut(),
            ptr::null(),
        )
    };
    if !ctrl.is_null() && !font.is_null() {
        // SAFETY: Applies `font` to child control.
        unsafe {
            SendMessageW(ctrl, WM_SETFONT, font as usize, 1);
        }
    }
    ctrl
}

#[allow(clippy::too_many_arguments)]
fn create_checkbox(
    parent: HWND,
    text: &str,
    x: i32,
    y: i32,
    w: i32,
    id: u16,
    font: HFONT,
    checked: bool,
) -> HWND {
    let h = create_ctrl(
        parent,
        "BUTTON",
        text,
        WS_CHILD | WS_TABSTOP | (BS_AUTOCHECKBOX as u32),
        x,
        y,
        w,
        22,
        id,
        font,
    );
    if !h.is_null() {
        // SAFETY: Initializes checkbox state.
        unsafe {
            SendMessageW(
                h,
                BM_SETCHECK,
                if checked {
                    BST_CHECKED_VAL
                } else {
                    BST_UNCHECKED_VAL
                },
                0,
            );
        }
    }
    h
}

fn is_checked(hwnd: HWND) -> bool {
    if hwnd.is_null() {
        return false;
    }
    // SAFETY: Queries Win32 checkbox state via `BM_GETCHECK`.
    unsafe { SendMessageW(hwnd, BM_GETCHECK, 0, 0) as usize == BST_CHECKED_VAL }
}

fn set_window_text(hwnd: HWND, text: &str) {
    if hwnd.is_null() {
        return;
    }
    let wide = str_to_wide_null_ascii(text);
    // SAFETY: `wide` is NUL-terminated UTF-16.
    unsafe {
        SetWindowTextW(hwnd, wide.as_ptr());
    }
}

fn get_window_text(hwnd: HWND) -> String {
    if hwnd.is_null() {
        return String::new();
    }
    // SAFETY: Queries window text length and copies UTF-16 code units.
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize + 1];
        let copied = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if copied <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..copied as usize])
    }
}

fn browse_for_folder(owner: HWND) -> Option<PathBuf> {
    let title =
        str_to_wide_null_ascii("Select folder where MHS Download Manager will be installed:");
    let mut display_buf = vec![0u16; 260];
    let bi = BrowseInfoW {
        hwnd_owner: owner,
        pidl_root: ptr::null(),
        psz_display_name: display_buf.as_mut_ptr(),
        lpsz_title: title.as_ptr(),
        ul_flags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE,
        lpfn: None,
        l_param: 0,
        i_image: 0,
    };
    // SAFETY: `BROWSEINFOW` references live buffers across `SHBrowseForFolderW`.
    let pidl = unsafe { SHBrowseForFolderW(&bi) };
    if pidl.is_null() {
        return None;
    }
    let mut path_buf = vec![0u16; 1024];
    // SAFETY: Resolves `pidl` to filesystem path and frees `pidl` via `CoTaskMemFree`.
    let ok = unsafe { SHGetPathFromIDListW(pidl, path_buf.as_mut_ptr()) };
    // SAFETY: Frees shell PIDL allocated by `SHBrowseForFolderW`.
    unsafe {
        CoTaskMemFree(pidl.cast());
    }
    if ok == 0 {
        return None;
    }
    let end = path_buf.iter().position(|&c| c == 0).unwrap_or(0);
    if end == 0 {
        return None;
    }
    Some(PathBuf::from(std::ffi::OsString::from_wide(
        &path_buf[..end],
    )))
}

fn copy_text_to_clipboard(text: &str) -> bool {
    let mut wide: Vec<u16> = OsStr::new(text).encode_wide().filter(|&u| u != 0).collect();
    wide.push(0);
    let byte_len = wide.len() * std::mem::size_of::<u16>();

    // SAFETY: Standard Win32 `CF_UNICODETEXT` clipboard allocation & transfer.
    unsafe {
        if OpenClipboard(ptr::null_mut()) == 0 {
            return false;
        }
        let ok = if EmptyClipboard() != 0 {
            let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len);
            if hmem.is_null() {
                false
            } else {
                let dst = GlobalLock(hmem).cast::<u16>();
                if dst.is_null() {
                    let _ = GlobalFree(hmem);
                    false
                } else {
                    ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
                    let _ = GlobalUnlock(hmem);
                    if SetClipboardData(CF_UNICODETEXT, hmem).is_null() {
                        let _ = GlobalFree(hmem);
                        false
                    } else {
                        true
                    }
                }
            }
        } else {
            false
        };
        let _ = CloseClipboard();
        ok
    }
}

fn show_msg(owner: HWND, title: &str, text: &str, style: u32) -> i32 {
    let title_w = str_to_wide_null_ascii(title);
    let text_w = str_to_wide_null_ascii(text);
    // SAFETY: Both strings are NUL-terminated UTF-16.
    unsafe { MessageBoxW(owner, text_w.as_ptr(), title_w.as_ptr(), style) }
}
