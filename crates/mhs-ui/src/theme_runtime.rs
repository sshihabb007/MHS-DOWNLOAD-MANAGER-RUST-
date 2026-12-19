use std::path::Path;

use mhs_core::error::MhsResult;
use mhs_storage::{RgbColor, ThemePreset, ThemeRegistry, parse_custom_theme_toml};
use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;

/// Minimum allowed UI scale percentage (`80%`, matching `ShihabThemeManager`).
pub const MIN_UI_SCALE_PERCENT: i32 = 80;

/// Maximum allowed UI scale percentage (`200%`).
pub const MAX_UI_SCALE_PERCENT: i32 = 200;

/// Extension trait adding live custom-theme reloading to [`ThemeRegistry`] without restarting.
pub trait ThemeRegistryExt {
    /// Re-binds and re-scans custom `*.toml` themes under `themes_dir` (accepting either
    /// `<base_dir>/themes` or `<base_dir>`) and returns all available theme names.
    fn reload_custom_themes(&mut self, themes_dir: &Path) -> Vec<String>;
}

impl ThemeRegistryExt for ThemeRegistry {
    fn reload_custom_themes(&mut self, themes_dir: &Path) -> Vec<String> {
        reload_custom_themes(self, themes_dir)
    }
}

/// Re-binds `registry` to `themes_dir` (accepting either `<base_dir>/themes` or `<base_dir>`)
/// and returns the refreshed list of built-in + custom `*.toml` theme names.
pub fn reload_custom_themes(registry: &mut ThemeRegistry, themes_dir: &Path) -> Vec<String> {
    let base_dir = if themes_dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("themes"))
    {
        themes_dir.parent().unwrap_or(themes_dir)
    } else {
        themes_dir
    };
    *registry = ThemeRegistry::new(Some(base_dir));
    registry.list_available_theme_names()
}

/// Semantic color token identifiers resolved exclusively through [`ThemePaletteRuntime`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum ColorToken {
    BackgroundMain = 0,
    BackgroundCard = 1,
    BackgroundSidebar = 2,
    AccentPrimary = 3,
    TextPrimary = 4,
    TextSecondary = 5,
    GridAlternate = 6,
    Border = 7,
    BorderInactive = 8,
    CaptionBackground = 9,
    CaptionDivider = 10,
    CaptionText = 11,
    CaptionMutedText = 12,
    CaptionButtonHover = 13,
    CaptionButtonPressed = 14,
    CaptionBgMinimizeHover = 15,
    CaptionBgMinimizePressed = 16,
    CaptionBgMinimizeArrow = 17,
    CloseHover = 18,
    ClosePressed = 19,
    CloseTextHot = 20,
    AccentCyan = 21,
    AccentGreen = 22,
    AccentAmber = 23,
    AccentRed = 24,
    // Title bar (v1.2.4 chrome parity)
    TitleBarBackground = 25,
    TitleBarDivider = 26,
    TitleBarText = 27,
    TitleBarMuted = 28,
    CaptionBgMinimizeArrowHot = 29,
    // Menu bar & dropdown popups
    MenuBarBackground = 30,
    MenuBarBorder = 31,
    MenuBarText = 32,
    DropdownSurface = 33,
    DropdownBorder = 34,
    DropdownItemHover = 35,
    DropdownItemHoverBorder = 36,
    DropdownText = 37,
    DropdownDisabledText = 38,
    DropdownSeparator = 39,
    // Ribbon
    RibbonBackground = 40,
    RibbonBottomDivider = 41,
    RibbonButtonHoverFill = 42,
    RibbonButtonPressedFill = 43,
    RibbonButtonHoverBorder = 44,
    RibbonLabelText = 45,
    RibbonDisabledText = 46,
    RibbonChevron = 47,
    RibbonChevronHot = 48,
    // Sidebar & Storage Card
    SidebarDivider = 49,
    SidebarHeadingText = 50,
    StorageCardOuterBg = 51,
    StorageCardFill = 52,
    StorageCardBorder = 53,
    StorageCapBadgeFill = 54,
    StorageCapBadgeText = 55,
    StorageTrackBg = 56,
    StorageBarFill = 57,
    StorageSpeedLink = 58,
    StorageFreeText = 59,
    // Workspace Header & Pills
    HeaderBadgeFill = 60,
    HeaderBadgeBorder = 61,
    HeaderBadgeText = 62,
    HeaderPillFill = 63,
    HeaderPillHover = 64,
    HeaderPillPressed = 65,
    HeaderPillBorder = 66,
    HeaderPillHoverBorder = 67,
    HeaderPillText = 68,
    HeaderPrimaryPillFill = 69,
    HeaderPrimaryPillHover = 70,
    HeaderPrimaryPillPressed = 71,
    HeaderPrimaryPillBorder = 72,
    // Grid
    GridHeaderBackground = 73,
    GridHeaderBorder = 74,
    GridHeaderText = 75,
    GridHeaderSortedText = 76,
    GridRowSelectedFill = 77,
    GridRowSelectedBorder = 78,
    GridVerticalDivider = 79,
    GridProgressTrack = 80,
    GridProgressActive = 81,
    StatusDownloading = 82,
    StatusQueued = 83,
    // Footer 4 Pills
    FooterBackground = 84,
    FooterTopBorder = 85,
    FooterPillNeutralFill = 86,
    FooterPillNeutralBorder = 87,
    FooterPillNeutralText = 88,
    FooterPillGreenFill = 89,
    FooterPillGreenBorder = 90,
    FooterPillGreenText = 91,
    FooterPillBlueFill = 92,
    FooterPillBlueBorder = 93,
    FooterPillBlueText = 94,
    // Options / Tabs / Buttons
    SuccessButtonFill = 95,
    SuccessButtonHover = 96,
    SuccessButtonPressed = 97,
    ButtonBorder = 98,
    TabStripCanvas = 99,
    TabPageSurface = 100,
    TabFrameBorder = 101,
    TabActiveFill = 102,
    TabActiveBorder = 103,
    TabHoverFill = 104,
    TabActiveUnderline = 105,
    TabInactiveText = 106,
    SectionDivider = 107,
    CheckboxCheckedFill = 108,
    ComboArrowBg = 109,
    ComboArrowFg = 110,
    CheckboxUncheckedFill = 111,
    CheckboxUncheckedBorder = 112,
    CheckboxListUncheckedFill = 113,
    CheckboxListUncheckedBorder = 114,
    // Progress Dialog & Dynamic Segmentation Map
    ProgressBarTrack = 115,
    ProgressBarBorder = 116,
    ProgressBarGradStart = 117,
    ProgressBarGradEnd = 118,
    SegmentMapFill = 119,
    SegmentMapMarker = 120,
    ProgressBarLabelText = 121,
    ScrollbarThumb = 122,
}

impl ColorToken {
    const COUNT: usize = 123;

    #[inline]
    const fn index(self) -> usize {
        self as usize
    }
}

/// Vector icon identifier in the v1.2.4 11-button top ribbon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RibbonIconKind {
    AddUrl,
    Resume,
    Stop,
    StopAll,
    Delete,
    DeleteCompleted,
    Options,
    Scheduler,
    StartQueue,
    StopQueue,
    TellAFriend,
}

/// Three-stop vertical linear gradient (`0.0`, `0.52`, `1.0`) for ribbon outline glyphs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RibbonIconGradient {
    pub top: [f32; 4],
    pub mid: [f32; 4],
    pub bot: [f32; 4],
}

/// Pre-computed Direct2D `D2D1_COLOR_F` and Win32 `COLORREF` theme runtime built from any
/// [`ThemePreset`] (all 10 built-in presets or validated custom TOML themes) plus a UI scale
/// clamped to `90..=200`.
#[derive(Debug, Clone)]
pub struct ThemePaletteRuntime {
    preset: ThemePreset,
    is_dark: bool,
    scale_percent: i32,
    rgbs: [RgbColor; ColorToken::COUNT],
    d2d_colors: [D2D1_COLOR_F; ColorToken::COUNT],
    colorrefs: [u32; ColorToken::COUNT],
    rgba_u32s: [u32; ColorToken::COUNT],
}

impl ThemePaletteRuntime {
    /// Builds a runtime palette from a validated [`ThemePreset`] and UI scale percentage.
    pub fn from_preset(preset: ThemePreset, scale_percent: i32) -> Self {
        let is_dark = preset.is_dark();
        let clamped_scale = clamp_scale_percent(scale_percent);
        let rgbs = derive_token_rgbs(&preset, is_dark);

        let mut d2d_colors = [D2D1_COLOR_F::default(); ColorToken::COUNT];
        let mut colorrefs = [0u32; ColorToken::COUNT];
        let mut rgba_u32s = [0u32; ColorToken::COUNT];

        for i in 0..ColorToken::COUNT {
            let rgb = rgbs[i];
            let [r, g, b, a] = rgb.to_f32_rgba();
            d2d_colors[i] = D2D1_COLOR_F { r, g, b, a };
            colorrefs[i] = rgb.to_colorref();
            rgba_u32s[i] =
                ((rgb.r as u32) << 24) | ((rgb.g as u32) << 16) | ((rgb.b as u32) << 8) | 0xFF;
        }

        Self {
            preset,
            is_dark,
            scale_percent: clamped_scale,
            rgbs,
            d2d_colors,
            colorrefs,
            rgba_u32s,
        }
    }

    /// Resolves `theme_name` from `registry` (custom TOML first, then built-in presets,
    /// defaulting to `"Obsidian Dark"`).
    pub fn from_registry(registry: &ThemeRegistry, theme_name: &str, scale_percent: i32) -> Self {
        let preset = registry.resolve(theme_name);
        Self::from_preset(preset, scale_percent)
    }

    /// Parses and validates a custom TOML theme document into a [`ThemePaletteRuntime`].
    pub fn from_toml(fallback_name: &str, toml_text: &str, scale_percent: i32) -> MhsResult<Self> {
        let preset = parse_custom_theme_toml(fallback_name, toml_text)?;
        Ok(Self::from_preset(preset, scale_percent))
    }

    /// Returns the underlying [`ThemePreset`].
    pub fn preset(&self) -> &ThemePreset {
        &self.preset
    }

    /// Returns the active theme name.
    pub fn theme_name(&self) -> &str {
        &self.preset.name
    }

    /// Returns `true` when the active preset is dark (`background_main` luminance `< 0.5`).
    pub fn is_dark(&self) -> bool {
        self.is_dark
    }

    /// Returns the clamped UI scale percentage in `90..=200`.
    pub fn scale_percent(&self) -> i32 {
        self.scale_percent
    }

    /// Returns the UI scale multiplier (`scale_percent as f32 / 100.0`, in `0.90..=2.00`).
    pub fn scale_factor(&self) -> f32 {
        self.scale_percent as f32 / 100.0
    }

    /// Updates the UI scale percentage, clamped to `90..=200`.
    pub fn set_scale_percent(&mut self, scale_percent: i32) {
        self.scale_percent = clamp_scale_percent(scale_percent);
    }

    /// Scales a DIP value by the active UI scale factor.
    pub fn scaled_dip(&self, dip: f32) -> f32 {
        dip * self.scale_factor()
    }

    /// Returns the raw [`RgbColor`] for `token`.
    #[inline]
    pub fn rgb(&self, token: ColorToken) -> RgbColor {
        self.rgbs[token.index()]
    }

    /// Returns the pre-computed Direct2D `D2D1_COLOR_F` for `token`.
    #[inline]
    pub fn color(&self, token: ColorToken) -> D2D1_COLOR_F {
        self.d2d_colors[token.index()]
    }

    /// Returns the pre-computed Win32 `COLORREF` (`0x00BBGGRR`) for `token`.
    #[inline]
    pub fn colorref(&self, token: ColorToken) -> u32 {
        self.colorrefs[token.index()]
    }

    /// Returns the packed `0xRRGGBBAA` key for `BrushCache`.
    #[inline]
    pub fn rgba_u32(&self, token: ColorToken) -> u32 {
        self.rgba_u32s[token.index()]
    }

    /// Returns the exact v1.2.4 three-stop vertical gradient for a ribbon icon, or the
    /// disabled flat tone when `enabled == false`.
    pub fn ribbon_icon_gradient(&self, kind: RibbonIconKind, enabled: bool) -> RibbonIconGradient {
        let dark = self.is_dark;
        if !enabled {
            let dim = if dark {
                RgbColor::new(124, 129, 139)
            } else {
                RgbColor::new(156, 163, 175)
            }
            .to_f32_rgba();
            return RibbonIconGradient {
                top: dim,
                mid: dim,
                bot: dim,
            };
        }

        let (top, mid, bot) = match kind {
            RibbonIconKind::AddUrl => {
                if dark {
                    (
                        RgbColor::new(124, 232, 190),
                        RgbColor::new(94, 224, 200),
                        RgbColor::new(96, 196, 228),
                    )
                } else {
                    (
                        RgbColor::new(16, 185, 129),
                        RgbColor::new(20, 184, 166),
                        RgbColor::new(14, 165, 233),
                    )
                }
            }
            RibbonIconKind::Resume => {
                if dark {
                    (
                        RgbColor::new(110, 231, 183),
                        RgbColor::new(56, 189, 248),
                        RgbColor::new(52, 211, 153),
                    )
                } else {
                    (
                        RgbColor::new(16, 185, 129),
                        RgbColor::new(14, 165, 233),
                        RgbColor::new(5, 150, 105),
                    )
                }
            }
            RibbonIconKind::Stop => {
                if dark {
                    (
                        RgbColor::new(251, 113, 133),
                        RgbColor::new(244, 114, 182),
                        RgbColor::new(251, 191, 36),
                    )
                } else {
                    (
                        RgbColor::new(225, 29, 72),
                        RgbColor::new(219, 39, 119),
                        RgbColor::new(217, 119, 6),
                    )
                }
            }
            RibbonIconKind::StopAll => {
                if dark {
                    (
                        RgbColor::new(251, 113, 133),
                        RgbColor::new(249, 115, 22),
                        RgbColor::new(251, 191, 36),
                    )
                } else {
                    (
                        RgbColor::new(225, 29, 72),
                        RgbColor::new(234, 88, 12),
                        RgbColor::new(202, 138, 4),
                    )
                }
            }
            RibbonIconKind::Delete => {
                if dark {
                    (
                        RgbColor::new(244, 63, 94),
                        RgbColor::new(217, 70, 239),
                        RgbColor::new(139, 92, 246),
                    )
                } else {
                    (
                        RgbColor::new(225, 29, 72),
                        RgbColor::new(168, 85, 247),
                        RgbColor::new(99, 102, 241),
                    )
                }
            }
            RibbonIconKind::DeleteCompleted => {
                if dark {
                    (
                        RgbColor::new(236, 72, 153),
                        RgbColor::new(168, 85, 247),
                        RgbColor::new(129, 140, 248),
                    )
                } else {
                    (
                        RgbColor::new(219, 39, 119),
                        RgbColor::new(147, 51, 234),
                        RgbColor::new(79, 70, 229),
                    )
                }
            }
            RibbonIconKind::Options => {
                if dark {
                    (
                        RgbColor::new(192, 132, 252),
                        RgbColor::new(167, 139, 250),
                        RgbColor::new(129, 140, 248),
                    )
                } else {
                    (
                        RgbColor::new(147, 51, 234),
                        RgbColor::new(124, 58, 237),
                        RgbColor::new(79, 70, 229),
                    )
                }
            }
            RibbonIconKind::Scheduler => {
                if dark {
                    (
                        RgbColor::new(236, 72, 153),
                        RgbColor::new(168, 85, 247),
                        RgbColor::new(245, 180, 96),
                    )
                } else {
                    (
                        RgbColor::new(219, 39, 119),
                        RgbColor::new(139, 92, 246),
                        RgbColor::new(217, 119, 6),
                    )
                }
            }
            RibbonIconKind::StartQueue => {
                if dark {
                    (
                        RgbColor::new(96, 165, 250),
                        RgbColor::new(94, 234, 212),
                        RgbColor::new(110, 231, 183),
                    )
                } else {
                    (
                        RgbColor::new(37, 99, 235),
                        RgbColor::new(13, 148, 136),
                        RgbColor::new(16, 185, 129),
                    )
                }
            }
            RibbonIconKind::StopQueue => {
                if dark {
                    (
                        RgbColor::new(129, 140, 248),
                        RgbColor::new(192, 132, 252),
                        RgbColor::new(244, 114, 182),
                    )
                } else {
                    (
                        RgbColor::new(79, 70, 229),
                        RgbColor::new(147, 51, 234),
                        RgbColor::new(219, 39, 119),
                    )
                }
            }
            RibbonIconKind::TellAFriend => {
                if dark {
                    (
                        RgbColor::new(167, 139, 250),
                        RgbColor::new(129, 140, 248),
                        RgbColor::new(147, 175, 250),
                    )
                } else {
                    (
                        RgbColor::new(124, 58, 237),
                        RgbColor::new(79, 70, 229),
                        RgbColor::new(59, 130, 246),
                    )
                }
            }
        };

        RibbonIconGradient {
            top: top.to_f32_rgba(),
            mid: mid.to_f32_rgba(),
            bot: bot.to_f32_rgba(),
        }
    }
}

#[inline]
const fn pick_dl(is_dark: bool, dark: RgbColor, light: RgbColor) -> RgbColor {
    if is_dark { dark } else { light }
}

#[inline]
fn clamp_scale_percent(scale_percent: i32) -> i32 {
    scale_percent.clamp(MIN_UI_SCALE_PERCENT, MAX_UI_SCALE_PERCENT)
}

fn derive_token_rgbs(preset: &ThemePreset, is_dark: bool) -> [RgbColor; ColorToken::COUNT] {
    let border = blend_rgb(
        preset.background_card,
        preset.text_secondary,
        if is_dark { 0.22 } else { 0.35 },
    );
    let border_inactive = blend_rgb(border, preset.background_main, 0.35);

    let title_bg = pick_dl(
        is_dark,
        RgbColor::new(0x16, 0x18, 0x1E),
        RgbColor::new(0xF0, 0xF4, 0xF9),
    );
    let title_div = pick_dl(
        is_dark,
        RgbColor::new(0x24, 0x28, 0x32),
        RgbColor::new(0xD6, 0xDE, 0xEA),
    );
    let title_text = pick_dl(
        is_dark,
        RgbColor::new(0xE8, 0xEC, 0xF4),
        RgbColor::new(0x1E, 0x29, 0x3B),
    );
    let title_muted = pick_dl(
        is_dark,
        RgbColor::new(0x5F, 0x68, 0x78),
        RgbColor::new(0xA5, 0xAF, 0xBE),
    );
    let bg_min_arrow = pick_dl(
        is_dark,
        RgbColor::new(0x7D, 0xB9, 0xFC),
        RgbColor::new(0x25, 0x63, 0xEB),
    );
    let bg_min_arrow_hot = pick_dl(
        is_dark,
        RgbColor::new(0x60, 0xA5, 0xFA),
        RgbColor::new(0x1D, 0x4E, 0xD8),
    );
    let bg_min_hover = pick_dl(
        is_dark,
        RgbColor::new(0x24, 0x30, 0x46),
        RgbColor::new(0xDC, 0xE8, 0xF6),
    );
    let bg_min_pressed = pick_dl(
        is_dark,
        RgbColor::new(0x2C, 0x3E, 0x5C),
        RgbColor::new(0xC4, 0xD6, 0xEE),
    );
    let caption_hover = pick_dl(
        is_dark,
        RgbColor::new(0x23, 0x27, 0x31),
        RgbColor::new(0xE4, 0xEA, 0xF2),
    );
    let caption_pressed = pick_dl(
        is_dark,
        RgbColor::new(0x2E, 0x34, 0x42),
        RgbColor::new(0xD0, 0xDA, 0xE2),
    );

    let mut out = [preset.background_main; ColorToken::COUNT];
    out[ColorToken::BackgroundMain.index()] = preset.background_main;
    out[ColorToken::BackgroundCard.index()] = preset.background_card;
    out[ColorToken::BackgroundSidebar.index()] = preset.background_sidebar;
    out[ColorToken::AccentPrimary.index()] = preset.accent_primary;
    out[ColorToken::TextPrimary.index()] = preset.text_primary;
    out[ColorToken::TextSecondary.index()] = preset.text_secondary;
    out[ColorToken::GridAlternate.index()] = preset.grid_alternate;
    out[ColorToken::Border.index()] = border;
    out[ColorToken::BorderInactive.index()] = border_inactive;
    out[ColorToken::CaptionBackground.index()] = title_bg;
    out[ColorToken::CaptionDivider.index()] = title_div;
    out[ColorToken::CaptionText.index()] = title_text;
    out[ColorToken::CaptionMutedText.index()] = title_muted;
    out[ColorToken::CaptionButtonHover.index()] = caption_hover;
    out[ColorToken::CaptionButtonPressed.index()] = caption_pressed;
    out[ColorToken::CaptionBgMinimizeHover.index()] = bg_min_hover;
    out[ColorToken::CaptionBgMinimizePressed.index()] = bg_min_pressed;
    out[ColorToken::CaptionBgMinimizeArrow.index()] = bg_min_arrow;
    out[ColorToken::CloseHover.index()] = RgbColor::new(196, 43, 28);
    out[ColorToken::ClosePressed.index()] = RgbColor::new(168, 34, 24);
    out[ColorToken::CloseTextHot.index()] = RgbColor::new(255, 255, 255);
    out[ColorToken::AccentCyan.index()] = RgbColor::new(56, 189, 248);
    out[ColorToken::AccentGreen.index()] = RgbColor::new(16, 185, 129);
    out[ColorToken::AccentAmber.index()] = RgbColor::new(245, 158, 11);
    out[ColorToken::AccentRed.index()] = RgbColor::new(239, 68, 68);

    // Title bar
    out[ColorToken::TitleBarBackground.index()] = title_bg;
    out[ColorToken::TitleBarDivider.index()] = title_div;
    out[ColorToken::TitleBarText.index()] = title_text;
    out[ColorToken::TitleBarMuted.index()] = title_muted;
    out[ColorToken::CaptionBgMinimizeArrowHot.index()] = bg_min_arrow_hot;

    // Menu bar & dropdown popups
    out[ColorToken::MenuBarBackground.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x1B, 0x1D, 0x23),
        RgbColor::new(0xF4, 0xF6, 0xFA),
    );
    out[ColorToken::MenuBarBorder.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x3E, 0x42, 0x4C),
        RgbColor::new(0xD0, 0xD7, 0xE2),
    );
    out[ColorToken::MenuBarText.index()] = pick_dl(
        is_dark,
        RgbColor::new(0xEE, 0xF2, 0xF8),
        RgbColor::new(0x14, 0x1A, 0x24),
    );
    out[ColorToken::DropdownSurface.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x18, 0x1A, 0x24),
        RgbColor::new(0xFF, 0xFF, 0xFF),
    );
    out[ColorToken::DropdownBorder.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x2C, 0x30, 0x44),
        RgbColor::new(0xC3, 0xCB, 0xD6),
    );
    out[ColorToken::DropdownItemHover.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x23, 0x27, 0x38),
        RgbColor::new(0xE4, 0xE8, 0xFC),
    );
    out[ColorToken::DropdownItemHoverBorder.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x5C, 0x62, 0x8A),
        RgbColor::new(0x7C, 0x5C, 0xFF),
    );
    out[ColorToken::DropdownText.index()] = pick_dl(
        is_dark,
        RgbColor::new(0xDA, 0xDE, 0xEC),
        RgbColor::new(0x18, 0x1E, 0x26),
    );
    out[ColorToken::DropdownDisabledText.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x6C, 0x72, 0x80),
        RgbColor::new(0x94, 0xA3, 0xB8),
    );
    out[ColorToken::DropdownSeparator.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x26, 0x2A, 0x3A),
        RgbColor::new(0xD2, 0xD8, 0xE0),
    );

    // Ribbon
    out[ColorToken::RibbonBackground.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x2B, 0x2D, 0x33),
        RgbColor::new(0xF1, 0xF5, 0xF9),
    );
    out[ColorToken::RibbonBottomDivider.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x3E, 0x42, 0x4C),
        RgbColor::new(0xCB, 0xD5, 0xE1),
    );
    out[ColorToken::RibbonButtonHoverFill.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x34, 0x38, 0x41),
        RgbColor::new(0xE4, 0xEB, 0xF7),
    );
    out[ColorToken::RibbonButtonPressedFill.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x38, 0x3C, 0x46),
        RgbColor::new(0xDB, 0xE4, 0xF3),
    );
    out[ColorToken::RibbonButtonHoverBorder.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x4E, 0x54, 0x62),
        RgbColor::new(0xBA, 0xC6, 0xDA),
    );
    out[ColorToken::RibbonLabelText.index()] = pick_dl(
        is_dark,
        RgbColor::new(0xF2, 0xF4, 0xF8),
        RgbColor::new(0x0F, 0x17, 0x2A),
    );
    out[ColorToken::RibbonDisabledText.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x91, 0x96, 0xA0),
        RgbColor::new(0x94, 0xA3, 0xB8),
    );
    out[ColorToken::RibbonChevron.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x96, 0x9C, 0xA8),
        RgbColor::new(0x47, 0x55, 0x69),
    );
    out[ColorToken::RibbonChevronHot.index()] = pick_dl(
        is_dark,
        RgbColor::new(0xEC, 0xF0, 0xF8),
        RgbColor::new(0x47, 0x55, 0x69),
    );

    // Sidebar & Storage Card
    out[ColorToken::SidebarDivider.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x23, 0x27, 0x30),
        RgbColor::new(0xCE, 0xD6, 0xE0),
    );
    out[ColorToken::SidebarHeadingText.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x68, 0x70, 0x83),
        RgbColor::new(0x64, 0x74, 0x8B),
    );
    out[ColorToken::StorageCardOuterBg.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x12, 0x14, 0x18),
        RgbColor::new(0xF1, 0xF5, 0xF9),
    );
    out[ColorToken::StorageCardFill.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x0C, 0x0E, 0x12),
        RgbColor::new(0xFF, 0xFF, 0xFF),
    );
    out[ColorToken::StorageCardBorder.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x22, 0x26, 0x30),
        RgbColor::new(0xCB, 0xD5, 0xE1),
    );
    out[ColorToken::StorageCapBadgeFill.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x17, 0x1B, 0x24),
        RgbColor::new(0xF1, 0xF5, 0xF9),
    );
    out[ColorToken::StorageCapBadgeText.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x9A, 0xA3, 0xB8),
        RgbColor::new(0x47, 0x55, 0x69),
    );
    out[ColorToken::StorageTrackBg.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x1E, 0x24, 0x30),
        RgbColor::new(0xDC, 0xE2, 0xEC),
    );
    out[ColorToken::StorageBarFill.index()] = RgbColor::new(0x18, 0x77, 0xF2);
    out[ColorToken::StorageSpeedLink.index()] = RgbColor::new(0x25, 0x84, 0xFF);
    out[ColorToken::StorageFreeText.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x7C, 0x85, 0x98),
        RgbColor::new(0x64, 0x74, 0x8B),
    );

    // Workspace Header & Pills
    out[ColorToken::HeaderBadgeFill.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x22, 0x26, 0x30),
        RgbColor::new(0xE2, 0xE8, 0xF0),
    );
    out[ColorToken::HeaderBadgeBorder.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x2E, 0x34, 0x42),
        RgbColor::new(0xCB, 0xD5, 0xE1),
    );
    out[ColorToken::HeaderBadgeText.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x9A, 0xA3, 0xB5),
        RgbColor::new(0x47, 0x55, 0x69),
    );
    out[ColorToken::HeaderPillFill.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x21, 0x25, 0x2E),
        RgbColor::new(0xFF, 0xFF, 0xFF),
    );
    out[ColorToken::HeaderPillHover.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x2A, 0x30, 0x3C),
        RgbColor::new(0xE2, 0xE8, 0xF0),
    );
    out[ColorToken::HeaderPillPressed.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x1A, 0x1E, 0x26),
        RgbColor::new(0xCB, 0xD5, 0xE1),
    );
    out[ColorToken::HeaderPillBorder.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x30, 0x36, 0x44),
        RgbColor::new(0xC4, 0xCE, 0xDC),
    );
    out[ColorToken::HeaderPillHoverBorder.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x40, 0x49, 0x5C),
        RgbColor::new(0x94, 0xA3, 0xB8),
    );
    out[ColorToken::HeaderPillText.index()] = pick_dl(
        is_dark,
        RgbColor::new(0xE5, 0xEA, 0xF3),
        RgbColor::new(0x0F, 0x17, 0x2A),
    );
    out[ColorToken::HeaderPrimaryPillFill.index()] = RgbColor::new(0x0D, 0x74, 0xE7);
    out[ColorToken::HeaderPrimaryPillHover.index()] = RgbColor::new(0x18, 0x82, 0xF8);
    out[ColorToken::HeaderPrimaryPillPressed.index()] = RgbColor::new(0x0A, 0x60, 0xC4);
    out[ColorToken::HeaderPrimaryPillBorder.index()] = RgbColor::new(0x25, 0x8A, 0xFA);

    // Grid
    out[ColorToken::GridHeaderBackground.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x18, 0x1B, 0x21),
        RgbColor::new(0xEE, 0xF2, 0xF7),
    );
    out[ColorToken::GridHeaderBorder.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x24, 0x28, 0x32),
        RgbColor::new(0xCE, 0xD6, 0xE0),
    );
    out[ColorToken::GridHeaderText.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x7C, 0x85, 0x99),
        RgbColor::new(0x47, 0x55, 0x69),
    );
    out[ColorToken::GridHeaderSortedText.index()] = pick_dl(
        is_dark,
        RgbColor::new(0xE2, 0xE8, 0xF4),
        RgbColor::new(0x47, 0x55, 0x69),
    );
    out[ColorToken::GridRowSelectedFill.index()] = if is_dark {
        blend_rgb(preset.background_main, preset.accent_primary, 0.22)
    } else {
        RgbColor::new(0xDB, 0xEA, 0xFE)
    };
    out[ColorToken::GridRowSelectedBorder.index()] = if is_dark {
        blend_rgb(border, preset.accent_primary, 0.45)
    } else {
        RgbColor::new(0x93, 0xC5, 0xFD)
    };
    out[ColorToken::GridVerticalDivider.index()] = blend_rgb(preset.background_main, border, 0.65);
    out[ColorToken::GridProgressTrack.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x23, 0x28, 0x32),
        RgbColor::new(0xDC, 0xE2, 0xEC),
    );
    out[ColorToken::GridProgressActive.index()] = RgbColor::new(0x0D, 0x74, 0xE7);
    out[ColorToken::StatusDownloading.index()] = RgbColor::new(0x3B, 0x82, 0xF6);
    out[ColorToken::StatusQueued.index()] = RgbColor::new(0xA7, 0x8B, 0xFA);

    // Footer 4 Pills
    out[ColorToken::FooterBackground.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x12, 0x14, 0x18),
        RgbColor::new(0xF1, 0xF5, 0xF9),
    );
    out[ColorToken::FooterTopBorder.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x23, 0x27, 0x30),
        RgbColor::new(0xCE, 0xD6, 0xE0),
    );
    out[ColorToken::FooterPillNeutralFill.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x18, 0x1B, 0x22),
        RgbColor::new(0xFF, 0xFF, 0xFF),
    );
    out[ColorToken::FooterPillNeutralBorder.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x26, 0x2B, 0x36),
        RgbColor::new(0xCB, 0xD5, 0xE1),
    );
    out[ColorToken::FooterPillNeutralText.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x9A, 0xA3, 0xB5),
        RgbColor::new(0x47, 0x55, 0x69),
    );
    out[ColorToken::FooterPillGreenFill.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x10, 0x23, 0x1D),
        RgbColor::new(0xDC, 0xFC, 0xE7),
    );
    out[ColorToken::FooterPillGreenBorder.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x1B, 0x43, 0x35),
        RgbColor::new(0x86, 0xEF, 0xAC),
    );
    out[ColorToken::FooterPillGreenText.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x10, 0xB9, 0x81),
        RgbColor::new(0x15, 0x80, 0x3D),
    );
    out[ColorToken::FooterPillBlueFill.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x11, 0x1E, 0x33),
        RgbColor::new(0xDB, 0xEA, 0xFE),
    );
    out[ColorToken::FooterPillBlueBorder.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x1D, 0x38, 0x61),
        RgbColor::new(0x93, 0xC5, 0xFD),
    );
    out[ColorToken::FooterPillBlueText.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x3B, 0x82, 0xF6),
        RgbColor::new(0x1D, 0x4E, 0xD8),
    );

    // Options / Tabs / Buttons
    out[ColorToken::SuccessButtonFill.index()] = RgbColor::new(0x10, 0xB9, 0x81);
    out[ColorToken::SuccessButtonHover.index()] = RgbColor::new(0x1A, 0xC9, 0x8F);
    out[ColorToken::SuccessButtonPressed.index()] = RgbColor::new(0x0D, 0xA2, 0x71);
    out[ColorToken::ButtonBorder.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x34, 0x3A, 0x52),
        RgbColor::new(0xCB, 0xD5, 0xE1),
    );
    out[ColorToken::TabStripCanvas.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x12, 0x13, 0x19),
        RgbColor::new(0xF5, 0xF8, 0xFC),
    );
    out[ColorToken::TabPageSurface.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x16, 0x18, 0x21),
        RgbColor::new(0xFF, 0xFF, 0xFF),
    );
    out[ColorToken::TabFrameBorder.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x26, 0x2A, 0x3B),
        RgbColor::new(0xCB, 0xD5, 0xE1),
    );
    out[ColorToken::TabActiveFill.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x1F, 0x22, 0x31),
        RgbColor::new(0xFF, 0xFF, 0xFF),
    );
    out[ColorToken::TabActiveBorder.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x34, 0x39, 0x52),
        RgbColor::new(0xCB, 0xD5, 0xE1),
    );
    out[ColorToken::TabHoverFill.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x19, 0x1B, 0x26),
        RgbColor::new(0xE8, 0xEE, 0xF8),
    );
    out[ColorToken::TabActiveUnderline.index()] = RgbColor::new(0x7C, 0x5C, 0xFF);
    out[ColorToken::TabInactiveText.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x94, 0x9B, 0xB2),
        RgbColor::new(0x5F, 0x6C, 0x7E),
    );
    out[ColorToken::SectionDivider.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x3E, 0x4A, 0x60),
        RgbColor::new(0xB9, 0xC2, 0xD0),
    );
    out[ColorToken::CheckboxCheckedFill.index()] = RgbColor::new(0x25, 0x63, 0xEB);
    out[ColorToken::ComboArrowBg.index()] = pick_dl(
        is_dark,
        RgbColor::new(0xF1, 0xF5, 0xF9),
        RgbColor::new(0xE2, 0xE8, 0xF0),
    );
    out[ColorToken::ComboArrowFg.index()] = RgbColor::new(0x0F, 0x17, 0x2A);
    out[ColorToken::CheckboxUncheckedFill.index()] = pick_dl(
        is_dark,
        RgbColor::new(0xF1, 0xF5, 0xF9),
        RgbColor::new(0xFF, 0xFF, 0xFF),
    );
    out[ColorToken::CheckboxUncheckedBorder.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x64, 0x74, 0x8B),
        RgbColor::new(0x94, 0xA3, 0xB8),
    );
    out[ColorToken::CheckboxListUncheckedFill.index()] = preset.background_card;
    out[ColorToken::CheckboxListUncheckedBorder.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x94, 0x9B, 0xB2),
        RgbColor::new(0x64, 0x74, 0x8B),
    );

    // Progress Dialog & Dynamic Segmentation Map
    out[ColorToken::ProgressBarTrack.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x18, 0x1B, 0x26),
        RgbColor::new(0xE2, 0xE8, 0xF0),
    );
    out[ColorToken::ProgressBarBorder.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x2A, 0x30, 0x44),
        RgbColor::new(0xCB, 0xD5, 0xE1),
    );
    out[ColorToken::ProgressBarGradStart.index()] = RgbColor::new(0x38, 0xBD, 0xF8);
    out[ColorToken::ProgressBarGradEnd.index()] = RgbColor::new(0x8B, 0x5C, 0xF6);
    out[ColorToken::SegmentMapFill.index()] = RgbColor::new(0x7C, 0x5C, 0xFF);
    out[ColorToken::SegmentMapMarker.index()] = RgbColor::new(0x38, 0xBD, 0xF8);
    out[ColorToken::ProgressBarLabelText.index()] = pick_dl(
        is_dark,
        RgbColor::new(0xFF, 0xFF, 0xFF),
        RgbColor::new(0x0F, 0x17, 0x2A),
    );
    out[ColorToken::ScrollbarThumb.index()] = pick_dl(
        is_dark,
        RgbColor::new(0x4A, 0x52, 0x64),
        RgbColor::new(0x94, 0xA3, 0xB8),
    );

    out
}

/// Linear RGB channel blend matching `ShihabThemePalette.BlendThemeColor`.
pub fn blend_rgb(a: RgbColor, b: RgbColor, weight_b: f64) -> RgbColor {
    let w = weight_b.clamp(0.0, 1.0);
    let inv = 1.0 - w;
    let r = (f64::from(a.r) * inv + f64::from(b.r) * w).round();
    let g = (f64::from(a.g) * inv + f64::from(b.g) * w).round();
    let bl = (f64::from(a.b) * inv + f64::from(b.b) * w).round();
    RgbColor::new(
        r.clamp(0.0, 255.0) as u8,
        g.clamp(0.0, 255.0) as u8,
        bl.clamp(0.0, 255.0) as u8,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_clamps_to_80_through_200_percent() {
        let base = ThemeRegistry::default().resolve("Obsidian Dark");
        assert_eq!(MIN_UI_SCALE_PERCENT, 80);
        assert_eq!(MAX_UI_SCALE_PERCENT, 200);
        assert_eq!(
            ThemePaletteRuntime::from_preset(base.clone(), 50).scale_percent(),
            80
        );
        assert_eq!(
            ThemePaletteRuntime::from_preset(base.clone(), 80).scale_percent(),
            80
        );
        assert_eq!(
            ThemePaletteRuntime::from_preset(base.clone(), 125).scale_percent(),
            125
        );
        assert_eq!(
            ThemePaletteRuntime::from_preset(base, 250).scale_percent(),
            200
        );
    }

    #[test]
    fn reload_custom_themes_discovers_new_toml_dynamically() {
        let tmp = std::env::temp_dir().join(format!(
            "mhs_theme_reload_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let themes_dir = tmp.join("themes");
        std::fs::create_dir_all(&themes_dir).expect("create temp themes dir");

        let mut reg = ThemeRegistry::new(Some(&tmp));
        assert!(
            !reg.list_available_theme_names()
                .iter()
                .any(|n| n == "NeonCustom")
        );

        std::fs::write(
            themes_dir.join("NeonCustom.toml"),
            "name = \"NeonCustom\"\nbg_main = \"#10141C\"\nbg_card = \"#181F2C\"\nbg_sidebar = \"#0C1018\"\naccent = \"#38BDF8\"\ntext_primary = \"#F8FAFC\"\ntext_secondary = \"#94A3B8\"\ngrid_alt = \"#141A26\"\n",
        )
        .expect("write custom theme toml");

        let reloaded = reg.reload_custom_themes(&themes_dir);
        assert!(reloaded.iter().any(|n| n == "NeonCustom"));
        let resolved = reg.resolve("NeonCustom");
        assert_eq!(resolved.name, "NeonCustom");

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
