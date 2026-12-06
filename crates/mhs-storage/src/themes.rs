use std::io::Read;
use std::path::{Path, PathBuf};

use mhs_core::error::{MhsError, MhsResult};
use mhs_core::path_safety::{resolve_path_strictly_under_root, sanitize_file_name};
use mhs_core::serde_compat::strip_utf8_bom;
use mhs_win32::fs_ops::{has_reparse_point_in_path, open_pinned_read_only_no_inherit};

use crate::vault::map_win32;

/// Maximum allowed custom theme TOML size (256 KiB).
pub const MAX_THEME_TOML_BYTES: usize = 256 * 1024;

/// Minimum WCAG AA normal-text contrast ratio required for `text_primary` over `background_main`.
pub const MIN_PRIMARY_CONTRAST_RATIO: f64 = 4.5;

/// Minimum WCAG contrast ratio required for `text_secondary` over `background_card`.
pub const MIN_SECONDARY_CONTRAST_RATIO: f64 = 3.0;

const BUILT_IN_THEME_NAMES: [&str; 10] = [
    "Obsidian Dark",
    "Midnight Nord",
    "Emerald Matrix",
    "Solarized Dark",
    "Classic Light",
    "Luna XP",
    "Aero Glass",
    "Adwaita",
    "Breeze",
    "High Contrast",
];

/// sRGB 24-bit color used by [`ThemePreset`] and downstream Win32/Direct2D theme consumers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RgbColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl RgbColor {
    /// Creates an [`RgbColor`] from 8-bit RGB channels.
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// Parses `#RRGGBB` or `RRGGBB` hex strings.
    pub fn from_hex(hex: &str) -> MhsResult<Self> {
        let s = hex.trim().strip_prefix('#').unwrap_or(hex.trim());
        if s.len() != 6 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(MhsError::Internal(format!("invalid hex color: {hex:?}")));
        }
        let r = u8::from_str_radix(&s[0..2], 16)
            .map_err(|e| MhsError::Internal(format!("invalid hex red channel: {e}")))?;
        let g = u8::from_str_radix(&s[2..4], 16)
            .map_err(|e| MhsError::Internal(format!("invalid hex green channel: {e}")))?;
        let b = u8::from_str_radix(&s[4..6], 16)
            .map_err(|e| MhsError::Internal(format!("invalid hex blue channel: {e}")))?;
        Ok(Self { r, g, b })
    }

    /// Formats the color as `#RRGGBB`.
    pub fn to_hex(self) -> String {
        format!("#{:02X}{:02X}{:02X}", self.r, self.g, self.b)
    }

    /// Converts to normalized `[r, g, b, 1.0]` floats for Direct2D `D2D1_COLOR_F`.
    pub fn to_f32_rgba(self) -> [f32; 4] {
        [
            f32::from(self.r) / 255.0,
            f32::from(self.g) / 255.0,
            f32::from(self.b) / 255.0,
            1.0,
        ]
    }

    /// Converts to Win32 `COLORREF` (`0x00BBGGRR`).
    pub const fn to_colorref(self) -> u32 {
        ((self.b as u32) << 16) | ((self.g as u32) << 8) | (self.r as u32)
    }

    /// Computes WCAG 2.x relative luminance in `[0.0, 1.0]`.
    pub fn relative_luminance(self) -> f64 {
        let r = linearize_channel(f64::from(self.r) / 255.0);
        let g = linearize_channel(f64::from(self.g) / 255.0);
        let b = linearize_channel(f64::from(self.b) / 255.0);
        0.2126 * r + 0.7152 * g + 0.0722 * b
    }

    /// Computes WCAG contrast ratio in `[1.0, 21.0]`.
    pub fn contrast_ratio(self, other: Self) -> f64 {
        let l1 = self.relative_luminance();
        let l2 = other.relative_luminance();
        let (lighter, darker) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (lighter + 0.05) / (darker + 0.05)
    }
}

fn linearize_channel(v: f64) -> f64 {
    if v <= 0.03928 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

/// Complete 7-slot color palette matching `ShihabCustomThemePreset` in `ShihabThemeManager.cs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemePreset {
    pub name: String,
    pub background_main: RgbColor,
    pub background_card: RgbColor,
    pub background_sidebar: RgbColor,
    pub accent_primary: RgbColor,
    pub text_primary: RgbColor,
    pub text_secondary: RgbColor,
    pub grid_alternate: RgbColor,
}

impl ThemePreset {
    /// Returns `true` when `background_main` relative luminance is `< 0.5`.
    pub fn is_dark(&self) -> bool {
        self.background_main.relative_luminance() < 0.5
    }
}

/// Validates WCAG contrast invariants (`>= 4.5:1` primary text vs main bg, `>= 3.0:1` secondary text vs card bg).
pub fn validate_wcag_contrast(preset: &ThemePreset) -> MhsResult<()> {
    let primary_ratio = preset.text_primary.contrast_ratio(preset.background_main);
    if primary_ratio < MIN_PRIMARY_CONTRAST_RATIO {
        return Err(MhsError::Internal(format!(
            "theme {:?} rejected: primary text contrast {primary_ratio:.2}:1 < {MIN_PRIMARY_CONTRAST_RATIO}:1",
            preset.name
        )));
    }
    let secondary_ratio = preset.text_secondary.contrast_ratio(preset.background_card);
    if secondary_ratio < MIN_SECONDARY_CONTRAST_RATIO {
        return Err(MhsError::Internal(format!(
            "theme {:?} rejected: secondary text contrast {secondary_ratio:.2}:1 < {MIN_SECONDARY_CONTRAST_RATIO}:1",
            preset.name
        )));
    }
    Ok(())
}

/// Registry of all 10 built-in `v1.2.4` themes plus `<baseDir>\themes\*.toml` custom themes.
#[derive(Debug, Clone, Default)]
pub struct ThemeRegistry {
    base_dir: Option<PathBuf>,
}

impl ThemeRegistry {
    /// Creates a theme registry optionally backed by `<base_dir>\themes\*.toml`.
    pub fn new(base_dir: Option<&Path>) -> Self {
        Self {
            base_dir: base_dir.map(Path::to_path_buf),
        }
    }

    /// Returns the 10 built-in theme names in canonical `v1.2.4` order.
    pub fn built_in_names() -> &'static [&'static str] {
        &BUILT_IN_THEME_NAMES
    }

    /// Returns all 10 built-in theme presets with exact `ShihabThemeManager.cs` RGB values.
    pub fn built_in_presets() -> Vec<ThemePreset> {
        BUILT_IN_THEME_NAMES
            .iter()
            .map(|name| built_in_preset(name))
            .collect()
    }

    /// Lists all 10 built-in theme names followed by discovered custom `*.toml` stems under `<baseDir>\themes`.
    pub fn list_available_theme_names(&self) -> Vec<String> {
        let mut names: Vec<String> = BUILT_IN_THEME_NAMES
            .iter()
            .map(|s| (*s).to_string())
            .collect();

        let Some(ref base) = self.base_dir else {
            return names;
        };
        let themes_dir = base.join("themes");
        if !themes_dir.is_dir() || has_reparse_point_in_path(&themes_dir) {
            return names;
        }
        let Ok(entries) = std::fs::read_dir(&themes_dir) else {
            return names;
        };

        let mut custom_stems = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if has_reparse_point_in_path(&path) {
                continue;
            }
            if path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("toml"))
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            {
                let trimmed = stem.trim();
                if !trimmed.is_empty() {
                    custom_stems.push(trimmed.to_string());
                }
            }
        }
        custom_stems.sort_by_key(|s| s.to_ascii_lowercase());
        for stem in custom_stems {
            if !names.iter().any(|n| n.eq_ignore_ascii_case(&stem)) {
                names.push(stem);
            }
        }
        names
    }

    /// Strictly loads and validates `<baseDir>\themes\<name>.toml`, enforcing root confinement,
    /// reparse-point refusal, 256 KiB size cap, valid hex parsing, and WCAG contrast thresholds.
    pub fn load_custom_theme(&self, name: &str) -> MhsResult<ThemePreset> {
        let base = self
            .base_dir
            .as_ref()
            .ok_or_else(|| MhsError::NotFound("no theme base directory configured".into()))?;

        let trimmed = name.trim();
        if trimmed.is_empty()
            || trimmed.contains('\\')
            || trimmed.contains('/')
            || trimmed.contains("..")
            || trimmed.contains('\0')
        {
            return Err(MhsError::PathUnsafe(format!(
                "invalid custom theme name: {name:?}"
            )));
        }

        let safe_stem = sanitize_file_name(trimmed);
        if safe_stem.is_empty() || safe_stem != trimmed {
            return Err(MhsError::PathUnsafe(format!(
                "unsafe custom theme stem: {name:?}"
            )));
        }

        let themes_dir = base.join("themes");
        if !themes_dir.is_dir() {
            return Err(MhsError::NotFound(format!(
                "themes directory does not exist: {}",
                themes_dir.display()
            )));
        }
        if has_reparse_point_in_path(&themes_dir) {
            return Err(MhsError::PathUnsafe(format!(
                "refusing NTFS reparse point in themes directory: {}",
                themes_dir.display()
            )));
        }

        let candidate_path =
            resolve_path_strictly_under_root(&themes_dir, &format!("{safe_stem}.toml"))?;
        if has_reparse_point_in_path(&candidate_path) {
            return Err(MhsError::PathUnsafe(format!(
                "refusing NTFS reparse point on theme file: {}",
                candidate_path.display()
            )));
        }

        let file = open_pinned_read_only_no_inherit(&candidate_path).map_err(map_win32)?;
        let meta_len = file.metadata()?.len();
        if meta_len > MAX_THEME_TOML_BYTES as u64 {
            return Err(MhsError::PathUnsafe(format!(
                "theme file exceeds {MAX_THEME_TOML_BYTES} byte limit"
            )));
        }

        let mut bytes = Vec::with_capacity((meta_len as usize).min(MAX_THEME_TOML_BYTES));
        file.take((MAX_THEME_TOML_BYTES as u64) + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_THEME_TOML_BYTES {
            return Err(MhsError::PathUnsafe(format!(
                "theme file exceeds {MAX_THEME_TOML_BYTES} byte limit"
            )));
        }

        let text = std::str::from_utf8(strip_utf8_bom(&bytes))
            .map_err(|e| MhsError::Internal(format!("invalid UTF-8 in theme TOML: {e}")))?;
        parse_custom_theme_toml(trimmed, text)
    }

    /// Resolves `name` to a validated custom TOML theme if present and valid, or to the matching
    /// built-in preset (defaulting to `"Obsidian Dark"`).
    pub fn resolve(&self, name: &str) -> ThemePreset {
        let trimmed = name.trim();
        let target = if trimmed.is_empty() {
            "Obsidian Dark"
        } else {
            trimmed
        };

        if self.base_dir.is_some()
            && let Ok(custom) = self.load_custom_theme(target)
        {
            return custom;
        }
        built_in_preset(target)
    }
}

/// Parses a custom theme TOML document and enforces WCAG contrast requirements.
pub fn parse_custom_theme_toml(fallback_name: &str, toml_text: &str) -> MhsResult<ThemePreset> {
    let table: toml::Table = toml::from_str(toml_text)
        .map_err(|e| MhsError::Internal(format!("invalid theme TOML: {e}")))?;

    let mut preset = built_in_preset("Obsidian Dark");
    preset.name = fallback_name.to_string();

    apply_toml_table(&table, &mut preset)?;
    for section in ["theme", "colors", "palette"] {
        if let Some(sub) = table.get(section).and_then(toml::Value::as_table) {
            apply_toml_table(sub, &mut preset)?;
        }
    }

    validate_wcag_contrast(&preset)?;
    Ok(preset)
}

fn apply_toml_table(table: &toml::Table, preset: &mut ThemePreset) -> MhsResult<()> {
    for (raw_key, val) in table {
        let Some(s) = val.as_str() else {
            continue;
        };
        let key = raw_key.trim().to_ascii_lowercase();
        match key.as_str() {
            "name" => {
                let clean = s.trim();
                if !clean.is_empty() {
                    preset.name = clean.to_string();
                }
            }
            "bg_main" | "background_main" => preset.background_main = RgbColor::from_hex(s)?,
            "bg_card" | "background_card" => preset.background_card = RgbColor::from_hex(s)?,
            "bg_sidebar" | "background_sidebar" => {
                preset.background_sidebar = RgbColor::from_hex(s)?;
            }
            "accent" | "accent_primary" => preset.accent_primary = RgbColor::from_hex(s)?,
            "text_primary" => preset.text_primary = RgbColor::from_hex(s)?,
            "text_secondary" => preset.text_secondary = RgbColor::from_hex(s)?,
            "grid_alt" | "grid_alternate" => preset.grid_alternate = RgbColor::from_hex(s)?,
            _ => {}
        }
    }
    Ok(())
}

fn built_in_preset(name: &str) -> ThemePreset {
    if name.eq_ignore_ascii_case("Classic Light") {
        return ThemePreset {
            name: "Classic Light".into(),
            background_main: RgbColor::new(241, 245, 249),
            background_card: RgbColor::new(255, 255, 255),
            background_sidebar: RgbColor::new(226, 232, 240),
            accent_primary: RgbColor::new(2, 132, 199),
            text_primary: RgbColor::new(15, 23, 42),
            text_secondary: RgbColor::new(71, 85, 105),
            grid_alternate: RgbColor::new(248, 250, 252),
        };
    }
    if name.eq_ignore_ascii_case("Midnight Nord") {
        return ThemePreset {
            name: "Midnight Nord".into(),
            background_main: RgbColor::new(46, 52, 64),
            background_card: RgbColor::new(59, 66, 82),
            background_sidebar: RgbColor::new(36, 41, 51),
            accent_primary: RgbColor::new(136, 192, 208),
            text_primary: RgbColor::new(236, 239, 244),
            text_secondary: RgbColor::new(216, 222, 233),
            grid_alternate: RgbColor::new(67, 76, 94),
        };
    }
    if name.eq_ignore_ascii_case("Emerald Matrix") {
        return ThemePreset {
            name: "Emerald Matrix".into(),
            background_main: RgbColor::new(6, 20, 14),
            background_card: RgbColor::new(11, 34, 24),
            background_sidebar: RgbColor::new(4, 15, 10),
            accent_primary: RgbColor::new(16, 185, 129),
            text_primary: RgbColor::new(209, 250, 229),
            text_secondary: RgbColor::new(110, 231, 183),
            grid_alternate: RgbColor::new(14, 42, 30),
        };
    }
    if name.eq_ignore_ascii_case("Solarized Dark") {
        return ThemePreset {
            name: "Solarized Dark".into(),
            background_main: RgbColor::new(0, 43, 54),
            background_card: RgbColor::new(7, 54, 66),
            background_sidebar: RgbColor::new(0, 33, 43),
            accent_primary: RgbColor::new(38, 139, 210),
            text_primary: RgbColor::new(238, 232, 213),
            text_secondary: RgbColor::new(147, 161, 161),
            grid_alternate: RgbColor::new(10, 62, 76),
        };
    }
    if name.eq_ignore_ascii_case("Luna XP") {
        return ThemePreset {
            name: "Luna XP".into(),
            background_main: RgbColor::new(236, 233, 216),
            background_card: RgbColor::new(255, 255, 255),
            background_sidebar: RgbColor::new(214, 223, 247),
            accent_primary: RgbColor::new(0, 84, 227),
            text_primary: RgbColor::new(20, 28, 44),
            text_secondary: RgbColor::new(78, 92, 120),
            grid_alternate: RgbColor::new(245, 247, 252),
        };
    }
    if name.eq_ignore_ascii_case("Aero Glass") {
        return ThemePreset {
            name: "Aero Glass".into(),
            background_main: RgbColor::new(228, 238, 248),
            background_card: RgbColor::new(248, 252, 255),
            background_sidebar: RgbColor::new(210, 228, 245),
            accent_primary: RgbColor::new(26, 125, 212),
            text_primary: RgbColor::new(14, 30, 50),
            text_secondary: RgbColor::new(68, 92, 118),
            grid_alternate: RgbColor::new(238, 245, 252),
        };
    }
    if name.eq_ignore_ascii_case("Adwaita") {
        return ThemePreset {
            name: "Adwaita".into(),
            background_main: RgbColor::new(36, 36, 36),
            background_card: RgbColor::new(48, 48, 48),
            background_sidebar: RgbColor::new(30, 30, 30),
            accent_primary: RgbColor::new(53, 132, 228),
            text_primary: RgbColor::new(246, 245, 244),
            text_secondary: RgbColor::new(154, 153, 150),
            grid_alternate: RgbColor::new(42, 42, 42),
        };
    }
    if name.eq_ignore_ascii_case("Breeze") {
        return ThemePreset {
            name: "Breeze".into(),
            background_main: RgbColor::new(35, 38, 41),
            background_card: RgbColor::new(49, 54, 59),
            background_sidebar: RgbColor::new(29, 32, 35),
            accent_primary: RgbColor::new(61, 174, 233),
            text_primary: RgbColor::new(239, 240, 241),
            text_secondary: RgbColor::new(161, 169, 177),
            grid_alternate: RgbColor::new(41, 45, 49),
        };
    }
    if name.eq_ignore_ascii_case("High Contrast") {
        return ThemePreset {
            name: "High Contrast".into(),
            background_main: RgbColor::new(0, 0, 0),
            background_card: RgbColor::new(12, 12, 12),
            background_sidebar: RgbColor::new(0, 0, 0),
            accent_primary: RgbColor::new(255, 234, 0),
            text_primary: RgbColor::new(255, 255, 255),
            text_secondary: RgbColor::new(0, 255, 255),
            grid_alternate: RgbColor::new(20, 20, 20),
        };
    }

    ThemePreset {
        name: "Obsidian Dark".into(),
        background_main: RgbColor::new(14, 18, 28),
        background_card: RgbColor::new(21, 27, 40),
        background_sidebar: RgbColor::new(17, 22, 33),
        accent_primary: RgbColor::new(14, 165, 233),
        text_primary: RgbColor::new(241, 245, 249),
        text_secondary: RgbColor::new(148, 163, 184),
        grid_alternate: RgbColor::new(25, 32, 48),
    }
}
