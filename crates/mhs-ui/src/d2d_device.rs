use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr;
use std::sync::OnceLock;

use mhs_core::error::{MhsError, MhsResult};
use windows::Win32::Foundation::{
    D2DERR_RECREATE_TARGET, E_FAIL, FreeLibrary, GlobalFree, HINSTANCE, HMODULE, HWND,
    RPC_E_CHANGED_MODE, S_OK,
};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_IGNORE, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F,
    D2D1_GRADIENT_STOP, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_OPTIONS_TARGET,
    D2D1_BITMAP_PROPERTIES1, D2D1_CAP_STYLE_ROUND, D2D1_DASH_STYLE_SOLID,
    D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_EXTEND_MODE_CLAMP,
    D2D1_FACTORY_OPTIONS, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_GAMMA_2_2,
    D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, D2D1_LINE_JOIN_ROUND,
    D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES, D2D1_ROUNDED_RECT, D2D1_STROKE_STYLE_PROPERTIES,
    D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE, D2D1CreateFactory, ID2D1Bitmap, ID2D1Bitmap1, ID2D1Brush,
    ID2D1Device, ID2D1DeviceContext, ID2D1Factory, ID2D1Factory1, ID2D1LinearGradientBrush,
    ID2D1RenderTarget, ID2D1SolidColorBrush, ID2D1StrokeStyle,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL,
    D3D_FEATURE_LEVEL_9_1, D3D_FEATURE_LEVEL_9_2, D3D_FEATURE_LEVEL_9_3, D3D_FEATURE_LEVEL_10_0,
    D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWriteCreateFactory, IDWriteFactory, IDWriteTextLayout,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_PRESENT, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
    DXGI_SWAP_EFFECT_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter, IDXGIDevice,
    IDXGIFactory2, IDXGISurface, IDXGISwapChain1,
};
use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::LibraryLoader::{
    FindResourceW, GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    LoadResource, LockResource, SizeofResource,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
#[cfg(any(test, debug_assertions))]
use windows::Win32::UI::WindowsAndMessaging::CreateIconFromResourceEx;
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, HICON, IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTCOLOR, LR_SHARED, LoadIconW,
    LoadImageW, LookupIconIdFromDirectoryEx, RT_GROUP_ICON, RT_ICON, SM_CXICON, SM_CXSMICON,
    SM_CYICON, SM_CYSMICON,
};
use windows::core::{Error as WinError, HRESULT, Interface, PCSTR, PCWSTR, Result as WinResult, w};

use crate::font_cache::FontCache;
use crate::theme_runtime::{ColorToken, ThemePaletteRuntime};

/// Default Direct2D DPI (`100%` scale = `96.0`).
pub const DEFAULT_DPI: f32 = 96.0;

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct RawVec2 {
    pub(crate) x: f32,
    pub(crate) y: f32,
}

#[inline]
pub(crate) fn to_d2d_vec2<V: Copy>(x: f32, y: f32) -> V {
    assert_eq!(std::mem::size_of::<RawVec2>(), std::mem::size_of::<V>());
    assert_eq!(std::mem::align_of::<RawVec2>(), std::mem::align_of::<V>());
    let raw = RawVec2 { x, y };
    // SAFETY: `windows_numerics::Vector2` is `#[repr(C)] { X: f32, Y: f32 }` with matching layout.
    unsafe { std::mem::transmute_copy(&raw) }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct RawMatrix3x2 {
    pub(crate) m11: f32,
    pub(crate) m12: f32,
    pub(crate) m21: f32,
    pub(crate) m22: f32,
    pub(crate) m31: f32,
    pub(crate) m32: f32,
}

impl RawMatrix3x2 {
    pub(crate) const IDENTITY: Self = Self {
        m11: 1.0,
        m12: 0.0,
        m21: 0.0,
        m22: 1.0,
        m31: 0.0,
        m32: 0.0,
    };

    #[inline]
    pub(crate) const fn scale(s: f32) -> Self {
        Self {
            m11: s,
            m12: 0.0,
            m21: 0.0,
            m22: s,
            m31: 0.0,
            m32: 0.0,
        }
    }

    #[inline]
    pub(crate) fn is_identity(self) -> bool {
        (self.m11 - 1.0).abs() < 1e-4
            && self.m12.abs() < 1e-4
            && self.m21.abs() < 1e-4
            && (self.m22 - 1.0).abs() < 1e-4
            && self.m31.abs() < 1e-4
            && self.m32.abs() < 1e-4
    }
}

#[inline]
pub(crate) fn sanitize_ui_scale(scale: f32) -> f32 {
    if scale.is_finite() {
        scale.clamp(0.80, 2.00)
    } else {
        1.0
    }
}

#[inline]
fn call_set_transform<M: Copy>(set_fn: impl FnOnce(*const M), raw: RawMatrix3x2) {
    assert_eq!(
        std::mem::size_of::<RawMatrix3x2>(),
        std::mem::size_of::<M>()
    );
    assert_eq!(
        std::mem::align_of::<RawMatrix3x2>(),
        std::mem::align_of::<M>()
    );
    // SAFETY: `D2D_MATRIX_3X2_F` / `windows_numerics::Matrix3x2` is `#[repr(C)]` 6 `f32`s.
    let typed: M = unsafe { std::mem::transmute_copy(&raw) };
    set_fn(&raw const typed);
}

#[inline]
fn call_get_transform<M: Copy>(get_fn: impl FnOnce(*mut M)) -> RawMatrix3x2 {
    assert_eq!(
        std::mem::size_of::<RawMatrix3x2>(),
        std::mem::size_of::<M>()
    );
    assert_eq!(
        std::mem::align_of::<RawMatrix3x2>(),
        std::mem::align_of::<M>()
    );
    let mut typed = std::mem::MaybeUninit::<M>::zeroed();
    get_fn(typed.as_mut_ptr());
    // SAFETY: `GetTransform` initializes all 6 `f32` fields of the matrix.
    unsafe { std::mem::transmute_copy(&typed.assume_init()) }
}

#[inline]
pub(crate) fn set_dc_transform(dc: &ID2D1DeviceContext, m: RawMatrix3x2) {
    call_set_transform(|ptr| unsafe { dc.SetTransform(ptr) }, m);
}

#[inline]
pub(crate) fn get_dc_transform(dc: &ID2D1DeviceContext) -> RawMatrix3x2 {
    call_get_transform(|ptr| unsafe { dc.GetTransform(ptr) })
}

/// RAII guard applying a uniform UI scale transform only when the device context currently holds
/// the identity matrix (avoiding double-scaling when `HwndRenderTarget::set_ui_scale` already set it).
pub(crate) struct UiScaleTransformGuard<'a> {
    dc: &'a ID2D1DeviceContext,
    prev: Option<RawMatrix3x2>,
}

impl<'a> UiScaleTransformGuard<'a> {
    pub(crate) fn push_if_identity(dc: &'a ID2D1DeviceContext, ui_scale: f32) -> Self {
        let safe = sanitize_ui_scale(ui_scale);
        if (safe - 1.0).abs() < 1e-4 {
            return Self { dc, prev: None };
        }
        let prev = get_dc_transform(dc);
        if prev.is_identity() {
            set_dc_transform(dc, RawMatrix3x2::scale(safe));
            Self {
                dc,
                prev: Some(prev),
            }
        } else {
            Self { dc, prev: None }
        }
    }
}

impl Drop for UiScaleTransformGuard<'_> {
    fn drop(&mut self) {
        if let Some(prev) = self.prev {
            set_dc_transform(self.dc, prev);
        }
    }
}

/// Converts a `D2D1_COLOR_F` into a packed `0xRRGGBBAA` key for [`BrushCache`].
#[inline]
pub fn color_to_rgba_u32(color: D2D1_COLOR_F) -> u32 {
    let r = (color.r.clamp(0.0, 1.0) * 255.0).round() as u32;
    let g = (color.g.clamp(0.0, 1.0) * 255.0).round() as u32;
    let b = (color.b.clamp(0.0, 1.0) * 255.0).round() as u32;
    let a = (color.a.clamp(0.0, 1.0) * 255.0).round() as u32;
    (r << 24) | (g << 16) | (b << 8) | a
}

/// Converts a packed `0xRRGGBBAA` integer back into `D2D1_COLOR_F`.
#[inline]
pub fn color_from_rgba_u32(rgba: u32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: ((rgba >> 24) & 0xFF) as f32 / 255.0,
        g: ((rgba >> 16) & 0xFF) as f32 / 255.0,
        b: ((rgba >> 8) & 0xFF) as f32 / 255.0,
        a: (rgba & 0xFF) as f32 / 255.0,
    }
}

/// Converts a normalized `[r, g, b, a]` slice to packed `0xRRGGBBAA`.
#[inline]
pub fn f32_rgba_to_u32(rgba: [f32; 4]) -> u32 {
    color_to_rgba_u32(D2D1_COLOR_F {
        r: rgba[0],
        g: rgba[1],
        b: rgba[2],
        a: rgba[3],
    })
}

static APP_LOGO_PREMULTIPLIED_BGRA: OnceLock<(u32, u32, Vec<u8>)> = OnceLock::new();
#[cfg(any(test, debug_assertions))]
const EMBEDDED_APP_ICO: &[u8] = include_bytes!("../../../assets/mdm.ico");
static SHARED_APP_HICONS: OnceLock<(isize, isize)> = OnceLock::new();
static AUTHOR_AVATAR_PREMULTIPLIED_BGRA: OnceLock<Option<(u32, u32, Vec<u8>)>> = OnceLock::new();
const EMBEDDED_AUTHOR_JPG: &[u8] = include_bytes!("../../../assets/author_shihab.jpg");
const AUTHOR_AVATAR_TARGET_DIM: u32 = 192;

fn load_app_hicon_for_size(cx: i32, cy: i32) -> HICON {
    let target_w = cx.max(16);
    let target_h = cy.max(16);

    // 1. Primary path (production `mdm.exe`): load shared HICON from embedded RT_GROUP_ICON #1.
    if let Ok(hmod) = unsafe { GetModuleHandleW(None) } {
        let hinst = HINSTANCE::from(hmod);
        if let Ok(handle) = unsafe {
            LoadImageW(
                Some(hinst),
                PCWSTR(ptr::without_provenance::<u16>(1)),
                IMAGE_ICON,
                target_w,
                target_h,
                LR_SHARED,
            )
        } && !handle.is_invalid()
        {
            return HICON(handle.0);
        }
    }

    // 2. Fallback path (unit/integration test executables without mdm.res): build HICON from
    //    the closest resolution frame in embedded `assets/mdm.ico`.
    #[cfg(any(test, debug_assertions))]
    if let Some(frame) = select_ico_frame_for_size(EMBEDDED_APP_ICO, target_w as u32)
        && let Ok(hicon) = unsafe {
            CreateIconFromResourceEx(
                frame,
                true,
                0x0003_0000,
                target_w,
                target_h,
                LR_DEFAULTCOLOR,
            )
        }
        && !hicon.is_invalid()
    {
        return hicon;
    }

    unsafe { LoadIconW(None, IDI_APPLICATION) }.unwrap_or_default()
}

#[cfg(any(test, debug_assertions))]
fn select_ico_frame_for_size(ico: &[u8], target_dim: u32) -> Option<&[u8]> {
    if ico.len() < 6 {
        return None;
    }
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let ico_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if reserved != 0 || ico_type != 1 || count == 0 {
        return None;
    }
    let mut best: Option<(u32, usize, usize)> = None;
    for idx in 0..count {
        let dir_off = 6 + idx * 16;
        if dir_off + 16 > ico.len() {
            break;
        }
        let w = match ico[dir_off] {
            0 => 256u32,
            v => u32::from(v),
        };
        let img_sz = u32::from_le_bytes([
            ico[dir_off + 8],
            ico[dir_off + 9],
            ico[dir_off + 10],
            ico[dir_off + 11],
        ]) as usize;
        let img_off = u32::from_le_bytes([
            ico[dir_off + 12],
            ico[dir_off + 13],
            ico[dir_off + 14],
            ico[dir_off + 15],
        ]) as usize;
        if img_sz == 0
            || img_off
                .checked_add(img_sz)
                .is_none_or(|end| end > ico.len())
        {
            continue;
        }
        let score = w.abs_diff(target_dim);
        let better = match best {
            None => true,
            Some((best_score, _, _)) => score < best_score,
        };
        if better {
            best = Some((score, img_off, img_sz));
        }
    }
    best.map(|(_, off, sz)| &ico[off..off + sz])
}

/// Returns a process-lifetime shared official MHS `HICON` (`small=true` for system tray and
/// small title-bar/Alt+Tab icons; `small=false` for large taskbar/Alt+Tab icons).
///
/// Never call `DestroyIcon` on the returned handle; it is cached once per process.
pub fn load_shared_app_hicon(small: bool) -> HICON {
    let &(small_raw, big_raw) = SHARED_APP_HICONS.get_or_init(|| {
        let sm_x = unsafe { GetSystemMetrics(SM_CXSMICON) }.max(16);
        let sm_y = unsafe { GetSystemMetrics(SM_CYSMICON) }.max(16);
        let lg_x = unsafe { GetSystemMetrics(SM_CXICON) }.max(32);
        let lg_y = unsafe { GetSystemMetrics(SM_CYICON) }.max(32);
        let sm = load_app_hicon_for_size(sm_x, sm_y);
        let lg = load_app_hicon_for_size(lg_x, lg_y);
        (sm.0 as isize, lg.0 as isize)
    });
    let raw = if small { small_raw } else { big_raw };
    HICON(raw as *mut c_void)
}

fn load_app_logo_bgra_from_pe_resources() -> Option<(u32, u32, Vec<u8>)> {
    // Load the 64×64 (or closest) `RT_ICON` entry directly from the executable's `.rsrc` section
    // (`RT_GROUP_ICON` #1 linked by `bins/mhs-desktop/build.rs`), avoiding a duplicate 193.5 KiB
    // copy of `assets/mdm.ico` in release `.rdata`.
    let grp_res = unsafe {
        FindResourceW(
            None,
            PCWSTR(ptr::without_provenance::<u16>(1)),
            RT_GROUP_ICON,
        )
    };
    if grp_res.is_invalid() {
        return None;
    }
    let grp_size = unsafe { SizeofResource(None, grp_res) } as usize;
    if grp_size < 6 {
        return None;
    }
    let grp_hglob = unsafe { LoadResource(None, grp_res) }.ok()?;
    let grp_ptr = unsafe { LockResource(grp_hglob) };
    if grp_ptr.is_null() {
        return None;
    }

    let icon_id = unsafe {
        LookupIconIdFromDirectoryEx(
            grp_ptr.cast::<u8>().cast_const(),
            true,
            64,
            64,
            LR_DEFAULTCOLOR,
        )
    };
    let icon_id = u16::try_from(icon_id).ok().filter(|&id| id != 0)?;

    let icon_res = unsafe {
        FindResourceW(
            None,
            PCWSTR(ptr::without_provenance::<u16>(usize::from(icon_id))),
            RT_ICON,
        )
    };
    if icon_res.is_invalid() {
        return None;
    }
    let icon_size = unsafe { SizeofResource(None, icon_res) } as usize;
    if icon_size < 8 {
        return None;
    }
    let icon_hglob = unsafe { LoadResource(None, icon_res) }.ok()?;
    let icon_ptr = unsafe { LockResource(icon_hglob) };
    if icon_ptr.is_null() {
        return None;
    }

    // SAFETY: `icon_ptr` points to `icon_size` immutable bytes mapped inside the executable's
    // `.rsrc` section for the lifetime of the current process image.
    let icon_bytes = unsafe { std::slice::from_raw_parts(icon_ptr.cast::<u8>(), icon_size) };
    decode_rt_icon_bgra(icon_bytes).ok()
}

fn decode_rt_icon_bgra(icon_bytes: &[u8]) -> MhsResult<(u32, u32, Vec<u8>)> {
    const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if icon_bytes.starts_with(PNG_SIGNATURE) {
        return decode_gdiplus_image_premultiplied_bgra(icon_bytes)
            .ok_or_else(|| MhsError::Internal("failed to decode PNG RT_ICON via GDI+".into()));
    }
    decode_dib32_bgra(icon_bytes)
}

fn decoded_app_logo_bgra() -> MhsResult<&'static (u32, u32, Vec<u8>)> {
    if let Some(cached) = APP_LOGO_PREMULTIPLIED_BGRA.get() {
        return Ok(cached);
    }
    if let Some(decoded) = load_app_logo_bgra_from_pe_resources() {
        return Ok(APP_LOGO_PREMULTIPLIED_BGRA.get_or_init(|| decoded));
    }
    #[cfg(any(test, debug_assertions))]
    {
        let decoded = decode_ico_best_dib_bgra(EMBEDDED_APP_ICO)?;
        Ok(APP_LOGO_PREMULTIPLIED_BGRA.get_or_init(|| decoded))
    }
    #[cfg(not(any(test, debug_assertions)))]
    {
        Err(MhsError::Internal(
            "RT_GROUP_ICON #1 app logo resource not found in executable".into(),
        ))
    }
}

/// Decodes the embedded developer portrait (`assets/author_shihab.jpg`) once into a centered,
/// circularly masked, anti-aliased `192×192` premultiplied BGRA bitmap for Direct2D 1.1.
pub fn decoded_author_avatar_bgra() -> Option<&'static (u32, u32, Vec<u8>)> {
    AUTHOR_AVATAR_PREMULTIPLIED_BGRA
        .get_or_init(|| {
            decode_jpeg_circular_avatar_bgra(EMBEDDED_AUTHOR_JPG, AUTHOR_AVATAR_TARGET_DIM)
        })
        .as_ref()
}

#[repr(C)]
struct GdiplusStartupInput {
    gdiplus_version: u32,
    debug_event_callback: usize,
    suppress_background_thread: i32,
    suppress_external_codecs: i32,
}

#[repr(C)]
struct GpRect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct GpBitmapData {
    width: u32,
    height: u32,
    stride: i32,
    pixel_format: i32,
    scan0: *mut u8,
    reserved: usize,
}

struct LibraryGuard(HMODULE);

impl Drop for LibraryGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` was loaded by `LoadLibraryExW` and is freed exactly once.
            let _ = unsafe { FreeLibrary(self.0) };
        }
    }
}

/// Validates GDI+ `BitmapData` geometry and stride invariants for a 32bpp PARGB lock,
/// returning the verified signed byte stride on success.
fn validate_gdiplus_bitmap_data(
    expected_w: u32,
    expected_h: u32,
    data: &GpBitmapData,
    expected_pixel_format: i32,
) -> Option<isize> {
    if data.scan0.is_null()
        || expected_w == 0
        || expected_h == 0
        || data.width != expected_w
        || data.height != expected_h
        || data.pixel_format != expected_pixel_format
        || data.stride == 0
    {
        return None;
    }
    let min_row_bytes = u64::from(expected_w).checked_mul(4)?;
    let abs_stride = i64::from(data.stride).unsigned_abs();
    if abs_stride < min_row_bytes {
        return None;
    }
    let max_row = isize::try_from(expected_h - 1).ok()?;
    let stride_isize = isize::try_from(data.stride).ok()?;
    max_row.checked_mul(stride_isize)?;
    Some(stride_isize)
}

/// Computes the signed byte offset from GDI+ `BitmapData::Scan0` to visual row `sy`.
///
/// Per the GDI+ `BitmapData` contract, `Scan0` always points to visual row 0:
/// - When `stride > 0` (top-down), subsequent rows reside at higher addresses (`sy * stride`).
/// - When `stride < 0` (bottom-up), `Scan0` sits at the highest row in the buffer and subsequent
///   rows reside at lower addresses (`sy * stride < 0`).
#[inline]
fn gdiplus_row_byte_offset(sy: usize, src_h: u32, stride: isize) -> Option<isize> {
    if stride == 0 || sy >= src_h as usize {
        return None;
    }
    let sy_isize = isize::try_from(sy).ok()?;
    sy_isize.checked_mul(stride)
}

fn with_gdiplus_locked_32bpp_pargb<T>(
    image_bytes: &[u8],
    f: impl FnOnce(u32, u32, *const u8, isize) -> Option<T>,
) -> Option<T> {
    if image_bytes.is_empty() {
        return None;
    }

    type FnStartup =
        unsafe extern "system" fn(*mut usize, *const GdiplusStartupInput, *mut c_void) -> i32;
    type FnShutdown = unsafe extern "system" fn(usize);
    type FnCreateBitmapFromStream = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32;
    type FnDisposeImage = unsafe extern "system" fn(*mut c_void) -> i32;
    type FnGetImageDim = unsafe extern "system" fn(*mut c_void, *mut u32) -> i32;
    type FnBitmapLockBits =
        unsafe extern "system" fn(*mut c_void, *const GpRect, u32, i32, *mut GpBitmapData) -> i32;
    type FnBitmapUnlockBits = unsafe extern "system" fn(*mut c_void, *mut GpBitmapData) -> i32;

    const IMAGE_LOCK_MODE_READ: u32 = 1;
    const PIXEL_FORMAT_32BPP_PARGB: i32 = 0x000E_200B;
    const MAX_IMAGE_DIM: u32 = 16_384;

    // SAFETY: Loads system `gdiplus.dll` strictly from System32 (`LOAD_LIBRARY_SEARCH_SYSTEM32`)
    // to prevent DLL search-order hijacking when running in Portable Mode (e.g. `Downloads`).
    let module =
        unsafe { LoadLibraryExW(w!("gdiplus.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.ok()?;
    let _lib_guard = LibraryGuard(module);

    macro_rules! load_gp_fn {
        ($name:literal, $ty:ty) => {{
            let sym = unsafe { GetProcAddress(module, PCSTR(concat!($name, "\0").as_ptr())) }?;
            // SAFETY: Export matches the exact GDI+ Flat API signature on x86_64 Windows.
            unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(sym) }
        }};
    }

    let gp_startup = load_gp_fn!("GdiplusStartup", FnStartup);
    let gp_shutdown = load_gp_fn!("GdiplusShutdown", FnShutdown);
    let gp_from_stream = load_gp_fn!("GdipCreateBitmapFromStream", FnCreateBitmapFromStream);
    let gp_dispose = load_gp_fn!("GdipDisposeImage", FnDisposeImage);
    let gp_width = load_gp_fn!("GdipGetImageWidth", FnGetImageDim);
    let gp_height = load_gp_fn!("GdipGetImageHeight", FnGetImageDim);
    let gp_lock = load_gp_fn!("GdipBitmapLockBits", FnBitmapLockBits);
    let gp_unlock = load_gp_fn!("GdipBitmapUnlockBits", FnBitmapUnlockBits);

    // Copy encoded image bytes into an HGLOBAL-backed COM IStream owned by the stream.
    let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE, image_bytes.len()) }.ok()?;
    let locked = unsafe { GlobalLock(hmem) };
    if locked.is_null() {
        let _ = unsafe { GlobalFree(Some(hmem)) };
        return None;
    }
    unsafe {
        ptr::copy_nonoverlapping(image_bytes.as_ptr(), locked.cast::<u8>(), image_bytes.len());
        let _ = GlobalUnlock(hmem);
    }
    let stream = match unsafe { CreateStreamOnHGlobal(hmem, true) } {
        Ok(s) => s,
        Err(_) => {
            let _ = unsafe { GlobalFree(Some(hmem)) };
            return None;
        }
    };

    let mut token: usize = 0;
    let startup_input = GdiplusStartupInput {
        gdiplus_version: 1,
        debug_event_callback: 0,
        suppress_background_thread: 0,
        suppress_external_codecs: 0,
    };
    if unsafe { gp_startup(&mut token, &startup_input, ptr::null_mut()) } != 0 || token == 0 {
        return None;
    }

    struct GdiplusGuard {
        token: usize,
        shutdown: FnShutdown,
    }
    impl Drop for GdiplusGuard {
        fn drop(&mut self) {
            unsafe { (self.shutdown)(self.token) };
        }
    }
    let _gp_guard = GdiplusGuard {
        token,
        shutdown: gp_shutdown,
    };

    let mut gp_bitmap: *mut c_void = ptr::null_mut();
    if unsafe { gp_from_stream(stream.as_raw(), &mut gp_bitmap) } != 0 || gp_bitmap.is_null() {
        return None;
    }

    struct GpBitmapGuard {
        bmp: *mut c_void,
        dispose: FnDisposeImage,
    }
    impl Drop for GpBitmapGuard {
        fn drop(&mut self) {
            if !self.bmp.is_null() {
                let _ = unsafe { (self.dispose)(self.bmp) };
            }
        }
    }
    let _bmp_guard = GpBitmapGuard {
        bmp: gp_bitmap,
        dispose: gp_dispose,
    };

    let mut src_w: u32 = 0;
    let mut src_h: u32 = 0;
    if unsafe { gp_width(gp_bitmap, &mut src_w) } != 0
        || unsafe { gp_height(gp_bitmap, &mut src_h) } != 0
        || src_w == 0
        || src_h == 0
        || src_w > MAX_IMAGE_DIM
        || src_h > MAX_IMAGE_DIM
    {
        return None;
    }

    let rect = GpRect {
        x: 0,
        y: 0,
        width: i32::try_from(src_w).ok()?,
        height: i32::try_from(src_h).ok()?,
    };

    struct GpBitmapLockGuard {
        bmp: *mut c_void,
        data: GpBitmapData,
        unlock: FnBitmapUnlockBits,
        locked: bool,
    }
    impl Drop for GpBitmapLockGuard {
        fn drop(&mut self) {
            if self.locked {
                // SAFETY: Paired 1:1 with successful `GdipBitmapLockBits` and dropped strictly
                // before `_bmp_guard` invokes `GdipDisposeImage`.
                let _ = unsafe { (self.unlock)(self.bmp, &mut self.data) };
            }
        }
    }

    let mut lock_guard = GpBitmapLockGuard {
        bmp: gp_bitmap,
        data: GpBitmapData {
            width: 0,
            height: 0,
            stride: 0,
            pixel_format: 0,
            scan0: ptr::null_mut(),
            reserved: 0,
        },
        unlock: gp_unlock,
        locked: false,
    };

    if unsafe {
        gp_lock(
            gp_bitmap,
            &rect,
            IMAGE_LOCK_MODE_READ,
            PIXEL_FORMAT_32BPP_PARGB,
            &mut lock_guard.data,
        )
    } != 0
    {
        return None;
    }
    lock_guard.locked = true;

    let stride =
        validate_gdiplus_bitmap_data(src_w, src_h, &lock_guard.data, PIXEL_FORMAT_32BPP_PARGB)?;

    f(src_w, src_h, lock_guard.data.scan0.cast_const(), stride)
}

fn decode_gdiplus_image_premultiplied_bgra(image_bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    with_gdiplus_locked_32bpp_pargb(image_bytes, |src_w, src_h, scan0, stride| {
        let row_bytes = (src_w as usize).checked_mul(4)?;
        let total_bytes = row_bytes.checked_mul(src_h as usize)?;
        let mut out = vec![0u8; total_bytes];
        for sy in 0..(src_h as usize) {
            let row_off = gdiplus_row_byte_offset(sy, src_h, stride)?;
            // SAFETY: `validate_gdiplus_bitmap_data` verified `|stride| >= src_w * 4`,
            // `src_h == data.height`, and `(src_h - 1) * stride` is within the locked buffer.
            let src_row = unsafe { std::slice::from_raw_parts(scan0.offset(row_off), row_bytes) };
            let dst_off = sy * row_bytes;
            out[dst_off..dst_off + row_bytes].copy_from_slice(src_row);
        }
        Some((src_w, src_h, out))
    })
}

/// Decodes an in-memory JPEG/PNG byte slice via built-in Windows `gdiplus.dll` into a centered
/// square `target_dim × target_dim` circularly alpha-masked premultiplied BGRA buffer.
pub fn decode_jpeg_circular_avatar_bgra(
    image_bytes: &[u8],
    target_dim: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    if image_bytes.is_empty() || target_dim == 0 || target_dim > 512 {
        return None;
    }

    with_gdiplus_locked_32bpp_pargb(image_bytes, |src_w, src_h, scan0, stride| {
        // Center-crop square region and area-average downsample to `target_dim × target_dim` with
        // smooth anti-aliased circular masking.
        let crop_side = src_w.min(src_h) as usize;
        let crop_x0 = (src_w as usize - crop_side) / 2;
        let crop_y0 = (src_h as usize - crop_side) / 2;
        let dst_dim = target_dim as usize;
        let mut out = vec![0u8; dst_dim * dst_dim * 4];
        let center = (dst_dim as f32) * 0.5;
        let radius = center - 0.75;

        for dy in 0..dst_dim {
            let sy0 = crop_y0 + (dy * crop_side) / dst_dim;
            let sy1 = (crop_y0 + ((dy + 1) * crop_side) / dst_dim).max(sy0 + 1);
            let py = (dy as f32) + 0.5 - center;

            for dx in 0..dst_dim {
                let px = (dx as f32) + 0.5 - center;
                let dist = (px * px + py * py).sqrt();
                let cov = (radius + 0.6 - dist).clamp(0.0, 1.0);
                if cov <= 0.0 {
                    continue;
                }

                let sx0 = crop_x0 + (dx * crop_side) / dst_dim;
                let sx1 = (crop_x0 + ((dx + 1) * crop_side) / dst_dim).max(sx0 + 1);
                let mut sum_b = 0u64;
                let mut sum_g = 0u64;
                let mut sum_r = 0u64;
                let mut sum_a = 0u64;
                let mut count = 0u64;

                for sy in sy0..sy1.min(src_h as usize) {
                    let row_off = gdiplus_row_byte_offset(sy, src_h, stride)?;
                    // SAFETY: `validate_gdiplus_bitmap_data` verified `scan0`, `stride`, and
                    // bounds for both positive (top-down) and negative (bottom-up) strides.
                    let row_ptr = unsafe { scan0.offset(row_off) };
                    for sx in sx0..sx1.min(src_w as usize) {
                        let px_ptr = unsafe { row_ptr.add(sx * 4) };
                        sum_b += u64::from(unsafe { *px_ptr });
                        sum_g += u64::from(unsafe { *px_ptr.add(1) });
                        sum_r += u64::from(unsafe { *px_ptr.add(2) });
                        sum_a += u64::from(unsafe { *px_ptr.add(3) });
                        count += 1;
                    }
                }

                if count > 0 {
                    let scale = cov / (count as f32);
                    let idx = (dy * dst_dim + dx) * 4;
                    // Output is premultiplied BGRA scaled by circular edge coverage.
                    out[idx] = (sum_b as f32 * scale).round().clamp(0.0, 255.0) as u8;
                    out[idx + 1] = (sum_g as f32 * scale).round().clamp(0.0, 255.0) as u8;
                    out[idx + 2] = (sum_r as f32 * scale).round().clamp(0.0, 255.0) as u8;
                    out[idx + 3] = (sum_a as f32 * scale).round().clamp(0.0, 255.0) as u8;
                }
            }
        }

        Some((target_dim, target_dim, out))
    })
}

fn decode_dib32_bgra(dib: &[u8]) -> MhsResult<(u32, u32, Vec<u8>)> {
    if dib.len() < 40 {
        return Err(MhsError::Internal("DIB header truncated".into()));
    }
    let bi_size = u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]);
    if bi_size != 40 {
        return Err(MhsError::Internal("unsupported DIB header size".into()));
    }
    let w_i32 = i32::from_le_bytes([dib[4], dib[5], dib[6], dib[7]]);
    let h_i32 = i32::from_le_bytes([dib[8], dib[9], dib[10], dib[11]]);
    let bpp = u16::from_le_bytes([dib[14], dib[15]]);
    let compression = u32::from_le_bytes([dib[16], dib[17], dib[18], dib[19]]);
    if w_i32 <= 0 || h_i32 == 0 || bpp != 32 || compression != 0 {
        return Err(MhsError::Internal("unsupported 32bpp DIB frame".into()));
    }
    let w = w_i32 as u32;
    // ICO BITMAPINFOHEADER stores `2 * height` (XOR color rows + 1bpp AND mask rows).
    let h = (h_i32.unsigned_abs() / 2).max(1);
    let pixel_bytes = (w as usize)
        .checked_mul(h as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| MhsError::Internal("DIB pixel size overflow".into()))?;
    if 40usize
        .checked_add(pixel_bytes)
        .is_none_or(|end| end > dib.len())
    {
        return Err(MhsError::Internal("DIB pixel buffer truncated".into()));
    }

    let pixels = &dib[40..40 + pixel_bytes];
    let row_bytes = (w as usize) * 4;
    let mut bgra_pm = vec![0u8; pixel_bytes];
    let top_down = h_i32 < 0;

    for dst_row in 0..(h as usize) {
        let src_row = if top_down {
            dst_row
        } else {
            (h as usize) - 1 - dst_row
        };
        let src = &pixels[src_row * row_bytes..(src_row + 1) * row_bytes];
        let dst = &mut bgra_pm[dst_row * row_bytes..(dst_row + 1) * row_bytes];
        for (sp, dp) in src
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst.as_chunks_mut::<4>().0.iter_mut())
        {
            let a = u16::from(sp[3]);
            dp[0] = ((u16::from(sp[0]) * a + 127) / 255) as u8;
            dp[1] = ((u16::from(sp[1]) * a + 127) / 255) as u8;
            dp[2] = ((u16::from(sp[2]) * a + 127) / 255) as u8;
            dp[3] = sp[3];
        }
    }
    Ok((w, h, bgra_pm))
}

/// Decodes the highest-resolution uncompressed 32bpp BGRA DIB image (`<= 64x64`, preferring
/// `64x64` or `32x32` for clean bicubic downscaling) from an `.ico` container and converts rows
/// from bottom-up straight BGRA to top-down premultiplied BGRA accepted by Direct2D 1.1.
pub fn decode_ico_best_dib_bgra(ico: &[u8]) -> MhsResult<(u32, u32, Vec<u8>)> {
    if ico.len() < 6 {
        return Err(MhsError::Internal("ICO header truncated".into()));
    }
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let ico_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if reserved != 0 || ico_type != 1 || count == 0 {
        return Err(MhsError::Internal("invalid ICO directory header".into()));
    }

    let mut best: Option<(u32, usize, usize)> = None;
    for idx in 0..count {
        let dir_off = 6 + idx * 16;
        if dir_off + 16 > ico.len() {
            break;
        }
        let img_sz = u32::from_le_bytes([
            ico[dir_off + 8],
            ico[dir_off + 9],
            ico[dir_off + 10],
            ico[dir_off + 11],
        ]) as usize;
        let img_off = u32::from_le_bytes([
            ico[dir_off + 12],
            ico[dir_off + 13],
            ico[dir_off + 14],
            ico[dir_off + 15],
        ]) as usize;
        if img_off.checked_add(40).is_none_or(|end| end > ico.len())
            || img_off
                .checked_add(img_sz)
                .is_none_or(|end| end > ico.len())
            || img_sz < 40
        {
            continue;
        }
        let dib = &ico[img_off..img_off + img_sz];
        let bi_size = u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]);
        if bi_size != 40 {
            // Skip PNG-compressed entries (`0x474E5089`) and extended headers.
            continue;
        }
        let w_i32 = i32::from_le_bytes([dib[4], dib[5], dib[6], dib[7]]);
        let h_i32 = i32::from_le_bytes([dib[8], dib[9], dib[10], dib[11]]);
        let bpp = u16::from_le_bytes([dib[14], dib[15]]);
        let compression = u32::from_le_bytes([dib[16], dib[17], dib[18], dib[19]]);
        if w_i32 <= 0 || h_i32 == 0 || bpp != 32 || compression != 0 {
            continue;
        }
        let w = w_i32 as u32;
        let h = (h_i32.unsigned_abs() / 2).max(1);
        let pixel_bytes = (w as usize)
            .checked_mul(h as usize)
            .and_then(|px| px.checked_mul(4));
        if pixel_bytes.is_none_or(|pb| 40 + pb > dib.len()) {
            continue;
        }
        let is_better = match best {
            None => true,
            Some((bw, _, _)) => w > bw && w <= 64,
        };
        if is_better {
            best = Some((w, img_off, img_sz));
        }
    }

    let (_, img_off, img_sz) =
        best.ok_or_else(|| MhsError::Internal("no uncompressed 32bpp DIB frame in ICO".into()))?;
    decode_dib32_bgra(&ico[img_off..img_off + img_sz])
}

/// Device-epoch-aware cache of Direct2D solid brushes, vertical gradient brushes,
/// factory round stroke style, and the embedded app logo bitmap.
///
/// Reusing cached COM resources avoids per-frame allocations, and automatically purges stale
/// resources tied to a lost device as soon as [`D2dDeviceManager::device_epoch`] advances.
#[derive(Default)]
pub struct BrushCache {
    current_epoch: u64,
    last_dc_raw: usize,
    brushes: HashMap<(u64, u32), ID2D1SolidColorBrush>,
    linear_gradients: HashMap<(u64, u32, u32, u32), ID2D1LinearGradientBrush>,
    horizontal_gradients: HashMap<(u64, u32, u32), ID2D1LinearGradientBrush>,
    app_logo_bitmap: Option<(u64, ID2D1Bitmap1)>,
    author_avatar_bitmap: Option<(u64, ID2D1Bitmap1)>,
    round_stroke_style: Option<(usize, ID2D1StrokeStyle)>,
    cache_hits: u64,
}

impl BrushCache {
    /// Creates an empty [`BrushCache`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the `device_epoch` currently associated with cached brushes.
    pub fn epoch(&self) -> u64 {
        self.current_epoch
    }

    /// Returns the number of cached solid brushes for the active epoch.
    pub fn len(&self) -> usize {
        self.brushes.len()
    }

    /// Returns `true` when no solid brushes are cached.
    pub fn is_empty(&self) -> bool {
        self.brushes.is_empty()
    }

    /// Returns the cumulative number of cache hits served without COM allocation.
    pub fn cache_hits(&self) -> u64 {
        self.cache_hits
    }

    /// Releases all cached device-dependent brushes, gradient brushes, and bitmaps immediately.
    pub fn clear(&mut self) {
        self.brushes.clear();
        self.linear_gradients.clear();
        self.horizontal_gradients.clear();
        self.app_logo_bitmap = None;
        self.author_avatar_bitmap = None;
        self.last_dc_raw = 0;
    }

    fn sync_epoch(&mut self, epoch: u64, dc_raw: usize) {
        if self.current_epoch != epoch {
            self.brushes.clear();
            self.linear_gradients.clear();
            self.horizontal_gradients.clear();
            self.app_logo_bitmap = None;
            self.author_avatar_bitmap = None;
            self.current_epoch = epoch;
        }
        self.last_dc_raw = dc_raw;
    }

    fn sync_context(&mut self, dc: &ID2D1DeviceContext) {
        let dc_raw = dc.as_raw() as usize;
        if self.last_dc_raw != 0 && self.last_dc_raw != dc_raw {
            self.brushes.clear();
            self.linear_gradients.clear();
            self.horizontal_gradients.clear();
            self.app_logo_bitmap = None;
            self.author_avatar_bitmap = None;
            self.current_epoch = self.current_epoch.wrapping_add(1);
        }
        self.last_dc_raw = dc_raw;
    }

    /// Returns a cached factory-owned `ID2D1StrokeStyle` with round caps and round joins.
    pub fn get_or_create_round_stroke_style(
        &mut self,
        factory: &ID2D1Factory,
    ) -> MhsResult<ID2D1StrokeStyle> {
        let factory_raw = factory.as_raw() as usize;
        if let Some((cached_raw, ref style)) = self.round_stroke_style
            && cached_raw == factory_raw
        {
            return Ok(style.clone());
        }
        let props = D2D1_STROKE_STYLE_PROPERTIES {
            startCap: D2D1_CAP_STYLE_ROUND,
            endCap: D2D1_CAP_STYLE_ROUND,
            dashCap: D2D1_CAP_STYLE_ROUND,
            lineJoin: D2D1_LINE_JOIN_ROUND,
            miterLimit: 10.0,
            dashStyle: D2D1_DASH_STYLE_SOLID,
            dashOffset: 0.0,
        };
        let style = unsafe { factory.CreateStrokeStyle(&props, None) }
            .map_err(|e| MhsError::Internal(format!("CreateStrokeStyle(round) failed: {e}")))?;
        self.round_stroke_style = Some((factory_raw, style.clone()));
        Ok(style)
    }

    /// Returns a cached premultiplied `ID2D1Bitmap1` decoded from `assets/mdm.ico` on `dc`.
    pub fn get_or_create_app_logo_on_context(
        &mut self,
        dc: &ID2D1DeviceContext,
    ) -> MhsResult<&ID2D1Bitmap1> {
        self.sync_context(dc);
        self.ensure_app_logo_inner(self.current_epoch, dc)
    }

    /// Returns a cached premultiplied `ID2D1Bitmap1` decoded from `assets/mdm.ico` on `manager`.
    pub fn get_or_create_app_logo(
        &mut self,
        manager: &D2dDeviceManager,
    ) -> MhsResult<&ID2D1Bitmap1> {
        let epoch = manager.device_epoch();
        let dc = manager.device_context();
        self.sync_epoch(epoch, dc.as_raw() as usize);
        self.ensure_app_logo_inner(epoch, dc)
    }

    fn ensure_app_logo_inner(
        &mut self,
        epoch: u64,
        dc: &ID2D1DeviceContext,
    ) -> MhsResult<&ID2D1Bitmap1> {
        if let Some((bmp_epoch, _)) = self.app_logo_bitmap
            && bmp_epoch == epoch
        {
            return Ok(&self.app_logo_bitmap.as_ref().expect("logo bitmap").1);
        }

        let (w, h, bgra_pm) = decoded_app_logo_bgra()?;
        let size = D2D_SIZE_U {
            width: *w,
            height: *h,
        };
        let pitch = w * 4;
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: DEFAULT_DPI,
            dpiY: DEFAULT_DPI,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            colorContext: ManuallyDrop::new(None),
        };
        let bmp = unsafe { dc.CreateBitmap(size, Some(bgra_pm.as_ptr().cast()), pitch, &props) }
            .map_err(|e| MhsError::Internal(format!("CreateBitmap(app logo) failed: {e}")))?;
        self.app_logo_bitmap = Some((epoch, bmp));
        Ok(&self.app_logo_bitmap.as_ref().expect("inserted logo").1)
    }

    /// Returns a cached premultiplied circular `ID2D1Bitmap1` decoded from `assets/author_shihab.jpg`.
    pub fn get_or_create_author_avatar_on_context(
        &mut self,
        dc: &ID2D1DeviceContext,
    ) -> MhsResult<Option<&ID2D1Bitmap1>> {
        self.sync_context(dc);
        let epoch = self.current_epoch;
        if let Some((bmp_epoch, _)) = self.author_avatar_bitmap
            && bmp_epoch == epoch
        {
            return Ok(self.author_avatar_bitmap.as_ref().map(|(_, b)| b));
        }

        let Some((w, h, bgra_pm)) = decoded_author_avatar_bgra() else {
            return Ok(None);
        };
        let size = D2D_SIZE_U {
            width: *w,
            height: *h,
        };
        let pitch = w * 4;
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: DEFAULT_DPI,
            dpiY: DEFAULT_DPI,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            colorContext: ManuallyDrop::new(None),
        };
        let bmp = unsafe { dc.CreateBitmap(size, Some(bgra_pm.as_ptr().cast()), pitch, &props) }
            .map_err(|e| MhsError::Internal(format!("CreateBitmap(author avatar) failed: {e}")))?;
        self.author_avatar_bitmap = Some((epoch, bmp));
        Ok(self.author_avatar_bitmap.as_ref().map(|(_, b)| b))
    }

    /// Returns a cached 3-stop vertical [`ID2D1LinearGradientBrush`] (`0.0`, `0.52`, `1.0`)
    /// configured with `bounds` top-to-bottom start/end points.
    pub fn get_or_create_vertical_gradient_on_context(
        &mut self,
        dc: &ID2D1DeviceContext,
        top: [f32; 4],
        mid: [f32; 4],
        bot: [f32; 4],
        bounds: D2D_RECT_F,
    ) -> MhsResult<&ID2D1LinearGradientBrush> {
        self.sync_context(dc);
        let key = (
            self.current_epoch,
            f32_rgba_to_u32(top),
            f32_rgba_to_u32(mid),
            f32_rgba_to_u32(bot),
        );
        if let std::collections::hash_map::Entry::Vacant(entry) = self.linear_gradients.entry(key) {
            let stops = [
                D2D1_GRADIENT_STOP {
                    position: 0.0,
                    color: D2D1_COLOR_F {
                        r: top[0],
                        g: top[1],
                        b: top[2],
                        a: top[3],
                    },
                },
                D2D1_GRADIENT_STOP {
                    position: 0.52,
                    color: D2D1_COLOR_F {
                        r: mid[0],
                        g: mid[1],
                        b: mid[2],
                        a: mid[3],
                    },
                },
                D2D1_GRADIENT_STOP {
                    position: 1.0,
                    color: D2D1_COLOR_F {
                        r: bot[0],
                        g: bot[1],
                        b: bot[2],
                        a: bot[3],
                    },
                },
            ];
            let rt: &ID2D1RenderTarget = dc;
            let collection = unsafe {
                rt.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)
            }
            .map_err(|e| MhsError::Internal(format!("CreateGradientStopCollection failed: {e}")))?;
            let grad_props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                startPoint: to_d2d_vec2(bounds.left, bounds.top),
                endPoint: to_d2d_vec2(bounds.left, bounds.bottom),
            };
            let brush = unsafe { rt.CreateLinearGradientBrush(&grad_props, None, &collection) }
                .map_err(|e| {
                    MhsError::Internal(format!("CreateLinearGradientBrush failed: {e}"))
                })?;
            entry.insert(brush);
        }

        let brush = self.linear_gradients.get(&key).expect("inserted gradient");
        unsafe {
            brush.SetStartPoint(to_d2d_vec2(bounds.left, bounds.top));
            brush.SetEndPoint(to_d2d_vec2(bounds.left, bounds.bottom));
        }
        Ok(brush)
    }

    /// Returns a cached 2-stop horizontal [`ID2D1LinearGradientBrush`] (`0.0` -> `1.0`)
    /// configured with `bounds` left-to-right start/end points (`(bounds.left, bounds.top)` to
    /// `(bounds.right, bounds.top)`), cached cleanly per `device_epoch`.
    pub fn get_or_create_horizontal_gradient_on_context(
        &mut self,
        ctx: &ID2D1DeviceContext,
        device_epoch: u64,
        start_rgba: [f32; 4],
        end_rgba: [f32; 4],
        bounds: D2D_RECT_F,
    ) -> MhsResult<&ID2D1LinearGradientBrush> {
        let dc_raw = ctx.as_raw() as usize;
        let dc_changed = self.last_dc_raw != 0 && self.last_dc_raw != dc_raw;
        if dc_changed || self.current_epoch != device_epoch {
            self.brushes.clear();
            self.linear_gradients.clear();
            self.horizontal_gradients.clear();
            self.app_logo_bitmap = None;
            self.author_avatar_bitmap = None;
            self.current_epoch = if dc_changed && self.current_epoch == device_epoch {
                device_epoch.wrapping_add(1)
            } else {
                device_epoch
            };
        }
        self.last_dc_raw = dc_raw;

        let key = (
            self.current_epoch,
            f32_rgba_to_u32(start_rgba),
            f32_rgba_to_u32(end_rgba),
        );
        if let std::collections::hash_map::Entry::Vacant(entry) =
            self.horizontal_gradients.entry(key)
        {
            let stops = [
                D2D1_GRADIENT_STOP {
                    position: 0.0,
                    color: D2D1_COLOR_F {
                        r: start_rgba[0],
                        g: start_rgba[1],
                        b: start_rgba[2],
                        a: start_rgba[3],
                    },
                },
                D2D1_GRADIENT_STOP {
                    position: 1.0,
                    color: D2D1_COLOR_F {
                        r: end_rgba[0],
                        g: end_rgba[1],
                        b: end_rgba[2],
                        a: end_rgba[3],
                    },
                },
            ];
            let rt: &ID2D1RenderTarget = ctx;
            let collection = unsafe {
                rt.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)
            }
            .map_err(|e| {
                MhsError::Internal(format!(
                    "CreateGradientStopCollection(horizontal) failed: {e}"
                ))
            })?;
            let grad_props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                startPoint: to_d2d_vec2(bounds.left, bounds.top),
                endPoint: to_d2d_vec2(bounds.right, bounds.top),
            };
            let brush = unsafe { rt.CreateLinearGradientBrush(&grad_props, None, &collection) }
                .map_err(|e| {
                    MhsError::Internal(format!("CreateLinearGradientBrush(horizontal) failed: {e}"))
                })?;
            entry.insert(brush);
        } else {
            self.cache_hits = self.cache_hits.saturating_add(1);
        }

        let brush = self
            .horizontal_gradients
            .get(&key)
            .expect("inserted horizontal gradient");
        unsafe {
            brush.SetStartPoint(to_d2d_vec2(bounds.left, bounds.top));
            brush.SetEndPoint(to_d2d_vec2(bounds.right, bounds.top));
        }
        Ok(brush)
    }

    /// Returns a cached [`ID2D1SolidColorBrush`] for `color` on `manager`'s current device epoch.
    pub fn get_or_create(
        &mut self,
        manager: &D2dDeviceManager,
        color: D2D1_COLOR_F,
    ) -> MhsResult<&ID2D1SolidColorBrush> {
        let rgba = color_to_rgba_u32(color);
        self.get_or_create_inner(manager, rgba, color)
    }

    /// Returns a cached [`ID2D1SolidColorBrush`] for a [`ThemePaletteRuntime`] color token.
    pub fn get_or_create_token(
        &mut self,
        manager: &D2dDeviceManager,
        palette: &ThemePaletteRuntime,
        token: ColorToken,
    ) -> MhsResult<&ID2D1SolidColorBrush> {
        self.get_or_create_inner(manager, palette.rgba_u32(token), palette.color(token))
    }

    /// Returns a cached [`ID2D1SolidColorBrush`] for a packed `0xRRGGBBAA` color.
    pub fn get_or_create_rgba(
        &mut self,
        manager: &D2dDeviceManager,
        rgba_u32: u32,
    ) -> MhsResult<&ID2D1SolidColorBrush> {
        self.get_or_create_inner(manager, rgba_u32, color_from_rgba_u32(rgba_u32))
    }

    /// Returns a cached [`ID2D1SolidColorBrush`] directly against `dc` (used by retained [`DrawList`]
    /// submission), purging stale brushes automatically if the underlying device context changes.
    pub fn get_or_create_on_context(
        &mut self,
        dc: &ID2D1DeviceContext,
        color: D2D1_COLOR_F,
    ) -> MhsResult<&ID2D1SolidColorBrush> {
        self.sync_context(dc);

        let rgba_u32 = color_to_rgba_u32(color);
        let key = (self.current_epoch, rgba_u32);
        if self.brushes.contains_key(&key) {
            self.cache_hits = self.cache_hits.saturating_add(1);
            return Ok(self.brushes.get(&key).expect("checked contains_key"));
        }

        let brush = unsafe { dc.CreateSolidColorBrush(&color, None) }
            .map_err(|e| MhsError::Internal(format!("CreateSolidColorBrush failed: {e}")))?;
        self.brushes.insert(key, brush);
        Ok(self.brushes.get(&key).expect("inserted brush"))
    }

    fn get_or_create_inner(
        &mut self,
        manager: &D2dDeviceManager,
        rgba_u32: u32,
        color: D2D1_COLOR_F,
    ) -> MhsResult<&ID2D1SolidColorBrush> {
        let epoch = manager.device_epoch();
        self.sync_epoch(epoch, manager.device_context().as_raw() as usize);

        let key = (epoch, rgba_u32);
        if self.brushes.contains_key(&key) {
            self.cache_hits = self.cache_hits.saturating_add(1);
            return Ok(self.brushes.get(&key).expect("checked contains_key"));
        }

        let brush = unsafe { manager.device_context().CreateSolidColorBrush(&color, None) }
            .map_err(|e| MhsError::Internal(format!("CreateSolidColorBrush failed: {e}")))?;
        self.brushes.insert(key, brush);
        Ok(self.brushes.get(&key).expect("inserted brush"))
    }
}

/// Per-`HWND` DXGI swap chain and Direct2D target bitmap bound to a [`D2dDeviceManager`].
pub struct HwndRenderTarget {
    swap_chain: IDXGISwapChain1,
    device_context: ID2D1DeviceContext,
    target_bitmap: Option<ID2D1Bitmap1>,
    width: u32,
    height: u32,
    dpi: f32,
    ui_scale: f32,
    device_epoch: u64,
}

impl HwndRenderTarget {
    /// Returns the swap chain width in physical pixels.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Returns the swap chain height in physical pixels.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Returns the active target DPI.
    pub fn dpi(&self) -> f32 {
        self.dpi
    }

    /// Returns the active user UI scale multiplier (`0.80..=2.00`).
    pub fn ui_scale(&self) -> f32 {
        self.ui_scale
    }

    /// Sets the user UI scale multiplier (`0.80..=2.00`) applied via Direct2D `SetTransform` inside
    /// [`HwndRenderTarget::begin_draw`].
    pub fn set_ui_scale(&mut self, scale: f32) {
        self.ui_scale = sanitize_ui_scale(scale);
    }

    /// Returns the [`D2dDeviceManager::device_epoch`] this target was created on.
    pub fn device_epoch(&self) -> u64 {
        self.device_epoch
    }

    /// Returns `true` when this swap chain still belongs to `manager`'s current device epoch.
    pub fn is_current(&self, manager: &D2dDeviceManager) -> bool {
        self.device_epoch == manager.device_epoch()
    }

    /// Binds this target bitmap to the `ID2D1DeviceContext`, applies monitor DPI and `ui_scale`
    /// transform, and begins a Direct2D draw pass.
    pub fn begin_draw(&self) {
        unsafe {
            if let Some(ref bmp) = self.target_bitmap {
                self.device_context.SetTarget(bmp);
            }
            self.device_context.SetDpi(self.dpi, self.dpi);
            self.device_context
                .SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE);
            self.device_context.BeginDraw();
        }
        set_dc_transform(&self.device_context, RawMatrix3x2::scale(self.ui_scale));
    }

    /// Clears the target with `color` inside an active `begin_draw` / `end_draw_and_present` pair.
    pub fn clear(&self, color: D2D1_COLOR_F) {
        unsafe {
            self.device_context.Clear(Some(&color));
        }
    }

    /// Ends the Direct2D draw pass and presents the DXGI swap chain, returning the raw `HRESULT`
    /// for [`D2dDeviceManager::handle_present_result`].
    pub fn end_draw_and_present(&self, sync_interval: u32) -> MhsResult<HRESULT> {
        let end_res = unsafe { self.device_context.EndDraw(None, None) };
        if let Err(err) = end_res {
            let hr = err.code();
            if hr == D2DERR_RECREATE_TARGET
                || hr == DXGI_ERROR_DEVICE_REMOVED
                || hr == DXGI_ERROR_DEVICE_RESET
            {
                return Ok(hr);
            }
            return Err(MhsError::Internal(format!(
                "ID2D1DeviceContext::EndDraw failed: {err}"
            )));
        }

        let hr = unsafe { self.swap_chain.Present(sync_interval, DXGI_PRESENT(0)) };
        Ok(hr)
    }

    /// Resizes the DXGI swap chain safely by detaching and dropping the target bitmap prior to
    /// calling `ResizeBuffers`, then rebinding a fresh bitmap at `(width, height, dpi)`.
    pub fn resize(&mut self, width: u32, height: u32, dpi: f32) -> MhsResult<()> {
        let clamped_w = width.max(1);
        let clamped_h = height.max(1);
        let safe_dpi = sanitize_dpi(dpi);

        unsafe {
            self.device_context.SetTarget(None);
        }
        self.target_bitmap = None;

        unsafe {
            self.swap_chain.ResizeBuffers(
                0,
                clamped_w,
                clamped_h,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_SWAP_CHAIN_FLAG(0),
            )
        }
        .map_err(|e| MhsError::Internal(format!("IDXGISwapChain1::ResizeBuffers failed: {e}")))?;

        let bitmap = create_target_bitmap(&self.swap_chain, &self.device_context, safe_dpi)?;
        unsafe {
            self.device_context.SetTarget(&bitmap);
            self.device_context.SetDpi(safe_dpi, safe_dpi);
        }

        self.target_bitmap = Some(bitmap);
        self.width = clamped_w;
        self.height = clamped_h;
        self.dpi = safe_dpi;
        Ok(())
    }
}

impl Drop for HwndRenderTarget {
    fn drop(&mut self) {
        // Release the backbuffer target binding before dropping the swap chain.
        unsafe {
            self.device_context.SetTarget(None);
        }
        self.target_bitmap = None;
    }
}

struct ComApartmentGuard {
    should_uninit: bool,
}

impl ComApartmentGuard {
    fn initialize() -> MhsResult<Self> {
        // SAFETY: Initializes an STA apartment on the calling thread; `RPC_E_CHANGED_MODE`
        // indicates COM was already initialized in another mode (e.g., MTA) on this thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(MhsError::Internal(format!(
                "CoInitializeEx failed with HRESULT 0x{:08X}",
                hr.0 as u32
            )))
        }
    }
}

impl Drop for ComApartmentGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Paired 1:1 with successful `CoInitializeEx` after COM interface fields drop.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// Owner of Direct2D 1.1 (`ID2D1Factory1`, `ID2D1Device`, `ID2D1DeviceContext`), Direct3D 11
/// (`ID3D11Device` with automatic `D3D_DRIVER_TYPE_WARP` fallback), and DirectWrite (`IDWriteFactory`).
pub struct D2dDeviceManager {
    prefer_warp: bool,
    is_warp: bool,
    device_epoch: u64,
    d2d_factory: ID2D1Factory1,
    dwrite_factory: IDWriteFactory,
    d3d_device: ID3D11Device,
    d2d_device: ID2D1Device,
    device_context: ID2D1DeviceContext,
    // Must stay last so every COM interface field above drops strictly before `CoUninitialize`.
    _com_guard: ComApartmentGuard,
}

impl D2dDeviceManager {
    /// Initializes Direct2D 1.1, DirectWrite, and D3D11 (`HARDWARE` with automatic `WARP`
    /// fallback, or direct `WARP` when `prefer_warp` is `true`).
    pub fn new(prefer_warp: bool) -> MhsResult<Self> {
        let com_guard = ComApartmentGuard::initialize()?;

        let factory_opts = D2D1_FACTORY_OPTIONS::default();
        let d2d_factory: ID2D1Factory1 =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, Some(&factory_opts)) }
                .map_err(|e| MhsError::Internal(format!("D2D1CreateFactory failed: {e}")))?;

        let dwrite_factory: IDWriteFactory =
            unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }
                .map_err(|e| MhsError::Internal(format!("DWriteCreateFactory failed: {e}")))?;

        let (d3d_device, d2d_device, device_context, is_warp) =
            build_device_stack(&d2d_factory, &dwrite_factory, prefer_warp)?;

        Ok(Self {
            prefer_warp,
            is_warp,
            device_epoch: 1,
            d2d_factory,
            dwrite_factory,
            d3d_device,
            d2d_device,
            device_context,
            _com_guard: com_guard,
        })
    }

    /// Returns `true` when the active D3D11 device is backed by the software `WARP` rasterizer.
    pub fn is_warp(&self) -> bool {
        self.is_warp
    }

    /// Returns the monotonic device epoch, incremented whenever device loss recovery rebuilds the stack.
    pub fn device_epoch(&self) -> u64 {
        self.device_epoch
    }

    /// Returns the shared `ID2D1Factory1`.
    pub fn d2d_factory(&self) -> &ID2D1Factory1 {
        &self.d2d_factory
    }

    /// Returns the shared `IDWriteFactory`.
    pub fn dwrite_factory(&self) -> &IDWriteFactory {
        &self.dwrite_factory
    }

    /// Returns the active `ID3D11Device`.
    pub fn d3d_device(&self) -> &ID3D11Device {
        &self.d3d_device
    }

    /// Returns the active `ID2D1Device`.
    pub fn d2d_device(&self) -> &ID2D1Device {
        &self.d2d_device
    }

    /// Returns the active `ID2D1DeviceContext`.
    pub fn device_context(&self) -> &ID2D1DeviceContext {
        &self.device_context
    }

    /// Creates a DXGI swap chain (`DXGI_FORMAT_B8G8R8A8_UNORM`) bound to `hwnd`.
    pub fn create_hwnd_target(
        &self,
        hwnd: HWND,
        width: u32,
        height: u32,
        dpi: f32,
    ) -> MhsResult<HwndRenderTarget> {
        if hwnd.is_invalid() {
            return Err(MhsError::Internal(
                "create_hwnd_target received invalid HWND".into(),
            ));
        }

        let clamped_w = width.max(1);
        let clamped_h = height.max(1);
        let safe_dpi = sanitize_dpi(dpi);

        let dxgi_device: IDXGIDevice = self
            .d3d_device
            .cast()
            .map_err(|e| MhsError::Internal(format!("cast ID3D11Device -> IDXGIDevice: {e}")))?;
        let adapter: IDXGIAdapter = unsafe { dxgi_device.GetAdapter() }
            .map_err(|e| MhsError::Internal(format!("IDXGIDevice::GetAdapter failed: {e}")))?;
        let dxgi_factory: IDXGIFactory2 = unsafe { adapter.GetParent() }
            .map_err(|e| MhsError::Internal(format!("IDXGIAdapter::GetParent failed: {e}")))?;

        let mut desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: clamped_w,
            Height: clamped_h,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: 0,
        };

        let swap_chain = match unsafe {
            dxgi_factory.CreateSwapChainForHwnd(&self.d3d_device, hwnd, &desc, None, None)
        } {
            Ok(sc) => sc,
            Err(_) => {
                desc.SwapEffect = DXGI_SWAP_EFFECT_SEQUENTIAL;
                unsafe {
                    dxgi_factory.CreateSwapChainForHwnd(&self.d3d_device, hwnd, &desc, None, None)
                }
                .map_err(|e| MhsError::Internal(format!("CreateSwapChainForHwnd failed: {e}")))?
            }
        };

        let target_bitmap = create_target_bitmap(&swap_chain, &self.device_context, safe_dpi)?;
        unsafe {
            self.device_context.SetTarget(&target_bitmap);
            self.device_context.SetDpi(safe_dpi, safe_dpi);
            self.device_context
                .SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE);
        }

        Ok(HwndRenderTarget {
            swap_chain,
            device_context: self.device_context.clone(),
            target_bitmap: Some(target_bitmap),
            width: clamped_w,
            height: clamped_h,
            dpi: safe_dpi,
            ui_scale: 1.0,
            device_epoch: self.device_epoch,
        })
    }

    /// Evaluates a `Present()`/`EndDraw()` `HRESULT`:
    /// - Rebuilds the device stack (falling back to `WARP` if hardware fails), bumps `device_epoch`,
    ///   and returns `Ok(true)` on `DXGI_ERROR_DEVICE_REMOVED`, `DXGI_ERROR_DEVICE_RESET`, or
    ///   `D2DERR_RECREATE_TARGET`.
    /// - Returns `Ok(false)` on `S_OK` (or other success status codes like `DXGI_STATUS_OCCLUDED`).
    /// - Returns `Err(...)` on other failure `HRESULT`s.
    pub fn handle_present_result(&mut self, hr: HRESULT) -> MhsResult<bool> {
        if hr == S_OK || hr.is_ok() {
            return Ok(false);
        }
        if hr == DXGI_ERROR_DEVICE_REMOVED
            || hr == DXGI_ERROR_DEVICE_RESET
            || hr == D2DERR_RECREATE_TARGET
        {
            self.recover_from_device_lost()?;
            return Ok(true);
        }
        Err(MhsError::Internal(format!(
            "DXGI/Direct2D present failed with HRESULT 0x{:08X}",
            hr.0 as u32
        )))
    }

    /// Rebuilds the D3D11/D2D1 device stack (with automatic `WARP` fallback) and increments `device_epoch`.
    pub fn recover_from_device_lost(&mut self) -> MhsResult<()> {
        let hw_faulted = unsafe { self.d3d_device.GetDeviceRemovedReason() }.is_err();
        unsafe {
            self.device_context.SetTarget(None);
        }
        let (d3d_device, d2d_device, device_context, is_warp) = build_device_stack(
            &self.d2d_factory,
            &self.dwrite_factory,
            self.prefer_warp || hw_faulted,
        )?;
        self.d3d_device = d3d_device;
        self.d2d_device = d2d_device;
        self.device_context = device_context;
        self.is_warp = is_warp;
        self.device_epoch = self.device_epoch.saturating_add(1);
        Ok(())
    }

    /// Deterministically exercises the real `handle_present_result(DXGI_ERROR_DEVICE_REMOVED)`
    /// recovery path for tests and diagnostics.
    pub fn simulate_device_lost_and_recover(&mut self) -> MhsResult<()> {
        let recovered = self.handle_present_result(DXGI_ERROR_DEVICE_REMOVED)?;
        if !recovered {
            return Err(MhsError::Internal(
                "simulated device-lost did not trigger recovery".into(),
            ));
        }
        Ok(())
    }

    /// Draws an `IDWriteTextLayout` at DIP coordinates `(x, y)` onto `device_context`.
    pub fn draw_text_layout(
        &self,
        x: f32,
        y: f32,
        layout: &IDWriteTextLayout,
        brush: &ID2D1SolidColorBrush,
    ) {
        let base_brush: &ID2D1Brush = brush.into();
        unsafe {
            self.device_context.DrawTextLayout(
                to_d2d_vec2(x, y),
                layout,
                base_brush,
                D2D1_DRAW_TEXT_OPTIONS_NONE,
            );
        }
    }

    /// Draws a straight line between DIP coordinates `(x0, y0)` and `(x1, y1)`.
    pub fn draw_line(
        &self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        brush: &ID2D1SolidColorBrush,
        stroke_width: f32,
    ) {
        let base_brush: &ID2D1Brush = brush.into();
        unsafe {
            self.device_context.DrawLine(
                to_d2d_vec2(x0, y0),
                to_d2d_vec2(x1, y1),
                base_brush,
                stroke_width,
                None,
            );
        }
    }

    /// Draws a rectangle outline in DIP coordinates.
    pub fn draw_rect(&self, rect: D2D_RECT_F, brush: &ID2D1SolidColorBrush, stroke_width: f32) {
        let base_brush: &ID2D1Brush = brush.into();
        unsafe {
            self.device_context
                .DrawRectangle(&rect, base_brush, stroke_width, None);
        }
    }

    /// Fills a solid rectangle in DIP coordinates.
    pub fn fill_rect(&self, rect: D2D_RECT_F, brush: &ID2D1SolidColorBrush) {
        let base_brush: &ID2D1Brush = brush.into();
        unsafe {
            self.device_context.FillRectangle(&rect, base_brush);
        }
    }

    /// Applies a uniform UI scale matrix (`0.80..=2.00`) to `device_context`.
    pub fn set_ui_scale(&self, scale: f32) {
        set_dc_transform(
            &self.device_context,
            RawMatrix3x2::scale(sanitize_ui_scale(scale)),
        );
    }

    /// Resets `device_context` transform back to identity.
    pub fn reset_transform(&self) {
        set_dc_transform(&self.device_context, RawMatrix3x2::IDENTITY);
    }

    /// Returns the current horizontal scale factor (`M11`) configured on `device_context`.
    pub fn current_ui_scale(&self) -> f32 {
        get_dc_transform(&self.device_context).m11
    }

    /// Fills a rounded rectangle in DIP coordinates.
    pub fn fill_rounded_rect(&self, rect: D2D1_ROUNDED_RECT, brush: &ID2D1SolidColorBrush) {
        let base_brush: &ID2D1Brush = brush.into();
        unsafe {
            self.device_context.FillRoundedRectangle(&rect, base_brush);
        }
    }

    /// Strokes a rounded rectangle in DIP coordinates.
    pub fn draw_rounded_rect(
        &self,
        rect: D2D1_ROUNDED_RECT,
        brush: &ID2D1SolidColorBrush,
        stroke_width: f32,
    ) {
        let base_brush: &ID2D1Brush = brush.into();
        unsafe {
            self.device_context
                .DrawRoundedRectangle(&rect, base_brush, stroke_width, None);
        }
    }

    /// Draws the embedded MHS application logo bitmap scaled cleanly into `rect`.
    pub fn draw_app_logo(&self, brushes: &mut BrushCache, rect: D2D_RECT_F) -> MhsResult<()> {
        let bmp1 = brushes.get_or_create_app_logo(self)?;
        let base_bmp: &ID2D1Bitmap = bmp1;
        unsafe {
            self.device_context.DrawBitmap(
                base_bmp,
                Some(&rect),
                1.0,
                D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
                None,
                None,
            );
        }
        Ok(())
    }

    /// Draws a straight line with round end-caps between `p0` and `p1` in DIP coordinates.
    pub fn draw_line_round(
        &self,
        brushes: &mut BrushCache,
        p0: [f32; 2],
        p1: [f32; 2],
        brush: &ID2D1SolidColorBrush,
        stroke_width: f32,
    ) -> MhsResult<()> {
        let factory_base: &ID2D1Factory = &self.d2d_factory;
        let round_style = brushes.get_or_create_round_stroke_style(factory_base)?;
        let base_brush: &ID2D1Brush = brush.into();
        unsafe {
            self.device_context.DrawLine(
                to_d2d_vec2(p0[0], p0[1]),
                to_d2d_vec2(p1[0], p1[1]),
                base_brush,
                stroke_width,
                &round_style,
            );
        }
        Ok(())
    }
}

pub(crate) fn sanitize_dpi(dpi: f32) -> f32 {
    if dpi.is_finite() && (48.0..=480.0).contains(&dpi) {
        dpi
    } else {
        DEFAULT_DPI
    }
}

fn create_target_bitmap(
    swap_chain: &IDXGISwapChain1,
    device_context: &ID2D1DeviceContext,
    dpi: f32,
) -> MhsResult<ID2D1Bitmap1> {
    let surface: IDXGISurface = unsafe { swap_chain.GetBuffer(0) }
        .map_err(|e| MhsError::Internal(format!("IDXGISwapChain1::GetBuffer failed: {e}")))?;

    let props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_IGNORE,
        },
        dpiX: dpi,
        dpiY: dpi,
        bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
        colorContext: ManuallyDrop::new(None),
    };

    unsafe { device_context.CreateBitmapFromDxgiSurface(&surface, Some(&props)) }
        .map_err(|e| MhsError::Internal(format!("CreateBitmapFromDxgiSurface failed: {e}")))
}

fn build_device_stack(
    d2d_factory: &ID2D1Factory1,
    dwrite_factory: &IDWriteFactory,
    prefer_warp: bool,
) -> MhsResult<(ID3D11Device, ID2D1Device, ID2D1DeviceContext, bool)> {
    let (d3d_device, is_warp) = if prefer_warp {
        let dev = create_d3d11_device(D3D_DRIVER_TYPE_WARP)
            .map_err(|e| MhsError::Internal(format!("WARP D3D11CreateDevice failed: {e}")))?;
        (dev, true)
    } else if let Ok(hw) = create_d3d11_device(D3D_DRIVER_TYPE_HARDWARE) {
        (hw, false)
    } else {
        let warp = create_d3d11_device(D3D_DRIVER_TYPE_WARP).map_err(|e| {
            MhsError::Internal(format!("Hardware & WARP D3D11CreateDevice failed: {e}"))
        })?;
        (warp, true)
    };

    let dxgi_device: IDXGIDevice = d3d_device
        .cast()
        .map_err(|e| MhsError::Internal(format!("cast ID3D11Device -> IDXGIDevice: {e}")))?;
    let d2d_device = unsafe { d2d_factory.CreateDevice(&dxgi_device) }
        .map_err(|e| MhsError::Internal(format!("ID2D1Factory1::CreateDevice failed: {e}")))?;
    let device_context =
        unsafe { d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE) }.map_err(
            |e| MhsError::Internal(format!("ID2D1Device::CreateDeviceContext failed: {e}")),
        )?;

    unsafe {
        device_context.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE);
    }
    if let Ok(params) = FontCache::new(dwrite_factory.clone()).create_cleartype_rendering_params() {
        unsafe {
            device_context.SetTextRenderingParams(&params);
        }
    }

    Ok((d3d_device, d2d_device, device_context, is_warp))
}

fn create_d3d11_device(driver: D3D_DRIVER_TYPE) -> WinResult<ID3D11Device> {
    const LEVELS: [D3D_FEATURE_LEVEL; 7] = [
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
        D3D_FEATURE_LEVEL_9_3,
        D3D_FEATURE_LEVEL_9_2,
        D3D_FEATURE_LEVEL_9_1,
    ];
    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;

    let mut device = None;
    let first = unsafe {
        D3D11CreateDevice(
            None,
            driver,
            HMODULE::default(),
            flags,
            Some(&LEVELS),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
    };
    if let Err(err) = first {
        let mut fallback = None;
        unsafe {
            D3D11CreateDevice(
                None,
                driver,
                HMODULE::default(),
                flags,
                Some(&LEVELS[1..]),
                D3D11_SDK_VERSION,
                Some(&mut fallback),
                None,
                None,
            )
        }
        .map_err(|_| err)?;
        return fallback.ok_or_else(|| WinError::from(E_FAIL));
    }
    device.ok_or_else(|| WinError::from(E_FAIL))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PIXEL_FORMAT_32BPP_PARGB: i32 = 0x000E_200B;

    #[test]
    fn gdiplus_positive_and_negative_stride_offsets_stay_in_bounds() {
        let w = 3u32;
        let h = 4u32;
        let row_stride = 16usize; // 12 pixel bytes + 4 bytes alignment padding
        let mut buf = vec![0u8; row_stride * (h as usize)];
        let base_addr = buf.as_ptr() as usize;
        let end_addr = base_addr + buf.len();

        // 1. Top-down (`stride > 0`): row `sy` starts at `buf + sy * 16`.
        for sy in 0..(h as usize) {
            buf[sy * row_stride] = (sy as u8) + 10;
        }
        let top_down_data = GpBitmapData {
            width: w,
            height: h,
            stride: row_stride as i32,
            pixel_format: PIXEL_FORMAT_32BPP_PARGB,
            scan0: buf.as_mut_ptr(),
            reserved: 0,
        };
        let pos_stride =
            validate_gdiplus_bitmap_data(w, h, &top_down_data, PIXEL_FORMAT_32BPP_PARGB)
                .expect("valid positive stride");
        assert_eq!(pos_stride, 16);
        for sy in 0..(h as usize) {
            let off = gdiplus_row_byte_offset(sy, h, pos_stride).expect("valid top-down offset");
            let row_ptr = unsafe { top_down_data.scan0.offset(off) };
            let addr = row_ptr as usize;
            assert!(
                addr >= base_addr && addr + (w as usize) * 4 <= end_addr,
                "top-down row {sy} out of buffer bounds"
            );
            assert_eq!(unsafe { *row_ptr }, (sy as u8) + 10);
        }

        // 2. Bottom-up (`stride < 0`): GDI+ sets `scan0` to visual row 0 at the HIGHEST row address
        //    in the buffer (`buf + (h - 1) * 16`), and subsequent rows walk DOWNWARD (`sy * -16`).
        buf.fill(0);
        for sy in 0..(h as usize) {
            let mem_row = (h as usize) - 1 - sy;
            buf[mem_row * row_stride] = (sy as u8) + 100;
        }
        let bottom_up_scan0 = unsafe { buf.as_mut_ptr().add(((h as usize) - 1) * row_stride) };
        let bottom_up_data = GpBitmapData {
            width: w,
            height: h,
            stride: -(row_stride as i32),
            pixel_format: PIXEL_FORMAT_32BPP_PARGB,
            scan0: bottom_up_scan0,
            reserved: 0,
        };
        let neg_stride =
            validate_gdiplus_bitmap_data(w, h, &bottom_up_data, PIXEL_FORMAT_32BPP_PARGB)
                .expect("valid negative stride");
        assert_eq!(neg_stride, -16);
        for sy in 0..(h as usize) {
            let off = gdiplus_row_byte_offset(sy, h, neg_stride).expect("valid bottom-up offset");
            assert!(
                off <= 0,
                "negative stride must never walk forward past scan0"
            );
            let row_ptr = unsafe { bottom_up_data.scan0.offset(off) };
            let addr = row_ptr as usize;
            assert!(
                addr >= base_addr && addr + (w as usize) * 4 <= end_addr,
                "bottom-up row {sy} out of buffer bounds"
            );
            assert_eq!(unsafe { *row_ptr }, (sy as u8) + 100);
        }
    }

    #[test]
    fn gdiplus_bitmap_data_validation_rejects_malformed_metadata() {
        let mut dummy = [0u8; 64];
        let valid = GpBitmapData {
            width: 4,
            height: 4,
            stride: -16,
            pixel_format: PIXEL_FORMAT_32BPP_PARGB,
            scan0: dummy.as_mut_ptr(),
            reserved: 0,
        };
        assert_eq!(
            validate_gdiplus_bitmap_data(4, 4, &valid, PIXEL_FORMAT_32BPP_PARGB),
            Some(-16)
        );

        let null_scan = GpBitmapData {
            scan0: ptr::null_mut(),
            ..valid
        };
        assert!(validate_gdiplus_bitmap_data(4, 4, &null_scan, PIXEL_FORMAT_32BPP_PARGB).is_none());

        let zero_stride = GpBitmapData { stride: 0, ..valid };
        assert!(
            validate_gdiplus_bitmap_data(4, 4, &zero_stride, PIXEL_FORMAT_32BPP_PARGB).is_none()
        );

        let short_stride = GpBitmapData {
            stride: -12,
            ..valid
        };
        assert!(
            validate_gdiplus_bitmap_data(4, 4, &short_stride, PIXEL_FORMAT_32BPP_PARGB).is_none()
        );

        let bad_dims = GpBitmapData { width: 3, ..valid };
        assert!(validate_gdiplus_bitmap_data(4, 4, &bad_dims, PIXEL_FORMAT_32BPP_PARGB).is_none());

        let bad_fmt = GpBitmapData {
            pixel_format: 0x0026_200A,
            ..valid
        };
        assert!(validate_gdiplus_bitmap_data(4, 4, &bad_fmt, PIXEL_FORMAT_32BPP_PARGB).is_none());

        assert!(gdiplus_row_byte_offset(4, 4, 16).is_none());
        assert!(gdiplus_row_byte_offset(0, 4, 0).is_none());
    }
}
