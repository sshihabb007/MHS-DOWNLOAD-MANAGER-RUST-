use mhs_storage::{RgbColor, ThemeRegistry};
use mhs_ui::{
    BrushCache, CaptionButton, ChromeHitZone, ChromeWindow, ChromeWindowConfig, ColorToken,
    D2dDeviceManager, DEFAULT_CAPTION_HEIGHT_DIP, DEFAULT_RESIZE_BORDER_DIP, FontCache, PointPx,
    RectPx, RibbonIconKind, TextAlignment, TextStyle, ThemePaletteRuntime, classify_nc_hit_test,
    is_background_minimize_hotkey, maximized_work_rect_inset, scale_dip_to_px_for_dpi,
};
use windows::Win32::Foundation::{E_FAIL, LPARAM, S_OK, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::{
    GR_GDIOBJECTS, GR_USEROBJECTS, GetCurrentProcess, GetGuiResources,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, SendMessageW, TranslateMessage, WM_ACTIVATE,
    WM_NCACTIVATE, WM_NCHITTEST, WM_SETTINGCHANGE, WM_THEMECHANGED,
};

fn pump_thread_messages() {
    let mut msg = MSG::default();
    let mut count = 0u32;
    while count < 256 && unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() } {
        unsafe {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
        count += 1;
    }
}

use std::sync::Mutex;

static WIN32_HANDLE_TEST_LOCK: Mutex<()> = Mutex::new(());

struct TempTestDir(std::path::PathBuf);

impl TempTestDir {
    fn new(prefix: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("{prefix}_{}_{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn d2d_device_warp_and_auto_present() {
    let _lock = WIN32_HANDLE_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut warp_mgr = D2dDeviceManager::new(true).expect("WARP device manager must succeed");
    assert!(
        warp_mgr.is_warp(),
        "prefer_warp=true must create WARP device"
    );
    assert!(warp_mgr.device_epoch() >= 1);

    let auto_mgr = D2dDeviceManager::new(false).expect("auto device manager must succeed");
    assert!(auto_mgr.device_epoch() >= 1);

    let theme = ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    let win = ChromeWindow::new(
        ChromeWindowConfig {
            title: "MHS Test Chrome".to_string(),
            width_dip: 640.0,
            height_dip: 480.0,
            visible: false,
            ..Default::default()
        },
        theme.clone(),
    )
    .expect("create hidden ChromeWindow");

    let mut target = warp_mgr
        .create_hwnd_target(win.hwnd(), 640, 480, 96.0)
        .expect("create_hwnd_target");
    assert!(target.is_current(&warp_mgr));

    let mut brushes = BrushCache::new();
    let mut fonts = FontCache::from_device(&warp_mgr);

    target.begin_draw();
    target.clear(theme.color(ColorToken::BackgroundMain));
    win.render_chrome(&warp_mgr, &mut brushes, &mut fonts)
        .expect("render_chrome must succeed");
    {
        let card_brush = brushes
            .get_or_create_token(&warp_mgr, &theme, ColorToken::BackgroundCard)
            .expect("card brush");
        let rect = windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
            left: 16.0,
            top: 48.0,
            right: 624.0,
            bottom: 464.0,
        };
        unsafe {
            warp_mgr.device_context().FillRectangle(&rect, card_brush);
        }
    }
    let style = TextStyle::default();
    let layout = fonts
        .create_text_layout("MHS Download Manager 2.0", &style, 500.0, 40.0)
        .expect("create_text_layout");
    let text_brush = brushes
        .get_or_create_token(&warp_mgr, &theme, ColorToken::TextPrimary)
        .expect("text brush");
    warp_mgr.draw_text_layout(24.0, 56.0, &layout, text_brush);

    let hr = target
        .end_draw_and_present(0)
        .expect("end_draw_and_present");
    assert!(
        !warp_mgr
            .handle_present_result(hr)
            .expect("handle_present_result ok"),
        "normal present must not trigger recovery"
    );

    assert!(
        !warp_mgr
            .handle_present_result(S_OK)
            .expect("S_OK must return Ok(false)")
    );
    assert!(
        warp_mgr.handle_present_result(E_FAIL).is_err(),
        "non-device-lost failure HRESULT must return Err"
    );

    target
        .resize(800, 600, 144.0)
        .expect("HwndRenderTarget resize must succeed");
    target.begin_draw();
    target.clear(theme.color(ColorToken::BackgroundMain));
    let hr2 = target
        .end_draw_and_present(0)
        .expect("end_draw_and_present after resize");
    assert!(hr2.is_ok());
}

#[test]
fn d2d_device_lost_simulation_and_brush_cache_recovery() {
    let _lock = WIN32_HANDLE_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut mgr = D2dDeviceManager::new(false).expect("auto D2dDeviceManager");
    let theme = ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Midnight Nord", 100);
    let win = ChromeWindow::new(
        ChromeWindowConfig {
            title: "MHS Device Lost Test".to_string(),
            width_dip: 480.0,
            height_dip: 320.0,
            visible: false,
            ..Default::default()
        },
        theme.clone(),
    )
    .expect("create ChromeWindow");

    let target = mgr
        .create_hwnd_target(win.hwnd(), 480, 320, 96.0)
        .expect("create_hwnd_target");

    let mut brushes = BrushCache::new();
    let _ = brushes
        .get_or_create_token(&mgr, &theme, ColorToken::BackgroundMain)
        .expect("cache bg brush");
    let _ = brushes
        .get_or_create_token(&mgr, &theme, ColorToken::AccentPrimary)
        .expect("cache accent brush");
    let _ = brushes
        .get_or_create_token(&mgr, &theme, ColorToken::AccentPrimary)
        .expect("cache hit");
    assert_eq!(brushes.len(), 2);
    assert!(brushes.cache_hits() >= 1);

    let epoch_before = mgr.device_epoch();
    assert_eq!(brushes.epoch(), epoch_before);
    assert!(target.is_current(&mgr));

    mgr.simulate_device_lost_and_recover()
        .expect("simulate_device_lost_and_recover must succeed");
    let epoch_after_removed = mgr.device_epoch();
    assert!(
        epoch_after_removed > epoch_before,
        "device_epoch must monotonically increment on DXGI_ERROR_DEVICE_REMOVED"
    );
    assert!(
        !target.is_current(&mgr),
        "stale HwndRenderTarget must report non-current after device recovery"
    );

    let recovered = mgr
        .handle_present_result(DXGI_ERROR_DEVICE_RESET)
        .expect("DXGI_ERROR_DEVICE_RESET must recover cleanly");
    assert!(recovered);
    assert!(mgr.device_epoch() > epoch_after_removed);

    let direct_removed = mgr
        .handle_present_result(DXGI_ERROR_DEVICE_REMOVED)
        .expect("DXGI_ERROR_DEVICE_REMOVED must recover cleanly");
    assert!(direct_removed);

    drop(target);
    let new_target = mgr
        .create_hwnd_target(win.hwnd(), 480, 320, 96.0)
        .expect("recreate HwndRenderTarget after recovery");
    assert!(new_target.is_current(&mgr));

    let _ = brushes
        .get_or_create_token(&mgr, &theme, ColorToken::TextPrimary)
        .expect("brush cache auto-rebuilds on new epoch");
    assert_eq!(brushes.epoch(), mgr.device_epoch());
    assert_eq!(
        brushes.len(),
        1,
        "stale brushes from previous epoch must be purged"
    );

    new_target.begin_draw();
    new_target.clear(theme.color(ColorToken::BackgroundMain));
    let b = brushes
        .get_or_create_token(&mgr, &theme, ColorToken::AccentPrimary)
        .expect("accent brush after recovery");
    let rect = windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
        left: 10.0,
        top: 10.0,
        right: 110.0,
        bottom: 60.0,
    };
    unsafe {
        mgr.device_context().FillRectangle(&rect, b);
    }
    let hr = new_target
        .end_draw_and_present(0)
        .expect("present after recovery");
    assert!(hr.is_ok());
}

#[test]
fn font_cache_cleartype_ascii_bengali_and_arabic_rtl() {
    let _lock = WIN32_HANDLE_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mgr = D2dDeviceManager::new(true).expect("WARP D2dDeviceManager");
    let mut fonts = FontCache::from_device(&mgr);

    let style = TextStyle {
        font_family: String::new(),
        font_size: 14.0,
        weight: 400,
        italic: false,
        alignment: TextAlignment::Leading,
        rtl: false,
        word_wrapping: false,
        trim_ellipsis: false,
        underline_char: None,
    };

    let mnemonic_style = TextStyle {
        underline_char: Some(0),
        ..style.clone()
    };
    let mn_metrics = fonts
        .measure_text("Tasks", &mnemonic_style, 200.0)
        .expect("mnemonic underline text measurement");
    assert!(mn_metrics.width > 10.0 && mn_metrics.height > 5.0);

    let ascii = fonts
        .measure_text("MHS Download Manager 2.0", &style, 800.0)
        .expect("ASCII text measurement");
    assert!(ascii.width > 10.0 && ascii.height > 5.0);
    assert!(ascii.line_count >= 1);
    assert!(!ascii.is_rtl);

    let bengali = fonts
        .measure_text("বাংলা ডাউনলোড ম্যানেজার", &style, 800.0)
        .expect("Bengali text measurement");
    assert!(
        bengali.width > 10.0 && bengali.height > 5.0,
        "Bengali shaping produced zero metrics: {bengali:?}"
    );
    assert!(bengali.line_count >= 1);

    let arabic_auto = fonts
        .measure_text("مدير التحميل", &style, 800.0)
        .expect("Arabic RTL auto measurement");
    assert!(
        arabic_auto.width > 10.0 && arabic_auto.height > 5.0,
        "Arabic RTL shaping produced zero metrics: {arabic_auto:?}"
    );
    assert!(arabic_auto.line_count >= 1);
    assert!(
        arabic_auto.is_rtl,
        "Arabic script must trigger DWRITE_READING_DIRECTION_RIGHT_TO_LEFT"
    );
    assert!(
        arabic_auto.max_bidi_reordering_depth >= 1,
        "Arabic RTL layout must have bidi reordering depth >= 1"
    );

    let rtl_style = TextStyle {
        rtl: true,
        alignment: TextAlignment::Trailing,
        weight: 600,
        ..style.clone()
    };
    let arabic_explicit = fonts
        .measure_text("مدير التحميل", &rtl_style, 800.0)
        .expect("Arabic explicit RTL measurement");
    assert!(arabic_explicit.width > 10.0 && arabic_explicit.is_rtl);

    let cache_count_before = fonts.format_cache_len();
    let _ = fonts
        .measure_text("Another ASCII string", &style, 800.0)
        .expect("cached format reuse");
    assert_eq!(
        fonts.format_cache_len(),
        cache_count_before,
        "identical TextStyle must reuse cached IDWriteTextFormat"
    );
}

#[test]
fn theme_runtime_all_10_presets_custom_toml_and_scale_clamp() {
    let presets = ThemeRegistry::built_in_presets();
    assert_eq!(presets.len(), 10);

    for preset in presets {
        let rt = ThemePaletteRuntime::from_preset(preset.clone(), 100);
        assert_eq!(rt.theme_name(), preset.name);
        assert_eq!(rt.is_dark(), preset.is_dark());
        assert_eq!(rt.scale_percent(), 100);
        assert!((rt.scale_factor() - 1.0).abs() < f32::EPSILON);

        let checks = [
            (ColorToken::BackgroundMain, preset.background_main),
            (ColorToken::BackgroundCard, preset.background_card),
            (ColorToken::BackgroundSidebar, preset.background_sidebar),
            (ColorToken::AccentPrimary, preset.accent_primary),
            (ColorToken::TextPrimary, preset.text_primary),
            (ColorToken::TextSecondary, preset.text_secondary),
            (ColorToken::GridAlternate, preset.grid_alternate),
        ];
        for (token, expected) in checks {
            assert_eq!(rt.colorref(token), expected.to_colorref());
            let c = rt.color(token);
            let rgba = expected.to_f32_rgba();
            assert!((c.r - rgba[0]).abs() < 1e-6);
            assert!((c.g - rgba[1]).abs() < 1e-6);
            assert!((c.b - rgba[2]).abs() < 1e-6);
            assert!((c.a - rgba[3]).abs() < 1e-6);
        }
    }

    let tmp = TempTestDir::new("mhs_ui_theme_test");
    let themes_dir = tmp.path().join("themes");
    std::fs::create_dir_all(&themes_dir).expect("mkdir themes");
    std::fs::write(
        themes_dir.join("OceanBlue.toml"),
        r##"
name = "Ocean Blue"
bg_main = "#0B1622"
bg_card = "#122335"
bg_sidebar = "#09111B"
accent = "#38BDF8"
text_primary = "#F0F9FF"
text_secondary = "#94A3B8"
grid_alt = "#162A40"
"##,
    )
    .expect("write custom toml");

    let registry = ThemeRegistry::new(Some(tmp.path()));
    let custom_rt = ThemePaletteRuntime::from_registry(&registry, "OceanBlue", 125);
    assert_eq!(custom_rt.theme_name(), "Ocean Blue");
    assert_eq!(
        custom_rt.colorref(ColorToken::AccentPrimary),
        RgbColor::new(0x38, 0xBD, 0xF8).to_colorref()
    );
    assert_eq!(custom_rt.scale_percent(), 125);
    assert!((custom_rt.scale_factor() - 1.25).abs() < 1e-6);

    let bad_toml = ThemePaletteRuntime::from_toml(
        "BadContrast",
        "bg_main = \"#FFFFFF\"\ntext_primary = \"#EEEEEE\"",
        100,
    );
    assert!(bad_toml.is_err(), "WCAG low-contrast TOML must fail");

    let base = ThemeRegistry::default().resolve("Obsidian Dark");
    assert_eq!(
        ThemePaletteRuntime::from_preset(base.clone(), 10).scale_percent(),
        80
    );
    assert_eq!(
        ThemePaletteRuntime::from_preset(base.clone(), 79).scale_percent(),
        80
    );
    assert_eq!(
        ThemePaletteRuntime::from_preset(base.clone(), 80).scale_percent(),
        80
    );
    assert_eq!(
        ThemePaletteRuntime::from_preset(base.clone(), 90).scale_percent(),
        90
    );
    assert_eq!(
        ThemePaletteRuntime::from_preset(base.clone(), 200).scale_percent(),
        200
    );
    assert_eq!(
        ThemePaletteRuntime::from_preset(base, 450).scale_percent(),
        200
    );

    // Verify exact v1.2.4 derived tokens across dark & light modes + ribbon gradient table
    let reg = ThemeRegistry::default();
    let dark_rt = ThemePaletteRuntime::from_registry(&reg, "Obsidian Dark", 100);
    assert_eq!(
        dark_rt.colorref(ColorToken::TitleBarBackground),
        RgbColor::new(0x16, 0x18, 0x1E).to_colorref()
    );
    assert_eq!(
        dark_rt.colorref(ColorToken::MenuBarBackground),
        RgbColor::new(0x1B, 0x1D, 0x23).to_colorref()
    );
    assert_eq!(
        dark_rt.colorref(ColorToken::RibbonBackground),
        RgbColor::new(0x2B, 0x2D, 0x33).to_colorref()
    );
    assert_eq!(
        dark_rt.colorref(ColorToken::FooterPillGreenText),
        RgbColor::new(0x10, 0xB9, 0x81).to_colorref()
    );
    assert_eq!(
        dark_rt.colorref(ColorToken::ProgressBarTrack),
        RgbColor::new(0x18, 0x1B, 0x26).to_colorref()
    );
    assert_eq!(
        dark_rt.colorref(ColorToken::ProgressBarBorder),
        RgbColor::new(0x2A, 0x30, 0x44).to_colorref()
    );
    assert_eq!(
        dark_rt.colorref(ColorToken::ProgressBarGradStart),
        RgbColor::new(0x38, 0xBD, 0xF8).to_colorref()
    );
    assert_eq!(
        dark_rt.colorref(ColorToken::ProgressBarGradEnd),
        RgbColor::new(0x8B, 0x5C, 0xF6).to_colorref()
    );
    assert_eq!(
        dark_rt.colorref(ColorToken::SegmentMapFill),
        RgbColor::new(0x7C, 0x5C, 0xFF).to_colorref()
    );
    assert_eq!(
        dark_rt.colorref(ColorToken::SegmentMapMarker),
        RgbColor::new(0x38, 0xBD, 0xF8).to_colorref()
    );
    assert_eq!(
        dark_rt.colorref(ColorToken::ProgressBarLabelText),
        RgbColor::new(0xFF, 0xFF, 0xFF).to_colorref()
    );
    let add_grad = dark_rt.ribbon_icon_gradient(RibbonIconKind::AddUrl, true);
    assert!((add_grad.top[1] - 232.0 / 255.0).abs() < 1e-4);
    let dis_dark = dark_rt.ribbon_icon_gradient(RibbonIconKind::Resume, false);
    assert!((dis_dark.top[0] - 124.0 / 255.0).abs() < 1e-4);

    let light_rt = ThemePaletteRuntime::from_registry(&reg, "Classic Light", 100);
    assert_eq!(
        light_rt.colorref(ColorToken::TitleBarBackground),
        RgbColor::new(0xF0, 0xF4, 0xF9).to_colorref()
    );
    assert_eq!(
        light_rt.colorref(ColorToken::MenuBarBackground),
        RgbColor::new(0xF4, 0xF6, 0xFA).to_colorref()
    );
    assert_eq!(
        light_rt.colorref(ColorToken::RibbonBackground),
        RgbColor::new(0xF1, 0xF5, 0xF9).to_colorref()
    );
    let dis_light = light_rt.ribbon_icon_gradient(RibbonIconKind::Resume, false);
    assert!((dis_light.top[0] - 156.0 / 255.0).abs() < 1e-4);
    assert_eq!(
        light_rt.colorref(ColorToken::ProgressBarTrack),
        RgbColor::new(0xE2, 0xE8, 0xF0).to_colorref()
    );
    assert_eq!(
        light_rt.colorref(ColorToken::ProgressBarBorder),
        RgbColor::new(0xCB, 0xD5, 0xE1).to_colorref()
    );
    assert_eq!(
        light_rt.colorref(ColorToken::ProgressBarLabelText),
        RgbColor::new(0x0F, 0x17, 0x2A).to_colorref()
    );

    // Smoke-test Direct2D gradient brush, round stroke style & app logo ICO decoding on WARP
    let _lock = WIN32_HANDLE_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let warp = D2dDeviceManager::new(true).expect("WARP for primitives check");
    let logo_win = ChromeWindow::new(
        ChromeWindowConfig {
            title: "Logo Check".to_string(),
            width_dip: 320.0,
            height_dip: 180.0,
            visible: false,
            ..Default::default()
        },
        dark_rt.clone(),
    )
    .expect("hidden logo window");
    let target = warp
        .create_hwnd_target(logo_win.hwnd(), 320, 180, 96.0)
        .expect("hwnd target");
    let mut b_cache = BrushCache::new();
    let dc = warp.device_context();
    target.begin_draw();
    target.clear(dark_rt.color(ColorToken::BackgroundMain));
    warp.draw_app_logo(
        &mut b_cache,
        D2D_RECT_F {
            left: 10.0,
            top: 8.0,
            right: 26.0,
            bottom: 24.0,
        },
    )
    .expect("draw_app_logo must succeed on WARP");
    let arrow_brush = b_cache
        .get_or_create_on_context(dc, dark_rt.color(ColorToken::CaptionBgMinimizeArrow))
        .expect("arrow brush must succeed on WARP")
        .clone();
    warp.draw_line_round(&mut b_cache, [40.0, 12.0], [56.0, 20.0], &arrow_brush, 1.5)
        .expect("draw_line_round must succeed on WARP");
    let _grad_brush = b_cache
        .get_or_create_vertical_gradient_on_context(
            dc,
            add_grad.top,
            add_grad.mid,
            add_grad.bot,
            D2D_RECT_F {
                left: 60.0,
                top: 8.0,
                right: 92.0,
                bottom: 40.0,
            },
        )
        .expect("linear gradient brush must succeed on WARP");
    let grad_start = dark_rt.rgb(ColorToken::ProgressBarGradStart).to_f32_rgba();
    let grad_end = dark_rt.rgb(ColorToken::ProgressBarGradEnd).to_f32_rgba();
    let horiz_bounds = D2D_RECT_F {
        left: 100.0,
        top: 8.0,
        right: 260.0,
        bottom: 30.0,
    };
    let _horiz_brush = b_cache
        .get_or_create_horizontal_gradient_on_context(
            dc,
            warp.device_epoch(),
            grad_start,
            grad_end,
            horiz_bounds,
        )
        .expect("horizontal gradient brush must succeed on WARP");
    let hits_before = b_cache.cache_hits();
    let _horiz_brush_cached = b_cache
        .get_or_create_horizontal_gradient_on_context(
            dc,
            warp.device_epoch(),
            grad_start,
            grad_end,
            horiz_bounds,
        )
        .expect("cached horizontal gradient brush reuse");
    assert!(b_cache.cache_hits() > hits_before);
    let _ = target.end_draw_and_present(0).expect("present");
    drop(target);
    drop(logo_win);
    pump_thread_messages();
}

#[test]
fn chrome_window_hit_test_dpi_and_handle_leak_soak() {
    let win_rect = RectPx::new(100, 100, 1300, 900); // 1200x800 px

    for (dpi, scale) in [(96.0f32, 1.0f32), (144.0, 1.5), (192.0, 2.0)] {
        let grip = (DEFAULT_RESIZE_BORDER_DIP * scale).round() as i32;
        let cap_h = (DEFAULT_CAPTION_HEIGHT_DIP * scale).round() as i32;
        let btn_w = (44.0 * scale).round() as i32;

        // 8 resize borders
        assert_eq!(
            classify_nc_hit_test(
                PointPx::new(win_rect.left + 1, win_rect.top + 1),
                win_rect,
                dpi,
                false,
                DEFAULT_CAPTION_HEIGHT_DIP,
                DEFAULT_RESIZE_BORDER_DIP,
            ),
            ChromeHitZone::TopLeft
        );
        assert_eq!(
            classify_nc_hit_test(
                PointPx::new(win_rect.left + 400, win_rect.top + 1),
                win_rect,
                dpi,
                false,
                DEFAULT_CAPTION_HEIGHT_DIP,
                DEFAULT_RESIZE_BORDER_DIP,
            ),
            ChromeHitZone::Top
        );
        assert_eq!(
            classify_nc_hit_test(
                PointPx::new(win_rect.right - 2, win_rect.top + 1),
                win_rect,
                dpi,
                false,
                DEFAULT_CAPTION_HEIGHT_DIP,
                DEFAULT_RESIZE_BORDER_DIP,
            ),
            ChromeHitZone::TopRight
        );
        assert_eq!(
            classify_nc_hit_test(
                PointPx::new(win_rect.left + 1, win_rect.top + 300),
                win_rect,
                dpi,
                false,
                DEFAULT_CAPTION_HEIGHT_DIP,
                DEFAULT_RESIZE_BORDER_DIP,
            ),
            ChromeHitZone::Left
        );
        assert_eq!(
            classify_nc_hit_test(
                PointPx::new(win_rect.right - 2, win_rect.top + 300),
                win_rect,
                dpi,
                false,
                DEFAULT_CAPTION_HEIGHT_DIP,
                DEFAULT_RESIZE_BORDER_DIP,
            ),
            ChromeHitZone::Right
        );
        assert_eq!(
            classify_nc_hit_test(
                PointPx::new(win_rect.left + 1, win_rect.bottom - 2),
                win_rect,
                dpi,
                false,
                DEFAULT_CAPTION_HEIGHT_DIP,
                DEFAULT_RESIZE_BORDER_DIP,
            ),
            ChromeHitZone::BottomLeft
        );
        assert_eq!(
            classify_nc_hit_test(
                PointPx::new(win_rect.left + 400, win_rect.bottom - 2),
                win_rect,
                dpi,
                false,
                DEFAULT_CAPTION_HEIGHT_DIP,
                DEFAULT_RESIZE_BORDER_DIP,
            ),
            ChromeHitZone::Bottom
        );
        assert_eq!(
            classify_nc_hit_test(
                PointPx::new(win_rect.right - 2, win_rect.bottom - 2),
                win_rect,
                dpi,
                false,
                DEFAULT_CAPTION_HEIGHT_DIP,
                DEFAULT_RESIZE_BORDER_DIP,
            ),
            ChromeHitZone::BottomRight
        );

        // One pixel past grip is NOT Left resize border
        assert_eq!(
            classify_nc_hit_test(
                PointPx::new(win_rect.left + grip + 2, win_rect.top + cap_h + 20),
                win_rect,
                dpi,
                false,
                DEFAULT_CAPTION_HEIGHT_DIP,
                DEFAULT_RESIZE_BORDER_DIP,
            ),
            ChromeHitZone::Client
        );

        // 4 caption buttons right-to-left
        let mid_cap_y = win_rect.top + cap_h / 2;
        assert_eq!(
            classify_nc_hit_test(
                PointPx::new(win_rect.right - btn_w / 2, mid_cap_y),
                win_rect,
                dpi,
                false,
                DEFAULT_CAPTION_HEIGHT_DIP,
                DEFAULT_RESIZE_BORDER_DIP,
            ),
            ChromeHitZone::CaptionButton(CaptionButton::Close)
        );
        assert_eq!(
            classify_nc_hit_test(
                PointPx::new(win_rect.right - btn_w - btn_w / 2, mid_cap_y),
                win_rect,
                dpi,
                false,
                DEFAULT_CAPTION_HEIGHT_DIP,
                DEFAULT_RESIZE_BORDER_DIP,
            ),
            ChromeHitZone::CaptionButton(CaptionButton::MaximizeRestore)
        );
        assert_eq!(
            classify_nc_hit_test(
                PointPx::new(win_rect.right - 2 * btn_w - btn_w / 2, mid_cap_y),
                win_rect,
                dpi,
                false,
                DEFAULT_CAPTION_HEIGHT_DIP,
                DEFAULT_RESIZE_BORDER_DIP,
            ),
            ChromeHitZone::CaptionButton(CaptionButton::Minimize)
        );
        assert_eq!(
            classify_nc_hit_test(
                PointPx::new(win_rect.right - 3 * btn_w - btn_w / 2, mid_cap_y),
                win_rect,
                dpi,
                false,
                DEFAULT_CAPTION_HEIGHT_DIP,
                DEFAULT_RESIZE_BORDER_DIP,
            ),
            ChromeHitZone::CaptionButton(CaptionButton::BackgroundMinimize)
        );

        // Caption drag zone
        assert_eq!(
            classify_nc_hit_test(
                PointPx::new(win_rect.left + 200, mid_cap_y),
                win_rect,
                dpi,
                false,
                DEFAULT_CAPTION_HEIGHT_DIP,
                DEFAULT_RESIZE_BORDER_DIP,
            ),
            ChromeHitZone::Caption
        );

        // Client area
        assert_eq!(
            classify_nc_hit_test(
                PointPx::new(win_rect.left + 200, win_rect.top + cap_h + 10),
                win_rect,
                dpi,
                false,
                DEFAULT_CAPTION_HEIGHT_DIP,
                DEFAULT_RESIZE_BORDER_DIP,
            ),
            ChromeHitZone::Client
        );

        // Outside window
        assert_eq!(
            classify_nc_hit_test(
                PointPx::new(win_rect.left - 1, win_rect.top),
                win_rect,
                dpi,
                false,
                DEFAULT_CAPTION_HEIGHT_DIP,
                DEFAULT_RESIZE_BORDER_DIP,
            ),
            ChromeHitZone::Nowhere
        );

        // Maximized: resize borders disabled, top-right hits Close
        assert_eq!(
            classify_nc_hit_test(
                PointPx::new(win_rect.left, win_rect.top),
                win_rect,
                dpi,
                true,
                DEFAULT_CAPTION_HEIGHT_DIP,
                DEFAULT_RESIZE_BORDER_DIP,
            ),
            ChromeHitZone::Caption
        );
        assert_eq!(
            classify_nc_hit_test(
                PointPx::new(win_rect.right - 1, win_rect.top),
                win_rect,
                dpi,
                true,
                DEFAULT_CAPTION_HEIGHT_DIP,
                DEFAULT_RESIZE_BORDER_DIP,
            ),
            ChromeHitZone::CaptionButton(CaptionButton::Close)
        );
    }

    // Maximized work-area inset & Ctrl+Shift+B hotkey
    let inset = maximized_work_rect_inset(
        RectPx::new(-8, -8, 1928, 1088),
        RectPx::new(0, 0, 1920, 1040),
        RectPx::new(0, 0, 1920, 1080),
    );
    assert_eq!(inset, RectPx::new(0, 0, 1920, 1040));
    assert!(is_background_minimize_hotkey(0x42, true, true, false));
    assert!(!is_background_minimize_hotkey(0x42, true, false, false));
    assert!(!is_background_minimize_hotkey(0x42, true, true, true));

    // Real ChromeWindow WM_NCHITTEST & GDI/USER handle-leak soak
    let _lock = WIN32_HANDLE_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let dark_theme =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    let light_theme =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Classic Light", 150);

    let mut soak_mgr = D2dDeviceManager::new(true).expect("soak D2dDeviceManager");
    let mut soak_brushes = BrushCache::new();
    let mut soak_fonts = FontCache::from_device(&soak_mgr);

    // Warm up one complete window + D2D/DirectWrite + DXGI Present cycle so one-time
    // process-wide GDI/USER caches settle before measuring handle deltas.
    {
        let mut win = ChromeWindow::new(
            ChromeWindowConfig {
                title: "Warmup".to_string(),
                width_dip: 400.0,
                height_dip: 300.0,
                visible: false,
                ..Default::default()
            },
            dark_theme.clone(),
        )
        .expect("warmup ChromeWindow");
        win.apply_theme(light_theme.clone());
        let lparam = LPARAM(((10i32 & 0xFFFF) | ((15i32 & 0xFFFF) << 16)) as isize);
        let _ = unsafe { SendMessageW(win.hwnd(), WM_NCHITTEST, Some(WPARAM(0)), Some(lparam)) };
        let target = soak_mgr
            .create_hwnd_target(win.hwnd(), 400, 300, 96.0)
            .expect("warmup target");
        target.begin_draw();
        target.clear(dark_theme.color(ColorToken::BackgroundMain));
        win.render_chrome(&soak_mgr, &mut soak_brushes, &mut soak_fonts)
            .expect("warmup render_chrome");
        let hr = target.end_draw_and_present(0).expect("warmup present");
        assert!(
            !soak_mgr
                .handle_present_result(hr)
                .expect("warmup present hr")
        );
        drop(target);
        drop(win);
        pump_thread_messages();
        soak_mgr
            .simulate_device_lost_and_recover()
            .expect("warmup recover");
    }

    let proc_handle = unsafe { GetCurrentProcess() };
    let before_gdi = unsafe { GetGuiResources(proc_handle, GR_GDIOBJECTS) };
    let before_user = unsafe { GetGuiResources(proc_handle, GR_USEROBJECTS) };

    for idx in 0..25u32 {
        let mut win = ChromeWindow::new(
            ChromeWindowConfig {
                title: format!("Soak Window {idx}"),
                width_dip: 640.0,
                height_dip: 480.0,
                visible: false,
                ..Default::default()
            },
            if idx % 2 == 0 {
                dark_theme.clone()
            } else {
                light_theme.clone()
            },
        )
        .expect("soak ChromeWindow");
        win.apply_theme(dark_theme.clone());
        win.set_dpi(if idx % 2 == 0 { 96.0 } else { 144.0 });
        let target = soak_mgr
            .create_hwnd_target(win.hwnd(), 640, 480, win.dpi())
            .expect("soak target");
        target.begin_draw();
        target.clear(dark_theme.color(ColorToken::BackgroundMain));
        win.render_chrome(&soak_mgr, &mut soak_brushes, &mut soak_fonts)
            .expect("soak render_chrome");
        let hr = target.end_draw_and_present(0).expect("soak present");
        assert!(!soak_mgr.handle_present_result(hr).expect("soak present hr"));
        drop(target);
        drop(win);
        pump_thread_messages();
    }

    let custom_scale_theme =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 125);
    let mut dpi_win = ChromeWindow::new(
        ChromeWindowConfig {
            title: "DPI Scale Check".to_string(),
            width_dip: 480.0,
            height_dip: 320.0,
            visible: false,
            ..Default::default()
        },
        custom_scale_theme,
    )
    .expect("dpi check ChromeWindow");
    dpi_win.set_dpi(144.0);
    assert!((dpi_win.dpi() - 144.0).abs() < 1e-6);
    assert_eq!(dpi_win.palette().scale_percent(), 125);
    assert!((dpi_win.effective_scale() - 1.875).abs() < 1e-6);
    drop(dpi_win);
    pump_thread_messages();

    let after_gdi = unsafe { GetGuiResources(proc_handle, GR_GDIOBJECTS) };
    let after_user = unsafe { GetGuiResources(proc_handle, GR_USEROBJECTS) };
    assert!(
        after_gdi <= before_gdi,
        "GDI handle leak detected: before={before_gdi}, after={after_gdi}"
    );
    assert!(
        after_user <= before_user,
        "USER handle leak detected: before={before_user}, after={after_user}"
    );
}

#[test]
fn round1_wndproc_reentrancy_com_guard_and_dpi_sizing() {
    let _lock = WIN32_HANDLE_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    // 1. Verify scale_dip_to_px_for_dpi across 96 / 144 / 192 DPI x user scale factors.
    assert_eq!(scale_dip_to_px_for_dpi(640.0, 96.0, 1.0), 640);
    assert_eq!(scale_dip_to_px_for_dpi(640.0, 144.0, 1.0), 960);
    assert_eq!(scale_dip_to_px_for_dpi(640.0, 192.0, 1.0), 1280);
    assert_eq!(scale_dip_to_px_for_dpi(640.0, 144.0, 1.25), 1200);
    assert_eq!(scale_dip_to_px_for_dpi(640.0, 192.0, 1.5), 1920);
    assert_eq!(scale_dip_to_px_for_dpi(640.0, 96.0, 0.9), 576);
    assert_eq!(scale_dip_to_px_for_dpi(100.0, 96.0, 2.0), 200);

    // 2. Verify synchronous WM_THEMECHANGED / WM_SETTINGCHANGE / WM_NCACTIVATE / WM_ACTIVATE
    //    complete cleanly with zero RefCell BorrowMutError or FFI panic unwind.
    let theme = ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 125);
    let mut win = ChromeWindow::new(
        ChromeWindowConfig {
            title: "Round 1 WndProc Test".to_string(),
            width_dip: 640.0,
            height_dip: 480.0,
            visible: false,
            ..Default::default()
        },
        theme,
    )
    .expect("create ChromeWindow");

    let nc_inactive =
        unsafe { SendMessageW(win.hwnd(), WM_NCACTIVATE, Some(WPARAM(0)), Some(LPARAM(0))) };
    assert_eq!(nc_inactive.0, 1);
    let nc_active =
        unsafe { SendMessageW(win.hwnd(), WM_NCACTIVATE, Some(WPARAM(1)), Some(LPARAM(0))) };
    assert_eq!(nc_active.0, 1);

    let _ = unsafe {
        SendMessageW(
            win.hwnd(),
            WM_THEMECHANGED,
            Some(WPARAM(0)),
            Some(LPARAM(0)),
        )
    };
    let _ = unsafe {
        SendMessageW(
            win.hwnd(),
            WM_SETTINGCHANGE,
            Some(WPARAM(0)),
            Some(LPARAM(0)),
        )
    };
    let _ = unsafe { SendMessageW(win.hwnd(), WM_ACTIVATE, Some(WPARAM(1)), Some(LPARAM(0))) };
    let _ = unsafe { SendMessageW(win.hwnd(), WM_ACTIVATE, Some(WPARAM(0)), Some(LPARAM(0))) };

    win.apply_theme(ThemePaletteRuntime::from_registry(
        &ThemeRegistry::default(),
        "Classic Light",
        100,
    ));
    assert!(win.is_alive());
    drop(win);
    pump_thread_messages();

    // 3. Verify ComApartmentGuard succeeds on both an uninitialized thread and an already-MTA thread.
    let uninit_thread = std::thread::spawn(|| {
        let mgr = D2dDeviceManager::new(true).expect("D2dDeviceManager on fresh uninit thread");
        let mut fonts = FontCache::from_device(&mgr);
        let metrics = fonts
            .measure_text("Fresh STA thread", &TextStyle::default(), 400.0)
            .expect("measure on fresh STA thread");
        assert!(metrics.width > 0.0);
    });
    uninit_thread.join().expect("uninit thread must not panic");

    let mta_thread = std::thread::spawn(|| {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        assert!(
            hr.is_ok(),
            "CoInitializeEx(MTA) failed: 0x{:08X}",
            hr.0 as u32
        );
        {
            let mgr =
                D2dDeviceManager::new(true).expect("D2dDeviceManager must tolerate MTA thread");
            let mut fonts = FontCache::from_device(&mgr);
            let metrics = fonts
                .measure_text("MTA RPC_E_CHANGED_MODE", &TextStyle::default(), 400.0)
                .expect("measure on MTA thread");
            assert!(metrics.width > 0.0);
        }
        unsafe {
            CoUninitialize();
        }
    });
    mta_thread.join().expect("MTA thread must not panic");
}
