use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use mhs_app::UiSnapshot;
use mhs_core::error::{MhsError, MhsResult};
use mhs_core::format::format_speed;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, PAINTSTRUCT, ScreenToClient};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{IDropTarget, RegisterDragDrop, RevokeDragDrop};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, GWLP_USERDATA, GetCursorPos,
    GetWindowLongPtrW, GetWindowRect, IDC_ARROW, LWA_ALPHA, LoadCursorW, RegisterClassExW, SW_HIDE,
    SW_SHOWNA, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetLayeredWindowAttributes,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_NCCREATE, WM_NCDESTROY, WM_PAINT, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use crate::chrome_window::RectPx;
use crate::d2d_device::{BrushCache, D2dDeviceManager, DEFAULT_DPI, HwndRenderTarget};
use crate::font_cache::{FontCache, TextAlignment};
use crate::theme_runtime::{ColorToken, ThemePaletteRuntime};
use crate::widgets::{
    DrawList, DroppedTarget, GridDropTarget, PointF, RectF, SpeedUnit, TextDrawStyle, ThemeColor,
    render_draw_list,
};

pub const DROP_TARGET_SIZE_DIP: f32 = 88.0;
const DROP_CLASS_NAME: PCWSTR = w!("MhsFloatingDropTargetClass");

#[derive(Debug, Clone)]
pub struct DropTargetState {
    pub x: i32,
    pub y: i32,
    pub visible: bool,
    pub dragging: bool,
    pub drag_origin_cursor: (i32, i32),
    pub drag_origin_window: (i32, i32),
    pub hovering_drop: bool,
    pub speed_label: String,
    pub active_count: usize,
    pub dropped_queue: Vec<DroppedTarget>,
}

impl DropTargetState {
    pub fn new(initial_x: i32, initial_y: i32, work_area: RectPx) -> Self {
        let (x, y) = Self::clamp_position(initial_x, initial_y, work_area);
        Self {
            x,
            y,
            visible: false,
            dragging: false,
            drag_origin_cursor: (0, 0),
            drag_origin_window: (x, y),
            hovering_drop: false,
            speed_label: "Drop URL".to_string(),
            active_count: 0,
            dropped_queue: Vec::new(),
        }
    }

    pub fn clamp_position(x: i32, y: i32, work_area: RectPx) -> (i32, i32) {
        let size = DROP_TARGET_SIZE_DIP as i32;
        let max_x = (work_area.right - size).max(work_area.left);
        let max_y = (work_area.bottom - size).max(work_area.top);
        let cx = if x < 0 {
            (work_area.right - size - 20).max(work_area.left)
        } else {
            x.clamp(work_area.left, max_x)
        };
        let cy = if y < 0 {
            (work_area.bottom - size - 20).max(work_area.top)
        } else {
            y.clamp(work_area.top, max_y)
        };
        (cx, cy)
    }

    pub fn update_from_snapshot(&mut self, snapshot: &UiSnapshot, unit: SpeedUnit) -> bool {
        self.active_count = snapshot.active_count;
        let next = if snapshot.active_count > 0 {
            let formatted = format_speed(snapshot.global_speed_bps, unit.as_mhs_unit_str());
            if formatted.is_empty() {
                "Active".to_string()
            } else {
                formatted
            }
        } else {
            "Drop URL".to_string()
        };
        if next != self.speed_label {
            self.speed_label = next;
            true
        } else {
            false
        }
    }

    pub fn build_draw_list(&self, _palette: &ThemePaletteRuntime, draw_list: &mut DrawList) {
        let bounds = RectF::new(0.0, 0.0, DROP_TARGET_SIZE_DIP, DROP_TARGET_SIZE_DIP);
        draw_list.fill_rounded_rect(bounds, 14.0, ColorToken::BackgroundCard);
        draw_list.stroke_rounded_rect(
            bounds.inset(1.0, 1.0),
            13.0,
            if self.hovering_drop { 2.5 } else { 1.8 },
            if self.hovering_drop {
                ColorToken::AccentCyan
            } else {
                ColorToken::AccentPrimary
            },
        );

        let cx = bounds.width * 0.5;
        let arrow_col = ThemeColor::solid(ColorToken::AccentCyan);
        draw_list.draw_line(PointF::new(cx, 18.0), PointF::new(cx, 36.0), 2.2, arrow_col);
        draw_list.draw_line(
            PointF::new(cx - 7.0, 29.0),
            PointF::new(cx, 36.5),
            2.2,
            arrow_col,
        );
        draw_list.draw_line(
            PointF::new(cx + 7.0, 29.0),
            PointF::new(cx, 36.5),
            2.2,
            arrow_col,
        );

        draw_list.draw_text(
            RectF::new(6.0, 44.0, bounds.width - 12.0, 16.0),
            "MHS DM",
            TextDrawStyle::default()
                .with_size(11.0)
                .with_weight(700)
                .with_alignment(TextAlignment::Center),
            ColorToken::AccentPrimary,
        );
        draw_list.draw_text(
            RectF::new(4.0, 62.0, bounds.width - 8.0, 18.0),
            &self.speed_label,
            TextDrawStyle::default()
                .with_size(10.5)
                .with_weight(600)
                .with_alignment(TextAlignment::Center),
            ColorToken::TextPrimary,
        );
    }
}

struct DropWndInner {
    hwnd: HWND,
    state: DropTargetState,
    destroyed: bool,
    attached: AtomicBool,
    drop_registered: bool,
}

pub struct FloatingDropTarget {
    inner: Rc<RefCell<DropWndInner>>,
    pending_drops: Arc<Mutex<Vec<DroppedTarget>>>,
    draw_list: RefCell<DrawList>,
    brushes: RefCell<BrushCache>,
    fonts: RefCell<FontCache>,
    target: HwndRenderTarget,
    // Declared strictly AFTER `target`, `brushes`, and `fonts` so all Direct2D/DXGI/DirectWrite
    // COM resources drop strictly before `CoUninitialize` and `OleUninitialize`.
    device: D2dDeviceManager,
    _ole_guard: super::OleInitGuard,
}

struct DropConstructGuard {
    hwnd: HWND,
    drop_registered: bool,
    armed: bool,
}

impl Drop for DropConstructGuard {
    fn drop(&mut self) {
        if !self.armed || self.hwnd.is_invalid() {
            return;
        }
        if self.drop_registered {
            unsafe {
                let _ = RevokeDragDrop(self.hwnd);
            }
        }
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

impl FloatingDropTarget {
    pub fn new(
        initial_x: i32,
        initial_y: i32,
        palette: ThemePaletteRuntime,
        prefer_warp: bool,
    ) -> MhsResult<Self> {
        let ole_guard = super::OleInitGuard::initialize();
        let device = D2dDeviceManager::new(prefer_warp)?;

        let hmod = unsafe { GetModuleHandleW(None) }
            .map_err(|e| MhsError::Internal(format!("GetModuleHandleW failed: {e}")))?;
        let hinstance = HINSTANCE::from(hmod);
        register_drop_window_class(hinstance)?;

        let work_area = RectPx::new(0, 0, 1920, 1040);
        let state = DropTargetState::new(initial_x, initial_y, work_area);
        let inner = Rc::new(RefCell::new(DropWndInner {
            hwnd: HWND::default(),
            state: state.clone(),
            destroyed: false,
            attached: AtomicBool::new(false),
            drop_registered: false,
        }));

        let raw_param = Rc::into_raw(Rc::clone(&inner));
        let title_w = crate::font_cache::to_wide_null("MHS Drop Target");
        let size_px = DROP_TARGET_SIZE_DIP as i32;
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
                DROP_CLASS_NAME,
                PCWSTR(title_w.as_ptr()),
                WS_POPUP,
                state.x,
                state.y,
                size_px,
                size_px,
                None,
                None,
                Some(hinstance),
                Some(raw_param as *const core::ffi::c_void),
            )
        }
        .map_err(|e| {
            if !inner.borrow().attached.load(Ordering::Acquire) {
                unsafe {
                    drop(Rc::from_raw(raw_param));
                }
            }
            MhsError::Internal(format!("CreateWindowExW FloatingDropTarget failed: {e}"))
        })?;

        let mut rollback = DropConstructGuard {
            hwnd,
            drop_registered: false,
            armed: true,
        };

        unsafe {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 230, LWA_ALPHA);
        }

        let pending_drops = Arc::new(Mutex::new(Vec::new()));
        let queue_ref = Arc::clone(&pending_drops);
        let drop_target: IDropTarget = GridDropTarget::new(Arc::new(move |targets| {
            queue_ref
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(targets);
        }))
        .into();
        if unsafe { RegisterDragDrop(hwnd, &drop_target) }.is_ok() {
            inner.borrow_mut().drop_registered = true;
            rollback.drop_registered = true;
        }

        let target =
            device.create_hwnd_target(hwnd, size_px as u32, size_px as u32, DEFAULT_DPI)?;
        let fonts = FontCache::from_device(&device);
        rollback.armed = false;

        let me = Self {
            inner,
            pending_drops,
            draw_list: RefCell::new(DrawList::new()),
            brushes: RefCell::new(BrushCache::new()),
            fonts: RefCell::new(fonts),
            target,
            device,
            _ole_guard: ole_guard,
        };
        let _ = me.render_frame(&palette);
        Ok(me)
    }

    pub fn is_ole_drop_registered(&self) -> bool {
        self.inner.borrow().drop_registered
    }

    pub fn hwnd(&self) -> HWND {
        self.inner.borrow().hwnd
    }

    pub fn position(&self) -> (i32, i32) {
        let st = &self.inner.borrow().state;
        (st.x, st.y)
    }

    pub fn prepare_visible(&mut self, visible: bool) -> (HWND, bool) {
        let mut st = self.inner.borrow_mut();
        st.state.visible = visible;
        (st.hwnd, visible)
    }

    pub fn set_visible(&mut self, visible: bool) {
        let (hwnd, vis) = self.prepare_visible(visible);
        show_drop_target_unlocked(hwnd, vis);
    }

    pub fn update_from_snapshot(
        &mut self,
        snapshot: &UiSnapshot,
        unit: SpeedUnit,
        palette: &ThemePaletteRuntime,
    ) {
        let changed = self
            .inner
            .borrow_mut()
            .state
            .update_from_snapshot(snapshot, unit);
        if changed && self.inner.borrow().state.visible {
            let _ = self.render_frame(palette);
        }
    }

    pub fn take_dropped_targets(&self) -> Vec<DroppedTarget> {
        std::mem::take(&mut *self.pending_drops.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn render_frame(&self, palette: &ThemePaletteRuntime) -> MhsResult<()> {
        let mut draw_list = self.draw_list.borrow_mut();
        draw_list.clear();
        {
            let st = self.inner.borrow();
            st.state.build_draw_list(palette, &mut draw_list);
        }
        let mut brushes = self.brushes.borrow_mut();
        let mut fonts = self.fonts.borrow_mut();
        self.target.begin_draw();
        self.target.clear(palette.color(ColorToken::BackgroundMain));
        render_draw_list(
            &draw_list,
            self.device.device_context(),
            &mut brushes,
            &mut fonts,
            palette,
        )?;
        let _ = self.target.end_draw_and_present(0)?;
        Ok(())
    }
}

pub fn show_drop_target_unlocked(hwnd: HWND, visible: bool) {
    if !hwnd.is_invalid() {
        unsafe {
            let _ = ShowWindow(hwnd, if visible { SW_SHOWNA } else { SW_HIDE });
        }
    }
}

impl Drop for FloatingDropTarget {
    fn drop(&mut self) {
        let (hwnd, drop_reg) = if let Ok(mut st) = self.inner.try_borrow_mut() {
            let reg = st.drop_registered;
            st.drop_registered = false;
            (st.hwnd, reg)
        } else {
            (HWND::default(), false)
        };
        if !hwnd.is_invalid() {
            if drop_reg {
                unsafe {
                    let _ = RevokeDragDrop(hwnd);
                }
            }
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

fn register_drop_window_class(hinstance: HINSTANCE) -> MhsResult<()> {
    static ATOM: OnceLock<u16> = OnceLock::new();
    if ATOM.get().is_some() {
        return Ok(());
    }
    let cursor = unsafe { LoadCursorW(None, IDC_ARROW) }
        .map_err(|e| MhsError::Internal(format!("LoadCursorW failed: {e}")))?;
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(drop_wnd_proc),
        hInstance: hinstance,
        hIcon: crate::d2d_device::load_shared_app_hicon(false),
        hCursor: cursor,
        lpszClassName: DROP_CLASS_NAME,
        hIconSm: crate::d2d_device::load_shared_app_hicon(true),
        ..Default::default()
    };
    let atom = unsafe { RegisterClassExW(&wc) };
    if atom == 0 {
        return Err(MhsError::Internal(format!(
            "RegisterClassExW drop target failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    let _ = ATOM.set(atom);
    Ok(())
}

unsafe extern "system" fn drop_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        drop_wnd_proc_inner(hwnd, msg, wparam, lparam)
    })) {
        Ok(r) => r,
        Err(_) => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe fn drop_wnd_proc_inner(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let cs = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
        let raw_ptr = cs.lpCreateParams as *const RefCell<DropWndInner>;
        if !raw_ptr.is_null() {
            unsafe {
                let inner_ref = &*raw_ptr;
                if let Ok(mut st) = inner_ref.try_borrow_mut() {
                    st.hwnd = hwnd;
                    st.attached.store(true, Ordering::Release);
                }
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw_ptr as isize);
            }
        }
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }

    let raw = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<DropWndInner>;
    if msg == WM_NCDESTROY {
        if !raw.is_null() {
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                let rc = Rc::from_raw(raw);
                if let Ok(mut st) = rc.try_borrow_mut() {
                    st.destroyed = true;
                    st.hwnd = HWND::default();
                }
                drop(rc);
            }
        }
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    if raw.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let inner = unsafe { &*raw };

    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            unsafe {
                let _ = BeginPaint(hwnd, &mut ps);
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let mut pt = POINT::default();
            let _ = unsafe { GetCursorPos(&mut pt) };
            let mut wr = RECT::default();
            let _ = unsafe { GetWindowRect(hwnd, &mut wr) };
            if let Ok(mut st) = inner.try_borrow_mut() {
                st.state.dragging = true;
                st.state.drag_origin_cursor = (pt.x, pt.y);
                st.state.drag_origin_window = (wr.left, wr.top);
            }
            let _ = unsafe { SetCapture(hwnd) };
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let move_pos = inner.try_borrow().ok().and_then(|st| {
                if st.state.dragging {
                    let mut pt = POINT::default();
                    let _ = unsafe { GetCursorPos(&mut pt) };
                    let dx = pt.x - st.state.drag_origin_cursor.0;
                    let dy = pt.y - st.state.drag_origin_cursor.1;
                    Some((
                        st.state.drag_origin_window.0 + dx,
                        st.state.drag_origin_window.1 + dy,
                    ))
                } else {
                    None
                }
            });
            if let Some((nx, ny)) = move_pos {
                if let Ok(mut st) = inner.try_borrow_mut() {
                    st.state.x = nx;
                    st.state.y = ny;
                }
                unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        nx,
                        ny,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
            let mut cpt = POINT::default();
            let _ = unsafe { ScreenToClient(hwnd, &mut cpt) };
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let was_dragging = inner.try_borrow_mut().ok().is_some_and(|mut st| {
                let d = st.state.dragging;
                st.state.dragging = false;
                d
            });
            if was_dragging {
                let _ = unsafe { ReleaseCapture() };
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
