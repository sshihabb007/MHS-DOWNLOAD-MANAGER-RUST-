use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::os::windows::io::AsRawHandle as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use mhs_core::checksum::{ChecksumAlgo, verify_hex_constant_time};
use mhs_core::error::{MhsError, MhsResult};
use mhs_core::models::AppConfig;
use mhs_core::path_safety::{resolve_path_strictly_under_root, sanitize_file_name};
use mhs_core::ssrf::{
    is_disallowed_hostname, is_official_mhs_release_https_url, validate_external_uri,
};
use mhs_muxer::{ExtractRequest, SafeArchiveExtractor, SubfolderMode};
use mhs_net::{HttpRequestSpec, MhsHttpClient, NetworkPolicyManager};
use mhs_storage::generate_secure_random_hex_token;
use mhs_win32::{
    Win32Result, apply_restricted_file_acl, create_restricted_file, has_reparse_point_in_path,
    is_handle_inheritable, move_file_atomic, open_pinned_read_only_no_inherit,
    safe_delete_dir_no_follow, schedule_delete_on_reboot,
};
use regex::Regex;
use reqwest::Method;
use reqwest::header::{ACCEPT, HeaderValue, LOCATION, USER_AGENT};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::http_util::{
    ParsedSha256Sums, TempFileCleanupGuard, compute_file_sha256_hex, is_valid_sha256_hex,
    parse_sha256_sums_text, read_bounded_bytes, stream_response_to_verified_temp,
};

pub const DEFAULT_REPO_SLUG: &str = "sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-";
pub const LEGACY_REPO_SLUG: &str = "sshihabb007/MHS-DOWNLOAD-MANAGER";
pub const VERSION_HISTORY_FILE_NAME: &str = "version_history.json";
pub const MAX_VERSION_HISTORY_ENTRIES: usize = 10;
pub const LATEST_USER_NOTIFICATION_GAP_SECS: i64 = 4 * 24 * 60 * 60;

const MAX_REDIRECTS: usize = 5;
const MAX_JSON_API_BYTES: usize = 5 * 1024 * 1024;
const MAX_SHASUMS_BYTES: usize = 256 * 1024;
const MAX_RELEASE_ASSET_BYTES: u64 = 256 * 1024 * 1024;
const MAX_EXTENSION_ASSET_BYTES: u64 = 64 * 1024 * 1024;
const MAX_VERSION_HISTORY_FILE_BYTES: u64 = 64 * 1024;
const MAX_WEB_FALLBACK_RELEASES: usize = 15;
const OLD_ARTIFACT_DELETE_ATTEMPTS: usize = 5;
const OLD_ARTIFACT_DELETE_RETRY_DELAY: Duration = Duration::from_millis(150);

/// Installation layout affecting release asset selection (`Portable` vs `InstalledSetup`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InstallMode {
    #[default]
    Portable,
    InstalledSetup,
}

/// Direction of a version transition relative to the currently installed version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VersionSwitchDirection {
    #[default]
    Upgrade,
    Rollback,
    Reinstall,
}

/// Intent governing version admission during download and verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateIntent<'a> {
    /// Automatic/background update check: strictly refuses candidate <= current.
    AutomaticUpgrade,
    /// Explicit user-confirmed switch/rollback/reinstall: enforces full SEC-10 SHA-256 + origin checks.
    ExplicitVersionSwitch { target_tag: &'a str },
}

/// Options controlling [`AutoUpdater::check_for_updates`].
#[derive(Debug, Clone, Default)]
pub struct ReleaseCheckOptions {
    pub ignore_skipped_version: bool,
    pub include_prereleases: Option<bool>,
}

/// GitHub Release asset metadata (`SHA256SUMS.txt`, Setup/Portable EXE, extension ZIP).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubReleaseAsset {
    pub name: String,
    #[serde(default)]
    pub size: i64,
    #[serde(default)]
    pub browser_download_url: String,
    #[serde(default)]
    pub content_type: String,
    #[serde(default)]
    pub digest: String,
}

/// Result returned by [`AutoUpdater::check_for_updates`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheckResult {
    pub ok: bool,
    pub update_available: bool,
    pub current_version: String,
    pub latest_version: String,
    pub tag_name: String,
    pub release_title: String,
    pub release_notes: String,
    pub html_url: String,
    pub published_at: String,
    pub is_prerelease: bool,
    pub install_mode: InstallMode,
    pub primary_asset: Option<GitHubReleaseAsset>,
    pub sha256_sums_asset: Option<GitHubReleaseAsset>,
    pub extension_zip_asset: Option<GitHubReleaseAsset>,
    pub error_message: String,
}

/// One published release entry in the multi-release Version Manager catalog.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseCatalogEntry {
    pub tag_name: String,
    pub version: String,
    pub release_title: String,
    pub release_notes: String,
    pub html_url: String,
    pub published_at: String,
    pub is_prerelease: bool,
    pub is_current: bool,
    pub is_latest: bool,
    pub direction: Option<VersionSwitchDirection>,
    pub install_mode: InstallMode,
    pub primary_asset: Option<GitHubReleaseAsset>,
    pub sha256_sums_asset: Option<GitHubReleaseAsset>,
    pub extension_zip_asset: Option<GitHubReleaseAsset>,
}

impl ReleaseCatalogEntry {
    /// Returns `true` when this release has a trusted primary asset and a verifiable SHA-256 source
    /// (`SHA256SUMS.txt` asset or a valid `sha256:` digest on the primary asset).
    pub fn has_verified_checksum_source(&self) -> bool {
        let Some(ref primary) = self.primary_asset else {
            return false;
        };
        if primary.browser_download_url.trim().is_empty() {
            return false;
        }
        let has_sums = self
            .sha256_sums_asset
            .as_ref()
            .is_some_and(|s| !s.browser_download_url.trim().is_empty());
        if has_sums {
            return true;
        }
        has_inline_sha256_digest(primary)
    }

    /// Converts this catalog entry into an [`UpdateCheckResult`] suitable for
    /// [`AutoUpdater::download_release_with_intent`].
    pub fn to_update_check_result(&self, current_version: &str) -> UpdateCheckResult {
        UpdateCheckResult {
            ok: true,
            update_available: is_newer_version(&self.version, current_version),
            current_version: normalize_version_string(current_version),
            latest_version: self.version.clone(),
            tag_name: self.tag_name.clone(),
            release_title: self.release_title.clone(),
            release_notes: self.release_notes.clone(),
            html_url: self.html_url.clone(),
            published_at: self.published_at.clone(),
            is_prerelease: self.is_prerelease,
            install_mode: self.install_mode,
            primary_asset: self.primary_asset.clone(),
            sha256_sums_asset: self.sha256_sums_asset.clone(),
            extension_zip_asset: self.extension_zip_asset.clone(),
            error_message: String::new(),
        }
    }
}

/// Result returned by [`AutoUpdater::list_releases`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseCatalogResult {
    pub ok: bool,
    pub current_version: String,
    pub install_mode: InstallMode,
    pub releases: Vec<ReleaseCatalogEntry>,
    pub error_message: String,
}

/// Summary of stale update files and staging directories removed on disk.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCleanupReport {
    pub files_removed: usize,
    pub dirs_removed: usize,
    pub bytes_reclaimed: u64,
    pub errors: Vec<String>,
}

impl UpdateCleanupReport {
    fn merge(&mut self, other: Self) {
        self.files_removed = self.files_removed.saturating_add(other.files_removed);
        self.dirs_removed = self.dirs_removed.saturating_add(other.dirs_removed);
        self.bytes_reclaimed = self.bytes_reclaimed.saturating_add(other.bytes_reclaimed);
        self.errors.extend(other.errors);
    }
}

/// Single version transition recorded in `<data_dir>\version_history.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionSwitchRecord {
    #[serde(default)]
    pub from_version: String,
    #[serde(default)]
    pub to_version: String,
    #[serde(default)]
    pub direction: VersionSwitchDirection,
    #[serde(default)]
    pub switched_at_utc: String,
}

/// Lightweight persisted version-switch history and notification cadence state (`< 2 KB`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionHistoryFile {
    #[serde(default)]
    pub entries: Vec<VersionSwitchRecord>,
    #[serde(default)]
    pub rolled_back_mode: bool,
    #[serde(default)]
    pub rollback_baseline_version: String,
    #[serde(default)]
    pub rollback_notified_version: String,
    #[serde(default)]
    pub last_update_notification_utc: String,
    #[serde(default)]
    pub last_notified_version: String,
}

/// Notification policy outcome for an update check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdateNotificationDecision {
    Notify,
    Suppress,
}

/// Verified installer binary held open under an OS-enforced non-inheritable `FILE_SHARE_READ` lock
/// (`SEC-10`) denying concurrent writes, renames, and deletes from before final hash check through launch.
pub struct PinnedVerifiedInstaller {
    path: PathBuf,
    expected_sha256: String,
    pinned_file: File,
    ext_zip_path: Option<PathBuf>,
    expected_ext_sha256: Option<String>,
}

impl PinnedVerifiedInstaller {
    /// Filesystem path of the verified, OS-locked installer binary.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Parent staging directory containing the verified installer binary.
    pub fn stage_dir(&self) -> Option<&Path> {
        self.path.parent()
    }

    /// Lowercase hex SHA-256 digest verified over the pinned handle.
    pub fn expected_sha256(&self) -> &str {
        &self.expected_sha256
    }

    /// Optional verified sibling browser extension archive path.
    pub fn ext_zip_path(&self) -> Option<&Path> {
        self.ext_zip_path.as_deref()
    }

    /// Optional SHA-256 digest of [`Self::ext_zip_path`].
    pub fn expected_ext_sha256(&self) -> Option<&str> {
        self.expected_ext_sha256.as_deref()
    }

    /// Queries Win32 `GetHandleInformation` to prove `HANDLE_FLAG_INHERIT` is cleared (`false`).
    pub fn is_handle_inheritable(&self) -> Win32Result<bool> {
        is_handle_inheritable(self.pinned_file.as_raw_handle() as isize)
    }

    /// Invokes `launcher(&self.path)` WHILE holding the non-inheritable `FILE_SHARE_READ` pin handle.
    pub fn launch_with<F, R>(&self, launcher: F) -> MhsResult<R>
    where
        F: FnOnce(&Path) -> MhsResult<R>,
    {
        launcher(&self.path)
    }
}

struct DirCleanupGuard {
    path: PathBuf,
    armed: bool,
}

impl DirCleanupGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for DirCleanupGuard {
    fn drop(&mut self) {
        if self.armed && !self.path.as_os_str().is_empty() {
            let _ = safe_delete_dir_no_follow(&self.path);
        }
    }
}

/// Fail-closed auto-updater enforcing trusted HTTPS GitHub origins, anti-downgrade semver guards,
/// `SHA256SUMS.txt` verification, and `SEC-10` pinned-handle TOCTOU locking.
pub struct AutoUpdater {
    http: MhsHttpClient,
    test_manifest_url: Option<String>,
    trusted_test_origin: Option<Url>,
    current_version_override: Option<String>,
    install_mode_override: Option<InstallMode>,
}

impl AutoUpdater {
    /// Creates a production [`AutoUpdater`] enforcing strict official GitHub HTTPS origins.
    pub fn new(policy: Arc<NetworkPolicyManager>) -> Self {
        Self {
            http: MhsHttpClient::new(policy),
            test_manifest_url: None,
            trusted_test_origin: None,
            current_version_override: None,
            install_mode_override: None,
        }
    }

    /// Explicit test constructor pinning a mock manifest URL, trusted test origin (`http://127.0.0.1:port`),
    /// and current version string without relying on debug-only environment overrides.
    pub fn with_test_config(
        policy: Arc<NetworkPolicyManager>,
        manifest_url: impl Into<String>,
        trusted_test_origin: impl Into<String>,
        current_version: impl Into<String>,
    ) -> Self {
        let origin_parsed = Url::parse(trusted_test_origin.into().trim()).ok();
        Self {
            http: MhsHttpClient::new(policy),
            test_manifest_url: Some(manifest_url.into()),
            trusted_test_origin: origin_parsed,
            current_version_override: Some(current_version.into()),
            install_mode_override: None,
        }
    }

    /// Overrides the detected [`InstallMode`] (primarily for deterministic Portable vs Setup tests).
    pub fn with_install_mode_override(mut self, mode: InstallMode) -> Self {
        self.install_mode_override = Some(mode);
        self
    }

    /// Returns `true` ONLY in debug builds (`cfg!(debug_assertions)`); release binaries NEVER accept
    /// environment or config manifest URL overrides.
    pub fn allow_env_manifest_override() -> bool {
        cfg!(debug_assertions)
    }

    /// Resolves `SHIHAB_UPDATE_MANIFEST_URL` or `cfg.update_api_override_url` ONLY when
    /// [`cfg!(debug_assertions)`] is true; always returns `None` in release builds.
    pub fn resolve_release_env_override_for_config(cfg: Option<&AppConfig>) -> Option<String> {
        #[cfg(not(debug_assertions))]
        {
            let _ = cfg;
            None
        }
        #[cfg(debug_assertions)]
        {
            if let Ok(env_val) = std::env::var("SHIHAB_UPDATE_MANIFEST_URL") {
                let trimmed = env_val.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
            cfg.and_then(|c| {
                let trimmed = c.update_api_override_url.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            })
        }
    }

    /// Strict production HTTPS origin & repo allowlist accepting official Rust & legacy MHS
    /// GitHub release origins (`sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-`, `sshihabb007/MHS-DOWNLOAD-MANAGER`)
    /// and official GitHub release asset CDNs.
    pub fn is_trusted_production_url(raw_url: &str) -> bool {
        if !is_official_mhs_release_https_url(raw_url) {
            return false;
        }
        Url::parse(raw_url.trim())
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .is_some_and(|h| !is_disallowed_hostname(&h))
    }

    /// Returns the running application's version string (or test override).
    pub fn current_version(&self) -> String {
        self.current_version_override
            .clone()
            .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string())
    }

    /// Returns the effective [`InstallMode`] for asset selection.
    pub fn install_mode(&self) -> InstallMode {
        self.install_mode_override
            .unwrap_or_else(detect_current_install_mode)
    }

    /// Queries GitHub Releases API (falling back to HTML `/releases/latest` + `SHA256SUMS.txt` on
    /// `403`/`429` or API unavailability), applying semver comparison and trusted-origin filtering.
    pub async fn check_for_updates(
        &self,
        cfg: &AppConfig,
        opts: ReleaseCheckOptions,
    ) -> MhsResult<UpdateCheckResult> {
        let current_ver = self.current_version();
        let install_mode = self.install_mode();
        let mut res = UpdateCheckResult {
            install_mode,
            current_version: current_ver.clone(),
            ..UpdateCheckResult::default()
        };

        let include_pre = opts
            .include_prereleases
            .unwrap_or(cfg.update_include_prereleases);
        let debug_override = if self.test_manifest_url.is_none() {
            Self::resolve_release_env_override_for_config(Some(cfg))
        } else {
            None
        };

        let slug = resolve_repo_slug(cfg);
        if !is_valid_github_repo_slug(&slug) {
            res.ok = false;
            res.error_message = "Invalid GitHub repository slug configuration.".to_string();
            return Ok(res);
        }

        let api_url = if let Some(ref test_url) = self.test_manifest_url {
            test_url.clone()
        } else if let Some(ref ovr) = debug_override {
            ovr.clone()
        } else if include_pre {
            format!("https://api.github.com/repos/{slug}/releases?per_page=10")
        } else {
            format!("https://api.github.com/repos/{slug}/releases/latest")
        };

        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/vnd.github+json, application/json, */*"),
        );

        let allow_override_host = debug_override.is_some();
        match self
            .fetch_bytes_with_origin_checked_redirects(
                &api_url,
                headers,
                MAX_JSON_API_BYTES,
                allow_override_host,
            )
            .await
        {
            Ok((status, _final_url, body_bytes)) if status.is_success() => {
                let clean_slice = strip_utf8_bom(&body_bytes);
                let chosen = select_release_from_json_bytes(clean_slice, include_pre)?;
                self.apply_resolved_release(
                    chosen.as_ref(),
                    &slug,
                    &current_ver,
                    cfg,
                    opts.ignore_skipped_version,
                    &mut res,
                );
                Ok(res)
            }
            Ok((status, _, _)) => {
                let is_404 = status.as_u16() == 404;
                if debug_override.is_none()
                    && let Ok(Some(web_release)) = self.try_resolve_release_from_web(&slug).await
                {
                    self.apply_resolved_release(
                        Some(&web_release),
                        &slug,
                        &current_ver,
                        cfg,
                        opts.ignore_skipped_version,
                        &mut res,
                    );
                    return Ok(res);
                }
                if is_404 {
                    res.ok = true;
                    res.update_available = false;
                    res.error_message = "No published GitHub releases yet.".to_string();
                } else {
                    res.ok = false;
                    res.error_message = format!("Update check failed: HTTP {}", status.as_u16());
                }
                Ok(res)
            }
            Err(err) => {
                if debug_override.is_none()
                    && let Ok(Some(web_release)) = self.try_resolve_release_from_web(&slug).await
                {
                    self.apply_resolved_release(
                        Some(&web_release),
                        &slug,
                        &current_ver,
                        cfg,
                        opts.ignore_skipped_version,
                        &mut res,
                    );
                    return Ok(res);
                }
                res.ok = false;
                res.error_message = format!("Update check failed: {err}");
                Ok(res)
            }
        }
    }

    /// Fetches the multi-release GitHub Releases catalog (`/releases?per_page=30` with origin-checked
    /// redirects and HTML `/releases` fallback on `403`/`429` or API error), filters drafts and
    /// untrusted assets, sorts descending by SemVer, and populates `is_current`, `is_latest`,
    /// `direction`, and assets matching the detected [`InstallMode`].
    pub async fn list_releases(
        &self,
        cfg: &AppConfig,
        include_prereleases: Option<bool>,
    ) -> MhsResult<ReleaseCatalogResult> {
        let current_ver = self.current_version();
        let install_mode = self.install_mode();
        let mut res = ReleaseCatalogResult {
            ok: false,
            current_version: normalize_version_string(&current_ver),
            install_mode,
            releases: Vec::new(),
            error_message: String::new(),
        };

        let include_pre = include_prereleases.unwrap_or(cfg.update_include_prereleases);
        let debug_override = if self.test_manifest_url.is_none() {
            Self::resolve_release_env_override_for_config(Some(cfg))
        } else {
            None
        };

        let slug = resolve_repo_slug(cfg);
        if !is_valid_github_repo_slug(&slug) {
            res.error_message = "Invalid GitHub repository slug configuration.".to_string();
            return Ok(res);
        }

        let api_url = if let Some(ref test_url) = self.test_manifest_url {
            test_url.clone()
        } else if let Some(ref ovr) = debug_override {
            ovr.clone()
        } else {
            format!("https://api.github.com/repos/{slug}/releases?per_page=30")
        };

        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/vnd.github+json, application/json, */*"),
        );

        let allow_override_host = debug_override.is_some();
        match self
            .fetch_bytes_with_origin_checked_redirects(
                &api_url,
                headers,
                MAX_JSON_API_BYTES,
                allow_override_host,
            )
            .await
        {
            Ok((status, _final_url, body_bytes)) if status.is_success() => {
                let clean_slice = strip_utf8_bom(&body_bytes);
                let raw_list = parse_release_list_from_json_bytes(clean_slice, include_pre)?;
                res.ok = true;
                res.releases =
                    self.build_catalog_entries(raw_list, &slug, &current_ver, install_mode);
                Ok(res)
            }
            Ok((status, _, _)) => {
                let is_404 = status.as_u16() == 404;
                if debug_override.is_none()
                    && let Ok(web_releases) =
                        self.try_list_releases_from_web(&slug, include_pre).await
                    && !web_releases.is_empty()
                {
                    res.ok = true;
                    res.releases =
                        self.build_catalog_entries(web_releases, &slug, &current_ver, install_mode);
                    return Ok(res);
                }
                if is_404 {
                    res.ok = true;
                    res.error_message = "No published GitHub releases yet.".to_string();
                } else {
                    res.ok = false;
                    res.error_message = format!("Release catalog failed: HTTP {}", status.as_u16());
                }
                Ok(res)
            }
            Err(err) => {
                if debug_override.is_none()
                    && let Ok(web_releases) =
                        self.try_list_releases_from_web(&slug, include_pre).await
                    && !web_releases.is_empty()
                {
                    res.ok = true;
                    res.releases =
                        self.build_catalog_entries(web_releases, &slug, &current_ver, install_mode);
                    return Ok(res);
                }
                res.ok = false;
                res.error_message = format!("Release catalog failed: {err}");
                Ok(res)
            }
        }
    }

    fn build_catalog_entries(
        &self,
        raw_releases: Vec<RawGitHubRelease>,
        slug: &str,
        current_ver: &str,
        install_mode: InstallMode,
    ) -> Vec<ReleaseCatalogEntry> {
        let mut seen_versions: HashSet<String> = HashSet::new();
        let mut entries: Vec<ReleaseCatalogEntry> = Vec::new();

        for rel in raw_releases {
            if rel.draft || rel.tag_name.trim().is_empty() {
                continue;
            }
            let version = normalize_version_string(&rel.tag_name);
            if version == "0.0.0" {
                continue;
            }
            let dedup_key = version.to_ascii_lowercase();
            if !seen_versions.insert(dedup_key) {
                continue;
            }

            let direction = classify_version_switch(&version, current_ver);
            let is_current = direction == VersionSwitchDirection::Reinstall;
            let (primary_asset, sha256_sums_asset, extension_zip_asset) =
                self.select_assets_for_mode(&rel, install_mode);

            let html_url = if !rel.html_url.trim().is_empty()
                && self.validate_trusted_url(&rel.html_url).is_ok()
            {
                rel.html_url.clone()
            } else {
                format!("https://github.com/{slug}/releases/tag/{}", rel.tag_name)
            };

            let release_title = if rel.name.trim().is_empty() {
                format!("MHS Download Manager {}", rel.tag_name)
            } else {
                rel.name.clone()
            };

            entries.push(ReleaseCatalogEntry {
                tag_name: rel.tag_name,
                version,
                release_title,
                release_notes: rel.body,
                html_url,
                published_at: rel.published_at,
                is_prerelease: rel.prerelease,
                is_current,
                is_latest: false,
                direction: Some(direction),
                install_mode,
                primary_asset,
                sha256_sums_asset,
                extension_zip_asset,
            });
        }

        entries.sort_by(|a, b| compare_semver(&b.version, &a.version));

        if let Some(latest_idx) = entries
            .iter()
            .position(|e| !e.is_prerelease)
            .or_else(|| (!entries.is_empty()).then_some(0))
        {
            entries[latest_idx].is_latest = true;
        }

        entries
    }

    async fn try_list_releases_from_web(
        &self,
        slug: &str,
        include_prereleases: bool,
    ) -> MhsResult<Vec<RawGitHubRelease>> {
        let web_origin = self
            .trusted_test_origin
            .as_ref()
            .map(|u| u.as_str().trim_end_matches('/').to_string())
            .unwrap_or_else(|| "https://github.com".to_string());

        let web_list_url = format!("{web_origin}/{slug}/releases");
        let mut discovered_tags: Vec<String> = Vec::new();
        let mut seen_norm: HashSet<String> = HashSet::new();

        if let Ok((status, _final_url, html_bytes)) = self
            .fetch_bytes_with_origin_checked_redirects(
                &web_list_url,
                reqwest::header::HeaderMap::new(),
                MAX_JSON_API_BYTES,
                false,
            )
            .await
            && status.is_success()
        {
            let html = String::from_utf8_lossy(&html_bytes);
            let escaped = regex::escape(slug);
            let pat =
                format!(r"(?i)/{escaped}/releases/tag/(v?[0-9]+(?:\.[0-9]+)+(?:-[A-Za-z0-9.-]+)?)");
            if let Ok(rx) = Regex::new(&pat) {
                for caps in rx.captures_iter(&html) {
                    if let Some(m) = caps.get(1) {
                        let tag = percent_decode_lossy(m.as_str().trim());
                        let norm = normalize_version_string(&tag);
                        if norm == "0.0.0" {
                            continue;
                        }
                        if !include_prereleases && tag.contains('-') {
                            continue;
                        }
                        if seen_norm.insert(norm.to_ascii_lowercase()) {
                            discovered_tags.push(tag);
                            if discovered_tags.len() >= MAX_WEB_FALLBACK_RELEASES {
                                break;
                            }
                        }
                    }
                }
            }
        }

        if discovered_tags.is_empty() {
            if let Ok(Some(single)) = self.try_resolve_release_from_web(slug).await
                && (include_prereleases || !single.prerelease)
            {
                return Ok(vec![single]);
            }
            return Ok(Vec::new());
        }

        let mut releases = Vec::with_capacity(discovered_tags.len());
        for tag in discovered_tags {
            let release_url = format!("{web_origin}/{slug}/releases/tag/{tag}");
            let notes = format!(
                "Release {tag} is available on GitHub Releases.\n\nFull changelog: {release_url}"
            );
            let assets = self
                .fetch_web_release_assets_from_sums(&web_origin, slug, &tag)
                .await
                .unwrap_or_default();

            releases.push(RawGitHubRelease {
                tag_name: tag.clone(),
                name: format!("MHS Download Manager {tag}"),
                body: notes,
                html_url: release_url,
                published_at: String::new(),
                prerelease: tag.contains('-'),
                draft: false,
                assets,
            });
        }

        Ok(releases)
    }

    async fn fetch_web_release_assets_from_sums(
        &self,
        web_origin: &str,
        slug: &str,
        tag: &str,
    ) -> MhsResult<Vec<GitHubReleaseAsset>> {
        let mut assets = Vec::new();
        let sums_url = format!("{web_origin}/{slug}/releases/download/{tag}/SHA256SUMS.txt");
        if let Ok((sum_status, _, sums_bytes)) = self
            .fetch_bytes_with_origin_checked_redirects(
                &sums_url,
                reqwest::header::HeaderMap::new(),
                MAX_SHASUMS_BYTES,
                false,
            )
            .await
            && sum_status.is_success()
        {
            let sums_text = String::from_utf8_lossy(&sums_bytes);
            let (parsed_sums, display_names) = parse_sha256_sums_with_display_names(&sums_text);
            if !parsed_sums.conflicted.is_empty() {
                return Err(MhsError::InvalidChecksumSpec(
                    "conflicting SHA-256 entries in SHA256SUMS.txt".into(),
                ));
            }
            if !parsed_sums.entries.is_empty() {
                assets.push(GitHubReleaseAsset {
                    name: "SHA256SUMS.txt".to_string(),
                    size: i64::try_from(sums_bytes.len()).unwrap_or(0),
                    browser_download_url: sums_url,
                    content_type: "text/plain".to_string(),
                    digest: String::new(),
                });
                for (lower_name, hex) in parsed_sums.entries {
                    let exact_name = display_names
                        .get(&lower_name)
                        .cloned()
                        .unwrap_or(lower_name);
                    assets.push(GitHubReleaseAsset {
                        name: exact_name.clone(),
                        size: 0,
                        browser_download_url: format!(
                            "{web_origin}/{slug}/releases/download/{tag}/{exact_name}"
                        ),
                        content_type: String::new(),
                        digest: format!("sha256:{hex}"),
                    });
                }
            }
        }
        Ok(assets)
    }

    async fn try_resolve_release_from_web(
        &self,
        slug: &str,
    ) -> MhsResult<Option<RawGitHubRelease>> {
        let web_origin = self
            .trusted_test_origin
            .as_ref()
            .map(|u| u.as_str().trim_end_matches('/').to_string())
            .unwrap_or_else(|| "https://github.com".to_string());

        let web_latest_url = format!("{web_origin}/{slug}/releases/latest");
        let (status, final_url, html_bytes) = self
            .fetch_bytes_with_origin_checked_redirects(
                &web_latest_url,
                reqwest::header::HeaderMap::new(),
                MAX_JSON_API_BYTES,
                false,
            )
            .await?;
        if !status.is_success() {
            return Ok(None);
        }
        let html = String::from_utf8_lossy(&html_bytes);

        let mut tag = tag_path_rx()
            .captures(final_url.path())
            .and_then(|c| c.get(1))
            .map(|m| percent_decode_lossy(m.as_str().trim()))
            .unwrap_or_default();

        if tag.is_empty() {
            let escaped = regex::escape(slug);
            let pat =
                format!(r"(?i)/{escaped}/releases/tag/(v?[0-9]+(?:\.[0-9]+)+(?:-[A-Za-z0-9.-]+)?)");
            if let Ok(rx) = Regex::new(&pat)
                && let Some(caps) = rx.captures(&html)
                && let Some(m) = caps.get(1)
            {
                tag = percent_decode_lossy(m.as_str().trim());
            }
        }

        let norm = normalize_version_string(&tag);
        if tag.is_empty() || norm == "0.0.0" {
            return Ok(None);
        }

        let release_url = format!("{web_origin}/{slug}/releases/tag/{tag}");
        let mut notes = format!(
            "Release {tag} is available on GitHub Releases.\n\nFull changelog: {release_url}"
        );
        if let Some(caps) = markdown_body_rx().captures(&html)
            && let Some(m) = caps.get(1)
        {
            let slice = &m.as_str()[..m.as_str().floor_char_boundary(16384)];
            let extracted = decode_basic_html_entities(slice);
            if !extracted.trim().is_empty() {
                notes = extracted;
            }
        }

        let assets = self
            .fetch_web_release_assets_from_sums(&web_origin, slug, &tag)
            .await?;

        Ok(Some(RawGitHubRelease {
            tag_name: tag.clone(),
            name: format!("MHS Download Manager {tag}"),
            body: notes,
            html_url: release_url,
            published_at: String::new(),
            prerelease: tag.contains('-'),
            draft: false,
            assets,
        }))
    }

    fn apply_resolved_release(
        &self,
        chosen: Option<&RawGitHubRelease>,
        slug: &str,
        current_ver: &str,
        cfg: &AppConfig,
        ignore_skipped_version: bool,
        res: &mut UpdateCheckResult,
    ) {
        res.ok = true;
        let Some(rel) = chosen else {
            res.update_available = false;
            return;
        };

        let latest_norm = normalize_version_string(&rel.tag_name);
        res.tag_name = rel.tag_name.clone();
        res.latest_version = latest_norm.clone();
        res.release_title = if rel.name.trim().is_empty() {
            format!("MHS Download Manager {}", rel.tag_name)
        } else {
            rel.name.clone()
        };
        res.release_notes = rel.body.clone();
        res.html_url = if !rel.html_url.trim().is_empty()
            && self.validate_trusted_url(&rel.html_url).is_ok()
        {
            rel.html_url.clone()
        } else {
            format!("https://github.com/{slug}/releases")
        };
        res.published_at = rel.published_at.clone();
        res.is_prerelease = rel.prerelease;

        let (primary, sums, ext) = self.select_assets_for_mode(rel, res.install_mode);
        res.primary_asset = primary;
        res.sha256_sums_asset = sums;
        res.extension_zip_asset = ext;

        let mut newer = is_newer_version(&latest_norm, current_ver);
        if newer
            && !ignore_skipped_version
            && !cfg.skipped_update_version.trim().is_empty()
            && compare_semver(&latest_norm, &cfg.skipped_update_version)
                == std::cmp::Ordering::Equal
        {
            newer = false;
        }
        res.update_available = newer;
    }

    fn select_assets_for_mode(
        &self,
        release: &RawGitHubRelease,
        install_mode: InstallMode,
    ) -> (
        Option<GitHubReleaseAsset>,
        Option<GitHubReleaseAsset>,
        Option<GitHubReleaseAsset>,
    ) {
        let mut setup_asset: Option<GitHubReleaseAsset> = None;
        let mut portable_asset: Option<GitHubReleaseAsset> = None;
        let mut ext_zip_asset: Option<GitHubReleaseAsset> = None;
        let mut sums_asset: Option<GitHubReleaseAsset> = None;

        for a in &release.assets {
            if a.name.trim().is_empty() || a.browser_download_url.trim().is_empty() {
                continue;
            }
            if self.validate_trusted_url(&a.browser_download_url).is_err() {
                continue;
            }
            if a.size > MAX_RELEASE_ASSET_BYTES as i64 {
                continue;
            }
            let lower = a.name.trim().to_ascii_lowercase();
            if lower == "sha256sums.txt" || lower == "sha256sums" || lower.ends_with(".sha256") {
                if sums_asset.is_none() || lower == "sha256sums.txt" {
                    sums_asset = Some(a.clone());
                }
            } else if lower.ends_with(".zip") && lower.contains("extension") {
                ext_zip_asset = Some(a.clone());
            } else if lower.ends_with(".exe") && !lower.contains("arm64") && !lower.contains("x86")
            {
                if lower.contains("setup") {
                    setup_asset = Some(a.clone());
                } else if lower.contains("portable") || lower == "mdm.exe" {
                    portable_asset = Some(a.clone());
                }
            }
        }

        let primary_asset = match install_mode {
            InstallMode::InstalledSetup => setup_asset,
            InstallMode::Portable => portable_asset,
        };
        (primary_asset, sums_asset, ext_zip_asset)
    }

    /// Downloads the update EXE + `SHA256SUMS.txt` into `<data_dir>\updates\stage_<uuid>`, verifies
    /// SHA-256 in constant time, applies restricted user ACL, pins the file with a non-inheritable
    /// `FILE_SHARE_READ`-only handle (`SEC-10`), and re-verifies the hash over the pinned handle.
    ///
    /// Enforces [`UpdateIntent::AutomaticUpgrade`] (strictly refusing `remote <= current`).
    pub async fn download_and_verify(
        &self,
        check_res: &UpdateCheckResult,
        cfg: &AppConfig,
        data_dir: &Path,
    ) -> MhsResult<PinnedVerifiedInstaller> {
        self.download_and_verify_with_progress(check_res, cfg, data_dir, None)
            .await
    }

    /// Downloads the update EXE + `SHA256SUMS.txt` with optional `(bytes_received, total_bytes)`
    /// progress callbacks, enforcing [`UpdateIntent::AutomaticUpgrade`] and full `SEC-10` pinning.
    pub async fn download_and_verify_with_progress(
        &self,
        check_res: &UpdateCheckResult,
        cfg: &AppConfig,
        data_dir: &Path,
        progress_cb: Option<&(dyn Fn(u64, u64) + Send + Sync)>,
    ) -> MhsResult<PinnedVerifiedInstaller> {
        self.download_release_with_intent(
            check_res,
            cfg,
            data_dir,
            UpdateIntent::AutomaticUpgrade,
            progress_cb,
        )
        .await
    }

    /// Convenience wrapper around [`Self::download_release_with_intent`] accepting a
    /// [`ReleaseCatalogEntry`] directly.
    pub async fn download_catalog_entry_with_intent(
        &self,
        entry: &ReleaseCatalogEntry,
        cfg: &AppConfig,
        data_dir: &Path,
        intent: UpdateIntent<'_>,
        progress_cb: Option<&(dyn Fn(u64, u64) + Send + Sync)>,
    ) -> MhsResult<PinnedVerifiedInstaller> {
        let check_res = entry.to_update_check_result(&self.current_version());
        self.download_release_with_intent(&check_res, cfg, data_dir, intent, progress_cb)
            .await
    }

    /// Downloads and `SEC-10`-verifies a release according to `intent`:
    /// - [`UpdateIntent::AutomaticUpgrade`] enforces strict anti-downgrade (`remote > current`).
    /// - [`UpdateIntent::ExplicitVersionSwitch`] allows upgrading, rolling back, or reinstalling
    ///   the explicitly requested `target_tag` while still enforcing 100% of `SEC-10`:
    ///   trusted HTTPS origin allowlist, redirect origin re-validation, constant-time `SHA256SUMS.txt`
    ///   or `sha256:` digest verification (fail-closed on missing/conflicted/tampered), restricted
    ///   user ACL, non-inheritable `FILE_SHARE_READ` handle pinning, and pinned re-hash.
    pub async fn download_release_with_intent(
        &self,
        check_res: &UpdateCheckResult,
        _cfg: &AppConfig,
        data_dir: &Path,
        intent: UpdateIntent<'_>,
        progress_cb: Option<&(dyn Fn(u64, u64) + Send + Sync)>,
    ) -> MhsResult<PinnedVerifiedInstaller> {
        let Some(ref primary) = check_res.primary_asset else {
            return Err(MhsError::NotFound(
                "Release does not contain a compatible Windows x64 asset".into(),
            ));
        };
        if primary.browser_download_url.trim().is_empty() {
            return Err(MhsError::InvalidUrl(
                "Primary release asset missing download URL".into(),
            ));
        }

        let current_ver = self.current_version();
        let candidate_ver = if check_res.latest_version.trim().is_empty() {
            &check_res.tag_name
        } else {
            &check_res.latest_version
        };
        if normalize_version_string(candidate_ver) == "0.0.0" {
            return Err(MhsError::Internal(format!(
                "Security check refused update: invalid candidate version ({candidate_ver})"
            )));
        }

        match intent {
            UpdateIntent::AutomaticUpgrade => {
                // Strict anti-downgrade guard: reject remote <= current!
                if !is_newer_version(candidate_ver, &current_ver) {
                    return Err(MhsError::Internal(format!(
                        "Security check refused update: remote version ({candidate_ver}) is not newer than current ({current_ver})"
                    )));
                }
            }
            UpdateIntent::ExplicitVersionSwitch { target_tag } => {
                let target_clean = target_tag.trim();
                let target_norm = normalize_version_string(target_clean);
                if target_clean.is_empty() || target_norm == "0.0.0" {
                    return Err(MhsError::Internal(
                        "Explicit version switch requires a valid target release tag".into(),
                    ));
                }
                let tag_matches = !check_res.tag_name.trim().is_empty()
                    && check_res.tag_name.trim().eq_ignore_ascii_case(target_clean);
                let semver_matches =
                    compare_semver(candidate_ver, &target_norm) == std::cmp::Ordering::Equal;
                if !tag_matches && !semver_matches {
                    return Err(MhsError::Internal(format!(
                        "Security check refused switch: release ({candidate_ver} / {}) does not match requested target ({target_clean})",
                        check_res.tag_name
                    )));
                }
            }
        }

        let updates_dir = data_dir.join("updates");
        if has_reparse_point_in_path(&updates_dir) {
            return Err(MhsError::PathUnsafe(format!(
                "Security check refused update: reparse point in {}",
                updates_dir.display()
            )));
        }
        // Zero-bloat: purge any stale `stage_*` folders from prior aborted runs before staging anew.
        let _ = purge_stale_update_staging(data_dir);

        std::fs::create_dir_all(&updates_dir)?;
        if has_reparse_point_in_path(&updates_dir) {
            return Err(MhsError::PathUnsafe(format!(
                "Security check refused update: reparse point appeared in {}",
                updates_dir.display()
            )));
        }
        let stage_dir = resolve_path_strictly_under_root(
            &updates_dir,
            &format!("stage_{}", generate_secure_random_hex_token(16)),
        )?;
        std::fs::create_dir_all(&stage_dir)?;
        let mut stage_guard = DirCleanupGuard::new(stage_dir.clone());

        // Fetch SHA256SUMS.txt when present (origin-checked).
        let mut parsed_sums = ParsedSha256Sums::default();
        if let Some(ref sums_asset) = check_res.sha256_sums_asset
            && !sums_asset.browser_download_url.trim().is_empty()
        {
            let (status, _, sums_bytes) = self
                .fetch_bytes_with_origin_checked_redirects(
                    &sums_asset.browser_download_url,
                    reqwest::header::HeaderMap::new(),
                    MAX_SHASUMS_BYTES,
                    false,
                )
                .await?;
            if !status.is_success() {
                return Err(MhsError::HttpStatus {
                    status: status.as_u16(),
                    message: format!("SHA256SUMS.txt fetch returned HTTP {}", status.as_u16()),
                });
            }
            parsed_sums = parse_sha256_sums_text(&String::from_utf8_lossy(&sums_bytes));
        }

        let expected_primary_sha =
            resolve_expected_sha256(primary, &parsed_sums)?.ok_or_else(|| {
                MhsError::InvalidChecksumSpec(format!(
                    "missing SHA-256 digest in SHA256SUMS.txt or release metadata for {}",
                    primary.name
                ))
            })?;

        let safe_name = sanitize_file_name(&primary.name);
        let temp_part =
            resolve_path_strictly_under_root(&stage_dir, &format!("{safe_name}.download"))?;
        let final_verified = resolve_path_strictly_under_root(&stage_dir, &safe_name)?;

        self.download_verified_asset(
            &primary.browser_download_url,
            &temp_part,
            &final_verified,
            &expected_primary_sha,
            primary.size,
            MAX_RELEASE_ASSET_BYTES,
            progress_cb,
        )
        .await?;
        let _ = apply_restricted_file_acl(&final_verified);

        let mut ext_zip_path = None;
        let mut expected_ext_sha = None;
        if check_res.install_mode == InstallMode::Portable
            && let Some(ref ext_asset) = check_res.extension_zip_asset
            && !ext_asset.browser_download_url.trim().is_empty()
            && let Some(ext_hash) = resolve_expected_sha256(ext_asset, &parsed_sums)?
        {
            let ext_name = sanitize_file_name(&ext_asset.name);
            let ext_part =
                resolve_path_strictly_under_root(&stage_dir, &format!("{ext_name}.download"))?;
            let ext_final = resolve_path_strictly_under_root(&stage_dir, &ext_name)?;
            if self
                .download_verified_asset(
                    &ext_asset.browser_download_url,
                    &ext_part,
                    &ext_final,
                    &ext_hash,
                    ext_asset.size,
                    MAX_EXTENSION_ASSET_BYTES,
                    None,
                )
                .await
                .is_ok()
            {
                let _ = apply_restricted_file_acl(&ext_final);
                ext_zip_path = Some(ext_final);
                expected_ext_sha = Some(ext_hash);
            }
        }

        // SEC-10: Pin verified installer with FILE_SHARE_READ ONLY and HANDLE_FLAG_INHERIT = 0,
        // then re-verify SHA-256 directly over the locked OS file handle!
        let mut pinned_file = open_pinned_read_only_no_inherit(&final_verified)
            .map_err(|e| MhsError::Io(std::io::Error::other(e.to_string())))?;
        let actual_pinned_sha = match compute_file_sha256_hex(&mut pinned_file) {
            Ok(h) => h,
            Err(err) => {
                drop(pinned_file);
                return Err(err);
            }
        };
        if !verify_hex_constant_time(&expected_primary_sha, &actual_pinned_sha) {
            drop(pinned_file);
            return Err(MhsError::ChecksumMismatch {
                algo: ChecksumAlgo::Sha256.display_name().to_string(),
                expected: expected_primary_sha,
                actual: actual_pinned_sha,
            });
        }

        stage_guard.disarm();
        Ok(PinnedVerifiedInstaller {
            path: final_verified,
            expected_sha256: expected_primary_sha,
            pinned_file,
            ext_zip_path,
            expected_ext_sha256: expected_ext_sha,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_verified_asset(
        &self,
        url: &str,
        temp_part: &Path,
        final_dest: &Path,
        expected_sha256: &str,
        known_size: i64,
        max_bytes: u64,
        progress_cb: Option<&(dyn Fn(u64, u64) + Send + Sync)>,
    ) -> MhsResult<()> {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("application/octet-stream"));
        let (_final_url, resp) = self
            .send_origin_checked_redirects(url, headers, false)
            .await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(MhsError::HttpStatus {
                status: status.as_u16(),
                message: format!("Update asset download returned HTTP {}", status.as_u16()),
            });
        }
        stream_response_to_verified_temp(
            resp,
            temp_part,
            expected_sha256,
            known_size,
            max_bytes,
            None,
            progress_cb,
        )
        .await?;
        move_file_atomic(temp_part, final_dest)
            .map_err(|e| MhsError::Io(std::io::Error::other(e.to_string())))?;
        Ok(())
    }

    fn validate_trusted_url(&self, raw_url: &str) -> MhsResult<Url> {
        self.validate_url_with_mode(raw_url, false)
    }

    fn validate_url_with_mode(&self, raw_url: &str, allow_debug_override: bool) -> MhsResult<Url> {
        let trimmed = raw_url.trim();
        let parsed = validate_external_uri(trimmed, false)?;
        let scheme = parsed.scheme();
        if self.trusted_test_origin.is_none() {
            if !scheme.eq_ignore_ascii_case("https") {
                return Err(MhsError::SsrfBlocked(format!(
                    "update URL must use HTTPS: {trimmed}"
                )));
            }
        } else if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
            return Err(MhsError::InvalidUrl(format!(
                "disallowed update URL scheme: {scheme}"
            )));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(MhsError::SsrfBlocked(
                "update URL must not contain credentials".into(),
            ));
        }

        if let Some(ref origin) = self.trusted_test_origin {
            let same_origin = parsed.scheme().eq_ignore_ascii_case(origin.scheme())
                && parsed.host_str().map(str::to_ascii_lowercase)
                    == origin.host_str().map(str::to_ascii_lowercase)
                && parsed.port_or_known_default() == origin.port_or_known_default();
            if same_origin || Self::is_trusted_production_url(trimmed) {
                return Ok(parsed);
            }
            return Err(MhsError::SsrfBlocked(format!(
                "refused untrusted update URL outside allowed origins: {trimmed}"
            )));
        }

        if Self::is_trusted_production_url(trimmed) {
            return Ok(parsed);
        }

        if allow_debug_override
            && cfg!(debug_assertions)
            && !is_disallowed_hostname(parsed.host_str().unwrap_or(""))
        {
            return Ok(parsed);
        }

        Err(MhsError::SsrfBlocked(format!(
            "refused untrusted or insecure update URL: {trimmed}"
        )))
    }

    async fn send_origin_checked_redirects(
        &self,
        initial_url: &str,
        headers: reqwest::header::HeaderMap,
        allow_debug_override: bool,
    ) -> MhsResult<(Url, reqwest::Response)> {
        let mut current = self.validate_url_with_mode(initial_url, allow_debug_override)?;
        let ua = format!(
            "MHS-Download-Manager/{} (+https://github.com/{DEFAULT_REPO_SLUG})",
            self.current_version()
        );

        for _hop in 0..=MAX_REDIRECTS {
            let mut spec = HttpRequestSpec::new(Method::GET, current.to_string());
            spec.headers = headers.clone();
            spec.user_agent = Some(ua.clone());
            spec.headers.remove(USER_AGENT);

            let resp = self.http.send_no_redirects(spec).await?;
            let code = resp.status().as_u16();
            if matches!(code, 301 | 302 | 303 | 307 | 308) {
                let loc = resp
                    .headers()
                    .get(LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        MhsError::InvalidUrl("update redirect missing Location header".into())
                    })?;
                let next = current.join(loc).map_err(|e| {
                    MhsError::InvalidUrl(format!("malformed update redirect URI {loc:?}: {e}"))
                })?;
                // Validate redirect target BEFORE issuing the next hop!
                current = self.validate_trusted_url(next.as_str())?;
                continue;
            }
            return Ok((current, resp));
        }

        Err(MhsError::Io(std::io::Error::other(format!(
            "too many update HTTP redirects (> {MAX_REDIRECTS})"
        ))))
    }

    async fn fetch_bytes_with_origin_checked_redirects(
        &self,
        url: &str,
        headers: reqwest::header::HeaderMap,
        max_bytes: usize,
        allow_debug_override: bool,
    ) -> MhsResult<(reqwest::StatusCode, Url, Vec<u8>)> {
        let (final_url, resp) = self
            .send_origin_checked_redirects(url, headers, allow_debug_override)
            .await?;
        let status = resp.status();
        let bytes = read_bounded_bytes(resp, max_bytes, "updater").await?;
        Ok((status, final_url, bytes))
    }
}

/// Normalizes a release tag or version string (`v2.2.0+build` -> `2.2.0`).
pub fn normalize_version_string(raw: &str) -> String {
    let mut s = raw.trim();
    while let Some(rest) = s.strip_prefix('v').or_else(|| s.strip_prefix('V')) {
        s = rest.trim();
    }
    if let Some((before_plus, _)) = s.split_once('+') {
        s = before_plus;
    }
    if s.trim().is_empty() {
        "0.0.0".to_string()
    } else {
        s.trim().to_string()
    }
}

/// SemVer ordering matching `ShihabAutoUpdater.CompareSemVer`.
pub fn compare_semver(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let na = normalize_version_string(a);
    let nb = normalize_version_string(b);

    let (core_a, pre_a) = na.split_once('-').unwrap_or((&na, ""));
    let (core_b, pre_b) = nb.split_once('-').unwrap_or((&nb, ""));

    let parts_a: Vec<u64> = core_a
        .split('.')
        .map(|s| s.parse::<u64>().unwrap_or(0))
        .collect();
    let parts_b: Vec<u64> = core_b
        .split('.')
        .map(|s| s.parse::<u64>().unwrap_or(0))
        .collect();
    let max_len = parts_a.len().max(parts_b.len()).max(3);
    for i in 0..max_len {
        let va = parts_a.get(i).copied().unwrap_or(0);
        let vb = parts_b.get(i).copied().unwrap_or(0);
        match va.cmp(&vb) {
            Ordering::Equal => {}
            non_eq => return non_eq,
        }
    }

    match (pre_a.is_empty(), pre_b.is_empty()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => {
            let segs_a: Vec<&str> = pre_a.split('.').collect();
            let segs_b: Vec<&str> = pre_b.split('.').collect();
            let min_len = segs_a.len().min(segs_b.len());
            for i in 0..min_len {
                let sa = segs_a[i];
                let sb = segs_b[i];
                match (sa.parse::<u64>(), sb.parse::<u64>()) {
                    (Ok(na), Ok(nb)) => {
                        if na != nb {
                            return na.cmp(&nb);
                        }
                    }
                    (Ok(_), Err(_)) => return Ordering::Less,
                    (Err(_), Ok(_)) => return Ordering::Greater,
                    (Err(_), Err(_)) => {
                        let cmp = sa.to_ascii_lowercase().cmp(&sb.to_ascii_lowercase());
                        if cmp != Ordering::Equal {
                            return cmp;
                        }
                    }
                }
            }
            segs_a.len().cmp(&segs_b.len())
        }
    }
}

/// Returns `true` strictly when `candidate > current` (rejects downgrades & equal versions).
pub fn is_newer_version(candidate: &str, current: &str) -> bool {
    compare_semver(candidate, current) == std::cmp::Ordering::Greater
}

/// Classifies switching from `current_version` to `target_version`.
pub fn classify_version_switch(
    target_version: &str,
    current_version: &str,
) -> VersionSwitchDirection {
    match compare_semver(target_version, current_version) {
        std::cmp::Ordering::Greater => VersionSwitchDirection::Upgrade,
        std::cmp::Ordering::Less => VersionSwitchDirection::Rollback,
        std::cmp::Ordering::Equal => VersionSwitchDirection::Reinstall,
    }
}

/// Detects whether the current executable is running in `InstalledSetup` (sibling `Uninstall.exe`)
/// or `Portable` layout.
pub fn detect_current_install_mode() -> InstallMode {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
        && dir.join("Uninstall.exe").is_file()
    {
        return InstallMode::InstalledSetup;
    }
    InstallMode::Portable
}

/// Resolves the effective GitHub repository slug, transparently migrating unmodified legacy
/// `"sshihabb007/MHS-DOWNLOAD-MANAGER"` configs to [`DEFAULT_REPO_SLUG`].
pub fn resolve_repo_slug(cfg: &AppConfig) -> String {
    #[cfg(debug_assertions)]
    {
        let trimmed = cfg.update_repo_slug.trim().trim_matches('/');
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case(LEGACY_REPO_SLUG) {
            return trimmed.to_string();
        }
    }
    #[cfg(not(debug_assertions))]
    let _ = cfg;
    DEFAULT_REPO_SLUG.to_string()
}

fn is_valid_github_repo_slug(slug: &str) -> bool {
    let Some((owner, repo)) = slug.split_once('/') else {
        return false;
    };
    !owner.is_empty()
        && !repo.is_empty()
        && !repo.contains('/')
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && repo
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

#[derive(Debug, Clone, Deserialize)]
struct RawGitHubRelease {
    #[serde(default)]
    tag_name: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    published_at: String,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    assets: Vec<GitHubReleaseAsset>,
}

fn parse_release_list_from_json_bytes(
    clean_bytes: &[u8],
    include_prereleases: bool,
) -> MhsResult<Vec<RawGitHubRelease>> {
    let trimmed = std::str::from_utf8(clean_bytes)
        .map_err(|e| MhsError::Internal(format!("invalid UTF-8 in release metadata: {e}")))?
        .trim_start();

    let all: Vec<RawGitHubRelease> = if trimmed.starts_with('[') {
        serde_json::from_str(trimmed)?
    } else {
        vec![serde_json::from_str(trimmed)?]
    };

    Ok(all
        .into_iter()
        .filter(|rel| {
            !rel.draft
                && !rel.tag_name.trim().is_empty()
                && (include_prereleases || !rel.prerelease)
        })
        .collect())
}

fn select_release_from_json_bytes(
    clean_bytes: &[u8],
    include_prereleases: bool,
) -> MhsResult<Option<RawGitHubRelease>> {
    let candidates = parse_release_list_from_json_bytes(clean_bytes, include_prereleases)?;
    let mut chosen: Option<RawGitHubRelease> = None;
    for cand in candidates {
        let replace = match chosen {
            None => true,
            Some(ref cur) => {
                compare_semver(&cand.tag_name, &cur.tag_name) == std::cmp::Ordering::Greater
            }
        };
        if replace {
            chosen = Some(cand);
        }
    }
    Ok(chosen)
}

fn has_inline_sha256_digest(asset: &GitHubReleaseAsset) -> bool {
    let d = asset.digest.trim();
    d.strip_prefix("sha256:")
        .or_else(|| d.strip_prefix("SHA256:"))
        .is_some_and(is_valid_sha256_hex)
}

fn resolve_expected_sha256(
    asset: &GitHubReleaseAsset,
    sums: &ParsedSha256Sums,
) -> MhsResult<Option<String>> {
    if let Some(from_sums) = sums.resolve_asset(&asset.name)? {
        return Ok(Some(from_sums));
    }
    let d = asset.digest.trim();
    if let Some(hex) = d
        .strip_prefix("sha256:")
        .or_else(|| d.strip_prefix("SHA256:"))
        && is_valid_sha256_hex(hex)
    {
        return Ok(Some(hex.trim().to_ascii_lowercase()));
    }
    Ok(None)
}

fn parse_sha256_sums_with_display_names(
    content: &str,
) -> (ParsedSha256Sums, HashMap<String, String>) {
    let parsed = parse_sha256_sums_text(content);
    let mut display_names = HashMap::new();
    let clean = content.trim_start_matches('\u{FEFF}');
    for raw_line in clean.lines() {
        let line = raw_line.trim_matches(|c: char| matches!(c, '\u{FEFF}' | ' ' | '\t'));
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.splitn(2, |c: char| c.is_ascii_whitespace());
        let Some(hex_raw) = parts.next() else {
            continue;
        };
        let Some(rest_raw) = parts.next() else {
            continue;
        };
        if !is_valid_sha256_hex(hex_raw) {
            continue;
        }
        let file_token = rest_raw.trim_start().trim_start_matches('*').trim();
        let Some(leaf_raw) = Path::new(file_token).file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let sanitized = sanitize_file_name(leaf_raw);
        let lower = sanitized.to_ascii_lowercase();
        if !lower.is_empty() && !parsed.conflicted.contains(&lower) {
            display_names.entry(lower).or_insert(sanitized);
        }
    }
    (parsed, display_names)
}

fn strip_utf8_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

fn decode_basic_html_entities(raw: &str) -> String {
    let s = html_tag_rx().replace_all(raw, " ");
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
        .trim()
        .to_string()
}

fn percent_decode_lossy(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            out.push(((h << 4) | l) as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn tag_path_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| Regex::new(r"(?i)/releases/tag/([^/?#]+)").expect("tag path rx"))
}

fn markdown_body_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| {
        Regex::new(r#"(?is)<div[^>]*class="[^"]*markdown-body[^"]*"[^>]*>([\s\S]*?)</div>"#)
            .expect("markdown body rx")
    })
}

fn html_tag_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| Regex::new(r"(?s)<[^>]+>").expect("html tag rx"))
}

/// Persists `last_update_check_utc` timestamp safely formatted as UTC RFC-3339.
pub fn stamp_last_update_check_utc(cfg: &mut AppConfig) {
    cfg.last_update_check_utc = Utc::now().to_rfc3339();
}

fn is_stale_exe_dir_file_name(lower_name: &str) -> bool {
    lower_name.ends_with(".old")
        || lower_name.contains(".exe.old")
        || lower_name.ends_with(".shihab_new")
        || lower_name.ends_with(".tmp")
        || lower_name.ends_with(".part")
}

fn is_stale_exe_dir_subdir_name(lower_name: &str) -> bool {
    lower_name == "extension.old" || lower_name == "extension.shihab_new"
}

fn measure_tree_no_follow(path: &Path) -> (usize, usize, u64) {
    if path.as_os_str().is_empty() || has_reparse_point_in_path(path) {
        return (0, 0, 0);
    }
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return (0, 0, 0);
    };
    if meta.file_type().is_symlink() {
        return (0, 0, 0);
    }
    if meta.is_file() {
        return (1, 0, meta.len());
    }
    if !meta.is_dir() {
        return (0, 0, 0);
    }

    let mut files = 0usize;
    let mut dirs = 1usize;
    let mut bytes = 0u64;
    let Ok(entries) = std::fs::read_dir(path) else {
        return (files, dirs, bytes);
    };
    for entry in entries.flatten() {
        let child = entry.path();
        if has_reparse_point_in_path(&child) {
            continue;
        }
        let Ok(cmeta) = std::fs::symlink_metadata(&child) else {
            continue;
        };
        if cmeta.file_type().is_symlink() {
            continue;
        }
        if cmeta.is_file() {
            files = files.saturating_add(1);
            bytes = bytes.saturating_add(cmeta.len());
        } else if cmeta.is_dir() {
            let (cf, cd, cb) = measure_tree_no_follow(&child);
            files = files.saturating_add(cf);
            dirs = dirs.saturating_add(cd);
            bytes = bytes.saturating_add(cb);
        }
    }
    (files, dirs, bytes)
}

fn remove_file_with_brief_retry(path: &Path) -> Result<(), std::io::Error> {
    let mut last_err = None;
    for attempt in 0..OLD_ARTIFACT_DELETE_ATTEMPTS {
        match std::fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(err) => {
                if err.kind() == std::io::ErrorKind::NotFound {
                    return Ok(());
                }
                last_err = Some(err);
                if attempt + 1 < OLD_ARTIFACT_DELETE_ATTEMPTS {
                    std::thread::sleep(OLD_ARTIFACT_DELETE_RETRY_DELAY);
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("remove_file failed")))
}

/// Recursively deletes all stale `stage_*` subdirectories and loose files inside `<data_dir>\updates\`
/// without following reparse points, skipping locked active setup files cleanly, and removes
/// `<data_dir>\updates\` itself when empty so disk footprint reaches `0 B`.
pub fn purge_stale_update_staging(data_dir: &Path) -> UpdateCleanupReport {
    let mut report = UpdateCleanupReport::default();
    let updates_dir = data_dir.join("updates");
    if !updates_dir.exists() {
        return report;
    }
    if has_reparse_point_in_path(&updates_dir) {
        report.errors.push(format!(
            "refused reparse point in {}",
            updates_dir.display()
        ));
        return report;
    }
    let Ok(updates_meta) = std::fs::symlink_metadata(&updates_dir) else {
        return report;
    };
    if updates_meta.file_type().is_symlink() || !updates_meta.is_dir() {
        return report;
    }

    let entries = match std::fs::read_dir(&updates_dir) {
        Ok(rd) => rd,
        Err(err) => {
            report
                .errors
                .push(format!("failed reading {}: {err}", updates_dir.display()));
            return report;
        }
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if has_reparse_point_in_path(&path) {
            report
                .errors
                .push(format!("skipped reparse point {}", path.display()));
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            report
                .errors
                .push(format!("skipped symlink {}", path.display()));
            continue;
        }
        let lower_name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if meta.is_dir() && lower_name.starts_with("stage_") {
            let (before_files, before_dirs, before_bytes) = measure_tree_no_follow(&path);
            match safe_delete_dir_no_follow(&path) {
                Ok(()) => {
                    report.files_removed = report.files_removed.saturating_add(before_files);
                    report.dirs_removed = report.dirs_removed.saturating_add(before_dirs);
                    report.bytes_reclaimed = report.bytes_reclaimed.saturating_add(before_bytes);
                }
                Err(err) => {
                    let (after_files, after_dirs, after_bytes) = measure_tree_no_follow(&path);
                    report.files_removed = report
                        .files_removed
                        .saturating_add(before_files.saturating_sub(after_files));
                    report.dirs_removed = report
                        .dirs_removed
                        .saturating_add(before_dirs.saturating_sub(after_dirs));
                    report.bytes_reclaimed = report
                        .bytes_reclaimed
                        .saturating_add(before_bytes.saturating_sub(after_bytes));
                    report.errors.push(format!(
                        "skipped locked staging dir {}: {err}",
                        path.display()
                    ));
                }
            }
        } else if meta.is_file() {
            let size = meta.len();
            match std::fs::remove_file(&path) {
                Ok(()) => {
                    report.files_removed = report.files_removed.saturating_add(1);
                    report.bytes_reclaimed = report.bytes_reclaimed.saturating_add(size);
                }
                Err(err) => {
                    report.errors.push(format!(
                        "skipped locked update file {}: {err}",
                        path.display()
                    ));
                }
            }
        }
    }

    if !has_reparse_point_in_path(&updates_dir)
        && std::fs::read_dir(&updates_dir)
            .ok()
            .and_then(|mut rd| rd.next())
            .is_none()
        && std::fs::remove_dir(&updates_dir).is_ok()
    {
        report.dirs_removed = report.dirs_removed.saturating_add(1);
    }

    report
}

/// Cleans stale update artifacts from both `exe_path.parent()` (`*.old`, `*.exe.old`,
/// `*.shihab_new`, `*.tmp`, `*.part`, `extension.old/`, `extension.shihab_new/`) and
/// `<data_dir>\updates\` (`stage_*` directories and loose files), returning reclaimed counts/bytes.
pub fn tidy_old_update_artifacts(exe_path: &Path, data_dir: &Path) -> UpdateCleanupReport {
    let mut report = UpdateCleanupReport::default();

    if let Some(exe_dir) = exe_path.parent()
        && exe_dir.is_dir()
    {
        if has_reparse_point_in_path(exe_dir) {
            report
                .errors
                .push(format!("refused reparse point in {}", exe_dir.display()));
        } else if let Ok(entries) = std::fs::read_dir(exe_dir) {
            let current_exe_name_lower = exe_path
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase());

            for entry in entries.flatten() {
                let path = entry.path();
                if has_reparse_point_in_path(&path) {
                    continue;
                }
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.file_type().is_symlink() {
                    continue;
                }
                let lower_name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if current_exe_name_lower.as_deref() == Some(lower_name.as_str()) {
                    continue;
                }

                if meta.is_file() && is_stale_exe_dir_file_name(&lower_name) {
                    let size = meta.len();
                    match remove_file_with_brief_retry(&path) {
                        Ok(()) => {
                            report.files_removed = report.files_removed.saturating_add(1);
                            report.bytes_reclaimed = report.bytes_reclaimed.saturating_add(size);
                        }
                        Err(err) => {
                            report
                                .errors
                                .push(format!("failed removing {}: {err}", path.display()));
                        }
                    }
                } else if meta.is_dir() && is_stale_exe_dir_subdir_name(&lower_name) {
                    let (before_files, before_dirs, before_bytes) = measure_tree_no_follow(&path);
                    match safe_delete_dir_no_follow(&path) {
                        Ok(()) => {
                            report.files_removed =
                                report.files_removed.saturating_add(before_files);
                            report.dirs_removed = report.dirs_removed.saturating_add(before_dirs);
                            report.bytes_reclaimed =
                                report.bytes_reclaimed.saturating_add(before_bytes);
                        }
                        Err(err) => {
                            report
                                .errors
                                .push(format!("failed removing {}: {err}", path.display()));
                        }
                    }
                }
            }
        }
    }

    let staging_report = purge_stale_update_staging(data_dir);
    report.merge(staging_report);
    report
}

/// Computes the exact current byte footprint of leftover update staging files in `exe_path.parent()`
/// and `<data_dir>\updates\` (`0` when clean).
pub fn measure_update_staging_bytes(exe_path: &Path, data_dir: &Path) -> u64 {
    let mut total = 0u64;

    if let Some(exe_dir) = exe_path.parent()
        && exe_dir.is_dir()
        && !has_reparse_point_in_path(exe_dir)
        && let Ok(entries) = std::fs::read_dir(exe_dir)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            if has_reparse_point_in_path(&path) {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let lower_name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if meta.is_file() && is_stale_exe_dir_file_name(&lower_name) {
                total = total.saturating_add(meta.len());
            } else if meta.is_dir() && is_stale_exe_dir_subdir_name(&lower_name) {
                let (_, _, bytes) = measure_tree_no_follow(&path);
                total = total.saturating_add(bytes);
            }
        }
    }

    let updates_dir = data_dir.join("updates");
    if updates_dir.is_dir() && !has_reparse_point_in_path(&updates_dir) {
        let (_, _, bytes) = measure_tree_no_follow(&updates_dir);
        total = total.saturating_add(bytes);
    }

    total
}

/// Schedules a directory tree or file for deletion on next Windows reboot using Win32
/// `MoveFileExW(..., NULL, MOVEFILE_DELAY_UNTIL_REBOOT)` (Option A — zero `cmd.exe`/AV risk).
///
/// Schedules files first, then subdirectories bottom-up, then `path` itself; rejects reparse points.
/// Returns `true` only when every item in the tree was scheduled cleanly (requires elevation).
pub fn schedule_delete_tree_on_reboot(path: &Path) -> bool {
    if path.as_os_str().is_empty() || has_reparse_point_in_path(path) {
        return false;
    }
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return false;
    }

    if meta.is_file() {
        return schedule_delete_on_reboot(path).is_ok();
    }
    if !meta.is_dir() {
        return false;
    }

    let mut files: Vec<PathBuf> = Vec::new();
    let mut dirs_postorder: Vec<PathBuf> = Vec::new();
    if !collect_tree_bottom_up(path, &mut files, &mut dirs_postorder) {
        return false;
    }

    for file in files {
        if schedule_delete_on_reboot(&file).is_err() {
            return false;
        }
    }
    for dir in dirs_postorder {
        if schedule_delete_on_reboot(&dir).is_err() {
            return false;
        }
    }
    true
}

fn collect_tree_bottom_up(
    dir: &Path,
    files: &mut Vec<PathBuf>,
    dirs_postorder: &mut Vec<PathBuf>,
) -> bool {
    if has_reparse_point_in_path(dir) {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry_res in entries {
        let Ok(entry) = entry_res else {
            return false;
        };
        let child = entry.path();
        if has_reparse_point_in_path(&child) {
            return false;
        }
        let Ok(meta) = std::fs::symlink_metadata(&child) else {
            return false;
        };
        if meta.file_type().is_symlink() {
            return false;
        }
        if meta.is_dir() {
            if !collect_tree_bottom_up(&child, files, dirs_postorder) {
                return false;
            }
        } else if meta.is_file() {
            files.push(child);
        }
    }
    dirs_postorder.push(dir.to_path_buf());
    true
}

fn verify_zip_magic(path: &Path) -> MhsResult<()> {
    let mut f = File::open(path)?;
    let mut magic = [0u8; 4];
    let n = f.read(&mut magic)?;
    if n >= 4 && magic[0] == 0x50 && magic[1] == 0x4B && matches!(magic[2], 0x03 | 0x05 | 0x07) {
        return Ok(());
    }
    Err(MhsError::ArchiveUnsafe(format!(
        "extension archive is not a valid ZIP file: {}",
        path.display()
    )))
}

fn unwrap_single_extension_subdir_if_needed(exe_dir: &Path, ext_new: &Path) -> MhsResult<()> {
    if ext_new.join("manifest.json").is_file() {
        return Ok(());
    }
    let mut children = Vec::new();
    for entry in std::fs::read_dir(ext_new)? {
        children.push(entry?.path());
    }
    if children.len() != 1 {
        return Ok(());
    }
    let only_child = &children[0];
    if has_reparse_point_in_path(only_child) {
        return Err(MhsError::PathUnsafe(format!(
            "reparse point inside extracted extension directory: {}",
            only_child.display()
        )));
    }
    let meta = std::fs::symlink_metadata(only_child)?;
    if !meta.is_dir() || !only_child.join("manifest.json").is_file() {
        return Ok(());
    }

    let unwrap_tmp = resolve_path_strictly_under_root(
        exe_dir,
        &format!(
            "extension.shihab_unwrap_{}",
            generate_secure_random_hex_token(8)
        ),
    )?;
    if has_reparse_point_in_path(&unwrap_tmp) {
        return Err(MhsError::PathUnsafe(format!(
            "reparse point on unwrap path: {}",
            unwrap_tmp.display()
        )));
    }
    std::fs::rename(only_child, &unwrap_tmp)?;
    let _ = safe_delete_dir_no_follow(ext_new);
    if let Err(err) = std::fs::rename(&unwrap_tmp, ext_new) {
        let _ = safe_delete_dir_no_follow(&unwrap_tmp);
        return Err(MhsError::Io(err));
    }
    Ok(())
}

/// Atomically swaps a `SEC-10`-pinned verified portable executable into `current_exe`, optionally
/// swaps sibling `<exe_dir>\extension\` from `pinned.ext_zip_path()`, restores `mdm.exe.old` and
/// `extension.old` on any failure before commit, and immediately deletes `stage_dir` BEFORE
/// returning (`0 B` in `<data_dir>\updates\`).
pub fn apply_portable_in_place_swap(
    pinned: PinnedVerifiedInstaller,
    current_exe: &Path,
    stage_dir: &Path,
) -> MhsResult<PathBuf> {
    apply_portable_in_place_swap_impl(pinned, current_exe, stage_dir, false)
}

fn apply_portable_in_place_swap_impl(
    mut pinned: PinnedVerifiedInstaller,
    current_exe: &Path,
    stage_dir: &Path,
    fail_before_exe_commit_for_test: bool,
) -> MhsResult<PathBuf> {
    if pinned
        .path()
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.to_ascii_lowercase().contains("setup"))
    {
        return Err(MhsError::Internal(format!(
            "Security check refused portable swap: refusing to overwrite portable binary with Setup installer {}",
            pinned.path().display()
        )));
    }
    if current_exe.as_os_str().is_empty() || has_reparse_point_in_path(current_exe) {
        return Err(MhsError::PathUnsafe(format!(
            "Security check refused portable swap: unsafe or reparse current_exe {}",
            current_exe.display()
        )));
    }
    let exe_dir = current_exe.parent().ok_or_else(|| {
        MhsError::PathUnsafe("current executable has no parent directory".to_string())
    })?;
    if exe_dir.as_os_str().is_empty() || has_reparse_point_in_path(exe_dir) {
        return Err(MhsError::PathUnsafe(format!(
            "Security check refused portable swap: unsafe or reparse exe directory {}",
            exe_dir.display()
        )));
    }
    if !stage_dir.as_os_str().is_empty() && has_reparse_point_in_path(stage_dir) {
        return Err(MhsError::PathUnsafe(format!(
            "Security check refused portable swap: reparse point in stage_dir {}",
            stage_dir.display()
        )));
    }

    let cur_meta = std::fs::symlink_metadata(current_exe)?;
    if cur_meta.file_type().is_symlink() || !cur_meta.is_file() {
        return Err(MhsError::PathUnsafe(format!(
            "current executable is not a regular file: {}",
            current_exe.display()
        )));
    }

    let exe_name = current_exe
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| MhsError::PathUnsafe("invalid current executable filename".to_string()))?;

    let new_exe_path =
        resolve_path_strictly_under_root(exe_dir, &format!("{exe_name}.shihab_new"))?;
    let old_exe_path = resolve_path_strictly_under_root(exe_dir, &format!("{exe_name}.old"))?;

    if has_reparse_point_in_path(&new_exe_path) || has_reparse_point_in_path(&old_exe_path) {
        return Err(MhsError::PathUnsafe(
            "Security check refused portable swap: reparse point on swap target".to_string(),
        ));
    }

    if let Ok(stale_meta) = std::fs::symlink_metadata(&new_exe_path) {
        if stale_meta.file_type().is_symlink() || !stale_meta.is_file() {
            return Err(MhsError::PathUnsafe(format!(
                "refusing non-regular file at {}",
                new_exe_path.display()
            )));
        }
        std::fs::remove_file(&new_exe_path)?;
    }

    let mut new_exe_guard = TempFileCleanupGuard::new(&new_exe_path);
    {
        let mut dst = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&new_exe_path)
            .map_err(|err| {
                if err.kind() == std::io::ErrorKind::PermissionDenied {
                    MhsError::Io(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!(
                            "portable directory is not writable (read-only or elevated): {}",
                            exe_dir.display()
                        ),
                    ))
                } else {
                    MhsError::Io(err)
                }
            })?;

        pinned.pinned_file.seek(SeekFrom::Start(0))?;
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = pinned.pinned_file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n])?;
        }
        dst.flush()?;
        dst.sync_all()?;
    }

    // Pin <exe_dir>\<exe_name>.shihab_new and re-verify SHA-256 against pinned.expected_sha256().
    {
        let mut new_pinned = open_pinned_read_only_no_inherit(&new_exe_path)
            .map_err(|e| MhsError::Io(std::io::Error::other(e.to_string())))?;
        let actual_sha = compute_file_sha256_hex(&mut new_pinned)?;
        if !verify_hex_constant_time(&pinned.expected_sha256, &actual_sha) {
            drop(new_pinned);
            return Err(MhsError::ChecksumMismatch {
                algo: ChecksumAlgo::Sha256.display_name().to_string(),
                expected: pinned.expected_sha256.clone(),
                actual: actual_sha,
            });
        }
    }

    // Prepare optional extension swap BEFORE mutating running EXE so corrupt/unsafe ZIPs abort cleanly.
    let ext_dir = resolve_path_strictly_under_root(exe_dir, "extension")?;
    let ext_new = resolve_path_strictly_under_root(exe_dir, "extension.shihab_new")?;
    let ext_old = resolve_path_strictly_under_root(exe_dir, "extension.old")?;
    let mut ext_new_guard: Option<DirCleanupGuard> = None;

    if let Ok(ext_meta) = std::fs::symlink_metadata(&ext_dir) {
        if has_reparse_point_in_path(&ext_dir) || ext_meta.file_type().is_symlink() {
            return Err(MhsError::PathUnsafe(format!(
                "Security check refused portable swap: reparse point at {}",
                ext_dir.display()
            )));
        }
        if ext_meta.is_dir()
            && let Some(ext_zip) = pinned.ext_zip_path()
        {
            if has_reparse_point_in_path(ext_zip)
                || has_reparse_point_in_path(&ext_new)
                || has_reparse_point_in_path(&ext_old)
            {
                return Err(MhsError::PathUnsafe(
                    "Security check refused extension swap: reparse point detected".to_string(),
                ));
            }
            if let Some(expected_ext_sha) = pinned.expected_ext_sha256() {
                let mut ext_pinned = open_pinned_read_only_no_inherit(ext_zip)
                    .map_err(|e| MhsError::Io(std::io::Error::other(e.to_string())))?;
                let actual_ext_sha = compute_file_sha256_hex(&mut ext_pinned)?;
                if !verify_hex_constant_time(expected_ext_sha, &actual_ext_sha) {
                    return Err(MhsError::ChecksumMismatch {
                        algo: ChecksumAlgo::Sha256.display_name().to_string(),
                        expected: expected_ext_sha.to_string(),
                        actual: actual_ext_sha,
                    });
                }
            }
            verify_zip_magic(ext_zip)?;
            let _ = safe_delete_dir_no_follow(&ext_new);
            std::fs::create_dir_all(&ext_new)?;
            ext_new_guard = Some(DirCleanupGuard::new(ext_new.clone()));

            SafeArchiveExtractor::extract(ExtractRequest {
                archive_path: ext_zip.to_path_buf(),
                dest_dir: ext_new.clone(),
                subfolder_mode: SubfolderMode::Never,
                write_motw: false,
                max_decompressed_bytes: MAX_EXTENSION_ASSET_BYTES,
                ..ExtractRequest::default()
            })?;
            unwrap_single_extension_subdir_if_needed(exe_dir, &ext_new)?;
        }
    }

    // Commit Step 1: Rename running current_exe -> current_exe.old
    move_file_atomic(current_exe, &old_exe_path)
        .map_err(|e| MhsError::Io(std::io::Error::other(e.to_string())))?;

    // Commit Step 2: Move <exe>.shihab_new -> current_exe (restore .old on ANY failure)
    let exe_commit_res = if fail_before_exe_commit_for_test {
        Err(std::io::Error::other("simulated exe commit failure"))
    } else {
        move_file_atomic(&new_exe_path, current_exe)
            .map_err(|e| std::io::Error::other(e.to_string()))
    };
    if let Err(err) = exe_commit_res {
        let _ = move_file_atomic(&old_exe_path, current_exe);
        return Err(MhsError::Io(err));
    }
    new_exe_guard.disarm();

    // Commit Step 3: Swap extension -> extension.old -> extension.shihab_new (restore on error)
    if let Some(mut guard) = ext_new_guard {
        if ext_old.exists() {
            if has_reparse_point_in_path(&ext_old) {
                let _ = move_file_atomic(&old_exe_path, current_exe);
                return Err(MhsError::PathUnsafe(format!(
                    "reparse point at {}",
                    ext_old.display()
                )));
            }
            let _ = safe_delete_dir_no_follow(&ext_old);
        }

        if let Err(err) = std::fs::rename(&ext_dir, &ext_old) {
            let _ = move_file_atomic(&old_exe_path, current_exe);
            return Err(MhsError::Io(err));
        }

        if let Err(err) = std::fs::rename(&ext_new, &ext_dir) {
            let _ = std::fs::rename(&ext_old, &ext_dir);
            let _ = move_file_atomic(&old_exe_path, current_exe);
            return Err(MhsError::Io(err));
        }
        guard.disarm();

        // Immediately delete extension.old after successful swap.
        let _ = safe_delete_dir_no_follow(&ext_old);
    }

    // Drop staged file handle BEFORE deleting stage_dir so Windows allows immediate removal (0 B!).
    drop(pinned);

    if !stage_dir.as_os_str().is_empty() && !has_reparse_point_in_path(stage_dir) {
        let _ = safe_delete_dir_no_follow(stage_dir);
        if let Some(updates_parent) = stage_dir.parent()
            && updates_parent
                .file_name()
                .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case("updates"))
            && !has_reparse_point_in_path(updates_parent)
            && std::fs::read_dir(updates_parent)
                .ok()
                .and_then(|mut rd| rd.next())
                .is_none()
        {
            let _ = std::fs::remove_dir(updates_parent);
        }
    }

    Ok(current_exe.to_path_buf())
}

/// Loads `<data_dir>\version_history.json` (fail-soft to default on missing/malformed files).
pub fn load_version_history(data_dir: &Path) -> VersionHistoryFile {
    if data_dir.as_os_str().is_empty() || has_reparse_point_in_path(data_dir) {
        return VersionHistoryFile::default();
    }
    let Ok(path) = resolve_path_strictly_under_root(data_dir, VERSION_HISTORY_FILE_NAME) else {
        return VersionHistoryFile::default();
    };
    if has_reparse_point_in_path(&path) {
        return VersionHistoryFile::default();
    }
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return VersionHistoryFile::default();
    };
    if meta.file_type().is_symlink()
        || !meta.is_file()
        || meta.len() > MAX_VERSION_HISTORY_FILE_BYTES
    {
        return VersionHistoryFile::default();
    }
    let Ok(bytes) = std::fs::read(&path) else {
        return VersionHistoryFile::default();
    };
    let clean = strip_utf8_bom(&bytes);
    let mut parsed: VersionHistoryFile = match serde_json::from_slice(clean) {
        Ok(v) => v,
        Err(_) => return VersionHistoryFile::default(),
    };
    trim_version_history_entries(&mut parsed);
    parsed
}

/// Atomically persists `<data_dir>\version_history.json` with a restricted user ACL, capping
/// switch records to [`MAX_VERSION_HISTORY_ENTRIES`] (`< 2 KB`).
pub fn save_version_history(data_dir: &Path, state: &VersionHistoryFile) -> MhsResult<()> {
    if data_dir.as_os_str().is_empty() || has_reparse_point_in_path(data_dir) {
        return Err(MhsError::PathUnsafe(format!(
            "refusing unsafe data directory for version_history.json: {}",
            data_dir.display()
        )));
    }
    std::fs::create_dir_all(data_dir)?;
    if has_reparse_point_in_path(data_dir) {
        return Err(MhsError::PathUnsafe(format!(
            "reparse point detected in {}",
            data_dir.display()
        )));
    }

    let target_path = resolve_path_strictly_under_root(data_dir, VERSION_HISTORY_FILE_NAME)?;
    if has_reparse_point_in_path(&target_path) {
        return Err(MhsError::PathUnsafe(format!(
            "reparse point detected at {}",
            target_path.display()
        )));
    }

    let mut normalized = state.clone();
    trim_version_history_entries(&mut normalized);
    let payload = serde_json::to_vec(&normalized)?;

    let tmp_name = format!(
        "{VERSION_HISTORY_FILE_NAME}.{}.tmp",
        generate_secure_random_hex_token(8)
    );
    let tmp_path = resolve_path_strictly_under_root(data_dir, &tmp_name)?;
    let mut tmp_guard = TempFileCleanupGuard::new(&tmp_path);

    {
        let mut file = create_restricted_file(&tmp_path)
            .map_err(|e| MhsError::Io(std::io::Error::other(e.to_string())))?;
        file.write_all(&payload)?;
        file.flush()?;
        file.sync_all()?;
    }

    move_file_atomic(&tmp_path, &target_path)
        .map_err(|e| MhsError::Io(std::io::Error::other(e.to_string())))?;
    tmp_guard.disarm();
    let _ = apply_restricted_file_acl(&target_path);
    Ok(())
}

fn trim_version_history_entries(state: &mut VersionHistoryFile) {
    if state.entries.len() > MAX_VERSION_HISTORY_ENTRIES {
        let excess = state.entries.len() - MAX_VERSION_HISTORY_ENTRIES;
        state.entries.drain(0..excess);
    }
}

fn max_non_empty_semver(candidates: &[&str]) -> String {
    let mut best = String::new();
    for raw in candidates {
        let norm = normalize_version_string(raw);
        if norm == "0.0.0" {
            continue;
        }
        if best.is_empty() || is_newer_version(&norm, &best) {
            best = norm;
        }
    }
    best
}

/// Appends a version transition to `<data_dir>\version_history.json` and updates rollback-mode
/// notification state:
/// - On [`VersionSwitchDirection::Rollback`]: sets `rolled_back_mode = true`, sets
///   `rollback_baseline_version = max(from_ver, latest_known_ver, existing_baseline)`, and clears
///   `rollback_notified_version` so any brand-new GitHub release above baseline notifies once.
/// - On [`VersionSwitchDirection::Upgrade`]: clears `rolled_back_mode = false` (and baseline
///   tracking) when `to_ver` reaches `>= latest_known_ver` or `>= rollback_baseline_version`.
pub fn record_version_switch(
    data_dir: &Path,
    from_ver: &str,
    to_ver: &str,
    direction: VersionSwitchDirection,
    latest_known_ver: Option<&str>,
) -> MhsResult<VersionHistoryFile> {
    let mut state = load_version_history(data_dir);
    let from_norm = normalize_version_string(from_ver);
    let to_norm = normalize_version_string(to_ver);
    let latest_norm = latest_known_ver
        .map(normalize_version_string)
        .filter(|v| v != "0.0.0");

    state.entries.push(VersionSwitchRecord {
        from_version: from_norm.clone(),
        to_version: to_norm.clone(),
        direction,
        switched_at_utc: Utc::now().to_rfc3339(),
    });
    trim_version_history_entries(&mut state);

    match direction {
        VersionSwitchDirection::Rollback => {
            let existing_baseline = if state.rolled_back_mode {
                state.rollback_baseline_version.as_str()
            } else {
                ""
            };
            let latest_str = latest_norm.as_deref().unwrap_or("");
            state.rolled_back_mode = true;
            state.rollback_baseline_version =
                max_non_empty_semver(&[&from_norm, latest_str, existing_baseline]);
            state.rollback_notified_version.clear();
        }
        VersionSwitchDirection::Upgrade => {
            let reached_latest = latest_norm
                .as_deref()
                .is_some_and(|lat| compare_semver(&to_norm, lat) != std::cmp::Ordering::Less);
            let reached_baseline = !state.rollback_baseline_version.trim().is_empty()
                && compare_semver(&to_norm, &state.rollback_baseline_version)
                    != std::cmp::Ordering::Less;
            if reached_latest || reached_baseline {
                state.rolled_back_mode = false;
                state.rollback_baseline_version.clear();
                state.rollback_notified_version.clear();
            }
        }
        VersionSwitchDirection::Reinstall => {}
    }

    save_version_history(data_dir, &state)?;
    Ok(state)
}

/// Returns the most recent previous version in `state.entries` that differs from `current_ver`.
pub fn previous_switch_version(state: &VersionHistoryFile, current_ver: &str) -> Option<String> {
    let cur_norm = normalize_version_string(current_ver);
    for entry in state.entries.iter().rev() {
        let from_norm = normalize_version_string(&entry.from_version);
        if from_norm == "0.0.0" {
            continue;
        }
        if compare_semver(&from_norm, &cur_norm) != std::cmp::Ordering::Equal {
            return Some(from_norm);
        }
    }
    None
}

/// Pure notification-policy evaluator governing automatic and manual update checks:
/// - **Manual check (`is_manual_check == true`)**: ALWAYS returns [`UpdateNotificationDecision::Notify`]
///   when `remote_ver > current_ver`; if `current_ver >= remote_ver`, clears `rolled_back_mode = false`
///   and returns [`UpdateNotificationDecision::Suppress`].
/// - **Automatic check (`is_manual_check == false`)**:
///   - If `current_ver >= remote_ver`: clears `rolled_back_mode = false`, returns `Suppress`.
///   - **Rolled-back user (`state.rolled_back_mode == true`)**:
///     - If `remote_ver <= rollback_baseline_version`: returns `Suppress`.
///     - If `remote_ver > rollback_baseline_version`: notifies **EXACTLY ONE TIME** per new GitHub
///       release (`rollback_notified_version` empty or `remote_ver > rollback_notified_version`),
///       recording `rollback_notified_version`, `last_update_notification_utc`, and `last_notified_version`.
///   - **Latest-track user (`state.rolled_back_mode == false`)**:
///     - Enforces the 4-day gap ([`LATEST_USER_NOTIFICATION_GAP_SECS`]): notifies only when
///       `last_update_notification_utc` is empty/unparseable or
///       `(now_utc - last_notified) >= Duration::seconds(LATEST_USER_NOTIFICATION_GAP_SECS)`,
///       recording `last_update_notification_utc` and `last_notified_version`.
pub fn evaluate_auto_update_notification(
    state: &mut VersionHistoryFile,
    current_ver: &str,
    remote_ver: &str,
    now_utc: DateTime<Utc>,
    is_manual_check: bool,
) -> UpdateNotificationDecision {
    let cur_norm = normalize_version_string(current_ver);
    let rem_norm = normalize_version_string(remote_ver);
    if rem_norm == "0.0.0" {
        return UpdateNotificationDecision::Suppress;
    }

    if !is_newer_version(&rem_norm, &cur_norm) {
        state.rolled_back_mode = false;
        state.rollback_baseline_version.clear();
        state.rollback_notified_version.clear();
        return UpdateNotificationDecision::Suppress;
    }

    if is_manual_check {
        return UpdateNotificationDecision::Notify;
    }

    if state.rolled_back_mode {
        let baseline = normalize_version_string(&state.rollback_baseline_version);
        if baseline != "0.0.0" && !is_newer_version(&rem_norm, &baseline) {
            return UpdateNotificationDecision::Suppress;
        }
        let already_notified = normalize_version_string(&state.rollback_notified_version);
        if already_notified != "0.0.0" && !is_newer_version(&rem_norm, &already_notified) {
            return UpdateNotificationDecision::Suppress;
        }
        state.rollback_notified_version = rem_norm.clone();
        state.last_update_notification_utc = now_utc.to_rfc3339();
        state.last_notified_version = rem_norm;
        return UpdateNotificationDecision::Notify;
    }

    let gap = ChronoDuration::seconds(LATEST_USER_NOTIFICATION_GAP_SECS);
    let last_parsed = DateTime::parse_from_rfc3339(state.last_update_notification_utc.trim())
        .ok()
        .map(|dt| dt.with_timezone(&Utc));

    let should_notify = match last_parsed {
        None => true,
        Some(last_dt) => now_utc.signed_duration_since(last_dt) >= gap,
    };

    if should_notify {
        state.last_update_notification_utc = now_utc.to_rfc3339();
        state.last_notified_version = rem_norm;
        UpdateNotificationDecision::Notify
    } else {
        UpdateNotificationDecision::Suppress
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_util::encode_lower_hex;
    use sha2::{Digest as _, Sha256};

    #[test]
    fn portable_swap_restores_original_exe_when_commit_step_fails() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let exe_dir = tmp.path().join("portable");
        let stage_dir = tmp.path().join("appdata").join("updates").join("stage_abc");
        std::fs::create_dir_all(&exe_dir).unwrap();
        std::fs::create_dir_all(&stage_dir).unwrap();

        let original_bytes = b"MZ_ORIGINAL_V2_2_0_EXECUTABLE".to_vec();
        let new_bytes = b"MZ_TARGET_V2_0_1_EXECUTABLE".to_vec();
        let current_exe = exe_dir.join("mdm.exe");
        let staged_exe = stage_dir.join("MHS-Download-Manager-Portable-2.0.1-x64.exe");
        std::fs::write(&current_exe, &original_bytes).unwrap();
        std::fs::write(&staged_exe, &new_bytes).unwrap();

        let expected_sha = encode_lower_hex(&Sha256::digest(&new_bytes));
        let pinned_file = open_pinned_read_only_no_inherit(&staged_exe).unwrap();
        let pinned = PinnedVerifiedInstaller {
            path: staged_exe,
            expected_sha256: expected_sha,
            pinned_file,
            ext_zip_path: None,
            expected_ext_sha256: None,
        };

        let err = apply_portable_in_place_swap_impl(pinned, &current_exe, &stage_dir, true)
            .expect_err("simulated commit failure should error");
        assert!(err.to_string().contains("simulated exe commit failure"));
        assert_eq!(
            std::fs::read(&current_exe).unwrap(),
            original_bytes,
            "mdm.exe.old must be restored cleanly to mdm.exe on commit failure"
        );
        assert!(
            !exe_dir.join("mdm.exe.shihab_new").exists(),
            "temporary .shihab_new must be cleaned up on failure"
        );
        assert!(
            !exe_dir.join("mdm.exe.old").exists(),
            "mdm.exe.old must be moved back to mdm.exe"
        );
    }

    #[test]
    fn portable_swap_refuses_setup_installer_binary() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let exe_dir = tmp.path().join("portable");
        let stage_dir = tmp.path().join("appdata").join("updates").join("stage_def");
        std::fs::create_dir_all(&exe_dir).unwrap();
        std::fs::create_dir_all(&stage_dir).unwrap();

        let original_bytes = b"MZ_ORIGINAL_PORTABLE_MDM".to_vec();
        let setup_bytes = b"MZ_SETUP_INSTALLER_PAYLOAD".to_vec();
        let current_exe = exe_dir.join("mdm.exe");
        let staged_setup = stage_dir.join("MHS-Download-Manager-Setup-2.0.5-x64.exe");
        std::fs::write(&current_exe, &original_bytes).unwrap();
        std::fs::write(&staged_setup, &setup_bytes).unwrap();

        let expected_sha = encode_lower_hex(&Sha256::digest(&setup_bytes));
        let pinned_file = open_pinned_read_only_no_inherit(&staged_setup).unwrap();
        let pinned = PinnedVerifiedInstaller {
            path: staged_setup,
            expected_sha256: expected_sha,
            pinned_file,
            ext_zip_path: None,
            expected_ext_sha256: None,
        };

        let err = apply_portable_in_place_swap(pinned, &current_exe, &stage_dir)
            .expect_err("portable swap MUST refuse a Setup installer binary");
        assert!(err.to_string().contains("Setup installer"));
        assert_eq!(std::fs::read(&current_exe).unwrap(), original_bytes);
    }
}
