use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use chrono::Utc;
use mhs_app::{
    DEFAULT_REPO_SLUG, EngineCommand, InstallMode, ReleaseCatalogEntry, UpdateInstallState,
    UpdateStatusView, VersionSwitchDirection, classify_version_switch, compare_semver,
    normalize_version_string,
};
use mhs_core::error::MhsResult;
use mhs_core::format::{
    SPEED_UNIT_BITS_PER_SEC, SPEED_UNIT_BYTES_PER_SEC, format_bytes, normalize_speed_unit,
};
use mhs_core::models::{
    AppConfig, CategoryRule, DEFAULT_AUTO_CAPTURE_EXTENSIONS, DEFAULT_BROWSERS_CSV,
    DEFAULT_CONTEXT_MENU_CSV, DEFAULT_EXCLUDED_SITES, DebridAccount, HostConnectionLimit,
    SiteLoginCredential,
};
use mhs_core::path_safety::{resolve_path_strictly_under_root, sanitize_file_name};
use mhs_core::secret::SecretString;
use mhs_storage::{
    MIN_PRIMARY_CONTRAST_RATIO, MIN_SECONDARY_CONTRAST_RATIO, RgbColor, ThemePreset, ThemeRegistry,
    validate_wcag_contrast,
};
use mhs_win32::fs_ops::has_reparse_point_in_path;

use crate::font_cache::TextAlignment;
use crate::theme_runtime::{
    ColorToken, MAX_UI_SCALE_PERCENT, MIN_UI_SCALE_PERCENT, ThemePaletteRuntime,
};
use crate::widgets::{
    Button, ButtonVariant, Checkbox, CheckedListBox, DrawList, Dropdown, ModalDialogFrame, PointF,
    RectF, TabItem, TabStrip, TextDrawStyle, TextInput, ThemeColor, draw_group_box,
    draw_section_banner,
};

use super::{
    DialogHit, DialogHitTarget, draw_field_label, draw_kv_row, draw_validation_banner,
    format_bytes_compact, render_action_button, render_checkbox, render_dropdown,
    render_modal_frame_with_hits, render_tab_strip, render_text_input, validate_port,
};

pub const OPTIONS_DIALOG_WIDTH_DIP: f32 = 680.0;
pub const OPTIONS_DIALOG_HEIGHT_DIP: f32 = 560.0;
pub const OPTIONS_DIALOG_TITLE: &str = concat!(
    "Configuration — MHS Download Manager ",
    env!("CARGO_PKG_VERSION"),
    " (Mehedi Hasan Shihab)"
);

pub const BROWSE_FILE_ADD_BROWSER: &str = "opt_add_browser";
pub const BROWSE_FILE_VIRUS_SCANNER: &str = "opt_av_exe";
pub const BROWSE_FILE_SOUND_COMPLETE: &str = "opt_sound_complete";
pub const BROWSE_FILE_SOUND_ERROR: &str = "opt_sound_error";
pub const BROWSE_FOLDER_CAT_DEFAULT: &str = "opt_cat_folder";
pub const BROWSE_FOLDER_CAT_MODAL: &str = "opt_cat_modal_folder";
pub const BROWSE_FOLDER_TEMP_DIR: &str = "opt_tmp_dir";

const OPTIONS_MIN_UI_SCALE_PERCENT: i32 = 80;
const PAGE_SCROLLBAR_WIDTH: f32 = 12.0;
const PAGE_WHEEL_STEP_DIP: f32 = 36.0;

/// Exact 17 alphabetical built-in browsers matching `ShihabOptionsConfigForm.Core.cs`.
pub const KNOWN_BROWSERS: [&str; 17] = [
    "Apple Safari",
    "Arc Browser",
    "Brave Browser",
    "Chromium",
    "Floorp",
    "Google Chrome",
    "Helium Browser",
    "Internet Explorer",
    "LibreWolf",
    "Microsoft Edge",
    "Microsoft Edge Legacy",
    "Mozilla Firefox",
    "Opera",
    "Thorium Browser",
    "Vivaldi",
    "Waterfox",
    "Zen Browser",
];

/// Exact 14 supported languages matching `ShihabThemeManager.SupportedLanguages`.
pub const SUPPORTED_LANGUAGES: [&str; 14] = [
    "en - English",
    "bn - বাংলা (Bengali)",
    "es - Español",
    "fr - Français",
    "de - Deutsch",
    "ru - Русский",
    "zh - 中文 (Simplified)",
    "ja - 日本語",
    "ar - العربية",
    "pt - Português",
    "hi - हिन्दी",
    "tr - Türkçe",
    "ko - 한국어",
    "it - Italiano",
];

const UI_SCALE_LABELS: [&str; 6] = ["80%", "100%", "125%", "150%", "175%", "200%"];
const SPEED_UNIT_LABELS: [&str; 2] = ["MBps (Bytes/sec)", "Mbps (Bits/sec)"];
const CONTEXT_MENU_CHOICES: [&str; 3] = [
    "Download with MHS",
    "Download video with MHS",
    "Download all links with MHS",
];
const CONNECTION_PROFILES: [&str; 3] = [
    "High speed: Direct connection (Ethernet/Cable) / Wi-Fi / Mobile 4G/5G",
    "Medium speed: DSL / Cable 2M / Mobile 3G",
    "Low speed / Metered connection",
];
const DEBRID_PROVIDERS: [&str; 5] = [
    "Real-Debrid",
    "AllDebrid",
    "Premiumize",
    "TorBox",
    "Mega-Debrid",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum OptionsTab {
    General = 0,
    FileTypes = 1,
    SaveTo = 2,
    Downloads = 3,
    Connection = 4,
    ProxySocks = 5,
    SitesLogins = 6,
    DialUpVpn = 7,
    Sounds = 8,
    DebridVault = 9,
    UpdatesP2p = 10,
}

impl OptionsTab {
    pub const ALL: [Self; 11] = [
        Self::General,
        Self::FileTypes,
        Self::SaveTo,
        Self::Downloads,
        Self::Connection,
        Self::ProxySocks,
        Self::SitesLogins,
        Self::DialUpVpn,
        Self::Sounds,
        Self::DebridVault,
        Self::UpdatesP2p,
    ];

    pub const fn title(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::FileTypes => "File types",
            Self::SaveTo => "Save to",
            Self::Downloads => "Downloads",
            Self::Connection => "Connection",
            Self::ProxySocks => "Proxy / Socks",
            Self::SitesLogins => "Sites Logins",
            Self::DialUpVpn => "Dial Up / VPN",
            Self::Sounds => "Sounds",
            Self::DebridVault => "Debrid & Vault",
            Self::UpdatesP2p => "Updates & P2P",
        }
    }

    pub const fn id(self) -> &'static str {
        match self {
            Self::General => "opt_general",
            Self::FileTypes => "opt_file_types",
            Self::SaveTo => "opt_save_to",
            Self::Downloads => "opt_downloads",
            Self::Connection => "opt_connection",
            Self::ProxySocks => "opt_proxy_socks",
            Self::SitesLogins => "opt_sites_logins",
            Self::DialUpVpn => "opt_dial_up_vpn",
            Self::Sounds => "opt_sounds",
            Self::DebridVault => "opt_debrid_vault",
            Self::UpdatesP2p => "opt_updates_p2p",
        }
    }

    pub fn from_index(idx: usize) -> Self {
        Self::ALL.get(idx).copied().unwrap_or(Self::General)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OptionsSubModalKind {
    SiteLogin,
    CategoryEditor,
    ProxyBypass,
    FileTypesExclusions,
    DebridAccount,
    BrowserIntegration,
    CustomThemeWcag,
    AddBrowser,
    Keys,
    ContextMenu,
    DownloadPanels,
    ArchivePasswords,
    HostLimits,
    VersionSwitchConfirm,
    OptionsHelp,
}

#[derive(Debug, Clone, PartialEq)]
pub enum OptionsOutcome {
    Cancelled,
    Applied(Box<AppConfig>),
}

/// Immediate runtime side-effects emitted by interactive controls inside [`OptionsDialog`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OptionsSideEffect {
    RestartBridge,
    RegisterNativeHost {
        extension_id: String,
    },
    PreviewSound {
        path: String,
        is_error: bool,
    },
    VerifyDebrid {
        provider: String,
        token: String,
    },
    PurgeVault,
    CheckForUpdates,
    ResetSkippedVersion,
    RefreshReleaseCatalog {
        include_prereleases: bool,
    },
    SwitchToVersion {
        tag_name: String,
        allow_reinstall: bool,
    },
    CleanUpdateStaging,
    OpenExternalUrl(String),
    ReloadThemes {
        selected_theme: String,
    },
    BrowseFolder {
        target: &'static str,
    },
    BrowseFile {
        target: &'static str,
        filter_label: &'static str,
        extensions: &'static [&'static str],
    },
}

// ============================================================================
// Sub-Modals
// ============================================================================

#[derive(Debug, Clone)]
pub struct SiteLoginModal {
    pub edit_index: Option<usize>,
    pub server_input: TextInput,
    pub user_input: TextInput,
    pub password_input: TextInput,
    pub error: Option<String>,
}

impl SiteLoginModal {
    pub fn new(existing: Option<(usize, &SiteLoginCredential)>) -> Self {
        let mut server_input = TextInput::new("login_srv").with_placeholder("example.com/members");
        let mut user_input = TextInput::new("login_user").with_placeholder("Username");
        let mut password_input = TextInput::new("login_pass")
            .with_password_mode(true)
            .with_placeholder("Password");
        let edit_index = existing.map(|(idx, cred)| {
            server_input.set_text(&cred.server_pattern);
            user_input.set_text(&cred.user_name);
            password_input.set_text(cred.password.expose());
            idx
        });
        Self {
            edit_index,
            server_input,
            user_input,
            password_input,
            error: None,
        }
    }

    pub fn apply_to_draft(&mut self, draft: &mut AppConfig) -> Result<(), String> {
        let server = self.server_input.text().trim().to_string();
        let user = self.user_input.text().trim().to_string();
        if server.is_empty() || user.is_empty() {
            let msg = "Server pattern and username are required".to_string();
            self.error = Some(msg.clone());
            return Err(msg);
        }
        let cred = SiteLoginCredential {
            server_pattern: server,
            user_name: user,
            password: SecretString::new_plain(self.password_input.text().to_string()),
            ..Default::default()
        };
        if let Some(idx) = self.edit_index
            && idx < draft.site_logins.len()
        {
            draft.site_logins[idx] = cred;
        } else {
            draft.site_logins.push(cred);
        }
        self.error = None;
        Ok(())
    }

    pub fn build_draw_list(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) -> MhsResult<()> {
        self.render_into(bounds, palette, draw_list, None)
    }

    pub(crate) fn render_into(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        mut hits: Option<&mut Vec<DialogHit>>,
    ) -> MhsResult<()> {
        let frame = ModalDialogFrame::new(
            if self.edit_index.is_some() {
                "Edit Site Login"
            } else {
                "Add Site Login"
            },
            vec![
                Button::new("login_ok", "Save", ButtonVariant::Success).with_width(96.0),
                Button::new("login_cancel", "Cancel", ButtonVariant::Secondary).with_width(96.0),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let mut y = content.y + 14.0;
        let x_lbl = content.x + 14.0;
        let x_val = content.x + 132.0;
        let w = (content.width - 146.0).max(140.0);

        draw_field_label(
            draw_list,
            RectF::new(x_lbl, y, 112.0, 24.0),
            "Server Pattern:",
        );
        render_text_input(
            &self.server_input,
            "login_srv",
            RectF::new(x_val, y, w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 32.0;
        draw_field_label(draw_list, RectF::new(x_lbl, y, 112.0, 24.0), "Username:");
        render_text_input(
            &self.user_input,
            "login_user",
            RectF::new(x_val, y, w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 32.0;
        draw_field_label(draw_list, RectF::new(x_lbl, y, 112.0, 24.0), "Password:");
        render_text_input(
            &self.password_input,
            "login_pass",
            RectF::new(x_val, y, w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        if let Some(ref e) = self.error {
            draw_validation_banner(
                draw_list,
                RectF::new(x_lbl, content.bottom() - 26.0, content.width - 28.0, 22.0),
                e,
                true,
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct CategoryEditorModal {
    pub edit_index: Option<usize>,
    pub name_input: TextInput,
    pub extensions_input: TextInput,
    pub folder_input: TextInput,
    pub remember_last_path: Checkbox,
    pub error: Option<String>,
}

impl CategoryEditorModal {
    pub fn new(existing: Option<(usize, &CategoryRule)>, default_root: &Path) -> Self {
        let mut name_input = TextInput::new("cat_name").with_placeholder("Category name");
        let mut extensions_input = TextInput::new("cat_exts").with_placeholder("iso img bin");
        let default_root_str = default_root.to_string_lossy().into_owned();
        let mut folder_input =
            TextInput::new("cat_folder").with_placeholder(default_root_str.as_str());
        let mut remember = true;
        let edit_index = existing.map(|(idx, rule)| {
            name_input.set_text(&rule.name);
            extensions_input.set_text(&rule.extensions_space_separated);
            folder_input.set_text(&rule.default_folder);
            remember = rule.remember_last_save_path;
            idx
        });
        if edit_index.is_none() {
            name_input.set_text("Custom Category");
            extensions_input.set_text("torrent iso");
            folder_input.set_text(default_root.join("Custom").to_string_lossy().into_owned());
        }
        Self {
            edit_index,
            name_input,
            extensions_input,
            folder_input,
            remember_last_path: Checkbox::new(
                "cat_remember",
                "Remember last save path for this category",
                remember,
            ),
            error: None,
        }
    }

    pub fn apply_to_draft(&mut self, draft: &mut AppConfig) -> Result<(), String> {
        let name = self.name_input.text().trim().to_string();
        if name.is_empty() {
            let msg = "Category name is required".to_string();
            self.error = Some(msg.clone());
            return Err(msg);
        }
        let rule = CategoryRule {
            name,
            extensions_space_separated: self.extensions_input.text().trim().to_string(),
            default_folder: self.folder_input.text().trim().to_string(),
            remember_last_save_path: self.remember_last_path.checked,
            ..Default::default()
        };
        if let Some(idx) = self.edit_index
            && idx < draft.categories.len()
        {
            draft.categories[idx] = rule;
        } else {
            draft.categories.push(rule);
        }
        self.error = None;
        Ok(())
    }

    pub fn build_draw_list(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) -> MhsResult<()> {
        self.render_into(bounds, palette, draw_list, None)
    }

    pub(crate) fn render_into(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        mut hits: Option<&mut Vec<DialogHit>>,
    ) -> MhsResult<()> {
        let frame = ModalDialogFrame::new(
            if self.edit_index.is_some() {
                "Edit Category"
            } else {
                "New Category"
            },
            vec![
                Button::new("cat_ok", "OK", ButtonVariant::Success).with_width(92.0),
                Button::new("cat_cancel", "Cancel", ButtonVariant::Secondary).with_width(92.0),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let mut y = content.y + 14.0;
        let x_lbl = content.x + 14.0;
        let x_val = content.x + 132.0;
        let w = (content.width - 146.0).max(140.0);

        draw_field_label(draw_list, RectF::new(x_lbl, y, 112.0, 24.0), "Name:");
        render_text_input(
            &self.name_input,
            "cat_name",
            RectF::new(x_val, y, w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 32.0;
        draw_field_label(draw_list, RectF::new(x_lbl, y, 112.0, 24.0), "Extensions:");
        render_text_input(
            &self.extensions_input,
            "cat_exts",
            RectF::new(x_val, y, w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 32.0;
        draw_field_label(
            draw_list,
            RectF::new(x_lbl, y, 112.0, 24.0),
            "Default Folder:",
        );
        let folder_w = (w - 86.0).max(100.0);
        render_text_input(
            &self.folder_input,
            "cat_folder",
            RectF::new(x_val, y, folder_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "opt_browse_cat_modal_folder",
            "Browse",
            ButtonVariant::Secondary,
            RectF::new(x_val + folder_w + 6.0, y, 80.0, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 32.0;
        render_checkbox(
            &self.remember_last_path,
            "cat_remember",
            RectF::new(x_lbl, y, content.width - 28.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        if self.edit_index.is_some() {
            y += 30.0;
            render_action_button(
                "cat_del",
                "Delete",
                ButtonVariant::Danger,
                RectF::new(x_lbl, y, 86.0, 26.0),
                palette,
                draw_list,
                &mut hits,
            );
        }
        if let Some(ref e) = self.error {
            draw_validation_banner(
                draw_list,
                RectF::new(x_lbl, content.bottom() - 26.0, content.width - 28.0, 22.0),
                e,
                true,
            );
        }
        Ok(())
    }
}

/// Legacy compatibility struct retained solely for Wave 1 `windows/mod.rs` compilation;
/// not exposed on any Options tab (Tab 5 uses inline PAC/DNS inputs matching `MHSdownloaD`).
#[derive(Debug, Clone)]
pub struct ProxyBypassModal {
    pub pac_script_input: TextInput,
    pub excluded_sites_input: TextInput,
    pub host_limits: Vec<HostConnectionLimit>,
    pub new_host_input: TextInput,
    pub new_host_conns: i32,
    pub error: Option<String>,
}

impl ProxyBypassModal {
    pub fn new(cfg: &AppConfig) -> Self {
        let mut pac_script_input =
            TextInput::new("prx_pac").with_placeholder("https://corp/proxy.pac");
        pac_script_input.set_text(&cfg.pac_script_url);
        let mut excluded_sites_input =
            TextInput::new("prx_bypass").with_placeholder("localhost 127.0.0.1 *.local");
        excluded_sites_input.set_text(&cfg.excluded_sites_space_separated);
        Self {
            pac_script_input,
            excluded_sites_input,
            host_limits: cfg.host_connection_limits.clone(),
            new_host_input: TextInput::new("prx_host").with_placeholder("cdn.example.com"),
            new_host_conns: 8,
            error: None,
        }
    }

    pub fn add_host_limit(&mut self, host_pattern: &str, max_conns: i32) -> Result<(), String> {
        let pat = host_pattern.trim();
        if pat.is_empty() {
            return Err("Host pattern cannot be empty".to_string());
        }
        if !(1..=128).contains(&max_conns) {
            return Err("Per-host max connections must be in 1..=128".to_string());
        }
        self.host_limits.push(HostConnectionLimit {
            host_pattern: pat.to_string(),
            max_connections: max_conns,
            ..Default::default()
        });
        Ok(())
    }

    pub fn apply_to_draft(&mut self, draft: &mut AppConfig) -> Result<(), String> {
        let pac = self.pac_script_input.text().trim().to_string();
        if !pac.is_empty()
            && let Err(e) = validate_pac_or_doh_url(&pac)
        {
            self.error = Some(e.clone());
            return Err(e);
        }
        draft.pac_script_url = pac;
        draft.excluded_sites_space_separated = self.excluded_sites_input.text().trim().to_string();
        draft.host_connection_limits = self.host_limits.clone();
        self.error = None;
        Ok(())
    }

    pub fn build_draw_list(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) -> MhsResult<()> {
        self.render_into(bounds, palette, draw_list, None)
    }

    pub(crate) fn render_into(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        mut hits: Option<&mut Vec<DialogHit>>,
    ) -> MhsResult<()> {
        let frame = ModalDialogFrame::new(
            "Proxy Bypass & Per-Host Limits",
            vec![
                Button::new("prx_ok", "Apply", ButtonVariant::Success).with_width(96.0),
                Button::new("prx_cancel", "Cancel", ButtonVariant::Secondary).with_width(96.0),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let mut y = content.y + 12.0;
        let x_lbl = content.x + 14.0;
        let x_val = content.x + 138.0;
        let w = (content.width - 152.0).max(140.0);

        draw_field_label(
            draw_list,
            RectF::new(x_lbl, y, 118.0, 24.0),
            "PAC Script URL:",
        );
        render_text_input(
            &self.pac_script_input,
            "prx_pac",
            RectF::new(x_val, y, w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 32.0;
        draw_field_label(
            draw_list,
            RectF::new(x_lbl, y, 118.0, 24.0),
            "Bypass Hosts:",
        );
        render_text_input(
            &self.excluded_sites_input,
            "prx_bypass",
            RectF::new(x_val, y, w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 32.0;
        draw_field_label(
            draw_list,
            RectF::new(x_lbl, y, 118.0, 24.0),
            "Host Pattern:",
        );
        let host_w = (w - 94.0).max(80.0);
        render_text_input(
            &self.new_host_input,
            "prx_host",
            RectF::new(x_val, y, host_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "prx_add_host",
            "+ Limit",
            ButtonVariant::Secondary,
            RectF::new(x_val + host_w + 6.0, y, 88.0, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 30.0;
        draw_kv_row(
            draw_list,
            x_lbl,
            y,
            content.width - 28.0,
            "Per-Host Rules:",
            &format!("{} configured", self.host_limits.len()),
        );
        if let Some(ref e) = self.error {
            draw_validation_banner(
                draw_list,
                RectF::new(x_lbl, content.bottom() - 26.0, content.width - 28.0, 22.0),
                e,
                true,
            );
        }
        Ok(())
    }
}

/// Clean multiline Excluded Addresses sub-modal matching `ShowMehediExcludedAddressesModal` in `MHSdownloaD`.
#[derive(Debug, Clone)]
pub struct FileTypesExclusionsModal {
    pub extensions_input: TextInput,
    pub excluded_sites_input: TextInput,
    pub excluded_addresses_input: TextInput,
    pub capture_opened_files: Checkbox,
    pub capture_min_size_kb: i32,
    initial_extensions: String,
    initial_excluded_sites: String,
    initial_capture_opened: bool,
    initial_capture_min_size_kb: i32,
}

impl FileTypesExclusionsModal {
    pub fn new(cfg: &AppConfig) -> Self {
        let mut extensions_input = TextInput::new("ft_exts");
        extensions_input.set_text(&cfg.auto_capture_extensions);
        let mut excluded_sites_input = TextInput::new("ft_excl_sites");
        excluded_sites_input.set_text(&cfg.excluded_sites_space_separated);
        let mut excluded_addresses_input = TextInput::new("ft_excl_addrs")
            .with_multiline(true)
            .with_placeholder("https://example.com/private/*");
        let formatted_addrs = cfg
            .excluded_addresses_space_separated
            .split_whitespace()
            .collect::<Vec<_>>()
            .join("\n");
        excluded_addresses_input.set_text(&formatted_addrs);
        let min_kb = cfg.capture_min_size_kb.max(0);
        Self {
            extensions_input,
            excluded_sites_input,
            excluded_addresses_input,
            capture_opened_files: Checkbox::new(
                "ft_cap_open",
                "Capture files even when opened inline by browser",
                cfg.capture_opened_files,
            ),
            capture_min_size_kb: min_kb,
            initial_extensions: cfg.auto_capture_extensions.trim().to_string(),
            initial_excluded_sites: cfg.excluded_sites_space_separated.trim().to_string(),
            initial_capture_opened: cfg.capture_opened_files,
            initial_capture_min_size_kb: min_kb,
        }
    }

    pub fn apply_to_draft(&self, draft: &mut AppConfig) -> Result<(), String> {
        if self.capture_min_size_kb < 0 {
            return Err("Minimum capture size must be >= 0 KB".to_string());
        }
        let normalized_addrs = self
            .excluded_addresses_input
            .text()
            .split_whitespace()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        draft.excluded_addresses_space_separated = normalized_addrs;

        let exts = self.extensions_input.text().trim().to_string();
        if exts != self.initial_extensions {
            draft.auto_capture_extensions = exts;
        }
        let sites = self.excluded_sites_input.text().trim().to_string();
        if sites != self.initial_excluded_sites {
            draft.excluded_sites_space_separated = sites;
        }
        if self.capture_opened_files.checked != self.initial_capture_opened {
            draft.capture_opened_files = self.capture_opened_files.checked;
        }
        if self.capture_min_size_kb != self.initial_capture_min_size_kb {
            draft.capture_min_size_kb = self.capture_min_size_kb;
        }
        Ok(())
    }

    pub fn build_draw_list(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) -> MhsResult<()> {
        self.render_into(bounds, palette, draw_list, None)
    }

    pub(crate) fn render_into(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        mut hits: Option<&mut Vec<DialogHit>>,
    ) -> MhsResult<()> {
        let frame = ModalDialogFrame::new(
            "Addresses Excluded from Automatic Capture",
            vec![
                Button::new("ft_ok", "OK", ButtonVariant::Success).with_width(92.0),
                Button::new("ft_cancel", "Cancel", ButtonVariant::Secondary).with_width(92.0),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 14.0;
        let w = (content.width - 28.0).max(160.0);

        draw_list.draw_text(
            RectF::new(x, content.y + 12.0, w, 34.0),
            "Don't start downloading automatically from the following addresses (one URL pattern per line or space-separated):",
            TextDrawStyle::default()
                .with_size(12.0)
                .with_word_wrapping(true)
                .with_trim(false),
            ColorToken::TextPrimary,
        );
        let box_h = (content.height - 62.0).max(96.0);
        render_text_input(
            &self.excluded_addresses_input,
            "ft_excl_addrs",
            RectF::new(x, content.y + 50.0, w, box_h),
            palette,
            draw_list,
            &mut hits,
        );
        Ok(())
    }
}

/// Legacy compatibility struct retained solely for Wave 1 `windows/mod.rs` compilation;
/// Tab 9 uses inline Provider + API Token + `Save & Test` controls matching `MHSdownloaD`.
#[derive(Debug, Clone)]
pub struct DebridAccountModal {
    pub provider_dropdown: Dropdown,
    pub enabled: Checkbox,
    pub username_input: TextInput,
    pub token_input: TextInput,
    pub status_label: String,
    pub error: Option<String>,
}

impl DebridAccountModal {
    pub fn new(provider: &str, existing: Option<&DebridAccount>) -> Self {
        let providers: Vec<String> = DEBRID_PROVIDERS.iter().map(|s| (*s).to_string()).collect();
        let mut dropdown = Dropdown::new("deb_provider", providers.clone());
        if let Some(idx) = providers
            .iter()
            .position(|p| p.eq_ignore_ascii_case(provider))
        {
            dropdown.select(Some(idx));
        }
        let mut username_input = TextInput::new("deb_user").with_placeholder("Account username");
        let mut token_input = TextInput::new("deb_tok")
            .with_password_mode(true)
            .with_placeholder("API Token");
        let (enabled, status) = if let Some(acc) = existing {
            username_input.set_text(&acc.username);
            token_input.set_text(acc.encrypted_api_token.expose());
            (acc.enabled, acc.account_status.clone())
        } else {
            (false, "Not signed in".to_string())
        };
        Self {
            provider_dropdown: dropdown,
            enabled: Checkbox::new("deb_enabled", "Enable Debrid provider", enabled),
            username_input,
            token_input,
            status_label: status,
            error: None,
        }
    }

    pub fn apply_to_draft(&mut self, draft: &mut AppConfig) -> Result<(), String> {
        let provider = self
            .provider_dropdown
            .selected_text()
            .unwrap_or("Real-Debrid")
            .to_string();
        let token = self.token_input.text().trim().to_string();
        if self.enabled.checked && token.is_empty() {
            let msg = "API Token is required when Debrid provider is enabled".to_string();
            self.error = Some(msg.clone());
            return Err(msg);
        }
        let status = if !self.enabled.checked {
            "Disabled".to_string()
        } else {
            "Verifying...".to_string()
        };
        let entry = DebridAccount {
            provider: provider.clone(),
            enabled: self.enabled.checked,
            username: self.username_input.text().trim().to_string(),
            encrypted_api_token: SecretString::new_plain(token),
            account_status: status.clone(),
            ..Default::default()
        };
        if let Some(slot) = draft
            .debrid_accounts
            .iter_mut()
            .find(|a| a.provider.eq_ignore_ascii_case(&provider))
        {
            *slot = entry;
        } else {
            draft.debrid_accounts.push(entry);
        }
        self.status_label = status;
        self.error = None;
        Ok(())
    }

    pub fn build_draw_list(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) -> MhsResult<()> {
        self.render_into(bounds, palette, draw_list, None)
    }

    pub(crate) fn render_into(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        mut hits: Option<&mut Vec<DialogHit>>,
    ) -> MhsResult<()> {
        let frame = ModalDialogFrame::new(
            "Debrid Account Editor",
            vec![
                Button::new("deb_ok", "Save", ButtonVariant::Success).with_width(92.0),
                Button::new("deb_cancel", "Cancel", ButtonVariant::Secondary).with_width(92.0),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let mut y = content.y + 14.0;
        let x_lbl = content.x + 14.0;
        let x_val = content.x + 132.0;
        let w = (content.width - 146.0).max(140.0);

        draw_field_label(draw_list, RectF::new(x_lbl, y, 112.0, 24.0), "Provider:");
        let dd_rect = RectF::new(x_val, y, w, 24.0);
        y += 32.0;
        render_checkbox(
            &self.enabled,
            "deb_enabled",
            RectF::new(x_lbl, y, content.width - 28.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 28.0;
        draw_field_label(draw_list, RectF::new(x_lbl, y, 112.0, 24.0), "Username:");
        render_text_input(
            &self.username_input,
            "deb_user",
            RectF::new(x_val, y, w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 32.0;
        draw_field_label(draw_list, RectF::new(x_lbl, y, 112.0, 24.0), "API Token:");
        render_text_input(
            &self.token_input,
            "deb_tok",
            RectF::new(x_val, y, w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_dropdown(
            &self.provider_dropdown,
            "deb_provider",
            dd_rect,
            palette,
            draw_list,
            &mut hits,
        );
        if let Some(ref e) = self.error {
            draw_validation_banner(
                draw_list,
                RectF::new(x_lbl, content.bottom() - 26.0, content.width - 28.0, 22.0),
                e,
                true,
            );
        }
        Ok(())
    }
}

/// Legacy compatibility struct retained solely for Wave 1 `windows/mod.rs` compilation;
/// not exposed on any Options tab.
#[derive(Debug, Clone)]
pub struct BrowserIntegrationModal {
    pub enabled_browsers_input: TextInput,
    pub prevent_key: String,
    pub force_key: String,
    pub context_menu_csv_input: TextInput,
    pub show_video_panel: Checkbox,
    pub panel_mini_mode: Checkbox,
    pub panel_skip_auto_start: Checkbox,
    pub min_video_kb: i32,
    pub extension_id_input: TextInput,
    pub error: Option<String>,
}

impl BrowserIntegrationModal {
    pub fn new(cfg: &AppConfig) -> Self {
        let mut enabled_browsers_input = TextInput::new("br_list");
        enabled_browsers_input.set_text(&cfg.enabled_browsers_csv);
        let mut context_menu_csv_input = TextInput::new("br_ctx");
        context_menu_csv_input.set_text(&cfg.context_menu_items_csv);
        Self {
            enabled_browsers_input,
            prevent_key: cfg.prevent_key_name.clone(),
            force_key: cfg.force_key_name.clone(),
            context_menu_csv_input,
            show_video_panel: Checkbox::new(
                "br_vid_panel",
                "Show floating video capture panel on web players",
                cfg.show_video_floating_panel,
            ),
            panel_mini_mode: Checkbox::new(
                "br_mini",
                "Mini corner video badge mode",
                cfg.panel_mini_mode,
            ),
            panel_skip_auto_start: Checkbox::new(
                "br_skip_auto",
                "Prompt before auto-starting video player capture",
                cfg.panel_skip_auto_start,
            ),
            min_video_kb: cfg.min_video_size_kb.max(0),
            extension_id_input: TextInput::new("br_ext_id")
                .with_placeholder("32-char Chrome/Edge extension ID"),
            error: None,
        }
    }

    pub fn apply_to_draft(&mut self, draft: &mut AppConfig) -> Result<(), String> {
        if self.min_video_kb < 0 {
            let msg = "Minimum video size must be >= 0 KB".to_string();
            self.error = Some(msg.clone());
            return Err(msg);
        }
        draft.enabled_browsers_csv = self.enabled_browsers_input.text().trim().to_string();
        draft.prevent_key_name = self.prevent_key.clone();
        draft.force_key_name = self.force_key.clone();
        draft.context_menu_items_csv = self.context_menu_csv_input.text().trim().to_string();
        draft.show_video_floating_panel = self.show_video_panel.checked;
        draft.panel_mini_mode = self.panel_mini_mode.checked;
        draft.panel_skip_auto_start = self.panel_skip_auto_start.checked;
        draft.min_video_size_kb = self.min_video_kb;
        self.error = None;
        Ok(())
    }

    pub fn build_draw_list(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) -> MhsResult<()> {
        self.render_into(bounds, palette, draw_list, None)
    }

    pub(crate) fn render_into(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        mut hits: Option<&mut Vec<DialogHit>>,
    ) -> MhsResult<()> {
        let frame = ModalDialogFrame::new(
            "Browser Integration & Native Host Setup",
            vec![
                Button::new("br_ok", "OK", ButtonVariant::Success).with_width(92.0),
                Button::new("br_cancel", "Cancel", ButtonVariant::Secondary).with_width(92.0),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let mut y = content.y + 12.0;
        let x_lbl = content.x + 14.0;
        let x_val = content.x + 146.0;
        let w = (content.width - 160.0).max(140.0);

        draw_field_label(draw_list, RectF::new(x_lbl, y, 126.0, 24.0), "Browsers:");
        render_text_input(
            &self.enabled_browsers_input,
            "br_list",
            RectF::new(x_val, y, w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 30.0;
        draw_kv_row(
            draw_list,
            x_lbl,
            y,
            content.width - 28.0,
            "Shortcut Keys:",
            &format!(
                "Prevent: {}  |  Force: {}",
                self.prevent_key, self.force_key
            ),
        );
        y += 26.0;
        render_checkbox(
            &self.show_video_panel,
            "br_vid_panel",
            RectF::new(x_lbl, y, content.width - 28.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 26.0;
        render_checkbox(
            &self.panel_mini_mode,
            "br_mini",
            RectF::new(x_lbl, y, content.width - 28.0, 22.0),
            palette,
            draw_list,
            &mut hits,
        );
        y += 26.0;
        draw_field_label(
            draw_list,
            RectF::new(x_lbl, y, 126.0, 24.0),
            "Extension ID:",
        );
        render_text_input(
            &self.extension_id_input,
            "br_ext_id",
            RectF::new(x_val, y, w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct CustomThemeWcagModal {
    pub theme_name_input: TextInput,
    pub bg_main_input: TextInput,
    pub bg_card_input: TextInput,
    pub bg_sidebar_input: TextInput,
    pub accent_input: TextInput,
    pub text_primary_input: TextInput,
    pub text_secondary_input: TextInput,
    pub grid_alt_input: TextInput,
    pub error: Option<String>,
    save_base_dir: Option<PathBuf>,
    pub last_saved_path: Option<PathBuf>,
}

impl CustomThemeWcagModal {
    pub fn new(initial_name: &str) -> Self {
        Self::new_with_base_dir(initial_name, None)
    }

    pub fn new_with_base_dir(initial_name: &str, base_dir: Option<&Path>) -> Self {
        let base = ThemeRegistry::new(base_dir).resolve(initial_name);
        let mut theme_name_input = TextInput::new("thm_name").with_placeholder("Custom Theme Name");
        theme_name_input.set_text(initial_name);
        let mut bg_main_input = TextInput::new("thm_bg_main");
        bg_main_input.set_text(base.background_main.to_hex());
        let mut bg_card_input = TextInput::new("thm_bg_card");
        bg_card_input.set_text(base.background_card.to_hex());
        let mut bg_sidebar_input = TextInput::new("thm_bg_side");
        bg_sidebar_input.set_text(base.background_sidebar.to_hex());
        let mut accent_input = TextInput::new("thm_accent");
        accent_input.set_text(base.accent_primary.to_hex());
        let mut text_primary_input = TextInput::new("thm_fg1");
        text_primary_input.set_text(base.text_primary.to_hex());
        let mut text_secondary_input = TextInput::new("thm_fg2");
        text_secondary_input.set_text(base.text_secondary.to_hex());
        let mut grid_alt_input = TextInput::new("thm_grid");
        grid_alt_input.set_text(base.grid_alternate.to_hex());

        Self {
            theme_name_input,
            bg_main_input,
            bg_card_input,
            bg_sidebar_input,
            accent_input,
            text_primary_input,
            text_secondary_input,
            grid_alt_input,
            error: None,
            save_base_dir: base_dir.map(Path::to_path_buf),
            last_saved_path: None,
        }
    }

    pub fn build_preset(&self) -> Result<ThemePreset, String> {
        let name = self.theme_name_input.text().trim();
        if name.is_empty() {
            return Err("Theme name is required".to_string());
        }
        Ok(ThemePreset {
            name: name.to_string(),
            background_main: RgbColor::from_hex(self.bg_main_input.text())
                .map_err(|e| e.to_string())?,
            background_card: RgbColor::from_hex(self.bg_card_input.text())
                .map_err(|e| e.to_string())?,
            background_sidebar: RgbColor::from_hex(self.bg_sidebar_input.text())
                .map_err(|e| e.to_string())?,
            accent_primary: RgbColor::from_hex(self.accent_input.text())
                .map_err(|e| e.to_string())?,
            text_primary: RgbColor::from_hex(self.text_primary_input.text())
                .map_err(|e| e.to_string())?,
            text_secondary: RgbColor::from_hex(self.text_secondary_input.text())
                .map_err(|e| e.to_string())?,
            grid_alternate: RgbColor::from_hex(self.grid_alt_input.text())
                .map_err(|e| e.to_string())?,
        })
    }

    pub fn primary_contrast_ratio(&self) -> Result<f64, String> {
        let p = self.build_preset()?;
        Ok(p.text_primary.contrast_ratio(p.background_main))
    }

    pub fn secondary_contrast_ratio(&self) -> Result<f64, String> {
        let p = self.build_preset()?;
        Ok(p.text_secondary.contrast_ratio(p.background_card))
    }

    pub fn wcag_status_label(&self) -> String {
        match (
            self.primary_contrast_ratio(),
            self.secondary_contrast_ratio(),
        ) {
            (Ok(r1), Ok(r2)) => {
                let pass = r1 >= MIN_PRIMARY_CONTRAST_RATIO && r2 >= MIN_SECONDARY_CONTRAST_RATIO;
                format!(
                    "WCAG {}: Primary {:.2}:1 (min {:.1}:1) | Secondary {:.2}:1 (min {:.1}:1)",
                    if pass { "PASS AA" } else { "FAIL" },
                    r1,
                    MIN_PRIMARY_CONTRAST_RATIO,
                    r2,
                    MIN_SECONDARY_CONTRAST_RATIO
                )
            }
            (Err(e), _) | (_, Err(e)) => format!("Invalid color: {e}"),
        }
    }

    pub fn validate_wcag(&self) -> Result<ThemePreset, String> {
        let preset = self.build_preset()?;
        validate_wcag_contrast(&preset).map_err(|e| e.to_string())?;
        Ok(preset)
    }

    pub fn to_toml_string(&self) -> Result<String, String> {
        let p = self.validate_wcag()?;
        Ok(format!(
            "name = {:?}\nbg_main = {:?}\nbg_card = {:?}\nbg_sidebar = {:?}\naccent = {:?}\ntext_primary = {:?}\ntext_secondary = {:?}\ngrid_alt = {:?}\n",
            p.name,
            p.background_main.to_hex(),
            p.background_card.to_hex(),
            p.background_sidebar.to_hex(),
            p.accent_primary.to_hex(),
            p.text_primary.to_hex(),
            p.text_secondary.to_hex(),
            p.grid_alternate.to_hex(),
        ))
    }

    /// Writes `<base_dir>/themes/<safe_stem>.toml` cleanly so [`ThemeRegistry`] resolves the custom theme.
    pub fn save_toml_to_base_dir(&self, base_dir: &Path) -> Result<(String, PathBuf), String> {
        let preset = self.validate_wcag()?;
        let safe_stem = sanitize_file_name(preset.name.trim());
        if safe_stem.is_empty()
            || safe_stem.contains('\\')
            || safe_stem.contains('/')
            || safe_stem.contains("..")
            || safe_stem.contains('\0')
        {
            return Err("Theme name must produce a valid filename".to_string());
        }
        let toml_text = format!(
            "name = {:?}\nbg_main = {:?}\nbg_card = {:?}\nbg_sidebar = {:?}\naccent = {:?}\ntext_primary = {:?}\ntext_secondary = {:?}\ngrid_alt = {:?}\n",
            safe_stem,
            preset.background_main.to_hex(),
            preset.background_card.to_hex(),
            preset.background_sidebar.to_hex(),
            preset.accent_primary.to_hex(),
            preset.text_primary.to_hex(),
            preset.text_secondary.to_hex(),
            preset.grid_alternate.to_hex(),
        );
        let themes_dir = base_dir.join("themes");
        std::fs::create_dir_all(&themes_dir)
            .map_err(|e| format!("Failed to create themes directory: {e}"))?;
        if has_reparse_point_in_path(&themes_dir) {
            return Err("Refusing to write theme inside NTFS reparse point directory".to_string());
        }
        let target = resolve_path_strictly_under_root(&themes_dir, &format!("{safe_stem}.toml"))
            .map_err(|e| format!("Unsafe theme path: {e}"))?;
        if target.exists() && has_reparse_point_in_path(&target) {
            return Err("Refusing to overwrite NTFS reparse point theme file".to_string());
        }
        std::fs::write(&target, toml_text.as_bytes())
            .map_err(|e| format!("Failed to save custom theme file: {e}"))?;
        Ok((safe_stem, target))
    }

    pub fn apply_to_draft(&mut self, draft: &mut AppConfig) -> Result<(), String> {
        let preset = match self.validate_wcag() {
            Ok(p) => p,
            Err(e) => {
                self.error = Some(e.clone());
                return Err(e);
            }
        };
        let is_built_in = ThemeRegistry::built_in_names()
            .iter()
            .any(|b| b.eq_ignore_ascii_case(preset.name.trim()));
        if !is_built_in && let Some(ref base) = self.save_base_dir {
            match self.save_toml_to_base_dir(base) {
                Ok((stem, path)) => {
                    self.last_saved_path = Some(path);
                    draft.theme_name = stem;
                }
                Err(e) => {
                    self.error = Some(e.clone());
                    return Err(e);
                }
            }
        } else {
            draft.theme_name = preset.name.clone();
        }
        draft.dark_mode = preset.is_dark();
        self.error = None;
        Ok(())
    }

    pub fn build_draw_list(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) -> MhsResult<()> {
        self.render_into(bounds, palette, draw_list, None)
    }

    pub(crate) fn render_into(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        mut hits: Option<&mut Vec<DialogHit>>,
    ) -> MhsResult<()> {
        let frame = ModalDialogFrame::new(
            "Custom Theme Editor & Live WCAG Preview",
            vec![
                Button::new("thm_ok", "Apply Theme", ButtonVariant::Success).with_width(110.0),
                Button::new("thm_cancel", "Cancel", ButtonVariant::Secondary).with_width(96.0),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let mut y = content.y + 10.0;
        let x_lbl = content.x + 14.0;
        let x_val = content.x + 140.0;
        let w = (content.width - 154.0).max(140.0);

        for (label, id, input) in [
            ("Theme Name:", "thm_name", &self.theme_name_input),
            ("Main Bg (#hex):", "thm_bg_main", &self.bg_main_input),
            ("Card Bg (#hex):", "thm_bg_card", &self.bg_card_input),
            ("Accent (#hex):", "thm_accent", &self.accent_input),
            ("Primary Text:", "thm_fg1", &self.text_primary_input),
            ("Secondary Text:", "thm_fg2", &self.text_secondary_input),
        ] {
            draw_field_label(draw_list, RectF::new(x_lbl, y, 120.0, 22.0), label);
            render_text_input(
                input,
                id,
                RectF::new(x_val, y, w, 22.0),
                palette,
                draw_list,
                &mut hits,
            );
            y += 28.0;
        }

        let status = self.wcag_status_label();
        let passed = self.validate_wcag().is_ok();
        draw_validation_banner(
            draw_list,
            RectF::new(x_lbl, y + 6.0, content.width - 28.0, 24.0),
            self.error.as_deref().unwrap_or(&status),
            !passed || self.error.is_some(),
        );
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct AddBrowserModal {
    pub exe_path_input: TextInput,
    pub error: Option<String>,
}

impl AddBrowserModal {
    pub fn new() -> Self {
        Self {
            exe_path_input: TextInput::new("addbr_path")
                .with_placeholder(r"C:\Program Files\Browser\browser.exe"),
            error: None,
        }
    }

    pub fn apply_to_draft(&mut self, draft: &mut AppConfig) -> Result<(), String> {
        let raw = self.exe_path_input.text().trim().to_string();
        if raw.is_empty() {
            let msg = "Browser executable path cannot be empty".to_string();
            self.error = Some(msg.clone());
            return Err(msg);
        }
        add_custom_browser_path_to_draft(draft, &raw);
        self.error = None;
        Ok(())
    }

    pub(crate) fn render_into(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        mut hits: Option<&mut Vec<DialogHit>>,
    ) -> MhsResult<()> {
        let frame = ModalDialogFrame::new(
            "Select Browser Executable — MHS Download Manager",
            vec![
                Button::new("addbr_ok", "Add Browser", ButtonVariant::Success).with_width(110.0),
                Button::new("addbr_cancel", "Cancel", ButtonVariant::Secondary).with_width(92.0),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 14.0;
        let w = content.width - 28.0;
        draw_field_label(
            draw_list,
            RectF::new(x, content.y + 14.0, w, 20.0),
            "Browser Executable (.exe) path:",
        );
        render_text_input(
            &self.exe_path_input,
            "addbr_path",
            RectF::new(x, content.y + 40.0, w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        if let Some(ref e) = self.error {
            draw_validation_banner(
                draw_list,
                RectF::new(x, content.bottom() - 26.0, w, 22.0),
                e,
                true,
            );
        }
        Ok(())
    }
}

impl Default for AddBrowserModal {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct ShortcutKeysModal {
    pub prevent_dropdown: Dropdown,
    pub force_dropdown: Dropdown,
}

impl ShortcutKeysModal {
    pub fn new(cfg: &AppConfig) -> Self {
        let prevent_opts = vec![
            "Alt".to_string(),
            "Ctrl".to_string(),
            "Shift".to_string(),
            "None".to_string(),
        ];
        let mut prevent_dropdown = Dropdown::new("keys_prevent", prevent_opts.clone());
        let p_idx = prevent_opts
            .iter()
            .position(|k| k.eq_ignore_ascii_case(&cfg.prevent_key_name))
            .unwrap_or(0);
        prevent_dropdown.select(Some(p_idx));

        let force_opts = vec![
            "Ins".to_string(),
            "Ctrl+Alt".to_string(),
            "Shift+Alt".to_string(),
            "None".to_string(),
        ];
        let mut force_dropdown = Dropdown::new("keys_force", force_opts.clone());
        let f_idx = force_opts
            .iter()
            .position(|k| k.eq_ignore_ascii_case(&cfg.force_key_name))
            .unwrap_or(0);
        force_dropdown.select(Some(f_idx));

        Self {
            prevent_dropdown,
            force_dropdown,
        }
    }

    pub fn apply_to_draft(&self, draft: &mut AppConfig) {
        draft.prevent_key_name = self
            .prevent_dropdown
            .selected_text()
            .unwrap_or("Alt")
            .to_string();
        draft.force_key_name = self
            .force_dropdown
            .selected_text()
            .unwrap_or("Ins")
            .to_string();
    }

    pub(crate) fn render_into(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        mut hits: Option<&mut Vec<DialogHit>>,
    ) -> MhsResult<()> {
        let frame = ModalDialogFrame::new(
            "Customize Shortcut Keys — MHS Download Manager",
            vec![
                Button::new("keys_ok", "OK", ButtonVariant::Success).with_width(92.0),
                Button::new("keys_cancel", "Cancel", ButtonVariant::Secondary).with_width(92.0),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 14.0;
        let w = (content.width - 28.0).max(160.0);
        draw_field_label(
            draw_list,
            RectF::new(x, content.y + 16.0, w, 20.0),
            "Hold this key while clicking a link to PREVENT MHS capture:",
        );
        let prev_rect = RectF::new(x, content.y + 40.0, w, 24.0);
        draw_field_label(
            draw_list,
            RectF::new(x, content.y + 82.0, w, 20.0),
            "Hold this key while clicking a link to FORCE MHS capture:",
        );
        let force_rect = RectF::new(x, content.y + 106.0, w, 24.0);

        if self.prevent_dropdown.open {
            render_dropdown(
                &self.force_dropdown,
                "keys_force",
                force_rect,
                palette,
                draw_list,
                &mut hits,
            );
            render_dropdown(
                &self.prevent_dropdown,
                "keys_prevent",
                prev_rect,
                palette,
                draw_list,
                &mut hits,
            );
        } else {
            render_dropdown(
                &self.prevent_dropdown,
                "keys_prevent",
                prev_rect,
                palette,
                draw_list,
                &mut hits,
            );
            render_dropdown(
                &self.force_dropdown,
                "keys_force",
                force_rect,
                palette,
                draw_list,
                &mut hits,
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct ContextMenuModal {
    pub dl_file: Checkbox,
    pub dl_video: Checkbox,
    pub dl_all: Checkbox,
}

impl ContextMenuModal {
    pub fn new(cfg: &AppConfig) -> Self {
        let csv = if cfg.context_menu_items_csv.trim().is_empty() {
            DEFAULT_CONTEXT_MENU_CSV
        } else {
            &cfg.context_menu_items_csv
        };
        let lower = csv.to_ascii_lowercase();
        Self {
            dl_file: Checkbox::new(
                "ctx_dl_file",
                CONTEXT_MENU_CHOICES[0],
                lower.contains("download with mhs"),
            ),
            dl_video: Checkbox::new(
                "ctx_dl_video",
                CONTEXT_MENU_CHOICES[1],
                lower.contains("download video with mhs"),
            ),
            dl_all: Checkbox::new(
                "ctx_dl_all",
                CONTEXT_MENU_CHOICES[2],
                lower.contains("download all links with mhs"),
            ),
        }
    }

    pub fn apply_to_draft(&self, draft: &mut AppConfig) {
        let mut selected = Vec::new();
        if self.dl_file.checked {
            selected.push(CONTEXT_MENU_CHOICES[0]);
        }
        if self.dl_video.checked {
            selected.push(CONTEXT_MENU_CHOICES[1]);
        }
        if self.dl_all.checked {
            selected.push(CONTEXT_MENU_CHOICES[2]);
        }
        draft.context_menu_items_csv = selected.join(",");
    }

    pub(crate) fn render_into(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        mut hits: Option<&mut Vec<DialogHit>>,
    ) -> MhsResult<()> {
        let frame = ModalDialogFrame::new(
            "Customize Browser Context Menu — MHS Download Manager",
            vec![
                Button::new("ctx_ok", "OK", ButtonVariant::Success).with_width(92.0),
                Button::new("ctx_cancel", "Cancel", ButtonVariant::Secondary).with_width(92.0),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 14.0;
        let w = (content.width - 28.0).max(160.0);
        draw_field_label(
            draw_list,
            RectF::new(x, content.y + 14.0, w, 20.0),
            "Select items to display in browser right-click menu:",
        );
        let mut y = content.y + 42.0;
        for (id, cb) in [
            ("ctx_dl_file", &self.dl_file),
            ("ctx_dl_video", &self.dl_video),
            ("ctx_dl_all", &self.dl_all),
        ] {
            render_checkbox(
                cb,
                id,
                RectF::new(x, y, w, 22.0),
                palette,
                draw_list,
                &mut hits,
            );
            y += 28.0;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct DownloadPanelsModal {
    pub show_video_panel: Checkbox,
    pub panel_mini_mode: Checkbox,
    pub panel_skip_auto_start: Checkbox,
    pub min_video_kb_input: TextInput,
    pub error: Option<String>,
}

impl DownloadPanelsModal {
    pub fn new(cfg: &AppConfig) -> Self {
        let mut min_video_kb_input = TextInput::new("dp_min_kb").with_placeholder("300");
        min_video_kb_input.set_text(cfg.min_video_size_kb.max(0).to_string());
        Self {
            show_video_panel: Checkbox::new(
                "dp_show_panel",
                "Show floating MHS video download icon on web players",
                cfg.show_video_floating_panel,
            ),
            panel_mini_mode: Checkbox::new(
                "dp_mini_mode",
                "Mini mode (compact corner download badge)",
                cfg.panel_mini_mode,
            ),
            panel_skip_auto_start: Checkbox::new(
                "dp_skip_auto",
                "Don't start downloading from web players automatically",
                cfg.panel_skip_auto_start,
            ),
            min_video_kb_input,
            error: None,
        }
    }

    pub fn apply_to_draft(&mut self, draft: &mut AppConfig) -> Result<(), String> {
        let kb: i32 = self
            .min_video_kb_input
            .text()
            .trim()
            .parse()
            .map_err(|_| "Minimum video size must be an integer (KB)".to_string())?;
        if !(0..=500_000).contains(&kb) {
            let msg = "Minimum video size must be in 0..=500000 KB".to_string();
            self.error = Some(msg.clone());
            return Err(msg);
        }
        draft.show_video_floating_panel = self.show_video_panel.checked;
        draft.panel_mini_mode = self.panel_mini_mode.checked;
        draft.panel_skip_auto_start = self.panel_skip_auto_start.checked;
        draft.min_video_size_kb = kb;
        self.error = None;
        Ok(())
    }

    pub(crate) fn render_into(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        mut hits: Option<&mut Vec<DialogHit>>,
    ) -> MhsResult<()> {
        let frame = ModalDialogFrame::new(
            "Customize Download Panels in Browsers",
            vec![
                Button::new("dp_ok", "OK", ButtonVariant::Success).with_width(92.0),
                Button::new("dp_cancel", "Cancel", ButtonVariant::Secondary).with_width(92.0),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 14.0;
        let w = (content.width - 28.0).max(160.0);
        let mut y = content.y + 16.0;
        for (id, cb) in [
            ("dp_show_panel", &self.show_video_panel),
            ("dp_mini_mode", &self.panel_mini_mode),
            ("dp_skip_auto", &self.panel_skip_auto_start),
        ] {
            render_checkbox(
                cb,
                id,
                RectF::new(x, y, w, 22.0),
                palette,
                draw_list,
                &mut hits,
            );
            y += 28.0;
        }
        y += 6.0;
        draw_field_label(
            draw_list,
            RectF::new(x, y, 250.0, 24.0),
            "Minimum video size to show panel (KB):",
        );
        render_text_input(
            &self.min_video_kb_input,
            "dp_min_kb",
            RectF::new(x + 258.0, y, 110.0, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        if let Some(ref e) = self.error {
            draw_validation_banner(
                draw_list,
                RectF::new(x, content.bottom() - 26.0, w, 22.0),
                e,
                true,
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct ArchivePasswordsModal {
    pub password_input: TextInput,
}

impl ArchivePasswordsModal {
    pub fn new() -> Self {
        Self {
            password_input: TextInput::new("arch_pwd")
                .with_password_mode(true)
                .with_placeholder("Add archive password..."),
        }
    }

    pub(crate) fn render_into(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        saved_count: usize,
        mut hits: Option<&mut Vec<DialogHit>>,
    ) -> MhsResult<()> {
        let frame = ModalDialogFrame::new(
            "Saved Archive Passwords (DPAPI Vault) — MHS Download Manager",
            vec![Button::new("arch_close", "Close", ButtonVariant::Secondary).with_width(96.0)],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 14.0;
        let w = (content.width - 28.0).max(160.0);
        draw_list.draw_text(
            RectF::new(x, content.y + 12.0, w, 38.0),
            &format!(
                "Stored archive passwords (encrypted via Windows DPAPI): {saved_count}\nPasswords are tried in MRU order when auto-extracting protected archives."
            ),
            TextDrawStyle::default()
                .with_size(12.0)
                .with_word_wrapping(true)
                .with_trim(false),
            ColorToken::TextPrimary,
        );
        draw_field_label(
            draw_list,
            RectF::new(x, content.y + 62.0, w, 20.0),
            "Add password:",
        );
        let box_w = (w - 102.0).max(120.0);
        render_text_input(
            &self.password_input,
            "arch_pwd",
            RectF::new(x, content.y + 84.0, box_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "arch_add",
            "Add",
            ButtonVariant::Primary,
            RectF::new(x + box_w + 8.0, content.y + 83.0, 92.0, 26.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "arch_clear",
            "Clear All Saved Passwords",
            ButtonVariant::Danger,
            RectF::new(x, content.y + 124.0, 210.0, 28.0),
            palette,
            draw_list,
            &mut hits,
        );
        Ok(())
    }
}

impl Default for ArchivePasswordsModal {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct HostLimitsModal {
    pub host_input: TextInput,
    pub conns_input: TextInput,
    pub selected_index: Option<usize>,
    pub scroll_offset: usize,
    pub error: Option<String>,
}

impl HostLimitsModal {
    pub fn new() -> Self {
        let mut conns_input = TextInput::new("hl_conns").with_placeholder("16");
        conns_input.set_text("16");
        Self {
            host_input: TextInput::new("hl_host").with_placeholder("cdn.example.com"),
            conns_input,
            selected_index: None,
            scroll_offset: 0,
            error: None,
        }
    }

    pub fn scroll_by(&mut self, delta_rows: isize, total_rows: usize, visible_rows: usize) {
        let max_off = total_rows.saturating_sub(visible_rows.max(1));
        self.scroll_offset =
            (self.scroll_offset as isize + delta_rows).clamp(0, max_off as isize) as usize;
    }

    pub(crate) fn render_into(
        &mut self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        limits: &[HostConnectionLimit],
        mut hits: Option<&mut Vec<DialogHit>>,
    ) -> MhsResult<()> {
        let frame = ModalDialogFrame::new(
            "Per-Host Connection Limits (1..128)",
            vec![Button::new("hl_done", "Done", ButtonVariant::Success).with_width(100.0)],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 14.0;
        let w = (content.width - 28.0).max(160.0);
        let list_rect = RectF::new(x, content.y + 12.0, w, (content.height - 102.0).max(80.0));
        draw_list.fill_rect(list_rect, ColorToken::BackgroundCard);
        draw_list.stroke_rect(list_rect, 1.0, ColorToken::ButtonBorder);

        let hdr = RectF::new(
            list_rect.x + 1.0,
            list_rect.y + 1.0,
            list_rect.width - 2.0,
            22.0,
        );
        draw_list.fill_rect(hdr, ColorToken::GridHeaderBackground);
        draw_list.draw_text(
            RectF::new(hdr.x + 8.0, hdr.y, hdr.width * 0.65, hdr.height),
            "Host Pattern (e.g. github.com)",
            TextDrawStyle::default().with_size(11.5).with_weight(600),
            ColorToken::GridHeaderText,
        );
        draw_list.draw_text(
            RectF::new(
                hdr.x + hdr.width * 0.65,
                hdr.y,
                hdr.width * 0.35 - 8.0,
                hdr.height,
            ),
            "Max Connections",
            TextDrawStyle::default().with_size(11.5).with_weight(600),
            ColorToken::GridHeaderText,
        );

        let body_rect = RectF::from_ltrb(
            list_rect.x + 1.0,
            hdr.bottom(),
            list_rect.right() - 1.0,
            list_rect.bottom() - 1.0,
        );
        let row_h = 22.0f32;
        let visible_rows = ((body_rect.height - 2.0) / row_h).floor().max(1.0) as usize;
        let max_off = limits.len().saturating_sub(visible_rows);
        if self.scroll_offset > max_off {
            self.scroll_offset = max_off;
        }
        let needs_scroll = limits.len() > visible_rows;
        let row_w = if needs_scroll {
            (body_rect.width - PAGE_SCROLLBAR_WIDTH - 2.0).max(80.0)
        } else {
            body_rect.width - 2.0
        };

        draw_list.push_clip(body_rect);
        let mut ry = body_rect.y + 2.0;
        for (idx, lim) in limits
            .iter()
            .enumerate()
            .skip(self.scroll_offset)
            .take(visible_rows)
        {
            let row_rect = RectF::new(body_rect.x + 1.0, ry, row_w, 21.0);
            if self.selected_index == Some(idx) {
                draw_list.fill_rect(row_rect, ColorToken::GridRowSelectedFill);
            }
            draw_list.draw_text(
                RectF::new(
                    row_rect.x + 8.0,
                    row_rect.y,
                    row_rect.width * 0.65,
                    row_rect.height,
                ),
                &lim.host_pattern,
                TextDrawStyle::default().with_size(12.0),
                ColorToken::TextPrimary,
            );
            draw_list.draw_text(
                RectF::new(
                    row_rect.x + row_rect.width * 0.65,
                    row_rect.y,
                    row_rect.width * 0.35 - 8.0,
                    row_rect.height,
                ),
                &lim.max_connections.to_string(),
                TextDrawStyle::default().with_size(12.0),
                ColorToken::TextPrimary,
            );
            super::record_action_hit(&mut hits, row_rect, format!("hl_row:{idx}"));
            ry += row_h;
        }
        if needs_scroll {
            let sb_rect = RectF::new(
                body_rect.right() - PAGE_SCROLLBAR_WIDTH,
                body_rect.y,
                PAGE_SCROLLBAR_WIDTH,
                body_rect.height,
            );
            draw_table_scrollbar(
                sb_rect,
                body_rect,
                self.scroll_offset,
                visible_rows,
                limits.len(),
                "hl_scroll_up",
                "hl_scroll_down",
                draw_list,
                &mut hits,
            );
        }
        draw_list.pop_clip();

        let bar_y = list_rect.bottom() + 10.0;
        let host_w = (w - 220.0).max(110.0);
        render_text_input(
            &self.host_input,
            "hl_host",
            RectF::new(x, bar_y, host_w, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_text_input(
            &self.conns_input,
            "hl_conns",
            RectF::new(x + host_w + 8.0, bar_y, 64.0, 24.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "hl_add",
            "Add",
            ButtonVariant::Primary,
            RectF::new(x + host_w + 78.0, bar_y - 1.0, 68.0, 26.0),
            palette,
            draw_list,
            &mut hits,
        );
        render_action_button(
            "hl_del",
            "Del",
            ButtonVariant::Danger,
            RectF::new(x + host_w + 152.0, bar_y - 1.0, 64.0, 26.0),
            palette,
            draw_list,
            &mut hits,
        );
        if let Some(ref e) = self.error {
            draw_validation_banner(
                draw_list,
                RectF::new(x, content.bottom() - 26.0, w, 22.0),
                e,
                true,
            );
        }
        Ok(())
    }
}

impl Default for HostLimitsModal {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct VersionSwitchConfirmModal {
    pub tag_name: String,
    pub target_version: String,
    pub current_version: String,
    pub direction: VersionSwitchDirection,
    pub install_mode: InstallMode,
    pub has_sha256: bool,
    pub asset_name: String,
    pub asset_size: i64,
    pub allow_reinstall: bool,
}

impl Default for VersionSwitchConfirmModal {
    fn default() -> Self {
        let cur = env!("CARGO_PKG_VERSION").to_string();
        Self {
            tag_name: format!("v{cur}"),
            target_version: cur.clone(),
            current_version: cur,
            direction: VersionSwitchDirection::Upgrade,
            install_mode: InstallMode::Portable,
            has_sha256: true,
            asset_name: String::new(),
            asset_size: 0,
            allow_reinstall: false,
        }
    }
}

impl VersionSwitchConfirmModal {
    pub fn from_entry(
        entry: &ReleaseCatalogEntry,
        current_version: &str,
        install_mode: InstallMode,
    ) -> Self {
        let cur = normalize_version_string(if current_version.trim().is_empty() {
            env!("CARGO_PKG_VERSION")
        } else {
            current_version
        });
        let target_ver = normalize_version_string(if entry.version.trim().is_empty() {
            &entry.tag_name
        } else {
            &entry.version
        });
        let direction = entry.direction.unwrap_or_else(|| {
            if entry.is_current {
                VersionSwitchDirection::Reinstall
            } else {
                classify_version_switch(&target_ver, &cur)
            }
        });
        let (asset_name, asset_size) = entry
            .primary_asset
            .as_ref()
            .map_or((String::new(), 0), |a| (a.name.clone(), a.size));
        Self {
            tag_name: if entry.tag_name.trim().is_empty() {
                format!("v{target_ver}")
            } else {
                entry.tag_name.clone()
            },
            target_version: target_ver,
            current_version: cur,
            direction,
            install_mode,
            has_sha256: entry.has_verified_checksum_source(),
            asset_name,
            asset_size,
            allow_reinstall: direction == VersionSwitchDirection::Reinstall,
        }
    }

    pub fn for_quick_rollback(
        previous_version: &str,
        current_version: &str,
        install_mode: InstallMode,
        catalog: &[ReleaseCatalogEntry],
    ) -> Self {
        let prev_norm = normalize_version_string(previous_version);
        if let Some(entry) = catalog.iter().find(|r| {
            normalize_version_string(&r.version).eq_ignore_ascii_case(&prev_norm)
                || normalize_version_string(&r.tag_name).eq_ignore_ascii_case(&prev_norm)
        }) {
            return Self::from_entry(entry, current_version, install_mode);
        }
        let cur = normalize_version_string(if current_version.trim().is_empty() {
            env!("CARGO_PKG_VERSION")
        } else {
            current_version
        });
        let direction = classify_version_switch(&prev_norm, &cur);
        Self {
            tag_name: format!("v{prev_norm}"),
            target_version: prev_norm,
            current_version: cur,
            direction,
            install_mode,
            has_sha256: true,
            asset_name: String::new(),
            asset_size: 0,
            allow_reinstall: direction == VersionSwitchDirection::Reinstall,
        }
    }

    pub fn is_legacy_setup_rollback(&self) -> bool {
        self.direction == VersionSwitchDirection::Rollback
            && self.install_mode == InstallMode::InstalledSetup
            && compare_semver(&self.target_version, "2.2.0").is_lt()
    }

    pub fn build_draw_list(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) -> MhsResult<()> {
        self.render_into(bounds, palette, draw_list, None)
    }

    pub(crate) fn render_into(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        mut hits: Option<&mut Vec<DialogHit>>,
    ) -> MhsResult<()> {
        let (title, badge_label, badge_tok, confirm_variant) = match self.direction {
            VersionSwitchDirection::Upgrade => (
                "Confirm Version Upgrade",
                "UPGRADE",
                ColorToken::AccentPrimary,
                ButtonVariant::Primary,
            ),
            VersionSwitchDirection::Rollback => (
                "Confirm Version Rollback",
                "ROLLBACK",
                ColorToken::AccentAmber,
                ButtonVariant::Danger,
            ),
            VersionSwitchDirection::Reinstall => (
                "Confirm Version Reinstall",
                "REINSTALL",
                ColorToken::AccentCyan,
                ButtonVariant::Primary,
            ),
        };
        let frame = ModalDialogFrame::new(
            title,
            vec![
                Button::new("vsw_confirm", "Confirm & Switch Now", confirm_variant)
                    .with_width(174.0),
                Button::new("vsw_cancel", "Cancel", ButtonVariant::Secondary).with_width(96.0),
            ],
        );
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
        let x = content.x + 14.0;
        let w = (content.width - 28.0).max(200.0);
        let mut y = content.y + 12.0;

        let banner = RectF::new(x, y, w, 34.0);
        draw_list.fill_rounded_rect(banner, 5.0, ThemeColor::with_alpha(badge_tok, 0.14));
        draw_list.stroke_rounded_rect(banner, 5.0, 1.0, badge_tok);

        let pill = RectF::new(banner.x + 8.0, banner.y + 6.0, 86.0, 22.0);
        draw_list.fill_rounded_rect(pill, 4.0, badge_tok);
        draw_list.draw_text(
            pill,
            badge_label,
            TextDrawStyle::default()
                .with_size(11.0)
                .with_weight(700)
                .with_alignment(TextAlignment::Center),
            ColorToken::CloseTextHot,
        );
        draw_list.draw_text(
            RectF::new(
                pill.right() + 10.0,
                banner.y,
                (banner.width - 112.0).max(120.0),
                banner.height,
            ),
            &format!("v{}  ->  {}", self.current_version, self.tag_name),
            TextDrawStyle::default()
                .with_size(12.5)
                .with_weight(700)
                .with_alignment(TextAlignment::Leading),
            ColorToken::TextPrimary,
        );
        y += 44.0;

        let pkg_summary = if self.asset_name.is_empty() {
            match self.install_mode {
                InstallMode::Portable => "Portable Standalone (verified on download)".to_string(),
                InstallMode::InstalledSetup => {
                    "Windows Setup Installer (verified on download)".to_string()
                }
            }
        } else {
            format!(
                "{} ({})",
                self.asset_name,
                format_bytes_compact(self.asset_size)
            )
        };
        draw_kv_row(draw_list, x, y, w, "Package:", &pkg_summary);
        y += 22.0;

        let verify_text = if self.has_sha256 {
            "SHA-256 Verified (official GitHub SHA256SUMS.txt enforced before swap)"
        } else {
            "SHA-256 verification required before swap"
        };
        draw_kv_row(draw_list, x, y, w, "Integrity:", verify_text);
        y += 26.0;

        let summary_h = if self.direction == VersionSwitchDirection::Rollback {
            54.0
        } else {
            72.0
        };
        draw_list.draw_text(
            RectF::new(x, y, w, summary_h),
            "Zero-bloat cleanup: old version files and temporary staging folders are removed automatically (0 B leftover). Your download list, settings, and encrypted vault are preserved.",
            TextDrawStyle::default()
                .with_size(11.5)
                .with_word_wrapping(true)
                .with_trim(false),
            ColorToken::TextPrimary,
        );
        y += summary_h + 6.0;

        if self.direction == VersionSwitchDirection::Rollback {
            let note_h = (content.bottom() - y - 8.0).max(58.0);
            let note_rect = RectF::new(x, y, w, note_h);
            draw_list.fill_rounded_rect(
                note_rect,
                5.0,
                ThemeColor::with_alpha(ColorToken::AccentAmber, 0.12),
            );
            draw_list.stroke_rounded_rect(note_rect, 5.0, 1.0, ColorToken::AccentAmber);
            let mut note = String::from(
                "Notifications: While rolled back, you will only be notified once if a brand-new release ships on GitHub (never nagged repeatedly).",
            );
            if self.is_legacy_setup_rollback() {
                note.push_str(
                    "\nLegacy Setup (< v2.2.0): Final staging cleanup completes safely on reboot or next return to v2.2.0+.",
                );
            }
            draw_list.draw_text(
                note_rect.inset(8.0, 6.0),
                &note,
                TextDrawStyle::default()
                    .with_size(11.0)
                    .with_word_wrapping(true)
                    .with_trim(false),
                ColorToken::TextPrimary,
            );
        }

        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingUpdateUiFeedback {
    ManualCheck,
    CatalogRefresh,
    CleanStaging,
}

// ============================================================================
// OptionsDialog
// ============================================================================

#[derive(Debug)]
pub struct OptionsDialog {
    pub original: AppConfig,
    pub draft: AppConfig,
    pub tab_strip: TabStrip,
    active_tab: OptionsTab,
    pub theme_names: Vec<String>,
    pub validation_error: Option<String>,
    pub status_banner: Option<(String, bool)>,
    pub active_sub_modal: Option<OptionsSubModalKind>,
    pub site_login_modal: SiteLoginModal,
    pub category_modal: CategoryEditorModal,
    pub proxy_bypass_modal: ProxyBypassModal,
    pub filetypes_modal: FileTypesExclusionsModal,
    pub debrid_modal: DebridAccountModal,
    pub browser_modal: BrowserIntegrationModal,
    pub custom_theme_modal: CustomThemeWcagModal,
    pub add_browser_modal: AddBrowserModal,
    pub keys_modal: ShortcutKeysModal,
    pub context_menu_modal: ContextMenuModal,
    pub download_panels_modal: DownloadPanelsModal,
    pub archive_passwords_modal: ArchivePasswordsModal,
    pub host_limits_modal: HostLimitsModal,
    pub version_switch_modal: VersionSwitchConfirmModal,

    // Tab 0: General
    pub hotkey_input: TextInput,
    pub browsers_clb: CheckedListBox,
    pub lang_dropdown: Dropdown,
    pub scale_dropdown: Dropdown,
    pub speed_unit_dropdown: Dropdown,

    // Tab 1: File types
    pub ft_types_input: TextInput,
    pub ft_excl_sites_input: TextInput,
    pub ft_min_size_input: TextInput,

    // Tab 2: Save to
    pub cat_dropdown: Dropdown,
    pub selected_category_index: usize,
    pub cat_exts_input: TextInput,
    pub cat_dir_input: TextInput,
    pub tmp_dir_input: TextInput,

    // Tab 3: Downloads
    pub theme_dropdown: Dropdown,
    pub extract_subfolder_dropdown: Dropdown,
    pub dup_mode_dropdown: Dropdown,
    pub av_exe_input: TextInput,
    pub av_args_input: TextInput,
    pub native_ext_id_input: TextInput,

    // Tab 4: Connection
    pub conn_profile_dropdown: Dropdown,
    pub conn_max_input: TextInput,
    pub retry_sec_input: TextInput,
    pub max_retries_input: TextInput,
    pub glob_spd_input: TextInput,
    pub ua_input: TextInput,
    pub quota_mb_input: TextInput,
    pub quota_hrs_input: TextInput,
    pub quota_used_bytes: u64,

    // Tab 5: Proxy / Socks
    pub proxy_host_input: TextInput,
    pub proxy_port_input: TextInput,
    pub proxy_user_input: TextInput,
    pub proxy_pass_input: TextInput,
    pub socks_host_input: TextInput,
    pub socks_port_input: TextInput,
    pub pac_url_input: TextInput,
    pub dns_mode_dropdown: Dropdown,
    pub doh_provider_dropdown: Dropdown,
    pub custom_doh_input: TextInput,
    pub plain_dns_input: TextInput,
    pub nextdns_input: TextInput,

    // Tab 6: Sites Logins
    pub selected_login_index: Option<usize>,
    pub sites_logins_scroll_offset: usize,
    pub login_quick_srv: TextInput,
    pub login_quick_user: TextInput,
    pub login_quick_pass: TextInput,

    // Tab 7: Dial Up / VPN
    pub dial_conn_input: TextInput,
    pub bind_adapter_dropdown: Dropdown,

    // Tab 8: Sounds
    pub sound_complete_input: TextInput,
    pub sound_error_input: TextInput,

    // Tab 9: Debrid & Vault
    pub selected_debrid_index: Option<usize>,
    pub debrid_scroll_offset: usize,
    pub debrid_prov_dropdown: Dropdown,
    pub debrid_tok_input: TextInput,
    pub purge_vault_confirm_open: bool,
    pub vault_was_purged: bool,

    // Tab 10: Updates & P2P
    pub tor_port_input: TextInput,
    pub tor_blocklist_input: TextInput,
    pub update_status: UpdateStatusView,
    pub selected_release_index: Option<usize>,
    pub releases_scroll_offset: usize,
    catalog_auto_fetch_requested: bool,
    pending_update_feedback: Option<PendingUpdateUiFeedback>,

    // Per-tab scrolling, hover/press visual feedback, and side-effect queue
    pub tab_scroll_y: [f32; 11],
    last_tab_content_heights: [f32; 11],
    last_page_rect: RectF,
    last_browsers_clb_rect: RectF,
    last_logins_table_rect: RectF,
    last_debrid_table_rect: RectF,
    last_releases_table_rect: RectF,
    pub hovered_action_id: Option<String>,
    pub pressed_action_id: Option<String>,
    pending_side_effects: Vec<OptionsSideEffect>,
    pub pending_browse_folder_target: Option<&'static str>,
    pub pending_browse_file_target: Option<&'static str>,

    dirty_inputs: BTreeSet<&'static str>,
    numeric_input_errors: Vec<(&'static str, String)>,
    downloads_root: PathBuf,
    base_dir: Option<PathBuf>,
}

type OpenDropdownOverlay<'a> = (&'a Dropdown, &'static str, RectF);

impl OptionsDialog {
    pub fn new(live_config: &AppConfig, base_dir: Option<&Path>) -> Self {
        let mut draft = live_config.clone();
        let downloads_root = base_dir.map(|p| p.join("Downloads")).unwrap_or_else(|| {
            std::env::var_os("USERPROFILE")
                .map(PathBuf::from)
                .map(|p| p.join("Downloads"))
                .unwrap_or_else(|| PathBuf::from("Downloads"))
        });
        if draft.categories.is_empty() {
            draft.categories = AppConfig::default_categories(&downloads_root);
        }
        if draft.debrid_accounts.is_empty() {
            draft.debrid_accounts = AppConfig::default_debrid_accounts();
        }
        let tabs: Vec<TabItem> = OptionsTab::ALL
            .iter()
            .map(|t| TabItem::new(t.id(), t.title()))
            .collect();
        let registry = ThemeRegistry::new(base_dir);
        let theme_names = registry.list_available_theme_names();

        let browsers_items = build_browser_clb_items(&draft);
        let browsers_clb = CheckedListBox::new("opt_gen_browsers", browsers_items, 4);

        let mut lang_dropdown = Dropdown::new(
            "opt_gen_lang",
            SUPPORTED_LANGUAGES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        )
        .with_open_upward(true)
        .with_item_height(21.0);
        let iso = extract_language_iso(&draft.language_code);
        let lang_idx = SUPPORTED_LANGUAGES
            .iter()
            .position(|entry| extract_language_iso(entry).eq_ignore_ascii_case(iso))
            .unwrap_or(0);
        lang_dropdown.select(Some(lang_idx));

        let mut scale_dropdown = Dropdown::new(
            "opt_gen_scale",
            UI_SCALE_LABELS.iter().map(|s| (*s).to_string()).collect(),
        )
        .with_open_upward(true)
        .with_item_height(24.0);
        let scale_target = format!("{}%", draft.ui_scale_percent);
        let scale_idx = UI_SCALE_LABELS
            .iter()
            .position(|s| *s == scale_target)
            .unwrap_or(1);
        scale_dropdown.select(Some(scale_idx));

        let mut speed_unit_dropdown = Dropdown::new(
            "opt_gen_speed_unit",
            SPEED_UNIT_LABELS.iter().map(|s| (*s).to_string()).collect(),
        )
        .with_open_upward(true)
        .with_item_height(24.0);
        speed_unit_dropdown.select(Some(usize::from(
            normalize_speed_unit(&draft.default_speed_unit) == SPEED_UNIT_BITS_PER_SEC,
        )));

        let mut hotkey_input = TextInput::new("opt_gen_hotkey");
        hotkey_input.set_text(&draft.global_hotkey_spec);

        let mut ft_types_input = TextInput::new("opt_ft_types").with_multiline(true);
        ft_types_input.set_text(&draft.auto_capture_extensions);
        let mut ft_excl_sites_input = TextInput::new("opt_ft_excl_sites").with_multiline(true);
        ft_excl_sites_input.set_text(&draft.excluded_sites_space_separated);
        let mut ft_min_size_input = TextInput::new("opt_ft_min_kb");
        ft_min_size_input.set_text(draft.capture_min_size_kb.clamp(0, 1_000_000).to_string());

        let cat_names: Vec<String> = draft.categories.iter().map(|c| c.name.clone()).collect();
        let cat_dropdown = Dropdown::new("opt_save_cat", cat_names);
        let mut cat_exts_input = TextInput::new("opt_save_cat_exts");
        let mut cat_dir_input = TextInput::new("opt_save_cat_dir");
        let mut tmp_dir_input = TextInput::new("opt_save_tmp_dir");
        tmp_dir_input.set_text(&draft.temporary_directory);

        let mut theme_dropdown =
            Dropdown::new("opt_dl_theme", theme_names.clone()).with_item_height(20.0);
        let thm_idx = theme_names
            .iter()
            .position(|n| n.eq_ignore_ascii_case(&draft.theme_name))
            .unwrap_or(0);
        theme_dropdown.select(Some(thm_idx));

        let sub_opts = vec!["Smart".into(), "Always".into(), "Never".into()];
        let mut extract_subfolder_dropdown = Dropdown::new("opt_dl_sub", sub_opts.clone());
        let sub_idx = sub_opts
            .iter()
            .position(|s| s.eq_ignore_ascii_case(&draft.extract_subfolder_mode))
            .unwrap_or(0);
        extract_subfolder_dropdown.select(Some(sub_idx));

        let mut dup_mode_dropdown = Dropdown::new(
            "opt_dl_dup",
            vec![
                "Auto-rename new file with number (file_2.ext)".into(),
                "Overwrite existing file".into(),
            ],
        );
        dup_mode_dropdown.select(Some(usize::from(draft.duplicate_file_mode == 1)));

        let mut av_exe_input = TextInput::new("opt_dl_av_exe");
        av_exe_input.set_text(&draft.virus_scanner_exe);
        let mut av_args_input = TextInput::new("opt_dl_av_args");
        av_args_input.set_text(if draft.virus_scanner_args.trim().is_empty() {
            "\"%1\""
        } else {
            &draft.virus_scanner_args
        });
        let native_ext_id_input =
            TextInput::new("opt_dl_native_ext_id").with_placeholder("32-char Extension ID");

        let mut conn_profile_dropdown = Dropdown::new(
            "opt_conn_profile",
            CONNECTION_PROFILES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        );
        let cp_idx = CONNECTION_PROFILES
            .iter()
            .position(|p| p.eq_ignore_ascii_case(&draft.connection_profile))
            .unwrap_or(0);
        conn_profile_dropdown.select(Some(cp_idx));

        let mut conn_max_input = TextInput::new("opt_conn_max");
        conn_max_input.set_text(draft.default_max_connections.clamp(1, 128).to_string());

        let mut retry_sec_input = TextInput::new("opt_conn_retry_sec");
        retry_sec_input.set_text(
            if draft.auto_retry_interval_sec > 0 {
                draft.auto_retry_interval_sec
            } else {
                10
            }
            .to_string(),
        );
        let mut max_retries_input = TextInput::new("opt_conn_max_ret");
        max_retries_input.set_text(draft.max_retry_attempts.clamp(0, 999).to_string());
        let mut glob_spd_input = TextInput::new("opt_conn_glob_spd");
        glob_spd_input.set_text(draft.global_speed_limit_kb.max(16).to_string());
        let mut ua_input = TextInput::new("opt_conn_ua");
        ua_input.set_text(&draft.default_user_agent);
        let mut quota_mb_input = TextInput::new("opt_conn_quota_mb");
        quota_mb_input.set_text(draft.quota_limit_megabytes.max(10).to_string());
        let mut quota_hrs_input = TextInput::new("opt_conn_quota_hrs");
        quota_hrs_input.set_text(draft.quota_window_hours.clamp(1, 720).to_string());
        let quota_used_bytes = compute_rolling_quota_used_bytes(&draft);

        let mut proxy_host_input = TextInput::new("opt_prx_host");
        proxy_host_input.set_text(&draft.proxy_address);
        let mut proxy_port_input = TextInput::new("opt_prx_port");
        proxy_port_input.set_text(
            if draft.proxy_port > 0 {
                draft.proxy_port
            } else {
                8080
            }
            .to_string(),
        );
        let mut proxy_user_input = TextInput::new("opt_prx_user");
        proxy_user_input.set_text(&draft.proxy_user);
        let mut proxy_pass_input = TextInput::new("opt_prx_pass").with_password_mode(true);
        proxy_pass_input.set_text(draft.proxy_password.expose());

        let mut socks_host_input = TextInput::new("opt_prx_socks_host");
        socks_host_input.set_text(&draft.socks_host);
        let mut socks_port_input = TextInput::new("opt_prx_socks_port");
        socks_port_input.set_text(
            if draft.socks_port > 0 {
                draft.socks_port
            } else {
                1080
            }
            .to_string(),
        );
        let mut pac_url_input = TextInput::new("opt_prx_pac");
        pac_url_input.set_text(&draft.pac_script_url);

        let dns_modes = vec!["System".into(), "PlainDNS".into(), "EncryptedDoH".into()];
        let mut dns_mode_dropdown =
            Dropdown::new("opt_prx_dns_mode", dns_modes.clone()).with_open_upward(true);
        let dm_idx = dns_modes
            .iter()
            .position(|m| m.eq_ignore_ascii_case(&draft.dns_mode))
            .unwrap_or(0);
        dns_mode_dropdown.select(Some(dm_idx));

        let doh_provs = vec![
            "Cloudflare".into(),
            "Google".into(),
            "Quad9".into(),
            "AdGuard".into(),
            "NextDNS".into(),
            "Custom".into(),
        ];
        let mut doh_provider_dropdown =
            Dropdown::new("opt_prx_doh_prov", doh_provs.clone()).with_open_upward(true);
        let dp_idx = doh_provs
            .iter()
            .position(|p| p.eq_ignore_ascii_case(&draft.dns_provider))
            .unwrap_or(0);
        doh_provider_dropdown.select(Some(dp_idx));

        let mut custom_doh_input = TextInput::new("opt_prx_doh_url");
        custom_doh_input.set_text(&draft.custom_doh_url);
        let mut plain_dns_input = TextInput::new("opt_prx_plain_dns");
        plain_dns_input.set_text(if draft.plain_dns_server.trim().is_empty() {
            "1.1.1.1"
        } else {
            &draft.plain_dns_server
        });
        let mut nextdns_input = TextInput::new("opt_prx_nextdns");
        nextdns_input.set_text(&draft.nextdns_config_id);

        let login_quick_srv =
            TextInput::new("opt_login_srv").with_placeholder("example.com/members");
        let login_quick_user = TextInput::new("opt_login_user").with_placeholder("shihab");
        let login_quick_pass = TextInput::new("opt_login_pass")
            .with_password_mode(true)
            .with_placeholder("Password");

        let mut dial_conn_input = TextInput::new("opt_dial_conn");
        dial_conn_input.set_text(if draft.dial_up_connection_name.trim().is_empty() {
            "Default System Connection"
        } else {
            &draft.dial_up_connection_name
        });

        let mut adapter_opts = vec!["(Any / System Default Routing)".to_string()];
        if !draft.bound_network_adapter.trim().is_empty() {
            adapter_opts.push(format!("{} (Offline)", draft.bound_network_adapter.trim()));
        }
        let mut bind_adapter_dropdown = Dropdown::new("opt_dial_adapter", adapter_opts);
        if !draft.bound_network_adapter.trim().is_empty() {
            bind_adapter_dropdown.select(Some(1));
        }

        let mut sound_complete_input =
            TextInput::new("opt_snd_comp").with_placeholder("Default system chime (.wav path)");
        sound_complete_input.set_text(&draft.sound_complete_wav);
        let mut sound_error_input =
            TextInput::new("opt_snd_err").with_placeholder("Default error sound (.wav path)");
        sound_error_input.set_text(&draft.sound_error_wav);

        let debrid_prov_dropdown = Dropdown::new(
            "opt_deb_prov",
            DEBRID_PROVIDERS.iter().map(|s| (*s).to_string()).collect(),
        );
        let mut debrid_tok_input = TextInput::new("opt_deb_tok")
            .with_password_mode(true)
            .with_placeholder("Paste API Token...");
        if let Some(first_acc) = draft.debrid_accounts.first() {
            debrid_tok_input.set_text(first_acc.encrypted_api_token.expose());
        }

        let mut tor_port_input = TextInput::new("opt_p2p_port");
        tor_port_input.set_text(draft.torrent_listen_port.max(0).to_string());
        let mut tor_blocklist_input = TextInput::new("opt_p2p_blocklist")
            .with_placeholder("https://... or local blocklist.p2p");
        tor_blocklist_input.set_text(&draft.torrent_blocklist_url);

        if let Some(rule) = draft.categories.first() {
            let is_gen = rule.name.eq_ignore_ascii_case("General");
            cat_exts_input.set_read_only(is_gen);
            cat_exts_input.set_text(if is_gen {
                "The file types that are not listed in any other category"
            } else {
                &rule.extensions_space_separated
            });
            cat_dir_input.set_text(&rule.default_folder);
        }

        let site_login_modal = SiteLoginModal::new(None);
        let category_modal = CategoryEditorModal::new(None, &downloads_root);
        let proxy_bypass_modal = ProxyBypassModal::new(&draft);
        let filetypes_modal = FileTypesExclusionsModal::new(&draft);
        let debrid_modal = DebridAccountModal::new("Real-Debrid", draft.debrid_accounts.first());
        let browser_modal = BrowserIntegrationModal::new(&draft);
        let custom_theme_modal =
            CustomThemeWcagModal::new_with_base_dir(&draft.theme_name, base_dir);
        let add_browser_modal = AddBrowserModal::new();
        let keys_modal = ShortcutKeysModal::new(&draft);
        let context_menu_modal = ContextMenuModal::new(&draft);
        let download_panels_modal = DownloadPanelsModal::new(&draft);
        let archive_passwords_modal = ArchivePasswordsModal::new();
        let host_limits_modal = HostLimitsModal::new();

        Self {
            original: live_config.clone(),
            tab_strip: TabStrip::new(tabs).with_multiline_split(Some(6)),
            active_tab: OptionsTab::General,
            theme_names,
            validation_error: None,
            status_banner: None,
            active_sub_modal: None,
            site_login_modal,
            category_modal,
            proxy_bypass_modal,
            filetypes_modal,
            debrid_modal,
            browser_modal,
            custom_theme_modal,
            add_browser_modal,
            keys_modal,
            context_menu_modal,
            download_panels_modal,
            archive_passwords_modal,
            host_limits_modal,
            version_switch_modal: VersionSwitchConfirmModal::default(),
            hotkey_input,
            browsers_clb,
            lang_dropdown,
            scale_dropdown,
            speed_unit_dropdown,
            ft_types_input,
            ft_excl_sites_input,
            ft_min_size_input,
            cat_dropdown,
            selected_category_index: 0,
            cat_exts_input,
            cat_dir_input,
            tmp_dir_input,
            theme_dropdown,
            extract_subfolder_dropdown,
            dup_mode_dropdown,
            av_exe_input,
            av_args_input,
            native_ext_id_input,
            conn_profile_dropdown,
            conn_max_input,
            retry_sec_input,
            max_retries_input,
            glob_spd_input,
            ua_input,
            quota_mb_input,
            quota_hrs_input,
            quota_used_bytes,
            proxy_host_input,
            proxy_port_input,
            proxy_user_input,
            proxy_pass_input,
            socks_host_input,
            socks_port_input,
            pac_url_input,
            dns_mode_dropdown,
            doh_provider_dropdown,
            custom_doh_input,
            plain_dns_input,
            nextdns_input,
            selected_login_index: None,
            sites_logins_scroll_offset: 0,
            login_quick_srv,
            login_quick_user,
            login_quick_pass,
            dial_conn_input,
            bind_adapter_dropdown,
            sound_complete_input,
            sound_error_input,
            selected_debrid_index: (!draft.debrid_accounts.is_empty()).then_some(0),
            debrid_scroll_offset: 0,
            debrid_prov_dropdown,
            debrid_tok_input,
            purge_vault_confirm_open: false,
            vault_was_purged: false,
            tor_port_input,
            tor_blocklist_input,
            update_status: UpdateStatusView::default(),
            selected_release_index: None,
            releases_scroll_offset: 0,
            catalog_auto_fetch_requested: false,
            pending_update_feedback: None,
            tab_scroll_y: [0.0; 11],
            last_tab_content_heights: [
                396.0, 388.0, 408.0, 412.0, 382.0, 398.0, 366.0, 386.0, 266.0, 382.0, 662.0,
            ],
            last_page_rect: RectF::default(),
            last_browsers_clb_rect: RectF::default(),
            last_logins_table_rect: RectF::default(),
            last_debrid_table_rect: RectF::default(),
            last_releases_table_rect: RectF::default(),
            hovered_action_id: None,
            pressed_action_id: None,
            pending_side_effects: Vec::new(),
            pending_browse_folder_target: None,
            pending_browse_file_target: None,
            dirty_inputs: BTreeSet::new(),
            numeric_input_errors: Vec::new(),
            downloads_root,
            base_dir: base_dir.map(Path::to_path_buf),
            draft,
        }
    }

    pub fn active_tab(&self) -> OptionsTab {
        self.active_tab
    }

    pub fn select_tab(&mut self, tab: OptionsTab) {
        self.active_tab = tab;
        self.purge_vault_confirm_open = false;
        let _ = self
            .tab_strip
            .select(tab as usize, RectF::new(0.0, 0.0, 656.0, 56.0));
    }

    pub fn open_sub_modal(&mut self, kind: OptionsSubModalKind) {
        self.purge_vault_confirm_open = false;
        self.active_sub_modal = Some(kind);
    }

    pub fn close_sub_modal(&mut self) {
        self.active_sub_modal = None;
    }

    /// Deep-copy rollback on Cancel: discards all draft mutations and sub-modal edits completely.
    /// Callers should inspect [`Self::vault_was_purged`] prior to dropping if an immediate vault purge ran.
    pub fn cancel(self) -> OptionsOutcome {
        OptionsOutcome::Cancelled
    }

    pub fn vault_was_purged(&self) -> bool {
        self.vault_was_purged
    }

    pub fn is_purge_confirm_open(&self) -> bool {
        self.purge_vault_confirm_open
    }

    pub fn dismiss_purge_confirm(&mut self) -> bool {
        if self.purge_vault_confirm_open {
            self.purge_vault_confirm_open = false;
            true
        } else {
            false
        }
    }

    pub fn take_side_effects(&mut self) -> Vec<OptionsSideEffect> {
        std::mem::take(&mut self.pending_side_effects)
    }

    pub fn take_browse_folder_target(&mut self) -> Option<&'static str> {
        self.pending_browse_folder_target.take()
    }

    pub fn take_browse_file_target(&mut self) -> Option<&'static str> {
        self.pending_browse_file_target.take()
    }

    /// Updates live rolling download quota usage displayed on Tab 4 (`Connection`).
    pub fn set_quota_used_bytes(&mut self, used_bytes: u64) {
        self.quota_used_bytes = used_bytes;
    }

    /// Synchronizes live [`UpdateStatusView`] catalog, staging bytes, install mode, and history into Tab 10.
    pub fn sync_update_status(&mut self, status: &UpdateStatusView) {
        let prev_tag = self
            .selected_release_index
            .and_then(|i| self.update_status.available_releases.get(i))
            .map(|r| r.tag_name.clone());
        self.update_status = status.clone();
        if !status.available_releases.is_empty() || status.fetching_releases {
            self.catalog_auto_fetch_requested = true;
        }
        if self.update_status.available_releases.is_empty() {
            self.selected_release_index = None;
            self.releases_scroll_offset = 0;
        } else {
            let preserved = prev_tag.and_then(|tag| {
                self.update_status
                    .available_releases
                    .iter()
                    .position(|r| r.tag_name.eq_ignore_ascii_case(&tag))
            });
            self.selected_release_index = preserved.or(Some(0));
            let max_off = self
                .update_status
                .available_releases
                .len()
                .saturating_sub(1);
            if self.releases_scroll_offset > max_off {
                self.releases_scroll_offset = max_off;
            }
        }

        match self.pending_update_feedback {
            Some(PendingUpdateUiFeedback::ManualCheck) if !status.checking => {
                self.pending_update_feedback = None;
                if let Some(ref err) = status.last_error {
                    self.status_banner = Some((format!("Update check failed: {err}"), true));
                } else if let Some(ref res) = status.latest_result {
                    if !res.ok {
                        let msg = if res.error_message.trim().is_empty() {
                            "Update check failed.".to_string()
                        } else {
                            format!("Update check failed: {}", res.error_message.trim())
                        };
                        self.status_banner = Some((msg, true));
                    } else if res.update_available {
                        self.status_banner = Some((
                            format!(
                                "Update available: v{} (installed v{}).",
                                res.latest_version, res.current_version
                            ),
                            false,
                        ));
                    } else {
                        self.status_banner = Some((
                            format!("You are up to date (v{}).", res.current_version),
                            false,
                        ));
                    }
                } else {
                    self.status_banner = Some((
                        format!(
                            "You are up to date (v{}).",
                            self.effective_current_version()
                        ),
                        false,
                    ));
                }
            }
            Some(PendingUpdateUiFeedback::CatalogRefresh) if !status.fetching_releases => {
                self.pending_update_feedback = None;
                if let Some(ref err) = status.last_error {
                    self.status_banner = Some((format!("Failed to load releases: {err}"), true));
                } else if status.available_releases.is_empty() {
                    self.status_banner = Some(("No GitHub releases found.".to_string(), false));
                } else {
                    let count = status.available_releases.len();
                    let noun = if count == 1 { "release" } else { "releases" };
                    self.status_banner = Some((format!("Loaded {count} GitHub {noun}."), false));
                }
            }
            Some(PendingUpdateUiFeedback::CleanStaging) => {
                self.pending_update_feedback = None;
                if let Some(ref err) = status.last_error {
                    self.status_banner = Some((format!("Staging cleanup issue: {err}"), true));
                } else {
                    let rem = format_bytes_compact(status.staging_bytes as i64);
                    self.status_banner =
                        Some((format!("Update staging cleaned ({rem} remaining)."), false));
                }
            }
            _ => {}
        }
    }

    pub fn should_auto_fetch_releases(&self) -> bool {
        self.update_status.available_releases.is_empty()
            && !self.update_status.fetching_releases
            && !self.catalog_auto_fetch_requested
    }

    pub fn mark_catalog_fetch_started(&mut self) {
        self.catalog_auto_fetch_requested = true;
        self.update_status.fetching_releases = true;
    }

    pub fn selected_release(&self) -> Option<&ReleaseCatalogEntry> {
        self.selected_release_index
            .and_then(|i| self.update_status.available_releases.get(i))
    }

    pub fn resolved_update_repo_slug(&self) -> &str {
        let trimmed = self.draft.update_repo_slug.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("sshihabb007/MHS-DOWNLOAD-MANAGER") {
            DEFAULT_REPO_SLUG
        } else {
            trimmed
        }
    }

    fn effective_current_version(&self) -> &str {
        let v = self.update_status.current_version.trim();
        if v.is_empty() {
            env!("CARGO_PKG_VERSION")
        } else {
            v
        }
    }

    fn is_version_switch_busy(&self) -> bool {
        matches!(
            self.update_status.install_state,
            UpdateInstallState::Downloading { .. }
                | UpdateInstallState::VerifyingSha256
                | UpdateInstallState::Swapping
                | UpdateInstallState::ReadyToRestart
        )
    }

    pub fn open_version_switch_confirm_for_selected(&mut self) -> bool {
        if self.is_version_switch_busy() {
            return false;
        }
        let Some(entry) = self.selected_release().cloned() else {
            return false;
        };
        if entry.primary_asset.is_none() || !entry.has_verified_checksum_source() {
            self.status_banner = Some((
                format!(
                    "{} cannot be installed automatically: missing verified package or SHA256SUMS.txt.",
                    entry.tag_name
                ),
                true,
            ));
            return false;
        }
        let cur = self.effective_current_version().to_string();
        let mode = self.update_status.install_mode;
        self.version_switch_modal = VersionSwitchConfirmModal::from_entry(&entry, &cur, mode);
        self.open_sub_modal(OptionsSubModalKind::VersionSwitchConfirm);
        true
    }

    pub fn open_version_switch_confirm_for_quick_rollback(&mut self) -> bool {
        if self.is_version_switch_busy() {
            return false;
        }
        let Some(prev) = self
            .update_status
            .previous_version
            .as_deref()
            .map(normalize_version_string)
            .filter(|v| !v.is_empty())
        else {
            return false;
        };
        let cur = self.effective_current_version().to_string();
        let mode = self.update_status.install_mode;
        self.version_switch_modal = VersionSwitchConfirmModal::for_quick_rollback(
            &prev,
            &cur,
            mode,
            &self.update_status.available_releases,
        );
        self.open_sub_modal(OptionsSubModalKind::VersionSwitchConfirm);
        true
    }

    pub fn confirm_version_switch(&mut self) -> Result<(), String> {
        let tag = self.version_switch_modal.tag_name.trim().to_string();
        if tag.is_empty() {
            return Err("Target version tag cannot be empty".to_string());
        }
        let allow_reinstall = self.version_switch_modal.allow_reinstall
            || self.version_switch_modal.direction == VersionSwitchDirection::Reinstall;
        self.pending_side_effects
            .push(OptionsSideEffect::SwitchToVersion {
                tag_name: tag.clone(),
                allow_reinstall,
            });
        self.status_banner = Some((format!("Starting verified switch to {tag}..."), false));
        Ok(())
    }

    /// Populates the VPN Kill-Switch adapter dropdown on Tab 7 from live OS network interfaces,
    /// preserving any saved offline adapter with an `(Offline)` suffix.
    pub fn set_available_adapters(&mut self, adapters: Vec<String>) {
        let saved = self.draft.bound_network_adapter.trim().to_string();
        let mut options = vec!["(Any / System Default Routing)".to_string()];
        for raw in adapters {
            let clean = raw.trim();
            if clean.is_empty()
                || clean.eq_ignore_ascii_case("(Any / System Default Routing)")
                || options.iter().any(|e| e.eq_ignore_ascii_case(clean))
            {
                continue;
            }
            options.push(clean.to_string());
        }

        let selected_idx = if saved.is_empty() {
            0
        } else if let Some(idx) = options.iter().enumerate().skip(1).find_map(|(i, opt)| {
            let base = opt.split(" (").next().unwrap_or(opt).trim();
            (base.eq_ignore_ascii_case(&saved) || opt.eq_ignore_ascii_case(&saved)).then_some(i)
        }) {
            idx
        } else {
            options.push(format!("{saved} (Offline)"));
            options.len() - 1
        };

        self.bind_adapter_dropdown.set_options(options);
        self.bind_adapter_dropdown.select(Some(selected_idx));
    }

    /// Updates a Debrid account status row after an async `VerifyDebrid` network probe completes.
    pub fn apply_debrid_verify_result(&mut self, provider: &str, status: String, ok: bool) {
        if let Some(acc) = self
            .draft
            .debrid_accounts
            .iter_mut()
            .find(|a| a.provider.eq_ignore_ascii_case(provider))
        {
            acc.account_status = status.clone();
        }
        self.status_banner = Some((format!("{provider}: {status}"), !ok));
    }

    /// Displays status feedback from an executed [`OptionsSideEffect`] in the non-overlapping banner strip.
    pub fn apply_side_effect_status(&mut self, message: String, is_error: bool) {
        self.status_banner = Some((message, is_error));
    }

    /// Applies a native folder-picker selection to the corresponding Options field.
    pub fn apply_browse_folder_result(&mut self, target: &str, path: String) -> bool {
        let trimmed = path.trim().to_string();
        if trimmed.is_empty() {
            return false;
        }
        match target {
            BROWSE_FOLDER_CAT_DEFAULT => {
                if let Some(rule) = self.draft.categories.get_mut(self.selected_category_index) {
                    rule.default_folder = trimmed.clone();
                }
                self.cat_dir_input.set_text(&trimmed);
                self.dirty_inputs.insert("opt_save_cat_dir");
                true
            }
            BROWSE_FOLDER_CAT_MODAL => {
                self.category_modal.folder_input.set_text(&trimmed);
                true
            }
            BROWSE_FOLDER_TEMP_DIR => {
                self.draft.temporary_directory = trimmed.clone();
                self.tmp_dir_input.set_text(&trimmed);
                self.dirty_inputs.insert("opt_save_tmp_dir");
                true
            }
            _ => false,
        }
    }

    /// Applies a native file-picker selection (`*.exe` or `*.wav`) to the corresponding Options field.
    pub fn apply_browse_file_result(&mut self, target: &str, path: String) -> bool {
        let trimmed = path.trim().to_string();
        if trimmed.is_empty() {
            return false;
        }
        match target {
            BROWSE_FILE_ADD_BROWSER => {
                let label = add_custom_browser_path_to_draft(&mut self.draft, &trimmed);
                self.browsers_clb
                    .set_items(build_browser_clb_items(&self.draft));
                self.status_banner = Some((format!("Added browser: {label}"), false));
                true
            }
            BROWSE_FILE_VIRUS_SCANNER => {
                self.draft.virus_scanner_exe = trimmed.clone();
                self.av_exe_input.set_text(&trimmed);
                self.dirty_inputs.insert("opt_dl_av_exe");
                true
            }
            BROWSE_FILE_SOUND_COMPLETE => {
                self.draft.sound_complete_wav = trimmed.clone();
                self.sound_complete_input.set_text(&trimmed);
                self.dirty_inputs.insert("opt_snd_comp");
                true
            }
            BROWSE_FILE_SOUND_ERROR => {
                self.draft.sound_error_wav = trimmed.clone();
                self.sound_error_input.set_text(&trimmed);
                self.dirty_inputs.insert("opt_snd_err");
                true
            }
            _ => false,
        }
    }

    /// Reloads discovered `themes/*.toml` presets from disk into the Theme dropdown.
    pub fn refresh_themes_from_disk(&mut self) {
        let registry = ThemeRegistry::new(self.base_dir.as_deref());
        let mut names = registry.list_available_theme_names();
        let active_name = self.draft.theme_name.trim();
        if !active_name.is_empty() && !names.iter().any(|n| n.eq_ignore_ascii_case(active_name)) {
            names.push(active_name.to_string());
        }
        self.theme_names = names.clone();
        self.theme_dropdown.set_options(names);
        if let Some(idx) = self
            .theme_names
            .iter()
            .position(|n| n.eq_ignore_ascii_case(&self.draft.theme_name))
        {
            self.theme_dropdown.select(Some(idx));
        }
    }

    /// Updates button/checkbox hover visuals from the current hit-test list.
    pub(crate) fn update_hover(&mut self, hits: &[DialogHit], x: f32, y: f32) -> bool {
        let next = hits
            .iter()
            .rfind(|h| h.rect.contains(x, y))
            .and_then(|h| match &h.target {
                DialogHitTarget::Action(id) => Some(id.clone()),
                DialogHitTarget::FooterButton(id) => Some(id.clone()),
                _ => None,
            });
        if next != self.hovered_action_id {
            self.hovered_action_id = next;
            true
        } else {
            false
        }
    }

    pub fn set_pressed(&mut self, id: Option<String>) -> bool {
        if self.pressed_action_id != id {
            self.pressed_action_id = id;
            true
        } else {
            false
        }
    }

    pub fn clear_pressed(&mut self) -> bool {
        self.pressed_action_id.take().is_some()
    }

    pub fn scroll_offset_for_tab(&self, tab: OptionsTab) -> f32 {
        self.tab_scroll_y[tab as usize]
    }

    pub fn max_scroll_for_tab(&self, tab: OptionsTab) -> f32 {
        let content_h = self.last_tab_content_heights[tab as usize];
        let view_h = self.last_page_rect.height.max(1.0);
        (content_h - view_h).max(0.0)
    }

    pub fn scroll_active_tab_by(&mut self, delta_dip: f32) -> bool {
        let idx = self.active_tab as usize;
        let max_scroll = self.max_scroll_for_tab(self.active_tab);
        let prev = self.tab_scroll_y[idx];
        let next = (prev + delta_dip).clamp(0.0, max_scroll);
        self.tab_scroll_y[idx] = next;
        (next - prev).abs() > 0.01
    }

    /// Handles mouse-wheel scrolling across sub-modals, inner lists/tables, and the active tab page.
    pub fn handle_wheel(&mut self, delta_lines: f32, cursor_pos: Option<(f32, f32)>) -> bool {
        if delta_lines.abs() < f32::EPSILON {
            return false;
        }
        if self.purge_vault_confirm_open {
            return true;
        }
        let step_rows = {
            let scaled = (-delta_lines).round() as isize;
            if scaled == 0 {
                if delta_lines > 0.0 { -1 } else { 1 }
            } else {
                scaled
            }
        };

        if let Some(sub) = self.active_sub_modal {
            if sub == OptionsSubModalKind::HostLimits {
                self.host_limits_modal.scroll_by(
                    step_rows,
                    self.draft.host_connection_limits.len(),
                    6,
                );
                return true;
            }
            return true;
        }

        let over_clb = cursor_pos.is_some_and(|(x, y)| self.last_browsers_clb_rect.contains(x, y));
        if self.active_tab == OptionsTab::General
            && (over_clb || self.browsers_clb.focused)
            && self.browsers_clb.scroll_by(step_rows)
        {
            return true;
        }

        let over_logins =
            cursor_pos.is_some_and(|(x, y)| self.last_logins_table_rect.contains(x, y));
        if self.active_tab == OptionsTab::SitesLogins
            && (over_logins || self.draft.site_logins.len() > 10)
        {
            let visible = ((self.last_logins_table_rect.height - 28.0) / 24.0)
                .floor()
                .max(1.0) as usize;
            let max_off = self.draft.site_logins.len().saturating_sub(visible);
            if max_off > 0 {
                let prev = self.sites_logins_scroll_offset;
                self.sites_logins_scroll_offset =
                    (self.sites_logins_scroll_offset as isize + step_rows)
                        .clamp(0, max_off as isize) as usize;
                if self.sites_logins_scroll_offset != prev {
                    return true;
                }
            }
        }

        let over_debrid =
            cursor_pos.is_some_and(|(x, y)| self.last_debrid_table_rect.contains(x, y));
        if self.active_tab == OptionsTab::DebridVault && over_debrid {
            let visible = ((self.last_debrid_table_rect.height - 26.0) / 23.0)
                .floor()
                .max(1.0) as usize;
            let max_off = self.draft.debrid_accounts.len().saturating_sub(visible);
            if max_off > 0 {
                let prev = self.debrid_scroll_offset;
                self.debrid_scroll_offset = (self.debrid_scroll_offset as isize + step_rows)
                    .clamp(0, max_off as isize)
                    as usize;
                if self.debrid_scroll_offset != prev {
                    return true;
                }
            }
        }

        let over_releases =
            cursor_pos.is_some_and(|(x, y)| self.last_releases_table_rect.contains(x, y));
        if self.active_tab == OptionsTab::UpdatesP2p && over_releases {
            let visible = ((self.last_releases_table_rect.height - 26.0) / 24.0)
                .floor()
                .max(1.0) as usize;
            let max_off = self
                .update_status
                .available_releases
                .len()
                .saturating_sub(visible);
            if max_off > 0 {
                let prev = self.releases_scroll_offset;
                self.releases_scroll_offset = (self.releases_scroll_offset as isize + step_rows)
                    .clamp(0, max_off as isize)
                    as usize;
                if self.releases_scroll_offset != prev {
                    return true;
                }
            }
        }

        self.scroll_active_tab_by(-delta_lines * PAGE_WHEEL_STEP_DIP)
    }

    fn set_numeric_error(&mut self, id: &'static str, err: Option<String>) {
        self.numeric_input_errors.retain(|(k, _)| *k != id);
        if let Some(msg) = err {
            self.numeric_input_errors.push((id, msg));
        }
    }

    /// Synchronizes an edited `TextInput` field directly into `self.draft` immediately on input.
    pub fn sync_input_to_draft(&mut self, id: &str) {
        match id {
            "opt_gen_hotkey" => {
                self.dirty_inputs.insert("opt_gen_hotkey");
                self.draft.global_hotkey_spec = self.hotkey_input.text().trim().to_string();
            }
            "opt_ft_types" => {
                self.dirty_inputs.insert("opt_ft_types");
                self.draft.auto_capture_extensions = self.ft_types_input.text().trim().to_string();
            }
            "opt_ft_excl_sites" => {
                self.dirty_inputs.insert("opt_ft_excl_sites");
                self.draft.excluded_sites_space_separated =
                    self.ft_excl_sites_input.text().trim().to_string();
            }
            "opt_ft_min_kb" => {
                self.dirty_inputs.insert("opt_ft_min_kb");
                match self.ft_min_size_input.text().trim().parse::<i32>() {
                    Ok(v) if (0..=1_000_000).contains(&v) => {
                        self.draft.capture_min_size_kb = v;
                        self.set_numeric_error("opt_ft_min_kb", None);
                    }
                    _ => self.set_numeric_error(
                        "opt_ft_min_kb",
                        Some("Min capture size (KB) must be in 0..=1000000".to_string()),
                    ),
                }
            }
            "opt_save_cat_exts" => {
                self.dirty_inputs.insert("opt_save_cat_exts");
                if let Some(rule) = self.draft.categories.get_mut(self.selected_category_index)
                    && !rule.name.eq_ignore_ascii_case("General")
                {
                    rule.extensions_space_separated = self.cat_exts_input.text().trim().to_string();
                }
            }
            "opt_save_cat_dir" => {
                self.dirty_inputs.insert("opt_save_cat_dir");
                if let Some(rule) = self.draft.categories.get_mut(self.selected_category_index) {
                    rule.default_folder = self.cat_dir_input.text().trim().to_string();
                }
            }
            "opt_save_tmp_dir" => {
                self.dirty_inputs.insert("opt_save_tmp_dir");
                let trimmed = self.tmp_dir_input.text().trim();
                if !trimmed.is_empty() {
                    self.draft.temporary_directory = trimmed.to_string();
                }
            }
            "opt_dl_av_exe" => {
                self.dirty_inputs.insert("opt_dl_av_exe");
                self.draft.virus_scanner_exe = self.av_exe_input.text().trim().to_string();
            }
            "opt_dl_av_args" => {
                self.dirty_inputs.insert("opt_dl_av_args");
                self.draft.virus_scanner_args = self.av_args_input.text().trim().to_string();
            }
            "opt_dl_native_ext_id" => {
                self.dirty_inputs.insert("opt_dl_native_ext_id");
            }
            "opt_conn_max" => {
                self.dirty_inputs.insert("opt_conn_max");
                match self.conn_max_input.text().trim().parse::<i32>() {
                    Ok(v) if (1..=128).contains(&v) => {
                        self.draft.default_max_connections = v;
                        self.set_numeric_error("opt_conn_max", None);
                    }
                    _ => self.set_numeric_error(
                        "opt_conn_max",
                        Some("Default max connections must be in 1..=128".to_string()),
                    ),
                }
            }
            "opt_conn_retry_sec" => {
                self.dirty_inputs.insert("opt_conn_retry_sec");
                match self.retry_sec_input.text().trim().parse::<i32>() {
                    Ok(v) if (1..=3600).contains(&v) => {
                        self.draft.auto_retry_interval_sec = v;
                        self.set_numeric_error("opt_conn_retry_sec", None);
                    }
                    _ => self.set_numeric_error(
                        "opt_conn_retry_sec",
                        Some("Retry pause must be 1..=3600 seconds".to_string()),
                    ),
                }
            }
            "opt_conn_max_ret" => {
                self.dirty_inputs.insert("opt_conn_max_ret");
                match self.max_retries_input.text().trim().parse::<i32>() {
                    Ok(v) if (0..=999).contains(&v) => {
                        self.draft.max_retry_attempts = v;
                        self.set_numeric_error("opt_conn_max_ret", None);
                    }
                    _ => self.set_numeric_error(
                        "opt_conn_max_ret",
                        Some("Max retries must be 0..=999".to_string()),
                    ),
                }
            }
            "opt_conn_glob_spd" => {
                self.dirty_inputs.insert("opt_conn_glob_spd");
                match self.glob_spd_input.text().trim().parse::<i32>() {
                    Ok(v) if (16..=2_000_000).contains(&v) => {
                        self.draft.global_speed_limit_kb = v;
                        self.set_numeric_error("opt_conn_glob_spd", None);
                    }
                    _ => self.set_numeric_error(
                        "opt_conn_glob_spd",
                        Some("Global speed limit must be in 16..=2000000 KB/s".to_string()),
                    ),
                }
            }
            "opt_conn_ua" => {
                self.dirty_inputs.insert("opt_conn_ua");
                self.draft.default_user_agent = self.ua_input.text().trim().to_string();
            }
            "opt_conn_quota_mb" => {
                self.dirty_inputs.insert("opt_conn_quota_mb");
                match self.quota_mb_input.text().trim().parse::<i32>() {
                    Ok(v) if (10..=10_000_000).contains(&v) => {
                        self.draft.quota_limit_megabytes = v;
                        self.set_numeric_error("opt_conn_quota_mb", None);
                    }
                    _ => self.set_numeric_error(
                        "opt_conn_quota_mb",
                        Some("Rolling quota must be in 10..=10000000 MB".to_string()),
                    ),
                }
            }
            "opt_conn_quota_hrs" => {
                self.dirty_inputs.insert("opt_conn_quota_hrs");
                match self.quota_hrs_input.text().trim().parse::<i32>() {
                    Ok(v) if (1..=720).contains(&v) => {
                        self.draft.quota_window_hours = v;
                        self.quota_used_bytes = compute_rolling_quota_used_bytes(&self.draft);
                        self.set_numeric_error("opt_conn_quota_hrs", None);
                    }
                    _ => self.set_numeric_error(
                        "opt_conn_quota_hrs",
                        Some("Quota window must be 1..=720 hours".to_string()),
                    ),
                }
            }
            "opt_prx_host" => {
                self.dirty_inputs.insert("opt_prx_host");
                self.draft.proxy_address = self.proxy_host_input.text().trim().to_string();
            }
            "opt_prx_port" => {
                self.dirty_inputs.insert("opt_prx_port");
                match self.proxy_port_input.text().trim().parse::<i32>() {
                    Ok(v) if validate_port(v).is_ok() => {
                        self.draft.proxy_port = v;
                        self.set_numeric_error("opt_prx_port", None);
                    }
                    _ => self.set_numeric_error(
                        "opt_prx_port",
                        Some("Proxy port must be between 1 and 65535".to_string()),
                    ),
                }
            }
            "opt_prx_user" => {
                self.dirty_inputs.insert("opt_prx_user");
                self.draft.proxy_user = self.proxy_user_input.text().trim().to_string();
            }
            "opt_prx_pass" => {
                self.dirty_inputs.insert("opt_prx_pass");
                self.draft.proxy_password =
                    SecretString::new_plain(self.proxy_pass_input.text().to_string());
            }
            "opt_prx_socks_host" => {
                self.dirty_inputs.insert("opt_prx_socks_host");
                self.draft.socks_host = self.socks_host_input.text().trim().to_string();
            }
            "opt_prx_socks_port" => {
                self.dirty_inputs.insert("opt_prx_socks_port");
                match self.socks_port_input.text().trim().parse::<i32>() {
                    Ok(v) if validate_port(v).is_ok() => {
                        self.draft.socks_port = v;
                        self.set_numeric_error("opt_prx_socks_port", None);
                    }
                    _ => self.set_numeric_error(
                        "opt_prx_socks_port",
                        Some("SOCKS port must be between 1 and 65535".to_string()),
                    ),
                }
            }
            "opt_prx_pac" => {
                self.dirty_inputs.insert("opt_prx_pac");
                self.draft.pac_script_url = self.pac_url_input.text().trim().to_string();
            }
            "opt_prx_doh_url" => {
                self.dirty_inputs.insert("opt_prx_doh_url");
                self.draft.custom_doh_url = self.custom_doh_input.text().trim().to_string();
            }
            "opt_prx_plain_dns" => {
                self.dirty_inputs.insert("opt_prx_plain_dns");
                let raw = self.plain_dns_input.text().trim();
                self.draft.plain_dns_server = if raw.is_empty() {
                    "1.1.1.1".to_string()
                } else {
                    raw.to_string()
                };
            }
            "opt_prx_nextdns" => {
                self.dirty_inputs.insert("opt_prx_nextdns");
                self.draft.nextdns_config_id = self.nextdns_input.text().trim().to_string();
            }
            "opt_dial_conn" => {
                self.dirty_inputs.insert("opt_dial_conn");
                self.draft.dial_up_connection_name = self.dial_conn_input.text().trim().to_string();
            }
            "opt_snd_comp" => {
                self.dirty_inputs.insert("opt_snd_comp");
                self.draft.sound_complete_wav = self.sound_complete_input.text().trim().to_string();
            }
            "opt_snd_err" => {
                self.dirty_inputs.insert("opt_snd_err");
                self.draft.sound_error_wav = self.sound_error_input.text().trim().to_string();
            }
            "opt_p2p_port" => {
                self.dirty_inputs.insert("opt_p2p_port");
                match self.tor_port_input.text().trim().parse::<i32>() {
                    Ok(v) if (0..=65535).contains(&v) => {
                        self.draft.torrent_listen_port = v;
                        self.set_numeric_error("opt_p2p_port", None);
                    }
                    _ => self.set_numeric_error(
                        "opt_p2p_port",
                        Some("BitTorrent port must be 0..=65535".to_string()),
                    ),
                }
            }
            "opt_p2p_blocklist" => {
                self.dirty_inputs.insert("opt_p2p_blocklist");
                self.draft.torrent_blocklist_url =
                    self.tor_blocklist_input.text().trim().to_string();
            }
            _ => {}
        }
    }

    /// Synchronizes a dropdown selection change into `self.draft` cleanly.
    pub fn sync_dropdown_to_draft(&mut self, dd_id: &str) {
        match dd_id {
            "opt_gen_lang" => {
                if let Some(sel) = self.lang_dropdown.selected_text() {
                    self.draft.language_code = extract_language_iso(sel).to_string();
                }
            }
            "opt_gen_scale" => {
                if let Some(sel) = self.scale_dropdown.selected_text()
                    && let Ok(pct) = sel.trim_end_matches('%').parse::<i32>()
                {
                    let min_scale = MIN_UI_SCALE_PERCENT.min(OPTIONS_MIN_UI_SCALE_PERCENT);
                    self.draft.ui_scale_percent = pct.clamp(min_scale, MAX_UI_SCALE_PERCENT);
                }
            }
            "opt_gen_speed_unit" => {
                self.draft.default_speed_unit =
                    if self.speed_unit_dropdown.selected_index() == Some(1) {
                        SPEED_UNIT_BITS_PER_SEC.to_string()
                    } else {
                        SPEED_UNIT_BYTES_PER_SEC.to_string()
                    };
            }
            "opt_save_cat" => {
                self.selected_category_index = self.cat_dropdown.selected_index().unwrap_or(0);
                self.sync_selected_category_fields();
            }
            "opt_dl_theme" => {
                if let Some(name) = self.theme_dropdown.selected_text().map(str::to_string) {
                    let preset = ThemeRegistry::new(self.base_dir.as_deref()).resolve(&name);
                    self.draft.theme_name = name;
                    self.draft.dark_mode = preset.is_dark();
                }
            }
            "opt_dl_sub" => {
                if let Some(mode) = self.extract_subfolder_dropdown.selected_text() {
                    self.draft.extract_subfolder_mode = mode.to_string();
                }
            }
            "opt_dl_dup" => {
                self.draft.duplicate_file_mode =
                    i32::from(self.dup_mode_dropdown.selected_index() == Some(1));
            }
            "opt_conn_profile" => {
                if let Some(prof) = self.conn_profile_dropdown.selected_text() {
                    self.draft.connection_profile = prof.to_string();
                }
            }
            "opt_prx_dns_mode" => {
                if let Some(mode) = self.dns_mode_dropdown.selected_text() {
                    self.draft.dns_mode = mode.to_string();
                }
            }
            "opt_prx_doh_prov" => {
                if let Some(prov) = self.doh_provider_dropdown.selected_text() {
                    self.draft.dns_provider = prov.to_string();
                }
            }
            "opt_dial_adapter" => {
                if self.bind_adapter_dropdown.selected_index() == Some(0) {
                    self.draft.bound_network_adapter.clear();
                } else if let Some(sel) = self.bind_adapter_dropdown.selected_text() {
                    let clean = sel.split(" (").next().unwrap_or(sel).trim();
                    self.draft.bound_network_adapter = clean.to_string();
                }
            }
            "opt_deb_prov" => {
                if let Some(prov) = self
                    .debrid_prov_dropdown
                    .selected_text()
                    .map(str::to_string)
                {
                    if let Some((idx, acc)) = self
                        .draft
                        .debrid_accounts
                        .iter()
                        .enumerate()
                        .find(|(_, a)| a.provider.eq_ignore_ascii_case(&prov))
                    {
                        self.selected_debrid_index = Some(idx);
                        self.debrid_tok_input
                            .set_text(acc.encrypted_api_token.expose());
                    } else {
                        self.selected_debrid_index = None;
                        self.debrid_tok_input.set_text("");
                    }
                }
            }
            _ => {}
        }
    }

    pub fn sync_browsers_clb_to_draft(&mut self) {
        let mut selected = self.browsers_clb.checked_labels();
        selected.sort_by_key(|s| s.to_ascii_lowercase());
        selected.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        self.draft.enabled_browsers_csv = selected.join(",");
    }

    /// Re-populates widget view state from `self.draft` after sub-modal confirmation.
    pub fn sync_widgets_from_draft(&mut self) {
        self.browsers_clb
            .set_items(build_browser_clb_items(&self.draft));
        self.hotkey_input.set_text(&self.draft.global_hotkey_spec);
        let iso = extract_language_iso(&self.draft.language_code);
        if let Some(idx) = SUPPORTED_LANGUAGES
            .iter()
            .position(|e| extract_language_iso(e).eq_ignore_ascii_case(iso))
        {
            self.lang_dropdown.select(Some(idx));
        }
        let scale_target = format!("{}%", self.draft.ui_scale_percent);
        if let Some(idx) = UI_SCALE_LABELS.iter().position(|s| *s == scale_target) {
            self.scale_dropdown.select(Some(idx));
        }
        self.speed_unit_dropdown.select(Some(usize::from(
            normalize_speed_unit(&self.draft.default_speed_unit) == SPEED_UNIT_BITS_PER_SEC,
        )));

        self.ft_types_input
            .set_text(&self.draft.auto_capture_extensions);
        self.ft_excl_sites_input
            .set_text(&self.draft.excluded_sites_space_separated);
        self.ft_min_size_input.set_text(
            self.draft
                .capture_min_size_kb
                .clamp(0, 1_000_000)
                .to_string(),
        );

        let cat_names: Vec<String> = self
            .draft
            .categories
            .iter()
            .map(|c| c.name.clone())
            .collect();
        self.cat_dropdown.set_options(cat_names);
        if self.selected_category_index >= self.draft.categories.len() {
            self.selected_category_index = 0;
        }
        self.cat_dropdown
            .select((!self.draft.categories.is_empty()).then_some(self.selected_category_index));
        self.sync_selected_category_fields();

        if self.custom_theme_modal.last_saved_path.is_some()
            || !self
                .theme_names
                .iter()
                .any(|n| n.eq_ignore_ascii_case(&self.draft.theme_name))
        {
            let saved_name = self.draft.theme_name.clone();
            self.refresh_themes_from_disk();
            if let Some(saved_path) = self.custom_theme_modal.last_saved_path.take() {
                self.pending_side_effects
                    .push(OptionsSideEffect::ReloadThemes {
                        selected_theme: saved_name.clone(),
                    });
                self.status_banner = Some((
                    format!(
                        "Saved custom theme '{saved_name}' to {}",
                        saved_path.display()
                    ),
                    false,
                ));
            }
        } else if let Some(idx) = self
            .theme_names
            .iter()
            .position(|n| n.eq_ignore_ascii_case(&self.draft.theme_name))
        {
            self.theme_dropdown.select(Some(idx));
        }

        self.conn_max_input
            .set_text(self.draft.default_max_connections.clamp(1, 128).to_string());
        self.pac_url_input.set_text(&self.draft.pac_script_url);
        self.proxy_user_input.set_text(&self.draft.proxy_user);
        self.proxy_pass_input
            .set_text(self.draft.proxy_password.expose());
    }

    fn sync_selected_category_fields(&mut self) {
        if let Some(rule) = self.draft.categories.get(self.selected_category_index) {
            let is_gen = rule.name.eq_ignore_ascii_case("General");
            self.cat_exts_input.set_read_only(is_gen);
            self.cat_exts_input.set_text(if is_gen {
                "The file types that are not listed in any other category"
            } else {
                &rule.extensions_space_separated
            });
            self.cat_dir_input.set_text(&rule.default_folder);
        }
    }

    pub fn validate(&mut self) -> Result<(), String> {
        if let Some((_, msg)) = self.numeric_input_errors.first() {
            return Err(msg.clone());
        }
        if !(1..=128).contains(&self.draft.default_max_connections) {
            return Err("Default max connections must be in 1..=128".to_string());
        }
        let min_scale = MIN_UI_SCALE_PERCENT.min(OPTIONS_MIN_UI_SCALE_PERCENT);
        if !(min_scale..=MAX_UI_SCALE_PERCENT).contains(&self.draft.ui_scale_percent) {
            return Err(format!(
                "UI scale must be in {min_scale}..={MAX_UI_SCALE_PERCENT}%"
            ));
        }
        if self.draft.use_http_proxy {
            validate_port(self.draft.proxy_port)?;
            if self.draft.proxy_address.trim().is_empty() {
                return Err("HTTP Proxy address is required when HTTP Proxy is enabled".to_string());
            }
        } else {
            validate_port(self.draft.proxy_port)?;
        }
        validate_port(self.draft.socks_port)?;
        if self.draft.use_socks_proxy && self.draft.socks_host.trim().is_empty() {
            return Err("SOCKS host is required when SOCKS proxy is enabled".to_string());
        }
        validate_port(self.draft.local_bridge_port)?;
        validate_port(self.draft.remote_web_port)?;
        validate_port(self.draft.click_n_load_port)?;
        if self.draft.dns_mode.eq_ignore_ascii_case("EncryptedDoH")
            && self.draft.dns_provider.eq_ignore_ascii_case("Custom")
        {
            validate_pac_or_doh_url(&self.draft.custom_doh_url)?;
        }
        if !self.draft.pac_script_url.trim().is_empty() {
            validate_pac_or_doh_url(&self.draft.pac_script_url)?;
        }
        Ok(())
    }

    pub fn apply(&mut self) -> Result<EngineCommand, String> {
        if let Err(err) = self.validate() {
            self.validation_error = Some(err.clone());
            return Err(err);
        }
        if self.tmp_dir_input.text().trim().is_empty()
            && self.draft.temporary_directory.trim().is_empty()
        {
            self.draft.temporary_directory = self.original.temporary_directory.clone();
        }
        self.draft.proxy_mode = if !self.draft.pac_script_url.trim().is_empty() {
            "PAC".to_string()
        } else if self.draft.use_socks_proxy {
            "SOCKS5".to_string()
        } else if self.draft.use_http_proxy {
            "Manual".to_string()
        } else {
            "System".to_string()
        };
        self.validation_error = None;
        Ok(EngineCommand::update_config(self.draft.clone()))
    }

    pub(crate) fn perform_action(&mut self, action_id: &str) -> bool {
        if let Some(pct_str) = action_id.strip_prefix("opt_page_scroll_jump:")
            && let Ok(pct) = pct_str.parse::<u32>()
        {
            let max_scroll = self.max_scroll_for_tab(self.active_tab);
            self.tab_scroll_y[self.active_tab as usize] =
                (max_scroll * (pct.min(100) as f32 / 100.0)).clamp(0.0, max_scroll);
            return true;
        }
        if let Some(idx_str) = action_id.strip_prefix("opt_login_row:")
            && let Ok(idx) = idx_str.parse::<usize>()
            && idx < self.draft.site_logins.len()
        {
            self.selected_login_index = Some(idx);
            return true;
        }
        if let Some(idx_str) = action_id.strip_prefix("opt_deb_row:")
            && let Ok(idx) = idx_str.parse::<usize>()
            && idx < self.draft.debrid_accounts.len()
        {
            self.selected_debrid_index = Some(idx);
            self.debrid_prov_dropdown.select(
                DEBRID_PROVIDERS.iter().position(|p| {
                    p.eq_ignore_ascii_case(&self.draft.debrid_accounts[idx].provider)
                }),
            );
            self.debrid_tok_input
                .set_text(self.draft.debrid_accounts[idx].encrypted_api_token.expose());
            return true;
        }
        if let Some(idx_str) = action_id.strip_prefix("opt_rel_row:")
            && let Ok(idx) = idx_str.parse::<usize>()
            && idx < self.update_status.available_releases.len()
        {
            self.selected_release_index = Some(idx);
            return true;
        }
        if let Some(idx_str) = action_id.strip_prefix("hl_row:")
            && let Ok(idx) = idx_str.parse::<usize>()
            && idx < self.draft.host_connection_limits.len()
        {
            self.host_limits_modal.selected_index = Some(idx);
            return true;
        }

        match action_id {
            "opt_page_scroll_up" => self.scroll_active_tab_by(-PAGE_WHEEL_STEP_DIP),
            "opt_page_scroll_down" => self.scroll_active_tab_by(PAGE_WHEEL_STEP_DIP),
            "opt_login_scroll_up" => {
                let prev = self.sites_logins_scroll_offset;
                self.sites_logins_scroll_offset = prev.saturating_sub(1);
                self.sites_logins_scroll_offset != prev
            }
            "opt_login_scroll_down" => {
                let prev = self.sites_logins_scroll_offset;
                let max_off = self.draft.site_logins.len().saturating_sub(1);
                self.sites_logins_scroll_offset = (prev + 1).min(max_off);
                self.sites_logins_scroll_offset != prev
            }
            "opt_deb_scroll_up" => {
                let prev = self.debrid_scroll_offset;
                self.debrid_scroll_offset = prev.saturating_sub(1);
                self.debrid_scroll_offset != prev
            }
            "opt_deb_scroll_down" => {
                let prev = self.debrid_scroll_offset;
                let max_off = self.draft.debrid_accounts.len().saturating_sub(1);
                self.debrid_scroll_offset = (prev + 1).min(max_off);
                self.debrid_scroll_offset != prev
            }
            "opt_rel_scroll_up" => {
                let prev = self.releases_scroll_offset;
                self.releases_scroll_offset = prev.saturating_sub(1);
                self.releases_scroll_offset != prev
            }
            "opt_rel_scroll_down" => {
                let prev = self.releases_scroll_offset;
                let max_off = self
                    .update_status
                    .available_releases
                    .len()
                    .saturating_sub(1);
                self.releases_scroll_offset = (prev + 1).min(max_off);
                self.releases_scroll_offset != prev
            }
            "hl_scroll_up" => {
                self.host_limits_modal
                    .scroll_by(-1, self.draft.host_connection_limits.len(), 6);
                true
            }
            "hl_scroll_down" => {
                self.host_limits_modal
                    .scroll_by(1, self.draft.host_connection_limits.len(), 6);
                true
            }
            "opt_tog:monitor_clipboard" => {
                self.draft.monitor_clipboard = !self.draft.monitor_clipboard;
                true
            }
            "opt_tog:launch_on_startup" => {
                self.draft.launch_on_startup = !self.draft.launch_on_startup;
                true
            }
            "opt_tog:close_to_tray" => {
                self.draft.close_to_tray = !self.draft.close_to_tray;
                true
            }
            "opt_tog:minimize_to_tray" => {
                self.draft.minimize_to_tray = !self.draft.minimize_to_tray;
                true
            }
            "opt_tog:browser_int" => {
                self.draft.browser_integration_enabled = !self.draft.browser_integration_enabled;
                true
            }
            "opt_restart_bridge" => {
                self.pending_side_effects
                    .push(OptionsSideEffect::RestartBridge);
                self.status_banner = Some((
                    format!(
                        "Restarting browser integration bridge on 127.0.0.1:{}...",
                        self.draft.local_bridge_port
                    ),
                    false,
                ));
                true
            }
            "opt_browse_add_browser" => {
                self.pending_browse_file_target = Some(BROWSE_FILE_ADD_BROWSER);
                self.pending_side_effects
                    .push(OptionsSideEffect::BrowseFile {
                        target: BROWSE_FILE_ADD_BROWSER,
                        filter_label: "Executable files (*.exe)",
                        extensions: &["exe"],
                    });
                true
            }
            "opt_browse_cat_folder" => {
                self.pending_browse_folder_target = Some(BROWSE_FOLDER_CAT_DEFAULT);
                self.pending_side_effects
                    .push(OptionsSideEffect::BrowseFolder {
                        target: BROWSE_FOLDER_CAT_DEFAULT,
                    });
                true
            }
            "opt_browse_cat_modal_folder" => {
                self.pending_browse_folder_target = Some(BROWSE_FOLDER_CAT_MODAL);
                self.pending_side_effects
                    .push(OptionsSideEffect::BrowseFolder {
                        target: BROWSE_FOLDER_CAT_MODAL,
                    });
                true
            }
            "opt_browse_tmp_dir" => {
                self.pending_browse_folder_target = Some(BROWSE_FOLDER_TEMP_DIR);
                self.pending_side_effects
                    .push(OptionsSideEffect::BrowseFolder {
                        target: BROWSE_FOLDER_TEMP_DIR,
                    });
                true
            }
            "opt_browse_av_exe" => {
                self.pending_browse_file_target = Some(BROWSE_FILE_VIRUS_SCANNER);
                self.pending_side_effects
                    .push(OptionsSideEffect::BrowseFile {
                        target: BROWSE_FILE_VIRUS_SCANNER,
                        filter_label: "Executable files (*.exe)",
                        extensions: &["exe"],
                    });
                true
            }
            "opt_browse_snd_comp" => {
                self.pending_browse_file_target = Some(BROWSE_FILE_SOUND_COMPLETE);
                self.pending_side_effects
                    .push(OptionsSideEffect::BrowseFile {
                        target: BROWSE_FILE_SOUND_COMPLETE,
                        filter_label: "WAV Audio (*.wav)",
                        extensions: &["wav"],
                    });
                true
            }
            "opt_browse_snd_err" => {
                self.pending_browse_file_target = Some(BROWSE_FILE_SOUND_ERROR);
                self.pending_side_effects
                    .push(OptionsSideEffect::BrowseFile {
                        target: BROWSE_FILE_SOUND_ERROR,
                        filter_label: "WAV Audio (*.wav)",
                        extensions: &["wav"],
                    });
                true
            }
            "opt_play_snd_comp" => {
                let path = self.sound_complete_input.text().trim().to_string();
                self.pending_side_effects
                    .push(OptionsSideEffect::PreviewSound {
                        path,
                        is_error: false,
                    });
                true
            }
            "opt_play_snd_err" => {
                let path = self.sound_error_input.text().trim().to_string();
                self.pending_side_effects
                    .push(OptionsSideEffect::PreviewSound {
                        path,
                        is_error: true,
                    });
                true
            }
            "opt_ft_default_types" => {
                self.draft.auto_capture_extensions = DEFAULT_AUTO_CAPTURE_EXTENSIONS.to_string();
                self.ft_types_input
                    .set_text(&self.draft.auto_capture_extensions);
                self.dirty_inputs.insert("opt_ft_types");
                true
            }
            "opt_ft_default_sites" => {
                self.draft.excluded_sites_space_separated = DEFAULT_EXCLUDED_SITES.to_string();
                self.ft_excl_sites_input
                    .set_text(&self.draft.excluded_sites_space_separated);
                self.dirty_inputs.insert("opt_ft_excl_sites");
                true
            }
            "opt_tog:cap_opened" => {
                self.draft.capture_opened_files = !self.draft.capture_opened_files;
                true
            }
            "opt_min_cap_dec" => {
                self.draft.capture_min_size_kb = (self.draft.capture_min_size_kb - 1).max(0);
                self.ft_min_size_input
                    .set_text(self.draft.capture_min_size_kb.to_string());
                self.set_numeric_error("opt_ft_min_kb", None);
                true
            }
            "opt_min_cap_inc" => {
                self.draft.capture_min_size_kb =
                    (self.draft.capture_min_size_kb + 1).min(1_000_000);
                self.ft_min_size_input
                    .set_text(self.draft.capture_min_size_kb.to_string());
                self.set_numeric_error("opt_ft_min_kb", None);
                true
            }
            "opt_tog:cat_remember" => {
                if let Some(rule) = self.draft.categories.get_mut(self.selected_category_index) {
                    rule.remember_last_save_path = !rule.remember_last_save_path;
                }
                true
            }
            "opt_tog:server_creation" => {
                self.draft.set_server_creation_date = !self.draft.set_server_creation_date;
                true
            }
            "opt_tog:server_time" => {
                self.draft.set_server_file_timestamp = !self.draft.set_server_file_timestamp;
                true
            }
            "opt_tog:start_dlg" => {
                self.draft.show_start_download_dialog = !self.draft.show_start_download_dialog;
                true
            }
            "opt_tog:prog_dlg" => {
                self.draft.show_download_progress_dialog =
                    !self.draft.show_download_progress_dialog;
                true
            }
            "opt_tog:comp_dlg" => {
                self.draft.show_download_complete_dialog =
                    !self.draft.show_download_complete_dialog;
                true
            }
            "opt_tog:keep_private" => {
                self.draft.keep_private_downloads = !self.draft.keep_private_downloads;
                true
            }
            "opt_tog:cnl2" => {
                self.draft.enable_click_n_load = !self.draft.enable_click_n_load;
                true
            }
            "opt_tog:ytdlp_cfg" => {
                self.draft.use_user_ytdlp_config = !self.draft.use_user_ytdlp_config;
                true
            }
            "opt_tog:dark_mode" => {
                let next_dark = !self.draft.dark_mode;
                self.draft.dark_mode = next_dark;
                let target = if next_dark {
                    "Obsidian Dark"
                } else {
                    "Classic Light"
                };
                if let Some(idx) = self
                    .theme_names
                    .iter()
                    .position(|n| n.eq_ignore_ascii_case(target))
                {
                    self.theme_dropdown.select(Some(idx));
                    self.draft.theme_name = self.theme_names[idx].clone();
                }
                true
            }
            "opt_tog:auto_extract" => {
                self.draft.auto_extract_archives = !self.draft.auto_extract_archives;
                true
            }
            "opt_tog:del_archive" => {
                self.draft.delete_archive_after_extract = !self.draft.delete_archive_after_extract;
                true
            }
            "opt_tog:zone_id" => {
                self.draft.write_zone_identifier = !self.draft.write_zone_identifier;
                true
            }
            "opt_tog:prevent_sleep" => {
                self.draft.prevent_system_sleep = !self.draft.prevent_system_sleep;
                true
            }
            "opt_tog:hatch_zip" => {
                self.draft.use_hatch_zip_in_place = !self.draft.use_hatch_zip_in_place;
                true
            }
            "opt_tog:virus_check" => {
                self.draft.enable_virus_check = !self.draft.enable_virus_check;
                true
            }
            "opt_register_native" => {
                let ext_id = self.native_ext_id_input.text().trim().to_string();
                self.pending_side_effects
                    .push(OptionsSideEffect::RegisterNativeHost {
                        extension_id: ext_id,
                    });
                self.status_banner = Some((
                    "Registering Native Messaging Host (com.shihab.mehedi.idm)...".to_string(),
                    false,
                ));
                true
            }
            "opt_conn_dec" => {
                self.draft.default_max_connections =
                    (self.draft.default_max_connections - 1).max(1);
                self.conn_max_input
                    .set_text(self.draft.default_max_connections.to_string());
                self.set_numeric_error("opt_conn_max", None);
                true
            }
            "opt_conn_inc" => {
                self.draft.default_max_connections =
                    (self.draft.default_max_connections + 1).min(128);
                self.conn_max_input
                    .set_text(self.draft.default_max_connections.to_string());
                self.set_numeric_error("opt_conn_max", None);
                true
            }
            "opt_tog:allow_more_32" => {
                self.draft.allow_more_than_32_connections =
                    !self.draft.allow_more_than_32_connections;
                true
            }
            "opt_tog:shed_slow" => {
                self.draft.shed_slow_connections = !self.draft.shed_slow_connections;
                true
            }
            "opt_tog:verify_overlap" => {
                self.draft.verify_resume_overlap = !self.draft.verify_resume_overlap;
                true
            }
            "opt_tog:sparse_files" => {
                self.draft.enable_sparse_files = !self.draft.enable_sparse_files;
                true
            }
            "opt_tog:speed_limiter" => {
                self.draft.global_speed_limiter_enabled = !self.draft.global_speed_limiter_enabled;
                true
            }
            "opt_tog:quota" => {
                self.draft.quota_enabled = !self.draft.quota_enabled;
                true
            }
            "opt_tog:use_http_proxy" => {
                self.draft.use_http_proxy = !self.draft.use_http_proxy;
                true
            }
            "opt_tog:use_socks_proxy" => {
                self.draft.use_socks_proxy = !self.draft.use_socks_proxy;
                true
            }
            "opt_tog:dns_fallback" => {
                self.draft.dns_fallback_to_system = !self.draft.dns_fallback_to_system;
                true
            }
            "opt_add_login_quick" => {
                let srv = self.login_quick_srv.text().trim().to_string();
                let usr = self.login_quick_user.text().trim().to_string();
                if !srv.is_empty() && !usr.is_empty() {
                    self.draft.site_logins.push(SiteLoginCredential {
                        server_pattern: srv,
                        user_name: usr,
                        password: SecretString::new_plain(self.login_quick_pass.text().to_string()),
                        ..Default::default()
                    });
                    self.login_quick_pass.set_text("");
                    let new_idx = self.draft.site_logins.len() - 1;
                    self.selected_login_index = Some(new_idx);
                    let visible = ((self.last_logins_table_rect.height - 28.0) / 24.0)
                        .floor()
                        .max(1.0) as usize;
                    if new_idx >= self.sites_logins_scroll_offset + visible {
                        self.sites_logins_scroll_offset = new_idx.saturating_sub(visible - 1);
                    }
                }
                true
            }
            "opt_del_login" => {
                if let Some(idx) = self.selected_login_index
                    && idx < self.draft.site_logins.len()
                {
                    self.draft.site_logins.remove(idx);
                    self.selected_login_index = (!self.draft.site_logins.is_empty())
                        .then(|| idx.min(self.draft.site_logins.len() - 1));
                    let max_off = self.draft.site_logins.len().saturating_sub(1);
                    if self.sites_logins_scroll_offset > max_off {
                        self.sites_logins_scroll_offset = max_off;
                    }
                }
                true
            }
            "opt_tog:redial" => {
                self.draft.redial_if_disconnected = !self.draft.redial_if_disconnected;
                true
            }
            "opt_tog:hangup" => {
                self.draft.hang_up_when_done = !self.draft.hang_up_when_done;
                true
            }
            "opt_tog:netwatch" => {
                self.draft.auto_resume_on_network_restore =
                    !self.draft.auto_resume_on_network_restore;
                true
            }
            "opt_tog:allow_private_lan" => {
                self.draft.allow_private_network_downloads =
                    !self.draft.allow_private_network_downloads;
                true
            }
            "opt_tog:sound_done" => {
                self.draft.play_sound_complete = !self.draft.play_sound_complete;
                true
            }
            "opt_tog:sound_err" => {
                self.draft.play_sound_error = !self.draft.play_sound_error;
                true
            }
            "opt_deb_save_quick" => {
                let prov = self
                    .debrid_prov_dropdown
                    .selected_text()
                    .unwrap_or("Real-Debrid")
                    .to_string();
                let tok = self.debrid_tok_input.text().trim().to_string();
                let enabled = !tok.is_empty();
                let status = if enabled {
                    "Verifying...".to_string()
                } else {
                    "Disabled".to_string()
                };
                let entry = DebridAccount {
                    provider: prov.clone(),
                    enabled,
                    username: String::new(),
                    encrypted_api_token: SecretString::new_plain(tok.clone()),
                    account_status: status,
                    ..Default::default()
                };
                if let Some((idx, slot)) = self
                    .draft
                    .debrid_accounts
                    .iter_mut()
                    .enumerate()
                    .find(|(_, a)| a.provider.eq_ignore_ascii_case(&prov))
                {
                    *slot = entry;
                    self.selected_debrid_index = Some(idx);
                } else {
                    self.draft.debrid_accounts.push(entry);
                    self.selected_debrid_index = Some(self.draft.debrid_accounts.len() - 1);
                }
                if enabled {
                    self.pending_side_effects
                        .push(OptionsSideEffect::VerifyDebrid {
                            provider: prov.clone(),
                            token: tok,
                        });
                    self.status_banner = Some((format!("Verifying {prov} account..."), false));
                } else {
                    self.status_banner = Some((format!("{prov} disabled."), false));
                }
                true
            }
            "opt_purge_vault" => {
                self.purge_vault_confirm_open = true;
                true
            }
            "opt_purge_confirm_no" => {
                self.purge_vault_confirm_open = false;
                true
            }
            "opt_purge_confirm_yes" => {
                self.purge_vault_confirm_open = false;
                self.vault_was_purged = true;
                self.draft.site_logins.clear();
                self.draft.paired_remote_devices.clear();
                self.draft.saved_archive_passwords.clear();
                for acc in &mut self.draft.debrid_accounts {
                    acc.enabled = false;
                    acc.encrypted_api_token = SecretString::default();
                    acc.account_status = "Not signed in".to_string();
                }
                self.draft.proxy_user.clear();
                self.draft.proxy_password = SecretString::default();
                self.proxy_user_input.set_text("");
                self.proxy_pass_input.set_text("");
                self.debrid_tok_input.set_text("");
                self.selected_login_index = None;
                self.sites_logins_scroll_offset = 0;
                self.pending_side_effects
                    .push(OptionsSideEffect::PurgeVault);
                self.status_banner = Some((
                    "All saved sign-ins, Debrid tokens, proxy credentials, and paired devices purged."
                        .to_string(),
                    false,
                ));
                true
            }
            "opt_tog:tor_seq" => {
                self.draft.torrent_sequential_default = !self.draft.torrent_sequential_default;
                true
            }
            "opt_tog:tor_seed" => {
                self.draft.torrent_keep_seeding_default = !self.draft.torrent_keep_seeding_default;
                true
            }
            "opt_tog:tor_dht" => {
                self.draft.torrent_enable_dht = !self.draft.torrent_enable_dht;
                true
            }
            "opt_tog:tor_pex" => {
                self.draft.torrent_enable_pex = !self.draft.torrent_enable_pex;
                true
            }
            "opt_tog:tor_lsd" => {
                self.draft.torrent_enable_lsd = !self.draft.torrent_enable_lsd;
                true
            }
            "opt_tog:auto_update" => {
                self.draft.auto_check_updates = !self.draft.auto_check_updates;
                true
            }
            "opt_tog:pre_release" => {
                self.draft.update_include_prereleases = !self.draft.update_include_prereleases;
                true
            }
            "opt_tog:crash_mon" => {
                self.draft.crash_monitor_enabled = !self.draft.crash_monitor_enabled;
                true
            }
            "opt_check_updates" => {
                self.update_status.checking = true;
                self.update_status.last_error = None;
                self.pending_update_feedback = Some(PendingUpdateUiFeedback::ManualCheck);
                self.pending_side_effects
                    .push(OptionsSideEffect::CheckForUpdates);
                self.status_banner = Some((
                    "Checking GitHub Releases for software updates...".to_string(),
                    false,
                ));
                true
            }
            "opt_reset_skipped_ver" => {
                self.draft.skipped_update_version.clear();
                self.pending_side_effects
                    .push(OptionsSideEffect::ResetSkippedVersion);
                self.status_banner = Some(("Skipped update version cleared.".to_string(), false));
                true
            }
            "opt_refresh_releases" => {
                self.mark_catalog_fetch_started();
                self.update_status.last_error = None;
                self.pending_update_feedback = Some(PendingUpdateUiFeedback::CatalogRefresh);
                self.pending_side_effects
                    .push(OptionsSideEffect::RefreshReleaseCatalog {
                        include_prereleases: self.draft.update_include_prereleases,
                    });
                self.status_banner =
                    Some(("Loading GitHub Releases catalog...".to_string(), false));
                true
            }
            "opt_clean_staging" => {
                self.pending_update_feedback = Some(PendingUpdateUiFeedback::CleanStaging);
                self.pending_side_effects
                    .push(OptionsSideEffect::CleanUpdateStaging);
                self.status_banner = Some((
                    "Cleaning leftover update staging files...".to_string(),
                    false,
                ));
                true
            }
            "opt_rel_github_notes" => {
                let url = self
                    .selected_release()
                    .map(|r| r.html_url.trim())
                    .filter(|u| !u.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        format!(
                            "https://github.com/{}/releases",
                            self.resolved_update_repo_slug()
                        )
                    });
                self.pending_side_effects
                    .push(OptionsSideEffect::OpenExternalUrl(url));
                true
            }
            "opt_rel_switch" => {
                self.open_version_switch_confirm_for_selected();
                true
            }
            "opt_quick_rollback" => {
                self.open_version_switch_confirm_for_quick_rollback();
                true
            }
            "opt_sub:CategoryEditor" => {
                let existing = self
                    .draft
                    .categories
                    .get(self.selected_category_index)
                    .filter(|c| !c.name.eq_ignore_ascii_case("General"))
                    .map(|c| (self.selected_category_index, c));
                self.category_modal = CategoryEditorModal::new(existing, &self.downloads_root);
                self.open_sub_modal(OptionsSubModalKind::CategoryEditor);
                true
            }
            "opt_sub:CategoryEditorNew" => {
                self.category_modal = CategoryEditorModal::new(None, &self.downloads_root);
                self.open_sub_modal(OptionsSubModalKind::CategoryEditor);
                true
            }
            "opt_sub:FileTypesExclusions" => {
                self.filetypes_modal = FileTypesExclusionsModal::new(&self.draft);
                self.open_sub_modal(OptionsSubModalKind::FileTypesExclusions);
                true
            }
            "opt_sub:CustomThemeWcag" => {
                self.custom_theme_modal = CustomThemeWcagModal::new_with_base_dir(
                    &self.draft.theme_name,
                    self.base_dir.as_deref(),
                );
                self.open_sub_modal(OptionsSubModalKind::CustomThemeWcag);
                true
            }
            "opt_sub:AddBrowser" => {
                self.add_browser_modal = AddBrowserModal::new();
                self.open_sub_modal(OptionsSubModalKind::AddBrowser);
                true
            }
            "opt_sub:Keys" => {
                self.keys_modal = ShortcutKeysModal::new(&self.draft);
                self.open_sub_modal(OptionsSubModalKind::Keys);
                true
            }
            "opt_sub:ContextMenu" => {
                self.context_menu_modal = ContextMenuModal::new(&self.draft);
                self.open_sub_modal(OptionsSubModalKind::ContextMenu);
                true
            }
            "opt_sub:DownloadPanels" => {
                self.download_panels_modal = DownloadPanelsModal::new(&self.draft);
                self.open_sub_modal(OptionsSubModalKind::DownloadPanels);
                true
            }
            "opt_sub:ArchivePasswords" => {
                self.archive_passwords_modal = ArchivePasswordsModal::new();
                self.open_sub_modal(OptionsSubModalKind::ArchivePasswords);
                true
            }
            "opt_sub:HostLimits" => {
                self.host_limits_modal = HostLimitsModal::new();
                self.open_sub_modal(OptionsSubModalKind::HostLimits);
                true
            }
            "arch_add" => {
                let raw = self
                    .archive_passwords_modal
                    .password_input
                    .text()
                    .to_string();
                if !raw.is_empty() {
                    let s = SecretString::new_plain(raw);
                    if !self
                        .draft
                        .saved_archive_passwords
                        .iter()
                        .any(|p| p.expose() == s.expose())
                    {
                        self.draft.saved_archive_passwords.insert(0, s);
                    }
                    self.archive_passwords_modal.password_input.set_text("");
                }
                true
            }
            "arch_clear" => {
                self.draft.saved_archive_passwords.clear();
                true
            }
            "hl_add" => {
                let pat = self.host_limits_modal.host_input.text().trim().to_string();
                let conns = self
                    .host_limits_modal
                    .conns_input
                    .text()
                    .trim()
                    .parse::<i32>()
                    .unwrap_or(0);
                if pat.is_empty() {
                    self.host_limits_modal.error = Some("Host pattern cannot be empty".to_string());
                } else if !(1..=128).contains(&conns) {
                    self.host_limits_modal.error =
                        Some("Max connections must be in 1..=128".to_string());
                } else {
                    self.draft.host_connection_limits.push(HostConnectionLimit {
                        host_pattern: pat,
                        max_connections: conns,
                        ..Default::default()
                    });
                    self.host_limits_modal.host_input.set_text("");
                    self.host_limits_modal.error = None;
                }
                true
            }
            "hl_del" => {
                if let Some(idx) = self.host_limits_modal.selected_index
                    && idx < self.draft.host_connection_limits.len()
                {
                    self.draft.host_connection_limits.remove(idx);
                    self.host_limits_modal.selected_index =
                        (!self.draft.host_connection_limits.is_empty())
                            .then(|| idx.min(self.draft.host_connection_limits.len() - 1));
                    let max_off = self.draft.host_connection_limits.len().saturating_sub(1);
                    if self.host_limits_modal.scroll_offset > max_off {
                        self.host_limits_modal.scroll_offset = max_off;
                    }
                }
                true
            }
            "cat_del" => {
                if let Some(idx) = self.category_modal.edit_index
                    && idx < self.draft.categories.len()
                    && !self.draft.categories[idx]
                        .name
                        .eq_ignore_ascii_case("General")
                {
                    self.draft.categories.remove(idx);
                    self.selected_category_index = 0;
                    self.sync_widgets_from_draft();
                    self.close_sub_modal();
                }
                true
            }
            _ => false,
        }
    }

    pub fn build_draw_list(
        &mut self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
    ) -> MhsResult<()> {
        self.render_into(bounds, palette, draw_list, None)
    }

    fn footer_button(&self, id: &str, label: &str, variant: ButtonVariant, width: f32) -> Button {
        let mut b = Button::new(id, label, variant).with_width(width);
        b.hovered = self.hovered_action_id.as_deref() == Some(id);
        b.pressed = self.pressed_action_id.as_deref() == Some(id);
        b
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_button_clipped(
        &self,
        action_id: &str,
        label: &str,
        variant: ButtonVariant,
        rect: RectF,
        clip: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        hits: &mut Option<&mut Vec<DialogHit>>,
    ) {
        self.draw_button_clipped_enabled(
            action_id, label, variant, true, rect, clip, palette, draw_list, hits,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_button_clipped_enabled(
        &self,
        action_id: &str,
        label: &str,
        variant: ButtonVariant,
        enabled: bool,
        rect: RectF,
        clip: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        hits: &mut Option<&mut Vec<DialogHit>>,
    ) {
        let mut btn = Button::new(action_id, label, variant).with_enabled(enabled);
        btn.hovered = enabled && self.hovered_action_id.as_deref() == Some(action_id);
        btn.pressed = enabled && self.pressed_action_id.as_deref() == Some(action_id);
        btn.build_draw_list(rect, palette, draw_list);
        if enabled && let Some(visible) = intersect_rect(rect, clip) {
            super::record_action_hit(hits, visible, action_id);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_toggle_clipped(
        &self,
        action_id: &str,
        label: &str,
        checked: bool,
        rect: RectF,
        clip: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        hits: &mut Option<&mut Vec<DialogHit>>,
    ) {
        let mut cb = Checkbox::new(action_id, label, checked);
        cb.hovered = self.hovered_action_id.as_deref() == Some(action_id);
        cb.build_draw_list(rect, palette, draw_list);
        if let Some(visible) = intersect_rect(rect, clip) {
            super::record_action_hit(hits, visible, action_id);
        }
    }

    fn draw_input_clipped(
        input: &TextInput,
        id: &'static str,
        rect: RectF,
        clip: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        hits: &mut Option<&mut Vec<DialogHit>>,
    ) {
        input.build_draw_list(rect, palette, draw_list);
        if let Some(visible) = intersect_rect(rect, clip) {
            super::record_hit(hits, visible, DialogHitTarget::TextInput(id));
        }
    }

    pub(crate) fn render_into(
        &mut self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        mut hits: Option<&mut Vec<DialogHit>>,
    ) -> MhsResult<()> {
        let overlay_active = self.active_sub_modal.is_some() || self.purge_vault_confirm_open;
        let mut bg_hits = if !overlay_active { hits.take() } else { None };

        let frame = ModalDialogFrame::new(
            OPTIONS_DIALOG_TITLE,
            vec![
                self.footer_button("opt_ok", "OK", ButtonVariant::Success, 102.0),
                self.footer_button("opt_cancel", "Cancel", ButtonVariant::Secondary, 102.0),
                self.footer_button("opt_help", "Help", ButtonVariant::Secondary, 100.0),
            ],
        )
        .with_preferred_size(OPTIONS_DIALOG_WIDTH_DIP, OPTIONS_DIALOG_HEIGHT_DIP);
        let (content, _) =
            render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut bg_hits)?;

        draw_list.fill_rect(content.inset(1.0, 0.0), ColorToken::TabStripCanvas);

        let tab_rect = RectF::new(
            content.x + 12.0,
            content.y + 8.0,
            content.width - 24.0,
            56.0,
        );
        render_tab_strip(
            &mut self.tab_strip,
            tab_rect,
            palette,
            draw_list,
            &mut bg_hits,
        )?;

        let has_banner = self.validation_error.is_some() || self.status_banner.is_some();
        let banner_strip_h = if has_banner { 26.0 } else { 0.0 };

        let page_rect = RectF::from_ltrb(
            tab_rect.x,
            tab_rect.bottom(),
            tab_rect.right(),
            (content.bottom() - 8.0 - banner_strip_h).max(tab_rect.bottom() + 40.0),
        );
        self.last_page_rect = page_rect;
        draw_list.fill_rect(page_rect, ColorToken::BackgroundMain);
        draw_list.stroke_rect(page_rect, 1.0, ColorToken::TabFrameBorder);

        let tab_idx = self.active_tab as usize;
        let known_content_h = self.last_tab_content_heights[tab_idx];
        let est_max_scroll = (known_content_h - page_rect.height).max(0.0);
        let scroll_y = self.tab_scroll_y[tab_idx].clamp(0.0, est_max_scroll);
        self.tab_scroll_y[tab_idx] = scroll_y;

        let needs_scrollbar = est_max_scroll > 0.5;
        let inner_clip = RectF::from_ltrb(
            page_rect.x + 1.0,
            page_rect.y + 1.0,
            page_rect.right()
                - 1.0
                - if needs_scrollbar {
                    PAGE_SCROLLBAR_WIDTH
                } else {
                    0.0
                },
            page_rect.bottom() - 1.0,
        );
        let scrolled_page = RectF::new(
            page_rect.x,
            page_rect.y - scroll_y,
            page_rect.width
                - if needs_scrollbar {
                    PAGE_SCROLLBAR_WIDTH
                } else {
                    0.0
                },
            page_rect.height,
        );

        draw_list.push_clip(inner_clip);
        let (measured_h, open_dd_info): (f32, Option<(&'static str, RectF)>) = match self.active_tab
        {
            OptionsTab::General => {
                let (h, open_dd, clb_rect) = self.render_tab_general(
                    scrolled_page,
                    inner_clip,
                    palette,
                    draw_list,
                    &mut bg_hits,
                );
                self.last_browsers_clb_rect = clb_rect;
                (h, open_dd)
            }
            OptionsTab::FileTypes => {
                let h = self.render_tab_file_types(
                    scrolled_page,
                    inner_clip,
                    palette,
                    draw_list,
                    &mut bg_hits,
                );
                (h, None)
            }
            OptionsTab::SaveTo => {
                self.render_tab_save_to(scrolled_page, inner_clip, palette, draw_list, &mut bg_hits)
            }
            OptionsTab::Downloads => self.render_tab_downloads(
                scrolled_page,
                inner_clip,
                palette,
                draw_list,
                &mut bg_hits,
            ),
            OptionsTab::Connection => self.render_tab_connection(
                scrolled_page,
                inner_clip,
                palette,
                draw_list,
                &mut bg_hits,
            ),
            OptionsTab::ProxySocks => self.render_tab_proxy_socks(
                scrolled_page,
                inner_clip,
                palette,
                draw_list,
                &mut bg_hits,
            ),
            OptionsTab::SitesLogins => {
                let (h, tbl_rect) = self.render_tab_sites_logins(
                    scrolled_page,
                    inner_clip,
                    palette,
                    draw_list,
                    &mut bg_hits,
                );
                self.last_logins_table_rect = tbl_rect;
                (h, None)
            }
            OptionsTab::DialUpVpn => self.render_tab_dial_up_vpn(
                scrolled_page,
                inner_clip,
                palette,
                draw_list,
                &mut bg_hits,
            ),
            OptionsTab::Sounds => {
                let h = self.render_tab_sounds(
                    scrolled_page,
                    inner_clip,
                    palette,
                    draw_list,
                    &mut bg_hits,
                );
                (h, None)
            }
            OptionsTab::DebridVault => {
                let (h, open_dd, tbl_rect) = self.render_tab_debrid_vault(
                    scrolled_page,
                    inner_clip,
                    palette,
                    draw_list,
                    &mut bg_hits,
                );
                self.last_debrid_table_rect = tbl_rect;
                (h, open_dd)
            }
            OptionsTab::UpdatesP2p => {
                let (h, tbl_rect) = self.render_tab_updates_p2p(
                    scrolled_page,
                    inner_clip,
                    palette,
                    draw_list,
                    &mut bg_hits,
                );
                self.last_releases_table_rect = tbl_rect;
                (h, None)
            }
        };
        draw_list.pop_clip();

        self.last_tab_content_heights[tab_idx] = measured_h;
        let max_scroll = (measured_h - page_rect.height).max(0.0);
        if self.tab_scroll_y[tab_idx] > max_scroll {
            self.tab_scroll_y[tab_idx] = max_scroll;
        }
        if max_scroll > 0.5 {
            let sb_rect = RectF::new(
                page_rect.right() - PAGE_SCROLLBAR_WIDTH - 1.0,
                page_rect.y + 1.0,
                PAGE_SCROLLBAR_WIDTH,
                (page_rect.height - 2.0).max(24.0),
            );
            draw_page_scrollbar(
                sb_rect,
                self.tab_scroll_y[tab_idx],
                page_rect.height,
                measured_h,
                draw_list,
                &mut bg_hits,
            );
        }

        // Paint any currently open dropdown popup ABOVE the page clip so its list is never sliced.
        if let Some((dd_id, dd_rect)) = open_dd_info
            && let Some(dd) = self.dropdown_by_id(dd_id)
        {
            render_dropdown(dd, dd_id, dd_rect, palette, draw_list, &mut bg_hits);
        }

        // Dedicated non-overlapping banner strip strictly BELOW page_rect and ABOVE footer.
        if let Some(ref err) = self.validation_error {
            draw_validation_banner(
                draw_list,
                RectF::new(page_rect.x, page_rect.bottom() + 4.0, page_rect.width, 22.0),
                err,
                true,
            );
        } else if let Some((ref msg, is_err)) = self.status_banner {
            draw_validation_banner(
                draw_list,
                RectF::new(page_rect.x, page_rect.bottom() + 4.0, page_rect.width, 22.0),
                msg,
                is_err,
            );
        }

        if self.purge_vault_confirm_open {
            self.render_purge_vault_confirm(bounds, palette, draw_list, hits)?;
        } else if let Some(sub) = self.active_sub_modal {
            draw_list.fill_rect(
                bounds,
                ThemeColor::with_alpha(ColorToken::BackgroundMain, 0.72),
            );
            let sub_bounds = sub_modal_bounds(sub, bounds);
            match sub {
                OptionsSubModalKind::SiteLogin => {
                    self.site_login_modal
                        .render_into(sub_bounds, palette, draw_list, hits)?;
                }
                OptionsSubModalKind::CategoryEditor => {
                    self.category_modal
                        .render_into(sub_bounds, palette, draw_list, hits)?;
                }
                OptionsSubModalKind::ProxyBypass => {
                    self.proxy_bypass_modal
                        .render_into(sub_bounds, palette, draw_list, hits)?;
                }
                OptionsSubModalKind::FileTypesExclusions => {
                    self.filetypes_modal
                        .render_into(sub_bounds, palette, draw_list, hits)?;
                }
                OptionsSubModalKind::DebridAccount => {
                    self.debrid_modal
                        .render_into(sub_bounds, palette, draw_list, hits)?;
                }
                OptionsSubModalKind::BrowserIntegration => {
                    self.browser_modal
                        .render_into(sub_bounds, palette, draw_list, hits)?;
                }
                OptionsSubModalKind::CustomThemeWcag => {
                    self.custom_theme_modal
                        .render_into(sub_bounds, palette, draw_list, hits)?;
                }
                OptionsSubModalKind::AddBrowser => {
                    self.add_browser_modal
                        .render_into(sub_bounds, palette, draw_list, hits)?;
                }
                OptionsSubModalKind::Keys => {
                    self.keys_modal
                        .render_into(sub_bounds, palette, draw_list, hits)?;
                }
                OptionsSubModalKind::ContextMenu => {
                    self.context_menu_modal
                        .render_into(sub_bounds, palette, draw_list, hits)?;
                }
                OptionsSubModalKind::DownloadPanels => {
                    self.download_panels_modal
                        .render_into(sub_bounds, palette, draw_list, hits)?;
                }
                OptionsSubModalKind::ArchivePasswords => {
                    self.archive_passwords_modal.render_into(
                        sub_bounds,
                        palette,
                        draw_list,
                        self.draft.saved_archive_passwords.len(),
                        hits,
                    )?;
                }
                OptionsSubModalKind::HostLimits => {
                    self.host_limits_modal.render_into(
                        sub_bounds,
                        palette,
                        draw_list,
                        &self.draft.host_connection_limits,
                        hits,
                    )?;
                }
                OptionsSubModalKind::VersionSwitchConfirm => {
                    self.version_switch_modal
                        .render_into(sub_bounds, palette, draw_list, hits)?;
                }
                OptionsSubModalKind::OptionsHelp => {
                    render_options_help_submodal(sub_bounds, palette, draw_list, hits)?;
                }
            }
        }

        Ok(())
    }

    fn dropdown_by_id(&self, id: &str) -> Option<&Dropdown> {
        match id {
            "opt_gen_lang" => Some(&self.lang_dropdown),
            "opt_gen_scale" => Some(&self.scale_dropdown),
            "opt_gen_speed_unit" => Some(&self.speed_unit_dropdown),
            "opt_save_cat" => Some(&self.cat_dropdown),
            "opt_dl_theme" => Some(&self.theme_dropdown),
            "opt_dl_sub" => Some(&self.extract_subfolder_dropdown),
            "opt_dl_dup" => Some(&self.dup_mode_dropdown),
            "opt_conn_profile" => Some(&self.conn_profile_dropdown),
            "opt_prx_dns_mode" => Some(&self.dns_mode_dropdown),
            "opt_prx_doh_prov" => Some(&self.doh_provider_dropdown),
            "opt_dial_adapter" => Some(&self.bind_adapter_dropdown),
            "opt_deb_prov" => Some(&self.debrid_prov_dropdown),
            _ => None,
        }
    }

    fn render_purge_vault_confirm(
        &self,
        bounds: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        mut hits: Option<&mut Vec<DialogHit>>,
    ) -> MhsResult<()> {
        draw_list.fill_rect(
            bounds,
            ThemeColor::with_alpha(ColorToken::BackgroundMain, 0.72),
        );
        let w = 460.0f32.min((bounds.width - 32.0).max(320.0));
        let h = 196.0f32.min((bounds.height - 32.0).max(170.0));
        let box_rect = RectF::new(
            bounds.x + (bounds.width - w) * 0.5,
            bounds.y + (bounds.height - h) * 0.5,
            w,
            h,
        );
        draw_list.fill_rounded_rect(box_rect, 6.0, ColorToken::BackgroundCard);
        draw_list.stroke_rounded_rect(box_rect, 6.0, 1.0, ColorToken::AccentRed);

        let hdr = RectF::new(
            box_rect.x + 1.0,
            box_rect.y + 1.0,
            box_rect.width - 2.0,
            32.0,
        );
        draw_list.fill_rect(hdr, ColorToken::TitleBarBackground);
        draw_list.draw_text(
            RectF::new(hdr.x + 14.0, hdr.y, hdr.width - 28.0, hdr.height),
            "Confirm: Forget All Sign-Ins (Purge Vault)",
            TextDrawStyle::default().with_size(12.5).with_weight(600),
            ColorToken::TitleBarText,
        );

        draw_list.draw_text(
            RectF::new(
                box_rect.x + 16.0,
                hdr.bottom() + 14.0,
                box_rect.width - 32.0,
                84.0,
            ),
            "Permanently purge all saved site logins, proxy credentials, Debrid API tokens, archive passwords, and paired remote devices?\n\nThis runs immediately and cannot be undone by clicking Cancel.",
            TextDrawStyle::default()
                .with_size(12.0)
                .with_word_wrapping(true)
                .with_trim(false),
            ColorToken::TextPrimary,
        );

        let btn_y = box_rect.bottom() - 42.0;
        let yes_rect = RectF::new(box_rect.right() - 252.0, btn_y, 142.0, 28.0);
        let no_rect = RectF::new(box_rect.right() - 102.0, btn_y, 88.0, 28.0);
        self.draw_button_clipped(
            "opt_purge_confirm_yes",
            "Yes, Purge Vault",
            ButtonVariant::Danger,
            yes_rect,
            box_rect,
            palette,
            draw_list,
            &mut hits,
        );
        self.draw_button_clipped(
            "opt_purge_confirm_no",
            "Cancel",
            ButtonVariant::Secondary,
            no_rect,
            box_rect,
            palette,
            draw_list,
            &mut hits,
        );
        Ok(())
    }

    // ------------------------------------------------------------------------
    // Tab 0: General
    // ------------------------------------------------------------------------
    fn render_tab_general(
        &self,
        page: RectF,
        clip: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        hits: &mut Option<&mut Vec<DialogHit>>,
    ) -> (f32, Option<(&'static str, RectF)>, RectF) {
        let x = page.x + 14.0;
        let w = (page.width - 28.0).max(200.0);
        draw_section_banner(
            draw_list,
            RectF::new(x, page.y + 8.0, w, 24.0),
            "Browser/System Integration",
            palette,
        );

        let r1_y = page.y + 38.0;
        self.draw_toggle_clipped(
            "opt_tog:browser_int",
            "Use advanced browser integration",
            self.draft.browser_integration_enabled,
            RectF::new(x + 2.0, r1_y, (w - 110.0).max(180.0), 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_button_clipped(
            "opt_restart_bridge",
            "Restart",
            ButtonVariant::Secondary,
            RectF::new(x + w - 96.0, r1_y - 2.0, 96.0, 26.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let r2_y = page.y + 68.0;
        self.draw_toggle_clipped(
            "opt_tog:launch_on_startup",
            "Launch MHS Download Manager on startup",
            self.draft.launch_on_startup,
            RectF::new(x + 2.0, r2_y, 272.0, 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_toggle_clipped(
            "opt_tog:minimize_to_tray",
            "Minimize to Tray",
            self.draft.minimize_to_tray,
            RectF::new(x + 280.0, r2_y, 134.0, 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_toggle_clipped(
            "opt_tog:close_to_tray",
            "Close (X) to Tray",
            self.draft.close_to_tray,
            RectF::new(x + 422.0, r2_y, (w - 422.0).max(120.0), 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let r3_y = page.y + 95.0;
        self.draw_toggle_clipped(
            "opt_tog:monitor_clipboard",
            "Auto-download URLs copied to clipboard",
            self.draft.monitor_clipboard,
            RectF::new(x + 2.0, r3_y, 290.0, 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        draw_list.draw_text(
            RectF::new(x + w - 242.0, r3_y, 94.0, 22.0),
            "Global Hotkey:",
            TextDrawStyle::default()
                .with_size(12.0)
                .with_alignment(TextAlignment::Leading),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.hotkey_input,
            "opt_gen_hotkey",
            RectF::new(x + w - 142.0, r3_y - 1.0, 142.0, 24.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let grp = RectF::new(x, page.y + 125.0, w, 166.0);
        draw_group_box(
            draw_list,
            grp,
            "Capture downloads from the following browsers:",
            palette,
        );
        let clb_rect = RectF::new(grp.x + 14.0, grp.y + 20.0, grp.width - 28.0, 78.0);
        self.browsers_clb
            .build_draw_list(clb_rect, palette, draw_list);
        if let Some(vis_clb) = intersect_rect(clb_rect, clip) {
            super::record_hit(
                hits,
                vis_clb,
                DialogHitTarget::CheckedListBox("opt_gen_browsers"),
            );
        }

        self.draw_button_clipped(
            "opt_browse_add_browser",
            "Add browser...",
            ButtonVariant::Secondary,
            RectF::new(grp.right() - 14.0 - 132.0, grp.y + 102.0, 132.0, 26.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        draw_list.draw_text(
            RectF::new(
                grp.x + 14.0,
                grp.y + 134.0,
                (grp.width - 134.0).max(160.0),
                22.0,
            ),
            "Customize keys to prevent or force downloading with MHS",
            TextDrawStyle::default()
                .with_size(12.0)
                .with_alignment(TextAlignment::Leading),
            ColorToken::TextPrimary,
        );
        self.draw_button_clipped(
            "opt_sub:Keys",
            "Keys...",
            ButtonVariant::Secondary,
            RectF::new(grp.right() - 14.0 - 96.0, grp.y + 132.0, 96.0, 26.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let ctx_y = page.y + 300.0;
        draw_list.draw_text(
            RectF::new(x + 16.0, ctx_y, (w - 122.0).max(180.0), 22.0),
            "Customize MHS menu items in context menu of browsers",
            TextDrawStyle::default()
                .with_size(12.0)
                .with_alignment(TextAlignment::Leading),
            ColorToken::TextPrimary,
        );
        self.draw_button_clipped(
            "opt_sub:ContextMenu",
            "Edit...",
            ButtonVariant::Secondary,
            RectF::new(x + w - 96.0, ctx_y - 2.0, 96.0, 26.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let pnl_y = page.y + 330.0;
        draw_list.draw_text(
            RectF::new(x + 16.0, pnl_y, (w - 122.0).max(180.0), 22.0),
            "Customize MHS Download panels in browsers",
            TextDrawStyle::default()
                .with_size(12.0)
                .with_alignment(TextAlignment::Leading),
            ColorToken::TextPrimary,
        );
        self.draw_button_clipped(
            "opt_sub:DownloadPanels",
            "Edit...",
            ButtonVariant::Secondary,
            RectF::new(x + w - 96.0, pnl_y - 2.0, 96.0, 26.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let bot_y = page.y + 362.0;
        draw_list.draw_text(
            RectF::new(x, bot_y + 1.0, 66.0, 22.0),
            "Language:",
            TextDrawStyle::default()
                .with_size(12.0)
                .with_alignment(TextAlignment::Leading),
            ColorToken::TextPrimary,
        );
        let lang_rect = RectF::new(x + 68.0, bot_y, 146.0, 24.0);

        draw_list.draw_text(
            RectF::new(x + 224.0, bot_y + 1.0, 56.0, 22.0),
            "UI Scale:",
            TextDrawStyle::default()
                .with_size(12.0)
                .with_alignment(TextAlignment::Leading),
            ColorToken::TextPrimary,
        );
        let scale_rect = RectF::new(x + 282.0, bot_y, 68.0, 24.0);

        draw_list.draw_text(
            RectF::new(x + 362.0, bot_y + 1.0, 74.0, 22.0),
            "Speed Unit:",
            TextDrawStyle::default()
                .with_size(12.0)
                .with_alignment(TextAlignment::Leading),
            ColorToken::TextPrimary,
        );
        let speed_rect = RectF::from_ltrb(x + 438.0, bot_y, (x + w).max(x + 548.0), bot_y + 24.0);

        let open_dd = render_closed_dropdowns_and_capture_open(
            &[
                (&self.lang_dropdown, "opt_gen_lang", lang_rect),
                (&self.scale_dropdown, "opt_gen_scale", scale_rect),
                (&self.speed_unit_dropdown, "opt_gen_speed_unit", speed_rect),
            ],
            clip,
            palette,
            draw_list,
            hits,
        );

        (396.0, open_dd, clb_rect)
    }

    // ------------------------------------------------------------------------
    // Tab 1: File types
    // ------------------------------------------------------------------------
    fn render_tab_file_types(
        &self,
        page: RectF,
        clip: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        hits: &mut Option<&mut Vec<DialogHit>>,
    ) -> f32 {
        let x = page.x + 14.0;
        let w = (page.width - 28.0).max(200.0);
        draw_section_banner(
            draw_list,
            RectF::new(x, page.y + 8.0, w, 24.0),
            "Downloaded file types",
            palette,
        );

        draw_list.draw_text(
            RectF::new(x, page.y + 38.0, w, 20.0),
            "Automatically start downloading the following file types:",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.ft_types_input,
            "opt_ft_types",
            RectF::new(x, page.y + 60.0, w, 84.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_button_clipped(
            "opt_ft_default_types",
            "Default",
            ButtonVariant::Secondary,
            RectF::new(x + w - 98.0, page.y + 150.0, 98.0, 26.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        draw_list.draw_text(
            RectF::new(x, page.y + 182.0, w, 20.0),
            "Don't start downloading automatically from the following sites:",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.ft_excl_sites_input,
            "opt_ft_excl_sites",
            RectF::new(x, page.y + 204.0, w, 66.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        draw_list.draw_text(
            RectF::new(x, page.y + 278.0, 220.0, 20.0),
            "(separate names by spaces)",
            TextDrawStyle::default().with_size(11.5),
            ColorToken::TextSecondary,
        );
        self.draw_button_clipped(
            "opt_ft_default_sites",
            "Default",
            ButtonVariant::Secondary,
            RectF::new(x + w - 98.0, page.y + 276.0, 98.0, 26.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        draw_list.draw_text(
            RectF::new(x, page.y + 314.0, 196.0, 32.0),
            "Don't start downloading from these addresses:",
            TextDrawStyle::default()
                .with_size(12.0)
                .with_word_wrapping(true)
                .with_trim(false),
            ColorToken::TextPrimary,
        );
        self.draw_button_clipped(
            "opt_sub:FileTypesExclusions",
            "Edit list ...",
            ButtonVariant::Secondary,
            RectF::new(x, page.y + 350.0, 165.0, 28.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let rx = x + 210.0;
        self.draw_toggle_clipped(
            "opt_tog:cap_opened",
            "Capture files opened in browser (PDF, MP3, MP4)",
            self.draft.capture_opened_files,
            RectF::new(rx, page.y + 316.0, (w - 210.0).max(160.0), 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        draw_list.draw_text(
            RectF::new(rx, page.y + 352.0, 140.0, 22.0),
            "Min capture size (KB):",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.ft_min_size_input,
            "opt_ft_min_kb",
            RectF::new(rx + 144.0, page.y + 350.0, 82.0, 24.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_button_clipped(
            "opt_min_cap_dec",
            "-",
            ButtonVariant::Secondary,
            RectF::new(rx + 230.0, page.y + 350.0, 26.0, 24.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_button_clipped(
            "opt_min_cap_inc",
            "+",
            ButtonVariant::Secondary,
            RectF::new(rx + 260.0, page.y + 350.0, 26.0, 24.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        388.0
    }

    // ------------------------------------------------------------------------
    // Tab 2: Save to
    // ------------------------------------------------------------------------
    fn render_tab_save_to(
        &self,
        page: RectF,
        clip: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        hits: &mut Option<&mut Vec<DialogHit>>,
    ) -> (f32, Option<(&'static str, RectF)>) {
        let x = page.x + 14.0;
        let w = (page.width - 28.0).max(200.0);
        draw_section_banner(
            draw_list,
            RectF::new(x, page.y + 8.0, w, 24.0),
            "Categories, file types, folders",
            palette,
        );

        let save_grp = RectF::new(x, page.y + 38.0, w, 212.0);
        draw_group_box(draw_list, save_grp, "Save To...", palette);
        let gx = save_grp.x + 14.0;
        let gw = (save_grp.width - 28.0).max(160.0);

        let cur_cat = self.draft.categories.get(self.selected_category_index);
        let cat_name = cur_cat.map(|c| c.name.as_str()).unwrap_or("General");
        let is_general = cat_name.eq_ignore_ascii_case("General");

        draw_list.draw_text(
            RectF::new(gx, save_grp.y + 18.0, 120.0, 18.0),
            "Category",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        let cat_rect = RectF::new(gx, save_grp.y + 38.0, 285.0, 24.0);
        self.draw_button_clipped(
            "opt_sub:CategoryEditorNew",
            "New",
            ButtonVariant::Primary,
            RectF::new(gx + gw - 94.0, save_grp.y + 14.0, 94.0, 25.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        if !is_general {
            self.draw_button_clipped(
                "opt_sub:CategoryEditor",
                "Edit...",
                ButtonVariant::Secondary,
                RectF::new(gx + gw - 94.0, save_grp.y + 43.0, 94.0, 25.0),
                clip,
                palette,
                draw_list,
                hits,
            );
        } else {
            let mut b = Button::new(
                "opt_sub:CategoryEditor",
                "Edit...",
                ButtonVariant::Secondary,
            )
            .with_width(94.0);
            b.enabled = false;
            b.build_draw_list(
                RectF::new(gx + gw - 94.0, save_grp.y + 43.0, 94.0, 25.0),
                palette,
                draw_list,
            );
        }

        draw_list.draw_text(
            RectF::new(gx, save_grp.y + 72.0, gw, 18.0),
            &format!("Automatically put in \"{cat_name}\" category the following file types:"),
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.cat_exts_input,
            "opt_save_cat_exts",
            RectF::new(gx, save_grp.y + 92.0, gw, 24.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        draw_list.draw_text(
            RectF::new(gx, save_grp.y + 124.0, gw, 18.0),
            &format!("Default download directory for \"{cat_name}\" category"),
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.cat_dir_input,
            "opt_save_cat_dir",
            RectF::new(gx, save_grp.y + 144.0, (gw - 104.0).max(160.0), 24.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_button_clipped(
            "opt_browse_cat_folder",
            "Browse",
            ButtonVariant::Secondary,
            RectF::new(gx + gw - 98.0, save_grp.y + 143.0, 98.0, 25.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let remember_val = cur_cat.is_some_and(|c| c.remember_last_save_path);
        self.draw_toggle_clipped(
            "opt_tog:cat_remember",
            &format!("Change folder for \"{cat_name}\" category on last selected"),
            remember_val,
            RectF::new(gx, save_grp.y + 178.0, gw, 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let chk_y = save_grp.bottom() + 8.0;
        self.draw_toggle_clipped(
            "opt_tog:server_creation",
            "Set file creation date as provided by the server",
            self.draft.set_server_creation_date,
            RectF::new(x + 4.0, chk_y, w * 0.49, 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_toggle_clipped(
            "opt_tog:server_time",
            "Set file modification date/time as provided by server",
            self.draft.set_server_file_timestamp,
            RectF::new(x + w * 0.50, chk_y, w * 0.50, 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let tmp_grp = RectF::new(x, chk_y + 28.0, w, 102.0);
        draw_group_box(draw_list, tmp_grp, "Temporary directory", palette);
        Self::draw_input_clipped(
            &self.tmp_dir_input,
            "opt_save_tmp_dir",
            RectF::new(gx, tmp_grp.y + 22.0, (gw - 104.0).max(160.0), 24.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_button_clipped(
            "opt_browse_tmp_dir",
            "Browse",
            ButtonVariant::Secondary,
            RectF::new(gx + gw - 98.0, tmp_grp.y + 21.0, 98.0, 25.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        draw_list.draw_text(
            RectF::new(gx, tmp_grp.y + 54.0, gw, 40.0),
            "Temporary directory is required for storing file parts during download. Use a separate physical drive from Save To folders when available for faster assembling.",
            TextDrawStyle::default()
                .with_size(11.5)
                .with_word_wrapping(true)
                .with_trim(false),
            ColorToken::TextSecondary,
        );

        let open_dd = render_closed_dropdowns_and_capture_open(
            &[(&self.cat_dropdown, "opt_save_cat", cat_rect)],
            clip,
            palette,
            draw_list,
            hits,
        );

        ((tmp_grp.bottom() - page.y) + 10.0, open_dd)
    }

    // ------------------------------------------------------------------------
    // Tab 3: Downloads
    // ------------------------------------------------------------------------
    fn render_tab_downloads(
        &self,
        page: RectF,
        clip: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        hits: &mut Option<&mut Vec<DialogHit>>,
    ) -> (f32, Option<(&'static str, RectF)>) {
        let x = page.x + 14.0;
        let w = (page.width - 28.0).max(200.0);
        draw_section_banner(
            draw_list,
            RectF::new(x, page.y + 8.0, w, 24.0),
            "Download dialogs, duplicates & virus protection",
            palette,
        );

        let col1_w = 326.0;
        let col2_x = x + 334.0;
        let col2_w = (w - 334.0).max(160.0);
        let y0 = page.y + 38.0;

        self.draw_toggle_clipped(
            "opt_tog:start_dlg",
            "Show start download dialog ('Download File Info')",
            self.draft.show_start_download_dialog,
            RectF::new(x, y0, col1_w, 20.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_toggle_clipped(
            "opt_tog:prog_dlg",
            "Show download progress dialog during transfers",
            self.draft.show_download_progress_dialog,
            RectF::new(x, y0 + 23.0, col1_w, 20.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_toggle_clipped(
            "opt_tog:comp_dlg",
            "Show download complete dialog when finished",
            self.draft.show_download_complete_dialog,
            RectF::new(x, y0 + 46.0, col1_w, 20.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        self.draw_toggle_clipped(
            "opt_tog:keep_private",
            "Keep private downloads (strip cookies)",
            self.draft.keep_private_downloads,
            RectF::new(col2_x, y0, col2_w, 20.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_toggle_clipped(
            "opt_tog:cnl2",
            "Enable Click'n'Load 2 (127.0.0.1:9666)",
            self.draft.enable_click_n_load,
            RectF::new(col2_x, y0 + 23.0, col2_w, 20.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_toggle_clipped(
            "opt_tog:ytdlp_cfg",
            "Use my yt-dlp config file",
            self.draft.use_user_ytdlp_config,
            RectF::new(col2_x, y0 + 46.0, col2_w, 20.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let thm_y = y0 + 70.0;
        self.draw_toggle_clipped(
            "opt_tog:dark_mode",
            "Dark Mode UI Theme",
            self.draft.dark_mode,
            RectF::new(x, thm_y, 162.0, 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        draw_list.draw_text(
            RectF::new(x + 170.0, thm_y, 48.0, 22.0),
            "Theme:",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        let theme_rect = RectF::new(x + 220.0, thm_y, 168.0, 23.0);
        draw_list.draw_text(
            RectF::new(x + 398.0, thm_y, 64.0, 22.0),
            "Subfolder:",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        let sub_rect = RectF::new(x + 464.0, thm_y, (w - 464.0).max(80.0), 23.0);

        let arc_y = thm_y + 26.0;
        self.draw_toggle_clipped(
            "opt_tog:auto_extract",
            "Auto-extract archives",
            self.draft.auto_extract_archives,
            RectF::new(x, arc_y, 154.0, 20.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_toggle_clipped(
            "opt_tog:del_archive",
            "Del archive",
            self.draft.delete_archive_after_extract,
            RectF::new(x + 160.0, arc_y, 96.0, 20.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_toggle_clipped(
            "opt_tog:zone_id",
            "Mark-of-the-Web",
            self.draft.write_zone_identifier,
            RectF::new(x + 262.0, arc_y, 134.0, 20.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_toggle_clipped(
            "opt_tog:prevent_sleep",
            "Prevent Sleep",
            self.draft.prevent_system_sleep,
            RectF::new(x + 404.0, arc_y, (w - 404.0).max(110.0), 20.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let dup_y = arc_y + 25.0;
        draw_list.draw_text(
            RectF::new(x, dup_y + 1.0, 214.0, 22.0),
            "If target file already exists on disk:",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        let dup_rect = RectF::new(x + 220.0, dup_y, (w - 220.0).max(180.0), 23.0);

        let hz_y = dup_y + 28.0;
        self.draw_toggle_clipped(
            "opt_tog:hatch_zip",
            "Use HatchZip in-place extraction",
            self.draft.use_hatch_zip_in_place,
            RectF::new(x, hz_y, 240.0, 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_button_clipped(
            "opt_sub:CustomThemeWcag",
            "Custom Theme...",
            ButtonVariant::Secondary,
            RectF::new(x + w - 274.0, hz_y - 1.0, 120.0, 24.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_button_clipped(
            "opt_sub:ArchivePasswords",
            "Archive Passwords...",
            ButtonVariant::Secondary,
            RectF::new(x + w - 148.0, hz_y - 1.0, 148.0, 24.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let av_grp = RectF::new(x, hz_y + 28.0, w, 96.0);
        draw_group_box(
            draw_list,
            av_grp,
            "Virus checking on download completion",
            palette,
        );
        let gx = av_grp.x + 12.0;
        let gw = (av_grp.width - 24.0).max(160.0);
        self.draw_toggle_clipped(
            "opt_tog:virus_check",
            "Automatically check downloaded files with virus scanner:",
            self.draft.enable_virus_check,
            RectF::new(gx, av_grp.y + 18.0, gw, 20.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        Self::draw_input_clipped(
            &self.av_exe_input,
            "opt_dl_av_exe",
            RectF::new(gx, av_grp.y + 40.0, (gw - 98.0).max(140.0), 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_button_clipped(
            "opt_browse_av_exe",
            "Browse",
            ButtonVariant::Secondary,
            RectF::new(gx + gw - 92.0, av_grp.y + 39.0, 92.0, 24.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        draw_list.draw_text(
            RectF::new(gx, av_grp.y + 68.0, 240.0, 20.0),
            "Command line parameters (%1 = file):",
            TextDrawStyle::default().with_size(11.5),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.av_args_input,
            "opt_dl_av_args",
            RectF::new(gx + 244.0, av_grp.y + 66.0, (gw - 244.0).max(120.0), 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let nat_grp = RectF::new(x, av_grp.bottom() + 6.0, w, 54.0);
        draw_group_box(
            draw_list,
            nat_grp,
            "Optional Chrome / Edge Native Messaging Host (com.shihab.mehedi.idm)",
            palette,
        );
        draw_list.draw_text(
            RectF::new(gx, nat_grp.y + 22.0, 82.0, 22.0),
            "Extension ID:",
            TextDrawStyle::default().with_size(11.5),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.native_ext_id_input,
            "opt_dl_native_ext_id",
            RectF::new(gx + 86.0, nat_grp.y + 20.0, (gw - 258.0).max(140.0), 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_button_clipped(
            "opt_register_native",
            "Register Native Host",
            ButtonVariant::Primary,
            RectF::new(nat_grp.right() - 174.0, nat_grp.y + 19.0, 162.0, 24.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let open_dd = render_closed_dropdowns_and_capture_open(
            &[
                (&self.dup_mode_dropdown, "opt_dl_dup", dup_rect),
                (&self.extract_subfolder_dropdown, "opt_dl_sub", sub_rect),
                (&self.theme_dropdown, "opt_dl_theme", theme_rect),
            ],
            clip,
            palette,
            draw_list,
            hits,
        );

        ((nat_grp.bottom() - page.y) + 10.0, open_dd)
    }

    // ------------------------------------------------------------------------
    // Tab 4: Connection
    // ------------------------------------------------------------------------
    fn render_tab_connection(
        &self,
        page: RectF,
        clip: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        hits: &mut Option<&mut Vec<DialogHit>>,
    ) -> (f32, Option<(&'static str, RectF)>) {
        let x = page.x + 14.0;
        let w = (page.width - 28.0).max(200.0);
        draw_section_banner(
            draw_list,
            RectF::new(x, page.y + 8.0, w, 24.0),
            "Connection type and Dynamic Segmentation (1..128)",
            palette,
        );

        draw_list.draw_text(
            RectF::new(x, page.y + 40.0, 164.0, 22.0),
            "Connection Type / Speed:",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        let prof_rect = RectF::new(x + 168.0, page.y + 38.0, (w - 168.0).max(200.0), 24.0);

        let y2 = page.y + 72.0;
        draw_list.draw_text(
            RectF::new(x, y2, (w - 140.0).max(200.0), 22.0),
            "Default max. conn. number (Dynamic Segmentation 1..128):",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.conn_max_input,
            "opt_conn_max",
            RectF::new(x + w - 128.0, y2 - 1.0, 56.0, 24.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_button_clipped(
            "opt_conn_dec",
            "-",
            ButtonVariant::Secondary,
            RectF::new(x + w - 66.0, y2 - 1.0, 30.0, 24.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_button_clipped(
            "opt_conn_inc",
            "+",
            ButtonVariant::Secondary,
            RectF::new(x + w - 32.0, y2 - 1.0, 30.0, 24.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let y3 = page.y + 102.0;
        self.draw_toggle_clipped(
            "opt_tog:allow_more_32",
            "Unlock >32 connections per file (up to 128)",
            self.draft.allow_more_than_32_connections,
            RectF::new(x, y3, 294.0, 20.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_toggle_clipped(
            "opt_tog:shed_slow",
            "Shed slow connections (< 1/4 peak)",
            self.draft.shed_slow_connections,
            RectF::new(x + 302.0, y3, (w - 302.0).max(160.0), 20.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let y4 = page.y + 128.0;
        self.draw_toggle_clipped(
            "opt_tog:verify_overlap",
            "Verify 64-byte resume overlap",
            self.draft.verify_resume_overlap,
            RectF::new(x, y4, 294.0, 20.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_toggle_clipped(
            "opt_tog:sparse_files",
            "Use NTFS Sparse files",
            self.draft.enable_sparse_files,
            RectF::new(x + 302.0, y4, (w - 302.0).max(160.0), 20.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let y5 = page.y + 158.0;
        draw_list.draw_text(
            RectF::new(x, y5 + 1.0, 240.0, 22.0),
            "Pause between auto-retry attempts (s):",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.retry_sec_input,
            "opt_conn_retry_sec",
            RectF::new(x + 246.0, y5, 76.0, 23.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        draw_list.draw_text(
            RectF::new(x + 340.0, y5 + 1.0, 82.0, 22.0),
            "Max retries:",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.max_retries_input,
            "opt_conn_max_ret",
            RectF::new(x + 424.0, y5, 76.0, 23.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let y6 = page.y + 190.0;
        self.draw_toggle_clipped(
            "opt_tog:speed_limiter",
            "Enable Global Speed Limiter",
            self.draft.global_speed_limiter_enabled,
            RectF::new(x, y6, 232.0, 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        draw_list.draw_text(
            RectF::new(x + 240.0, y6 + 1.0, 152.0, 22.0),
            "Max rate (KBytes/sec):",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.glob_spd_input,
            "opt_conn_glob_spd",
            RectF::new(x + 394.0, y6, 106.0, 23.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let y7 = page.y + 222.0;
        draw_list.draw_text(
            RectF::new(x, y7, w, 18.0),
            "User-Agent for manually added downloads:",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.ua_input,
            "opt_conn_ua",
            RectF::new(x, y7 + 21.0, w, 24.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let q_grp = RectF::new(x, page.y + 278.0, w, 92.0);
        draw_group_box(
            draw_list,
            q_grp,
            "Rolling Download Quota & Per-Host Connection Limits",
            palette,
        );
        let gx = q_grp.x + 12.0;
        self.draw_toggle_clipped(
            "opt_tog:quota",
            "Enable Rolling Quota (MB):",
            self.draft.quota_enabled,
            RectF::new(gx, q_grp.y + 22.0, 192.0, 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        Self::draw_input_clipped(
            &self.quota_mb_input,
            "opt_conn_quota_mb",
            RectF::new(gx + 198.0, q_grp.y + 21.0, 88.0, 23.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        draw_list.draw_text(
            RectF::new(gx + 300.0, q_grp.y + 22.0, 102.0, 22.0),
            "Window (hours):",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.quota_hrs_input,
            "opt_conn_quota_hrs",
            RectF::new(gx + 404.0, q_grp.y + 21.0, 68.0, 23.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let used_label = format!(
            "Used in window: {}",
            format_bytes(self.quota_used_bytes.min(i64::MAX as u64) as i64)
        );
        draw_list.draw_text(
            RectF::new(gx, q_grp.y + 56.0, 320.0, 22.0),
            &used_label,
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextSecondary,
        );
        self.draw_button_clipped(
            "opt_sub:HostLimits",
            "Per-Host Limits...",
            ButtonVariant::Secondary,
            RectF::new(q_grp.right() - 158.0, q_grp.y + 53.0, 146.0, 25.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let open_dd = render_closed_dropdowns_and_capture_open(
            &[(&self.conn_profile_dropdown, "opt_conn_profile", prof_rect)],
            clip,
            palette,
            draw_list,
            hits,
        );

        ((q_grp.bottom() - page.y) + 12.0, open_dd)
    }

    // ------------------------------------------------------------------------
    // Tab 5: Proxy / Socks
    // ------------------------------------------------------------------------
    fn render_tab_proxy_socks(
        &self,
        page: RectF,
        clip: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        hits: &mut Option<&mut Vec<DialogHit>>,
    ) -> (f32, Option<(&'static str, RectF)>) {
        let x = page.x + 14.0;
        let w = (page.width - 28.0).max(200.0);
        draw_section_banner(
            draw_list,
            RectF::new(x, page.y + 8.0, w, 24.0),
            "Proxy and SOCKS configuration",
            palette,
        );

        let http_grp = RectF::new(x, page.y + 38.0, w, 120.0);
        draw_group_box(draw_list, http_grp, "HTTP / HTTPS / FTP Proxy", palette);
        let gx = http_grp.x + 12.0;
        let gw = (http_grp.width - 24.0).max(160.0);
        self.draw_toggle_clipped(
            "opt_tog:use_http_proxy",
            "Use HTTP / HTTPS Proxy server",
            self.draft.use_http_proxy,
            RectF::new(gx, http_grp.y + 20.0, 260.0, 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        draw_list.draw_text(
            RectF::new(gx, http_grp.y + 52.0, 134.0, 22.0),
            "Proxy server address:",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.proxy_host_input,
            "opt_prx_host",
            RectF::new(gx + 138.0, http_grp.y + 50.0, (gw - 290.0).max(120.0), 23.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        draw_list.draw_text(
            RectF::new(gx + gw - 140.0, http_grp.y + 52.0, 38.0, 22.0),
            "Port:",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.proxy_port_input,
            "opt_prx_port",
            RectF::new(gx + gw - 96.0, http_grp.y + 50.0, 96.0, 23.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        draw_list.draw_text(
            RectF::new(gx, http_grp.y + 84.0, 134.0, 22.0),
            "User name:",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.proxy_user_input,
            "opt_prx_user",
            RectF::new(gx + 138.0, http_grp.y + 82.0, 168.0, 23.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        draw_list.draw_text(
            RectF::new(gx + 318.0, http_grp.y + 84.0, 68.0, 22.0),
            "Password:",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.proxy_pass_input,
            "opt_prx_pass",
            RectF::new(gx + 388.0, http_grp.y + 82.0, (gw - 388.0).max(110.0), 23.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let socks_grp = RectF::new(x, http_grp.bottom() + 8.0, w, 92.0);
        draw_group_box(draw_list, socks_grp, "SOCKS Proxy", palette);
        self.draw_toggle_clipped(
            "opt_tog:use_socks_proxy",
            "Use SOCKS4 / SOCKS5 proxy server",
            self.draft.use_socks_proxy,
            RectF::new(gx, socks_grp.y + 20.0, 280.0, 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        draw_list.draw_text(
            RectF::new(gx, socks_grp.y + 52.0, 134.0, 22.0),
            "SOCKS server address:",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.socks_host_input,
            "opt_prx_socks_host",
            RectF::new(
                gx + 138.0,
                socks_grp.y + 50.0,
                (gw - 290.0).max(120.0),
                23.0,
            ),
            clip,
            palette,
            draw_list,
            hits,
        );
        draw_list.draw_text(
            RectF::new(gx + gw - 140.0, socks_grp.y + 52.0, 38.0, 22.0),
            "Port:",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.socks_port_input,
            "opt_prx_socks_port",
            RectF::new(gx + gw - 96.0, socks_grp.y + 50.0, 96.0, 23.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let pac_grp = RectF::new(x, socks_grp.bottom() + 8.0, w, 124.0);
        draw_group_box(
            draw_list,
            pac_grp,
            "PAC Auto-Config Script & DNS Mode (System / Plain UDP / Encrypted DoH)",
            palette,
        );
        draw_list.draw_text(
            RectF::new(gx, pac_grp.y + 22.0, 134.0, 22.0),
            "PAC Script URL (.pac):",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.pac_url_input,
            "opt_prx_pac",
            RectF::new(gx + 138.0, pac_grp.y + 20.0, (gw - 138.0).max(160.0), 23.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        draw_list.draw_text(
            RectF::new(gx, pac_grp.y + 54.0, 74.0, 22.0),
            "DNS Mode:",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        let dm_rect = RectF::new(gx + 76.0, pac_grp.y + 52.0, 118.0, 23.0);
        let dp_rect = RectF::new(gx + 202.0, pac_grp.y + 52.0, 110.0, 23.0);
        Self::draw_input_clipped(
            &self.custom_doh_input,
            "opt_prx_doh_url",
            RectF::new(gx + 320.0, pac_grp.y + 52.0, (gw - 320.0).max(120.0), 23.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        draw_list.draw_text(
            RectF::new(gx, pac_grp.y + 88.0, 82.0, 22.0),
            "Plain DNS IP:",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.plain_dns_input,
            "opt_prx_plain_dns",
            RectF::new(gx + 84.0, pac_grp.y + 86.0, 120.0, 23.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        draw_list.draw_text(
            RectF::new(gx + 214.0, pac_grp.y + 88.0, 76.0, 22.0),
            "NextDNS ID:",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.nextdns_input,
            "opt_prx_nextdns",
            RectF::new(gx + 292.0, pac_grp.y + 86.0, 110.0, 23.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_toggle_clipped(
            "opt_tog:dns_fallback",
            "Fallback to System",
            self.draft.dns_fallback_to_system,
            RectF::new(gx + 412.0, pac_grp.y + 86.0, (gw - 412.0).max(110.0), 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let open_dd = render_closed_dropdowns_and_capture_open(
            &[
                (&self.dns_mode_dropdown, "opt_prx_dns_mode", dm_rect),
                (&self.doh_provider_dropdown, "opt_prx_doh_prov", dp_rect),
            ],
            clip,
            palette,
            draw_list,
            hits,
        );

        ((pac_grp.bottom() - page.y) + 10.0, open_dd)
    }

    // ------------------------------------------------------------------------
    // Tab 6: Sites Logins (Scrollable 3-column table + inline New / Del)
    // ------------------------------------------------------------------------
    fn render_tab_sites_logins(
        &mut self,
        page: RectF,
        clip: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        hits: &mut Option<&mut Vec<DialogHit>>,
    ) -> (f32, RectF) {
        let x = page.x + 14.0;
        let w = (page.width - 28.0).max(200.0);
        draw_section_banner(
            draw_list,
            RectF::new(x, page.y + 8.0, w, 24.0),
            "Passwords for authenticated HTTP/HTTPS/FTP servers",
            palette,
        );

        let table_rect = RectF::new(x, page.y + 38.0, w, 278.0);
        draw_list.fill_rect(table_rect, ColorToken::BackgroundCard);
        draw_list.stroke_rect(table_rect, 1.0, ColorToken::ButtonBorder);

        let hdr = RectF::new(
            table_rect.x + 1.0,
            table_rect.y + 1.0,
            table_rect.width - 2.0,
            24.0,
        );
        draw_list.fill_rect(hdr, ColorToken::GridHeaderBackground);
        draw_list.draw_line(
            PointF::new(hdr.x, hdr.bottom()),
            PointF::new(hdr.right(), hdr.bottom()),
            1.0,
            ColorToken::GridHeaderBorder,
        );
        draw_list.draw_text(
            RectF::new(hdr.x + 10.0, hdr.y, 290.0, hdr.height),
            "Server / Path",
            TextDrawStyle::default().with_size(12.0).with_weight(600),
            ColorToken::GridHeaderText,
        );
        draw_list.draw_text(
            RectF::new(hdr.x + 306.0, hdr.y, 170.0, hdr.height),
            "User",
            TextDrawStyle::default().with_size(12.0).with_weight(600),
            ColorToken::GridHeaderText,
        );
        draw_list.draw_text(
            RectF::new(
                hdr.x + 480.0,
                hdr.y,
                (hdr.width - 486.0).max(60.0),
                hdr.height,
            ),
            "Password",
            TextDrawStyle::default().with_size(12.0).with_weight(600),
            ColorToken::GridHeaderText,
        );

        let body_rect = RectF::from_ltrb(
            table_rect.x + 1.0,
            hdr.bottom(),
            table_rect.right() - 1.0,
            table_rect.bottom() - 1.0,
        );
        let row_h = 24.0f32;
        let visible_rows = ((body_rect.height - 2.0) / row_h).floor().max(1.0) as usize;
        let total = self.draft.site_logins.len();
        let max_off = total.saturating_sub(visible_rows);
        if self.sites_logins_scroll_offset > max_off {
            self.sites_logins_scroll_offset = max_off;
        }
        let needs_scroll = total > visible_rows;
        let row_w = if needs_scroll {
            (body_rect.width - PAGE_SCROLLBAR_WIDTH - 2.0).max(120.0)
        } else {
            body_rect.width - 2.0
        };

        let table_clip = intersect_rect(body_rect, clip).unwrap_or(body_rect);
        draw_list.push_clip(table_clip);
        let mut ry = body_rect.y + 2.0;
        if self.draft.site_logins.is_empty() {
            draw_list.draw_text(
                RectF::new(body_rect.x + 12.0, ry + 8.0, body_rect.width - 24.0, 22.0),
                "No saved site logins yet. Enter Server / Path, User, and Password below, then click New.",
                TextDrawStyle::default().with_size(12.0),
                ColorToken::TextSecondary,
            );
        } else {
            for (idx, cred) in self
                .draft
                .site_logins
                .iter()
                .enumerate()
                .skip(self.sites_logins_scroll_offset)
                .take(visible_rows)
            {
                let row_rect = RectF::new(body_rect.x + 1.0, ry, row_w, 23.0);
                let is_hovered = self
                    .hovered_action_id
                    .as_deref()
                    .and_then(|h| h.strip_prefix("opt_login_row:"))
                    .and_then(|s| s.parse::<usize>().ok())
                    == Some(idx);
                if self.selected_login_index == Some(idx) {
                    draw_list.fill_rect(row_rect, ColorToken::GridRowSelectedFill);
                } else if is_hovered {
                    draw_list.fill_rect(row_rect, ColorToken::DropdownItemHover);
                }
                draw_list.draw_text(
                    RectF::new(row_rect.x + 10.0, row_rect.y, 286.0, row_rect.height),
                    &cred.server_pattern,
                    TextDrawStyle::default().with_size(12.0),
                    ColorToken::TextPrimary,
                );
                draw_list.draw_text(
                    RectF::new(row_rect.x + 306.0, row_rect.y, 168.0, row_rect.height),
                    &cred.user_name,
                    TextDrawStyle::default().with_size(12.0),
                    ColorToken::TextPrimary,
                );
                draw_list.draw_text(
                    RectF::new(
                        row_rect.x + 480.0,
                        row_rect.y,
                        (row_rect.width - 486.0).max(52.0),
                        row_rect.height,
                    ),
                    "******",
                    TextDrawStyle::default().with_size(12.0),
                    ColorToken::TextSecondary,
                );
                if let Some(vis) = intersect_rect(row_rect, table_clip) {
                    super::record_action_hit(hits, vis, format!("opt_login_row:{idx}"));
                }
                ry += row_h;
            }
            if needs_scroll {
                let sb_rect = RectF::new(
                    body_rect.right() - PAGE_SCROLLBAR_WIDTH,
                    body_rect.y,
                    PAGE_SCROLLBAR_WIDTH,
                    body_rect.height,
                );
                draw_table_scrollbar(
                    sb_rect,
                    table_clip,
                    self.sites_logins_scroll_offset,
                    visible_rows,
                    total,
                    "opt_login_scroll_up",
                    "opt_login_scroll_down",
                    draw_list,
                    hits,
                );
            }
        }
        draw_list.pop_clip();

        let bar_y = table_rect.bottom() + 12.0;
        let btn_del_w = 72.0;
        let btn_new_w = 76.0;
        let inputs_total = (w - btn_del_w - btn_new_w - 18.0).max(240.0);
        let srv_w = (inputs_total * 0.46).floor();
        let usr_w = (inputs_total * 0.27).floor();
        let pwd_w = (inputs_total - srv_w - usr_w - 12.0).max(80.0);

        Self::draw_input_clipped(
            &self.login_quick_srv,
            "opt_login_srv",
            RectF::new(x, bar_y, srv_w, 24.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        Self::draw_input_clipped(
            &self.login_quick_user,
            "opt_login_user",
            RectF::new(x + srv_w + 6.0, bar_y, usr_w, 24.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        Self::draw_input_clipped(
            &self.login_quick_pass,
            "opt_login_pass",
            RectF::new(x + srv_w + usr_w + 12.0, bar_y, pwd_w, 24.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_button_clipped(
            "opt_add_login_quick",
            "New",
            ButtonVariant::Primary,
            RectF::new(
                x + w - btn_del_w - btn_new_w - 6.0,
                bar_y - 1.0,
                btn_new_w,
                26.0,
            ),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_button_clipped(
            "opt_del_login",
            "Del",
            ButtonVariant::Danger,
            RectF::new(x + w - btn_del_w, bar_y - 1.0, btn_del_w, 26.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        ((bar_y + 26.0 - page.y) + 12.0, table_rect)
    }

    // ------------------------------------------------------------------------
    // Tab 7: Dial Up / VPN
    // ------------------------------------------------------------------------
    fn render_tab_dial_up_vpn(
        &self,
        page: RectF,
        clip: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        hits: &mut Option<&mut Vec<DialogHit>>,
    ) -> (f32, Option<(&'static str, RectF)>) {
        let x = page.x + 14.0;
        let w = (page.width - 28.0).max(200.0);
        draw_section_banner(
            draw_list,
            RectF::new(x, page.y + 8.0, w, 24.0),
            "Dial-Up Networking and VPN connection monitor",
            palette,
        );

        draw_list.draw_text(
            RectF::new(x, page.y + 46.0, 206.0, 22.0),
            "Connection / VPN adapter profile:",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.dial_conn_input,
            "opt_dial_conn",
            RectF::new(x + 214.0, page.y + 44.0, (w - 214.0).max(160.0), 24.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        self.draw_toggle_clipped(
            "opt_tog:redial",
            "Automatically resume/reconnect queued transfers when network is restored",
            self.draft.redial_if_disconnected,
            RectF::new(x, page.y + 82.0, w, 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_toggle_clipped(
            "opt_tog:hangup",
            "Disconnect Dial-Up / VPN connection when scheduled queue finishes",
            self.draft.hang_up_when_done,
            RectF::new(x, page.y + 112.0, w, 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        draw_list.draw_text(
            RectF::new(x, page.y + 142.0, w, 34.0),
            "Note: Per-queue start/stop times and exit-on-complete actions can also be configured in the Scheduler window.",
            TextDrawStyle::default()
                .with_size(11.5)
                .with_word_wrapping(true)
                .with_trim(false),
            ColorToken::TextSecondary,
        );

        let vpn_grp = RectF::new(x, page.y + 186.0, w, 122.0);
        draw_group_box(
            draw_list,
            vpn_grp,
            "VPN Kill-Switch (Bind Transfers to Specific Network Adapter / Interface)",
            palette,
        );
        let gx = vpn_grp.x + 12.0;
        let gw = (vpn_grp.width - 24.0).max(160.0);
        draw_list.draw_text(
            RectF::new(gx, vpn_grp.y + 22.0, gw, 20.0),
            "Bind outbound sockets to adapter (fail-closed if adapter drops):",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        let adp_rect = RectF::new(gx, vpn_grp.y + 48.0, gw, 24.0);
        self.draw_toggle_clipped(
            "opt_tog:netwatch",
            "Auto-resume stalled downloads when network connectivity returns (netwatch)",
            self.draft.auto_resume_on_network_restore,
            RectF::new(gx, vpn_grp.y + 84.0, gw, 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let lan_y = vpn_grp.bottom() + 10.0;
        self.draw_toggle_clipped(
            "opt_tog:allow_private_lan",
            "Allow local LAN / ISP FTP downloads (RFC 1918 & CGNAT)",
            self.draft.allow_private_network_downloads,
            RectF::new(x, lan_y, w, 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        draw_list.draw_text(
            RectF::new(x + 22.0, lan_y + 22.0, (w - 22.0).max(160.0), 32.0),
            "Allows local network, NAS & ISP media servers (e.g. BDIX/FTP). Loopback & cloud metadata stay blocked.",
            TextDrawStyle::default()
                .with_size(11.0)
                .with_word_wrapping(true)
                .with_trim(false),
            ColorToken::TextSecondary,
        );

        let open_dd = render_closed_dropdowns_and_capture_open(
            &[(&self.bind_adapter_dropdown, "opt_dial_adapter", adp_rect)],
            clip,
            palette,
            draw_list,
            hits,
        );

        ((lan_y + 56.0 - page.y) + 8.0, open_dd)
    }

    // ------------------------------------------------------------------------
    // Tab 8: Sounds (Browse *.wav + Play preview matching MHSdownloaD)
    // ------------------------------------------------------------------------
    fn render_tab_sounds(
        &self,
        page: RectF,
        clip: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        hits: &mut Option<&mut Vec<DialogHit>>,
    ) -> f32 {
        let x = page.x + 14.0;
        let w = (page.width - 28.0).max(200.0);
        draw_section_banner(
            draw_list,
            RectF::new(x, page.y + 8.0, w, 24.0),
            "Audio notifications for download events",
            palette,
        );

        let comp_grp = RectF::new(x, page.y + 44.0, w, 98.0);
        draw_group_box(draw_list, comp_grp, "Download complete", palette);
        let gx = comp_grp.x + 12.0;
        let gw = (comp_grp.width - 24.0).max(160.0);
        let browse_w = 82.0;
        let play_w = 78.0;
        let input_w = (gw - browse_w - play_w - 14.0).max(140.0);

        self.draw_toggle_clipped(
            "opt_tog:sound_done",
            "Play sound when a download finishes (leave blank for default system chime):",
            self.draft.play_sound_complete,
            RectF::new(gx, comp_grp.y + 22.0, gw, 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        Self::draw_input_clipped(
            &self.sound_complete_input,
            "opt_snd_comp",
            RectF::new(gx, comp_grp.y + 54.0, input_w, 24.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_button_clipped(
            "opt_browse_snd_comp",
            "Browse",
            ButtonVariant::Secondary,
            RectF::new(gx + input_w + 6.0, comp_grp.y + 53.0, browse_w, 26.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_button_clipped(
            "opt_play_snd_comp",
            "Play ▶",
            ButtonVariant::Secondary,
            RectF::new(
                gx + input_w + browse_w + 12.0,
                comp_grp.y + 53.0,
                play_w,
                26.0,
            ),
            clip,
            palette,
            draw_list,
            hits,
        );

        let err_grp = RectF::new(x, comp_grp.bottom() + 14.0, w, 98.0);
        draw_group_box(draw_list, err_grp, "Download failed / error", palette);
        self.draw_toggle_clipped(
            "opt_tog:sound_err",
            "Play sound when a download encounters an error:",
            self.draft.play_sound_error,
            RectF::new(gx, err_grp.y + 22.0, gw, 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        Self::draw_input_clipped(
            &self.sound_error_input,
            "opt_snd_err",
            RectF::new(gx, err_grp.y + 54.0, input_w, 24.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_button_clipped(
            "opt_browse_snd_err",
            "Browse",
            ButtonVariant::Secondary,
            RectF::new(gx + input_w + 6.0, err_grp.y + 53.0, browse_w, 26.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_button_clipped(
            "opt_play_snd_err",
            "Play ▶",
            ButtonVariant::Secondary,
            RectF::new(
                gx + input_w + browse_w + 12.0,
                err_grp.y + 53.0,
                play_w,
                26.0,
            ),
            clip,
            palette,
            draw_list,
            hits,
        );

        (err_grp.bottom() - page.y) + 12.0
    }

    // ------------------------------------------------------------------------
    // Tab 9: Debrid & Vault (Scrollable table + Save & Test + Purge confirm)
    // ------------------------------------------------------------------------
    fn render_tab_debrid_vault(
        &mut self,
        page: RectF,
        clip: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        hits: &mut Option<&mut Vec<DialogHit>>,
    ) -> (f32, Option<(&'static str, RectF)>, RectF) {
        let x = page.x + 14.0;
        let w = (page.width - 28.0).max(200.0);
        draw_section_banner(
            draw_list,
            RectF::new(x, page.y + 8.0, w, 24.0),
            "Multi-Host Debrid Accounts & DPAPI Encrypted Secret Vault",
            palette,
        );

        let table_rect = RectF::new(x, page.y + 38.0, w, 148.0);
        draw_list.fill_rect(table_rect, ColorToken::BackgroundCard);
        draw_list.stroke_rect(table_rect, 1.0, ColorToken::ButtonBorder);

        let hdr = RectF::new(
            table_rect.x + 1.0,
            table_rect.y + 1.0,
            table_rect.width - 2.0,
            22.0,
        );
        draw_list.fill_rect(hdr, ColorToken::GridHeaderBackground);
        draw_list.draw_text(
            RectF::new(hdr.x + 8.0, hdr.y, 130.0, hdr.height),
            "Provider",
            TextDrawStyle::default().with_size(11.5).with_weight(600),
            ColorToken::GridHeaderText,
        );
        draw_list.draw_text(
            RectF::new(hdr.x + 140.0, hdr.y, 68.0, hdr.height),
            "Enabled",
            TextDrawStyle::default().with_size(11.5).with_weight(600),
            ColorToken::GridHeaderText,
        );
        draw_list.draw_text(
            RectF::new(hdr.x + 214.0, hdr.y, 150.0, hdr.height),
            "API Token",
            TextDrawStyle::default().with_size(11.5).with_weight(600),
            ColorToken::GridHeaderText,
        );
        draw_list.draw_text(
            RectF::new(
                hdr.x + 370.0,
                hdr.y,
                (hdr.width - 376.0).max(80.0),
                hdr.height,
            ),
            "Account Status",
            TextDrawStyle::default().with_size(11.5).with_weight(600),
            ColorToken::GridHeaderText,
        );

        let body_rect = RectF::from_ltrb(
            table_rect.x + 1.0,
            hdr.bottom(),
            table_rect.right() - 1.0,
            table_rect.bottom() - 1.0,
        );
        let row_h = 23.0f32;
        let visible_rows = ((body_rect.height - 2.0) / row_h).floor().max(1.0) as usize;
        let total = self.draft.debrid_accounts.len();
        let max_off = total.saturating_sub(visible_rows);
        if self.debrid_scroll_offset > max_off {
            self.debrid_scroll_offset = max_off;
        }
        let needs_scroll = total > visible_rows;
        let row_w = if needs_scroll {
            (body_rect.width - PAGE_SCROLLBAR_WIDTH - 2.0).max(160.0)
        } else {
            body_rect.width - 2.0
        };

        let table_clip = intersect_rect(body_rect, clip).unwrap_or(body_rect);
        draw_list.push_clip(table_clip);
        let mut ry = body_rect.y + 2.0;
        for (idx, acc) in self
            .draft
            .debrid_accounts
            .iter()
            .enumerate()
            .skip(self.debrid_scroll_offset)
            .take(visible_rows)
        {
            let row_rect = RectF::new(body_rect.x + 1.0, ry, row_w, 22.0);
            let is_hovered = self
                .hovered_action_id
                .as_deref()
                .and_then(|h| h.strip_prefix("opt_deb_row:"))
                .and_then(|s| s.parse::<usize>().ok())
                == Some(idx);
            if self.selected_debrid_index == Some(idx) {
                draw_list.fill_rect(row_rect, ColorToken::GridRowSelectedFill);
            } else if is_hovered {
                draw_list.fill_rect(row_rect, ColorToken::DropdownItemHover);
            }
            let raw_tok = acc.encrypted_api_token.expose();
            let masked = if raw_tok.is_empty() {
                "(not set)".to_string()
            } else {
                let tail_start = raw_tok.len().saturating_sub(4);
                let tail = &raw_tok[tail_start..];
                format!("dpapi:****{tail}")
            };
            draw_list.draw_text(
                RectF::new(row_rect.x + 8.0, row_rect.y, 128.0, row_rect.height),
                &acc.provider,
                TextDrawStyle::default().with_size(12.0),
                ColorToken::TextPrimary,
            );
            draw_list.draw_text(
                RectF::new(row_rect.x + 140.0, row_rect.y, 64.0, row_rect.height),
                if acc.enabled { "Yes" } else { "No" },
                TextDrawStyle::default().with_size(12.0),
                ColorToken::TextPrimary,
            );
            draw_list.draw_text(
                RectF::new(row_rect.x + 214.0, row_rect.y, 146.0, row_rect.height),
                &masked,
                TextDrawStyle::default().with_size(12.0),
                ColorToken::TextSecondary,
            );
            draw_list.draw_text(
                RectF::new(
                    row_rect.x + 370.0,
                    row_rect.y,
                    (row_rect.width - 376.0).max(80.0),
                    row_rect.height,
                ),
                &acc.account_status,
                TextDrawStyle::default().with_size(12.0),
                ColorToken::TextPrimary,
            );
            if let Some(vis) = intersect_rect(row_rect, table_clip) {
                super::record_action_hit(hits, vis, format!("opt_deb_row:{idx}"));
            }
            ry += row_h;
        }
        if needs_scroll {
            let sb_rect = RectF::new(
                body_rect.right() - PAGE_SCROLLBAR_WIDTH,
                body_rect.y,
                PAGE_SCROLLBAR_WIDTH,
                body_rect.height,
            );
            draw_table_scrollbar(
                sb_rect,
                table_clip,
                self.debrid_scroll_offset,
                visible_rows,
                total,
                "opt_deb_scroll_up",
                "opt_deb_scroll_down",
                draw_list,
                hits,
            );
        }
        draw_list.pop_clip();

        let bar_y = table_rect.bottom() + 10.0;
        draw_list.draw_text(
            RectF::new(x, bar_y + 1.0, 58.0, 22.0),
            "Provider:",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        let prov_rect = RectF::new(x + 62.0, bar_y, 130.0, 24.0);
        draw_list.draw_text(
            RectF::new(x + 200.0, bar_y + 1.0, 66.0, 22.0),
            "API Token:",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        let save_btn_w = 114.0;
        Self::draw_input_clipped(
            &self.debrid_tok_input,
            "opt_deb_tok",
            RectF::new(
                x + 270.0,
                bar_y,
                (w - 270.0 - save_btn_w - 8.0).max(110.0),
                24.0,
            ),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_button_clipped(
            "opt_deb_save_quick",
            "Save & Test",
            ButtonVariant::Primary,
            RectF::new(x + w - save_btn_w, bar_y - 1.0, save_btn_w, 26.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let vault_grp = RectF::new(x, bar_y + 34.0, w, 134.0);
        draw_group_box(
            draw_list,
            vault_grp,
            "Windows DPAPI Secret Vault & Security Controls",
            palette,
        );
        let gx = vault_grp.x + 12.0;
        let gw = (vault_grp.width - 24.0).max(160.0);
        draw_list.draw_text(
            RectF::new(gx, vault_grp.y + 22.0, gw, 56.0),
            "All site login passwords, proxy credentials, and Debrid API tokens are encrypted at rest using Windows Data Protection API (DPAPI CurrentUser scope) with 'dpapi:' envelopes.\nClick 'Forget All Sign-Ins' to purge saved passwords, tokens, and remote sessions.",
            TextDrawStyle::default()
                .with_size(11.5)
                .with_word_wrapping(true)
                .with_trim(false),
            ColorToken::TextSecondary,
        );
        self.draw_button_clipped(
            "opt_purge_vault",
            "Forget All Sign-Ins (Purge Vault)",
            ButtonVariant::Danger,
            RectF::new(gx, vault_grp.y + 88.0, 250.0, 30.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let open_dd = render_closed_dropdowns_and_capture_open(
            &[(&self.debrid_prov_dropdown, "opt_deb_prov", prov_rect)],
            clip,
            palette,
            draw_list,
            hits,
        );

        ((vault_grp.bottom() - page.y) + 12.0, open_dd, table_rect)
    }

    // ------------------------------------------------------------------------
    // Tab 10: Updates & P2P (Auto-Updater, Version Manager & Rollback, P2P)
    // ------------------------------------------------------------------------
    fn render_tab_updates_p2p(
        &mut self,
        page: RectF,
        clip: RectF,
        palette: &ThemePaletteRuntime,
        draw_list: &mut DrawList,
        hits: &mut Option<&mut Vec<DialogHit>>,
    ) -> (f32, RectF) {
        let x = page.x + 14.0;
        let w = (page.width - 28.0).max(200.0);
        draw_section_banner(
            draw_list,
            RectF::new(x, page.y + 8.0, w, 24.0),
            "GitHub Releases Auto-Updater, Version Manager & BitTorrent P2P",
            palette,
        );

        let repo_slug = self.resolved_update_repo_slug().to_string();
        let upd_grp = RectF::new(x, page.y + 38.0, w, 152.0);
        draw_group_box(
            draw_list,
            upd_grp,
            &format!("GitHub Releases Auto-Updater ({repo_slug})"),
            palette,
        );
        let gx = upd_grp.x + 12.0;
        let gw = (upd_grp.width - 24.0).max(160.0);

        self.draw_toggle_clipped(
            "opt_tog:auto_update",
            "Auto-check GitHub Releases (notify every 4 days; 1x per new release when rolled back)",
            self.draft.auto_check_updates,
            RectF::new(gx, upd_grp.y + 22.0, gw, 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_toggle_clipped(
            "opt_tog:pre_release",
            "Include pre-release / beta builds when checking for updates",
            self.draft.update_include_prereleases,
            RectF::new(gx, upd_grp.y + 48.0, gw, 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let cur_ver = self.effective_current_version().to_string();
        let mode_label = match self.update_status.install_mode {
            InstallMode::Portable => "Portable",
            InstallMode::InstalledSetup => "Setup",
        };
        let staging_label = format_bytes_compact(self.update_status.staging_bytes as i64);
        let skipped_suffix = if self.draft.skipped_update_version.trim().is_empty() {
            String::new()
        } else {
            format!(
                "  |  Skipped: v{}",
                self.draft.skipped_update_version.trim()
            )
        };
        let ver_text = format!(
            "Installed: v{cur_ver} ({mode_label})  |  Staging: {staging_label}{skipped_suffix}"
        );
        let status_w = if self.update_status.rolled_back_mode {
            (gw - 96.0).max(120.0)
        } else {
            gw
        };
        draw_list.draw_text(
            RectF::new(gx, upd_grp.y + 76.0, status_w, 22.0),
            &ver_text,
            TextDrawStyle::default().with_size(11.5),
            ColorToken::TextSecondary,
        );
        if self.update_status.rolled_back_mode {
            let rb_pill = RectF::new(gx + gw - 88.0, upd_grp.y + 76.0, 88.0, 20.0);
            draw_list.fill_rounded_rect(
                rb_pill,
                4.0,
                ThemeColor::with_alpha(ColorToken::AccentAmber, 0.22),
            );
            draw_list.stroke_rounded_rect(rb_pill, 4.0, 1.0, ColorToken::AccentAmber);
            draw_list.draw_text(
                rb_pill,
                "Rolled Back",
                TextDrawStyle::default()
                    .with_size(10.5)
                    .with_weight(700)
                    .with_alignment(TextAlignment::Center),
                ColorToken::AccentAmber,
            );
        }

        let bar_y = upd_grp.y + 108.0;
        self.draw_button_clipped(
            "opt_check_updates",
            "Check for Updates Now...",
            ButtonVariant::Primary,
            RectF::new(gx, bar_y, 166.0, 28.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_button_clipped(
            "opt_refresh_releases",
            "Refresh Versions",
            ButtonVariant::Secondary,
            RectF::new(gx + 172.0, bar_y, 128.0, 28.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_button_clipped(
            "opt_clean_staging",
            "Clean Staging",
            ButtonVariant::Secondary,
            RectF::new(gx + 306.0, bar_y, 112.0, 28.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_button_clipped(
            "opt_reset_skipped_ver",
            "Reset Skipped",
            ButtonVariant::Secondary,
            RectF::new(gx + 424.0, bar_y, 116.0, 28.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let vm_grp = RectF::new(x, upd_grp.bottom() + 10.0, w, 256.0);
        draw_group_box(draw_list, vm_grp, "Version Manager & Rollback", palette);

        let table_rect = RectF::new(gx, vm_grp.y + 22.0, gw, 126.0);
        draw_list.fill_rect(table_rect, ColorToken::BackgroundCard);
        draw_list.stroke_rect(table_rect, 1.0, ColorToken::ButtonBorder);

        let hdr = RectF::new(
            table_rect.x + 1.0,
            table_rect.y + 1.0,
            table_rect.width - 2.0,
            24.0,
        );
        draw_list.fill_rect(hdr, ColorToken::GridHeaderBackground);
        draw_list.draw_line(
            PointF::new(hdr.x, hdr.bottom()),
            PointF::new(hdr.right(), hdr.bottom()),
            1.0,
            ColorToken::GridHeaderBorder,
        );
        draw_list.draw_text(
            RectF::new(hdr.x + 8.0, hdr.y, 102.0, hdr.height),
            "Version",
            TextDrawStyle::default().with_size(11.5).with_weight(600),
            ColorToken::GridHeaderText,
        );
        draw_list.draw_text(
            RectF::new(hdr.x + 114.0, hdr.y, 132.0, hdr.height),
            "Status",
            TextDrawStyle::default().with_size(11.5).with_weight(600),
            ColorToken::GridHeaderText,
        );
        draw_list.draw_text(
            RectF::new(hdr.x + 250.0, hdr.y, 96.0, hdr.height),
            "Published",
            TextDrawStyle::default().with_size(11.5).with_weight(600),
            ColorToken::GridHeaderText,
        );
        draw_list.draw_text(
            RectF::new(
                hdr.x + 350.0,
                hdr.y,
                (hdr.width - 356.0).max(90.0),
                hdr.height,
            ),
            "Package",
            TextDrawStyle::default().with_size(11.5).with_weight(600),
            ColorToken::GridHeaderText,
        );

        let body_rect = RectF::from_ltrb(
            table_rect.x + 1.0,
            hdr.bottom(),
            table_rect.right() - 1.0,
            table_rect.bottom() - 1.0,
        );
        let row_h = 24.0f32;
        let visible_rows = ((body_rect.height - 2.0) / row_h).floor().max(1.0) as usize;
        let total = self.update_status.available_releases.len();
        let max_off = total.saturating_sub(visible_rows);
        if self.releases_scroll_offset > max_off {
            self.releases_scroll_offset = max_off;
        }
        let needs_scroll = total > visible_rows;
        let row_w = if needs_scroll {
            (body_rect.width - PAGE_SCROLLBAR_WIDTH - 2.0).max(160.0)
        } else {
            body_rect.width - 2.0
        };

        let table_clip = intersect_rect(body_rect, clip).unwrap_or(body_rect);
        draw_list.push_clip(table_clip);
        if self.update_status.available_releases.is_empty() {
            let (empty_msg, empty_col) = if self.update_status.fetching_releases {
                (
                    "Loading GitHub releases...".to_string(),
                    ColorToken::AccentCyan,
                )
            } else if let Some(ref err) = self.update_status.last_error {
                (
                    format!("Failed to load releases: {err}"),
                    ColorToken::AccentRed,
                )
            } else {
                (
                    "Click Refresh Versions to load releases from GitHub.".to_string(),
                    ColorToken::TextSecondary,
                )
            };
            draw_list.draw_text(
                RectF::new(
                    body_rect.x + 10.0,
                    body_rect.y + 12.0,
                    body_rect.width - 20.0,
                    44.0,
                ),
                &empty_msg,
                TextDrawStyle::default()
                    .with_size(11.5)
                    .with_word_wrapping(true)
                    .with_trim(false),
                empty_col,
            );
        } else {
            let mut ry = body_rect.y + 2.0;
            for (idx, rel) in self
                .update_status
                .available_releases
                .iter()
                .enumerate()
                .skip(self.releases_scroll_offset)
                .take(visible_rows)
            {
                let row_rect = RectF::new(body_rect.x + 1.0, ry, row_w, 23.0);
                let is_hovered = self
                    .hovered_action_id
                    .as_deref()
                    .and_then(|h| h.strip_prefix("opt_rel_row:"))
                    .and_then(|s| s.parse::<usize>().ok())
                    == Some(idx);
                if self.selected_release_index == Some(idx) {
                    draw_list.fill_rect(row_rect, ColorToken::GridRowSelectedFill);
                } else if is_hovered {
                    draw_list.fill_rect(row_rect, ColorToken::DropdownItemHover);
                }
                let dir = rel.direction.unwrap_or_else(|| {
                    if rel.is_current {
                        VersionSwitchDirection::Reinstall
                    } else {
                        classify_version_switch(&rel.version, &cur_ver)
                    }
                });
                let (status_label, status_col) = if rel.is_current && rel.is_latest {
                    ("Current (Latest)", ColorToken::AccentCyan)
                } else if rel.is_current {
                    ("Current", ColorToken::AccentCyan)
                } else if rel.is_latest && dir == VersionSwitchDirection::Upgrade {
                    ("Latest / Upgrade", ColorToken::AccentGreen)
                } else if dir == VersionSwitchDirection::Upgrade {
                    ("Upgrade", ColorToken::AccentGreen)
                } else if dir == VersionSwitchDirection::Rollback {
                    ("Rollback", ColorToken::AccentAmber)
                } else {
                    ("Reinstall", ColorToken::TextSecondary)
                };
                let status_with_pre = if rel.is_prerelease {
                    format!("{status_label} (Pre)")
                } else {
                    status_label.to_string()
                };
                let published = format_release_date_short(&rel.published_at);
                let pkg_label = match rel.primary_asset.as_ref() {
                    Some(asset) if asset.size > 0 => {
                        format!("{} ({})", asset.name, format_bytes_compact(asset.size))
                    }
                    Some(asset) => asset.name.clone(),
                    None => "No compatible asset".to_string(),
                };
                draw_list.draw_text(
                    RectF::new(row_rect.x + 8.0, row_rect.y, 102.0, row_rect.height),
                    &rel.tag_name,
                    TextDrawStyle::default().with_size(11.5).with_weight(600),
                    ColorToken::TextPrimary,
                );
                draw_list.draw_text(
                    RectF::new(row_rect.x + 114.0, row_rect.y, 132.0, row_rect.height),
                    &status_with_pre,
                    TextDrawStyle::default().with_size(11.5).with_weight(600),
                    status_col,
                );
                draw_list.draw_text(
                    RectF::new(row_rect.x + 250.0, row_rect.y, 96.0, row_rect.height),
                    published,
                    TextDrawStyle::default().with_size(11.5),
                    ColorToken::TextSecondary,
                );
                draw_list.draw_text(
                    RectF::new(
                        row_rect.x + 350.0,
                        row_rect.y,
                        (row_rect.width - 356.0).max(80.0),
                        row_rect.height,
                    ),
                    &pkg_label,
                    TextDrawStyle::default().with_size(11.5),
                    if rel.primary_asset.is_some() {
                        ColorToken::TextSecondary
                    } else {
                        ColorToken::AccentRed
                    },
                );
                if let Some(vis) = intersect_rect(row_rect, table_clip) {
                    super::record_action_hit(hits, vis, format!("opt_rel_row:{idx}"));
                }
                ry += row_h;
            }
            if needs_scroll {
                let sb_rect = RectF::new(
                    body_rect.right() - PAGE_SCROLLBAR_WIDTH,
                    body_rect.y,
                    PAGE_SCROLLBAR_WIDTH,
                    body_rect.height,
                );
                draw_table_scrollbar(
                    sb_rect,
                    table_clip,
                    self.releases_scroll_offset,
                    visible_rows,
                    total,
                    "opt_rel_scroll_up",
                    "opt_rel_scroll_down",
                    draw_list,
                    hits,
                );
            }
        }
        draw_list.pop_clip();

        let info_rect = RectF::new(gx, table_rect.bottom() + 8.0, gw, 56.0);
        draw_list.fill_rounded_rect(info_rect, 4.0, ColorToken::BackgroundCard);
        draw_list.stroke_rounded_rect(info_rect, 4.0, 1.0, ColorToken::Border);

        let selected = self.selected_release().cloned();
        if let Some(ref rel) = selected {
            let title_text = if rel.release_title.trim().is_empty() {
                rel.tag_name.as_str()
            } else {
                rel.release_title.trim()
            };
            draw_list.draw_text(
                RectF::new(
                    info_rect.x + 8.0,
                    info_rect.y + 5.0,
                    (info_rect.width - 236.0).max(100.0),
                    20.0,
                ),
                title_text,
                TextDrawStyle::default().with_size(11.5).with_weight(600),
                ColorToken::TextPrimary,
            );
            let has_sha = rel.has_verified_checksum_source();
            let sha_tok = if has_sha {
                ColorToken::AccentGreen
            } else {
                ColorToken::AccentRed
            };
            let sha_pill = RectF::new(info_rect.right() - 222.0, info_rect.y + 6.0, 112.0, 20.0);
            draw_list.fill_rounded_rect(sha_pill, 4.0, ThemeColor::with_alpha(sha_tok, 0.16));
            draw_list.stroke_rounded_rect(sha_pill, 4.0, 1.0, sha_tok);
            draw_list.draw_text(
                sha_pill,
                if has_sha {
                    "SHA-256 Verified"
                } else {
                    "Missing SHA-256"
                },
                TextDrawStyle::default()
                    .with_size(10.5)
                    .with_weight(700)
                    .with_alignment(TextAlignment::Center),
                sha_tok,
            );
            self.draw_button_clipped_enabled(
                "opt_rel_github_notes",
                "GitHub Notes",
                ButtonVariant::Secondary,
                !rel.html_url.trim().is_empty(),
                RectF::new(info_rect.right() - 104.0, info_rect.y + 5.0, 98.0, 22.0),
                clip,
                palette,
                draw_list,
                hits,
            );

            let snippet = summarize_release_notes_line(&rel.release_notes);
            draw_list.draw_text(
                RectF::new(
                    info_rect.x + 8.0,
                    info_rect.y + 30.0,
                    info_rect.width - 16.0,
                    20.0,
                ),
                &snippet,
                TextDrawStyle::default().with_size(11.0),
                ColorToken::TextSecondary,
            );
        } else {
            let hint = if self.update_status.fetching_releases {
                "Fetching release details from GitHub..."
            } else {
                "Select a release above to inspect SHA-256 verification status and switch versions."
            };
            draw_list.draw_text(
                RectF::new(
                    info_rect.x + 8.0,
                    info_rect.y + 16.0,
                    info_rect.width - 16.0,
                    24.0,
                ),
                hint,
                TextDrawStyle::default().with_size(11.5),
                ColorToken::TextSecondary,
            );
        }

        let act_y = info_rect.bottom() + 8.0;
        let is_busy = self.is_version_switch_busy();
        let (switch_label, switch_variant, switch_enabled, missing_reason) =
            if let Some(ref rel) = selected {
                let dir = rel.direction.unwrap_or_else(|| {
                    if rel.is_current {
                        VersionSwitchDirection::Reinstall
                    } else {
                        classify_version_switch(&rel.version, &cur_ver)
                    }
                });
                let ver_tag = if rel.tag_name.trim().is_empty() {
                    format!("v{}", normalize_version_string(&rel.version))
                } else {
                    rel.tag_name.clone()
                };
                let (lbl, var) = match dir {
                    VersionSwitchDirection::Upgrade => {
                        (format!("Upgrade to {ver_tag}"), ButtonVariant::Primary)
                    }
                    VersionSwitchDirection::Rollback => {
                        (format!("Rollback to {ver_tag}"), ButtonVariant::Secondary)
                    }
                    VersionSwitchDirection::Reinstall => {
                        (format!("Reinstall {ver_tag}"), ButtonVariant::Secondary)
                    }
                };
                let has_asset = rel.primary_asset.is_some();
                let has_sha = rel.has_verified_checksum_source();
                let ready = has_asset && has_sha && !is_busy;
                let reason = if !has_asset {
                    Some("No package for install mode")
                } else if !has_sha {
                    Some("Missing SHA-256 checksum")
                } else {
                    None
                };
                (lbl, var, ready, reason)
            } else {
                (
                    "Select a Version".to_string(),
                    ButtonVariant::Secondary,
                    false,
                    None,
                )
            };

        self.draw_button_clipped_enabled(
            "opt_rel_switch",
            &switch_label,
            switch_variant,
            switch_enabled,
            RectF::new(gx, act_y, 196.0, 28.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        let mut next_x = gx + 204.0;
        if let Some(prev_ver) = self
            .update_status
            .previous_version
            .as_deref()
            .map(normalize_version_string)
            .filter(|v| {
                !v.is_empty() && !v.eq_ignore_ascii_case(&normalize_version_string(&cur_ver))
            })
        {
            self.draw_button_clipped_enabled(
                "opt_quick_rollback",
                &format!("Quick Rollback to v{prev_ver}"),
                ButtonVariant::Secondary,
                !is_busy,
                RectF::new(next_x, act_y, 198.0, 28.0),
                clip,
                palette,
                draw_list,
                hits,
            );
            next_x += 206.0;
        }
        let rem_w = (gx + gw) - next_x;
        if rem_w > 84.0 {
            if let Some(reason) = missing_reason {
                draw_list.draw_text(
                    RectF::new(next_x, act_y + 4.0, rem_w, 20.0),
                    reason,
                    TextDrawStyle::default().with_size(11.0),
                    ColorToken::AccentRed,
                );
            } else if self.update_status.fetching_releases {
                draw_list.draw_text(
                    RectF::new(next_x, act_y + 4.0, rem_w, 20.0),
                    "Refreshing...",
                    TextDrawStyle::default().with_size(11.0),
                    ColorToken::AccentCyan,
                );
            }
        }

        let p2p_grp = RectF::new(x, vm_grp.bottom() + 10.0, w, 184.0);
        draw_group_box(
            draw_list,
            p2p_grp,
            "BitTorrent P2P Defaults, IP Blocklist & Crash Watchdog",
            palette,
        );
        self.draw_toggle_clipped(
            "opt_tog:tor_seq",
            "Default to sequential piece download (stream media while downloading)",
            self.draft.torrent_sequential_default,
            RectF::new(gx, p2p_grp.y + 20.0, gw, 20.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_toggle_clipped(
            "opt_tog:tor_seed",
            "Keep seeding completed torrents by default",
            self.draft.torrent_keep_seeding_default,
            RectF::new(gx, p2p_grp.y + 44.0, gw, 20.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        let net_y = p2p_grp.y + 68.0;
        self.draw_toggle_clipped(
            "opt_tog:tor_dht",
            "Mainline DHT",
            self.draft.torrent_enable_dht,
            RectF::new(gx, net_y, 124.0, 20.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_toggle_clipped(
            "opt_tog:tor_pex",
            "Peer Exchange (PEX)",
            self.draft.torrent_enable_pex,
            RectF::new(gx + 130.0, net_y, 166.0, 20.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_toggle_clipped(
            "opt_tog:tor_lsd",
            "LSD",
            self.draft.torrent_enable_lsd,
            RectF::new(gx + 302.0, net_y, 82.0, 20.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        draw_list.draw_text(
            RectF::new(gx + 394.0, net_y, 76.0, 22.0),
            "Listen Port:",
            TextDrawStyle::default().with_size(11.5),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.tor_port_input,
            "opt_p2p_port",
            RectF::new(gx + 472.0, net_y - 1.0, (gw - 472.0).max(74.0), 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        draw_list.draw_text(
            RectF::new(gx, p2p_grp.y + 96.0, gw, 18.0),
            "P2P IP Blocklist URL / Path (P2P / CIDR):",
            TextDrawStyle::default().with_size(12.0),
            ColorToken::TextPrimary,
        );
        Self::draw_input_clipped(
            &self.tor_blocklist_input,
            "opt_p2p_blocklist",
            RectF::new(gx, p2p_grp.y + 118.0, gw, 23.0),
            clip,
            palette,
            draw_list,
            hits,
        );
        self.draw_toggle_clipped(
            "opt_tog:crash_mon",
            "Enable out-of-process Crash Monitor & interrupted-transfer recovery prompt",
            self.draft.crash_monitor_enabled,
            RectF::new(gx, p2p_grp.y + 150.0, gw, 22.0),
            clip,
            palette,
            draw_list,
            hits,
        );

        ((p2p_grp.bottom() - page.y) + 12.0, table_rect)
    }
}

// ============================================================================
// Geometry, Scrollbar, Validation & Helper Functions
// ============================================================================

fn intersect_rect(a: RectF, b: RectF) -> Option<RectF> {
    let left = a.x.max(b.x);
    let top = a.y.max(b.y);
    let right = a.right().min(b.right());
    let bottom = a.bottom().min(b.bottom());
    let w = right - left;
    let h = bottom - top;
    (w > 1.0 && h > 1.0).then_some(RectF::new(left, top, w, h))
}

/// Validates PAC script / custom DoH HTTP(S) URLs while permitting legitimate corporate LAN or
/// localhost endpoints (e.g., `http://192.168.1.1/proxy.pac`, `https://127.0.0.1/dns-query`).
fn validate_pac_or_doh_url(raw: &str) -> Result<String, String> {
    if raw.chars().any(char::is_control) {
        return Err("URL contains disallowed control or newline characters".to_string());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("URL cannot be empty".to_string());
    }
    let parsed = url::Url::parse(trimmed).map_err(|e| format!("Invalid URL: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "Only http:// or https:// URLs are allowed (got '{}')",
            parsed.scheme()
        ));
    }
    if parsed.host_str().is_none_or(|h| h.trim().is_empty()) {
        return Err("URL must include a host name or IP address".to_string());
    }
    Ok(trimmed.to_string())
}

fn compute_rolling_quota_used_bytes(cfg: &AppConfig) -> u64 {
    let now_hour = Utc::now().timestamp() / 3600;
    let window_hours = i64::from(cfg.quota_window_hours.clamp(1, 720));
    let cutoff = now_hour.saturating_sub(window_hours);
    cfg.quota_history
        .iter()
        .filter(|b| b.hour_epoch >= cutoff && b.bytes_downloaded > 0)
        .fold(0u64, |acc, b| acc.saturating_add(b.bytes_downloaded as u64))
}

fn add_custom_browser_path_to_draft(draft: &mut AppConfig, raw: &str) -> String {
    if !draft
        .custom_browser_paths
        .iter()
        .any(|p| p.eq_ignore_ascii_case(raw))
    {
        draft.custom_browser_paths.push(raw.to_string());
    }
    let label = Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(raw)
        .to_string();
    if !label.is_empty() {
        let mut entries: Vec<String> = draft
            .enabled_browsers_csv
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !entries.iter().any(|e| e.eq_ignore_ascii_case(&label)) {
            entries.push(label.clone());
            draft.enabled_browsers_csv = entries.join(",");
        }
    }
    label
}

fn render_closed_dropdowns_and_capture_open(
    entries: &[OpenDropdownOverlay<'_>],
    clip: RectF,
    palette: &ThemePaletteRuntime,
    draw_list: &mut DrawList,
    hits: &mut Option<&mut Vec<DialogHit>>,
) -> Option<(&'static str, RectF)> {
    let mut open_overlay: Option<(&'static str, RectF)> = None;
    for (dd, id, rect) in entries {
        if dd.open {
            if intersect_rect(*rect, clip).is_some() {
                open_overlay = Some((*id, *rect));
            }
        } else {
            dd.build_draw_list(*rect, palette, draw_list);
            if let Some(vis) = intersect_rect(*rect, clip) {
                super::record_hit(hits, vis, DialogHitTarget::Dropdown(id));
            }
        }
    }
    open_overlay
}

fn draw_page_scrollbar(
    sb_rect: RectF,
    scroll_y: f32,
    viewport_h: f32,
    content_h: f32,
    draw_list: &mut DrawList,
    hits: &mut Option<&mut Vec<DialogHit>>,
) {
    draw_list.fill_rect(sb_rect, ColorToken::BackgroundCard);
    let arrow_h = 14.0f32.min(sb_rect.height * 0.25);
    let up_rect = RectF::new(sb_rect.x, sb_rect.y, sb_rect.width, arrow_h);
    let dn_rect = RectF::new(
        sb_rect.x,
        sb_rect.bottom() - arrow_h,
        sb_rect.width,
        arrow_h,
    );
    draw_list.draw_text(
        up_rect,
        "▲",
        TextDrawStyle::default()
            .with_size(8.0)
            .with_alignment(TextAlignment::Center),
        ColorToken::TextSecondary,
    );
    draw_list.draw_text(
        dn_rect,
        "▼",
        TextDrawStyle::default()
            .with_size(8.0)
            .with_alignment(TextAlignment::Center),
        ColorToken::TextSecondary,
    );
    super::record_action_hit(hits, up_rect, "opt_page_scroll_up");
    super::record_action_hit(hits, dn_rect, "opt_page_scroll_down");

    let track = RectF::from_ltrb(
        sb_rect.x + 1.0,
        up_rect.bottom() + 1.0,
        sb_rect.right() - 1.0,
        dn_rect.y - 1.0,
    );
    if track.height < 12.0 {
        return;
    }
    let max_scroll = (content_h - viewport_h).max(1.0);
    let ratio = (viewport_h / content_h.max(1.0)).clamp(0.15, 1.0);
    let thumb_h = (track.height * ratio).clamp(20.0, track.height);
    let frac = (scroll_y / max_scroll).clamp(0.0, 1.0);
    let thumb_y = track.y + (track.height - thumb_h) * frac;
    let thumb = RectF::new(
        track.x + 1.0,
        thumb_y,
        (track.width - 2.0).max(4.0),
        thumb_h,
    );
    draw_list.fill_rounded_rect(thumb, 3.0, ColorToken::SectionDivider);

    if thumb.y > track.y + 2.0 {
        let above = RectF::from_ltrb(track.x, track.y, track.right(), thumb.y);
        super::record_action_hit(hits, above, "opt_page_scroll_up");
    }
    if thumb.bottom() < track.bottom() - 2.0 {
        let below = RectF::from_ltrb(track.x, thumb.bottom(), track.right(), track.bottom());
        super::record_action_hit(hits, below, "opt_page_scroll_down");
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_table_scrollbar(
    sb_rect: RectF,
    clip: RectF,
    scroll_offset: usize,
    visible_rows: usize,
    total_rows: usize,
    up_action: &str,
    down_action: &str,
    draw_list: &mut DrawList,
    hits: &mut Option<&mut Vec<DialogHit>>,
) {
    draw_list.fill_rect(sb_rect, ColorToken::BackgroundMain);
    let arrow_h = 14.0f32.min(sb_rect.height * 0.25);
    let up_rect = RectF::new(sb_rect.x, sb_rect.y, sb_rect.width, arrow_h);
    let dn_rect = RectF::new(
        sb_rect.x,
        sb_rect.bottom() - arrow_h,
        sb_rect.width,
        arrow_h,
    );
    draw_list.draw_text(
        up_rect,
        "▲",
        TextDrawStyle::default()
            .with_size(8.0)
            .with_alignment(TextAlignment::Center),
        ColorToken::TextSecondary,
    );
    draw_list.draw_text(
        dn_rect,
        "▼",
        TextDrawStyle::default()
            .with_size(8.0)
            .with_alignment(TextAlignment::Center),
        ColorToken::TextSecondary,
    );
    if let Some(vis) = intersect_rect(up_rect, clip) {
        super::record_action_hit(hits, vis, up_action);
    }
    if let Some(vis) = intersect_rect(dn_rect, clip) {
        super::record_action_hit(hits, vis, down_action);
    }

    let track = RectF::from_ltrb(
        sb_rect.x + 1.0,
        up_rect.bottom() + 1.0,
        sb_rect.right() - 1.0,
        dn_rect.y - 1.0,
    );
    if track.height < 12.0 || total_rows <= visible_rows {
        return;
    }
    let max_off = (total_rows - visible_rows).max(1) as f32;
    let ratio = (visible_rows as f32 / total_rows as f32).clamp(0.15, 1.0);
    let thumb_h = (track.height * ratio).clamp(18.0, track.height);
    let frac = (scroll_offset as f32 / max_off).clamp(0.0, 1.0);
    let thumb_y = track.y + (track.height - thumb_h) * frac;
    let thumb = RectF::new(
        track.x + 1.0,
        thumb_y,
        (track.width - 2.0).max(4.0),
        thumb_h,
    );
    draw_list.fill_rounded_rect(thumb, 3.0, ColorToken::SectionDivider);
}

fn sub_modal_bounds(kind: OptionsSubModalKind, outer: RectF) -> RectF {
    let (pref_w, pref_h): (f32, f32) = match kind {
        OptionsSubModalKind::SiteLogin => (460.0, 230.0),
        OptionsSubModalKind::CategoryEditor => (480.0, 265.0),
        OptionsSubModalKind::ProxyBypass => (520.0, 260.0),
        OptionsSubModalKind::FileTypesExclusions => (500.0, 290.0),
        OptionsSubModalKind::DebridAccount => (470.0, 260.0),
        OptionsSubModalKind::BrowserIntegration => (500.0, 270.0),
        OptionsSubModalKind::CustomThemeWcag => (520.0, 330.0),
        OptionsSubModalKind::AddBrowser => (460.0, 195.0),
        OptionsSubModalKind::Keys => (440.0, 240.0),
        OptionsSubModalKind::ContextMenu => (460.0, 230.0),
        OptionsSubModalKind::DownloadPanels => (480.0, 265.0),
        OptionsSubModalKind::ArchivePasswords => (460.0, 265.0),
        OptionsSubModalKind::HostLimits => (520.0, 340.0),
        OptionsSubModalKind::VersionSwitchConfirm => (520.0, 336.0),
        OptionsSubModalKind::OptionsHelp => (520.0, 280.0),
    };
    let w = pref_w.min((outer.width - 32.0).max(320.0));
    let h = pref_h.min((outer.height - 32.0).max(190.0));
    RectF::new(
        outer.x + (outer.width - w) * 0.5,
        outer.y + (outer.height - h) * 0.5,
        w,
        h,
    )
}

fn render_options_help_submodal(
    bounds: RectF,
    palette: &ThemePaletteRuntime,
    draw_list: &mut DrawList,
    mut hits: Option<&mut Vec<DialogHit>>,
) -> MhsResult<()> {
    let frame = ModalDialogFrame::new(
        "MHS Download Manager Help",
        vec![Button::new("help_ok", "OK", ButtonVariant::Success).with_width(96.0)],
    );
    let (content, _) = render_modal_frame_with_hits(&frame, bounds, palette, draw_list, &mut hits)?;
    let x = content.x + 16.0;
    let w = (content.width - 32.0).max(160.0);
    let text = concat!(
        "MHS Download Manager ",
        env!("CARGO_PKG_VERSION"),
        " Configuration\n",
        "Developer: Mehedi Hasan Shihab\n\n",
        "• General: Browser integration, startup launch, shortcut keys & web player panels\n",
        "• File types: Auto-captured extensions (wildcards like R0* supported), site & URL exclusions\n",
        "• Save to: Category folders, extensions, server creation/modification dates & temp directory\n",
        "• Downloads / Connection / Proxy / Sites Logins / Dial Up / Sounds / Debrid / P2P: Full transfer control."
    );
    draw_list.draw_text(
        RectF::new(x, content.y + 12.0, w, (content.height - 24.0).max(80.0)),
        text,
        TextDrawStyle::default()
            .with_size(12.0)
            .with_word_wrapping(true)
            .with_trim(false),
        ColorToken::TextPrimary,
    );
    Ok(())
}

fn browser_token_matches(name: &str, token: &str) -> bool {
    if token.eq_ignore_ascii_case(name) {
        return true;
    }
    match name {
        "Arc Browser" => token.eq_ignore_ascii_case("Arc"),
        "Helium Browser" => token.eq_ignore_ascii_case("Helium"),
        "Thorium Browser" => token.eq_ignore_ascii_case("Thorium"),
        _ => false,
    }
}

fn build_browser_clb_items(cfg: &AppConfig) -> Vec<(String, bool)> {
    let csv = if cfg.enabled_browsers_csv.trim().is_empty() {
        DEFAULT_BROWSERS_CSV
    } else {
        &cfg.enabled_browsers_csv
    };
    let enabled_tokens: Vec<&str> = csv
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let is_enabled = |name: &str| {
        enabled_tokens
            .iter()
            .any(|tok| browser_token_matches(name, tok))
    };

    let mut out = Vec::with_capacity(KNOWN_BROWSERS.len() + cfg.custom_browser_paths.len());
    for &b in &KNOWN_BROWSERS {
        out.push((b.to_string(), is_enabled(b)));
    }
    for path in &cfg.custom_browser_paths {
        let name = Path::new(path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(path.as_str())
            .trim();
        if !name.is_empty()
            && !out
                .iter()
                .any(|(existing, _)| existing.eq_ignore_ascii_case(name))
        {
            out.push((name.to_string(), is_enabled(name)));
        }
    }
    out
}

fn format_release_date_short(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.len() >= 10 && trimmed.as_bytes()[4] == b'-' && trimmed.as_bytes()[7] == b'-' {
        &trimmed[..10]
    } else if trimmed.is_empty() {
        "\u{2014}"
    } else {
        trimmed
    }
}

fn summarize_release_notes_line(raw: &str) -> String {
    let line = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("No release notes provided.");
    let cleaned = line.trim_start_matches(['#', '*', '-', ' ', '\t']);
    let display = if cleaned.is_empty() { line } else { cleaned };
    let mut chars = display.chars();
    let snippet: String = chars.by_ref().take(110).collect();
    if chars.next().is_some() {
        format!("{snippet}...")
    } else {
        snippet
    }
}

fn extract_language_iso(raw: &str) -> &str {
    let first = raw
        .split([' ', '-', '_'])
        .find(|s| !s.is_empty())
        .unwrap_or("en");
    if first.len() >= 2 { first } else { "en" }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_browsers_match_helium_thorium_and_arc() {
        let cfg = AppConfig::default();
        let dlg = OptionsDialog::new(&cfg, None);
        for name in ["Arc Browser", "Helium Browser", "Thorium Browser"] {
            let found = dlg
                .browsers_clb
                .items
                .iter()
                .find(|(label, _)| label == name)
                .expect("known browser present");
            assert!(found.1, "{name} should be checked by default");
        }
    }

    #[test]
    fn tab_scrolling_clips_and_keeps_footer_clear_on_short_viewport() {
        let cfg = AppConfig::default();
        let mut dlg = OptionsDialog::new(&cfg, None);
        let palette =
            ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
        let short_bounds = RectF::new(0.0, 0.0, 680.0, 420.0);
        let mut dl = DrawList::new();
        let mut hits = Vec::new();
        dlg.render_into(short_bounds, &palette, &mut dl, Some(&mut hits))
            .unwrap();
        assert!(dlg.max_scroll_for_tab(OptionsTab::General) > 0.0);
        assert!(dlg.handle_wheel(-2.0, Some((200.0, 200.0))));
        assert!(dlg.scroll_offset_for_tab(OptionsTab::General) > 0.0);

        let page_bottom = dlg.last_page_rect.bottom();
        for hit in &hits {
            if let DialogHitTarget::Action(id) = &hit.target
                && !id.starts_with("opt_page_scroll")
            {
                assert!(
                    hit.rect.bottom() <= page_bottom + 0.5,
                    "action {id} leaked past clipped page bottom ({} > {page_bottom})",
                    hit.rect.bottom()
                );
            }
        }
    }

    #[test]
    fn side_effects_and_browse_targets_wire_all_parity_actions() {
        let cfg = AppConfig::default();
        let mut dlg = OptionsDialog::new(&cfg, None);

        assert!(dlg.perform_action("opt_restart_bridge"));
        assert!(dlg.perform_action("opt_browse_add_browser"));
        assert!(dlg.perform_action("opt_browse_cat_folder"));
        assert!(dlg.perform_action("opt_browse_tmp_dir"));
        assert!(dlg.perform_action("opt_browse_av_exe"));
        assert!(dlg.perform_action("opt_register_native"));
        assert!(dlg.perform_action("opt_browse_snd_comp"));
        assert!(dlg.perform_action("opt_play_snd_comp"));
        assert!(dlg.perform_action("opt_browse_snd_err"));
        assert!(dlg.perform_action("opt_play_snd_err"));
        assert!(dlg.perform_action("opt_check_updates"));
        assert!(dlg.perform_action("opt_reset_skipped_ver"));

        let effects = dlg.take_side_effects();
        assert!(effects.contains(&OptionsSideEffect::RestartBridge));
        assert!(effects.contains(&OptionsSideEffect::CheckForUpdates));
        assert!(effects.contains(&OptionsSideEffect::ResetSkippedVersion));
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, OptionsSideEffect::RegisterNativeHost { .. }))
        );
        assert!(effects.iter().any(|e| matches!(
            e,
            OptionsSideEffect::PreviewSound {
                is_error: false,
                ..
            }
        )));
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, OptionsSideEffect::PreviewSound { is_error: true, .. }))
        );

        assert!(dlg.apply_browse_folder_result(BROWSE_FOLDER_TEMP_DIR, r"D:\Temp".to_string()));
        assert_eq!(dlg.draft.temporary_directory, r"D:\Temp");
        assert!(dlg.apply_browse_file_result(
            BROWSE_FILE_SOUND_COMPLETE,
            r"C:\Audio\done.wav".to_string()
        ));
        assert_eq!(dlg.draft.sound_complete_wav, r"C:\Audio\done.wav");
        assert!(dlg.apply_browse_file_result(
            BROWSE_FILE_ADD_BROWSER,
            r"C:\Apps\custom-browser.exe".to_string()
        ));
        assert!(
            dlg.draft
                .custom_browser_paths
                .iter()
                .any(|p| p == r"C:\Apps\custom-browser.exe")
        );
    }

    #[test]
    fn debrid_save_and_test_and_purge_vault_confirmation() {
        let cfg = AppConfig::default();
        let mut dlg = OptionsDialog::new(&cfg, None);

        dlg.debrid_prov_dropdown.select(Some(1)); // AllDebrid
        dlg.sync_dropdown_to_draft("opt_deb_prov");
        assert_eq!(dlg.selected_debrid_index, Some(1));

        dlg.debrid_tok_input.set_text("tok_secret_9876");
        assert!(dlg.perform_action("opt_deb_save_quick"));
        let effects = dlg.take_side_effects();
        assert!(effects.contains(&OptionsSideEffect::VerifyDebrid {
            provider: "AllDebrid".to_string(),
            token: "tok_secret_9876".to_string(),
        }));
        dlg.apply_debrid_verify_result("AllDebrid", "Premium (30d)".to_string(), true);
        assert_eq!(dlg.draft.debrid_accounts[1].account_status, "Premium (30d)");

        // Purge vault requires Yes/No confirmation first
        assert!(dlg.perform_action("opt_purge_vault"));
        assert!(dlg.is_purge_confirm_open());
        assert!(!dlg.vault_was_purged());
        assert!(dlg.take_side_effects().is_empty());

        assert!(dlg.perform_action("opt_purge_confirm_no"));
        assert!(!dlg.is_purge_confirm_open());
        assert!(!dlg.vault_was_purged());

        assert!(dlg.perform_action("opt_purge_vault"));
        assert!(dlg.perform_action("opt_purge_confirm_yes"));
        assert!(!dlg.is_purge_confirm_open());
        assert!(dlg.vault_was_purged());
        assert!(
            dlg.take_side_effects()
                .contains(&OptionsSideEffect::PurgeVault)
        );
    }

    #[test]
    fn vpn_adapters_preserve_offline_selection_and_lan_pac_url_validates() {
        let mut cfg = AppConfig {
            bound_network_adapter: "WireGuard-Home".to_string(),
            pac_script_url: "http://192.168.1.1/proxy.pac".to_string(),
            dns_mode: "EncryptedDoH".to_string(),
            dns_provider: "Custom".to_string(),
            custom_doh_url: "https://127.0.0.1:8443/dns-query".to_string(),
            default_max_connections: 64,
            allow_more_than_32_connections: false,
            ..Default::default()
        };
        let mut dlg = OptionsDialog::new(&cfg, None);
        dlg.set_available_adapters(vec![
            "Ethernet (192.168.1.10)".to_string(),
            "Wi-Fi (192.168.1.20)".to_string(),
        ]);
        assert_eq!(
            dlg.bind_adapter_dropdown.selected_text(),
            Some("WireGuard-Home (Offline)")
        );
        // Local LAN PAC/DoH + >32 conn without unlock flag must validate cleanly like MHSdownloaD
        assert!(dlg.validate().is_ok());

        cfg.bound_network_adapter = "Ethernet".to_string();
        let mut dlg2 = OptionsDialog::new(&cfg, None);
        dlg2.set_available_adapters(vec![
            "Ethernet (192.168.1.10)".to_string(),
            "Wi-Fi (192.168.1.20)".to_string(),
        ]);
        assert_eq!(
            dlg2.bind_adapter_dropdown.selected_text(),
            Some("Ethernet (192.168.1.10)")
        );
    }

    #[test]
    fn excluded_addresses_modal_normalizes_newlines_without_clobbering_tab1() {
        let mut cfg = AppConfig {
            auto_capture_extensions: "ZIP RAR".to_string(),
            excluded_sites_space_separated: "example.com".to_string(),
            capture_min_size_kb: 123,
            ..Default::default()
        };
        let mut modal = FileTypesExclusionsModal::new(&cfg);
        modal
            .excluded_addresses_input
            .set_text("https://a.test/1  https://b.test/2");
        modal.apply_to_draft(&mut cfg).unwrap();
        assert_eq!(
            cfg.excluded_addresses_space_separated,
            "https://a.test/1 https://b.test/2"
        );
        assert_eq!(cfg.auto_capture_extensions, "ZIP RAR");
        assert_eq!(cfg.excluded_sites_space_separated, "example.com");
        assert_eq!(cfg.capture_min_size_kb, 123);
    }

    #[test]
    fn blank_tmp_dir_preserves_existing_path() {
        let cfg = AppConfig {
            temporary_directory: r"C:\MhsTemp".to_string(),
            ..Default::default()
        };
        let mut dlg = OptionsDialog::new(&cfg, None);
        dlg.tmp_dir_input.set_text("   ");
        dlg.sync_input_to_draft("opt_save_tmp_dir");
        assert_eq!(dlg.draft.temporary_directory, r"C:\MhsTemp");
    }
}
