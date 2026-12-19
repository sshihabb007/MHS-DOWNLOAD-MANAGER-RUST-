use std::fs::File;
use std::os::windows::io::AsRawHandle as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use chrono::Utc;
use mhs_core::checksum::{ChecksumAlgo, verify_hex_constant_time};
use mhs_core::error::{MhsError, MhsResult};
use mhs_core::models::AppConfig;
use mhs_core::path_safety::{resolve_path_strictly_under_root, sanitize_file_name};
use mhs_core::ssrf::{
    is_disallowed_hostname, is_official_mhs_release_https_url, validate_external_uri,
};
use mhs_net::{HttpRequestSpec, MhsHttpClient, NetworkPolicyManager};
use mhs_storage::generate_secure_random_hex_token;
use mhs_win32::{
    Win32Result, apply_restricted_file_acl, has_reparse_point_in_path, is_handle_inheritable,
    move_file_atomic, open_pinned_read_only_no_inherit,
};
use regex::Regex;
use reqwest::Method;
use reqwest::header::{ACCEPT, HeaderValue, LOCATION, USER_AGENT};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::http_util::{
    ParsedSha256Sums, compute_file_sha256_hex, is_valid_sha256_hex, parse_sha256_sums_text,
    read_bounded_bytes, stream_response_to_verified_temp,
};

pub const DEFAULT_REPO_SLUG: &str = "sshihabb007/MHS-DOWNLOAD-MANAGER";
const MAX_REDIRECTS: usize = 5;
const MAX_JSON_API_BYTES: usize = 5 * 1024 * 1024;
const MAX_SHASUMS_BYTES: usize = 256 * 1024;
const MAX_RELEASE_ASSET_BYTES: u64 = 256 * 1024 * 1024;
const MAX_EXTENSION_ASSET_BYTES: u64 = 64 * 1024 * 1024;

/// Installation layout affecting release asset selection (`Portable` vs `InstalledSetup`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InstallMode {
    #[default]
    Portable,
    InstalledSetup,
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

/// Fail-closed auto-updater enforcing trusted HTTPS GitHub origins, anti-downgrade semver guards,
/// `SHA256SUMS.txt` verification, and `SEC-10` pinned-handle TOCTOU locking.
pub struct AutoUpdater {
    http: MhsHttpClient,
    test_manifest_url: Option<String>,
    trusted_test_origin: Option<Url>,
    current_version_override: Option<String>,
}

impl AutoUpdater {
    /// Creates a production [`AutoUpdater`] enforcing strict official GitHub HTTPS origins.
    pub fn new(policy: Arc<NetworkPolicyManager>) -> Self {
        Self {
            http: MhsHttpClient::new(policy),
            test_manifest_url: None,
            trusted_test_origin: None,
            current_version_override: None,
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
        }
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

    /// Strict production HTTPS origin & repo allowlist (`api.github.com/repos/sshihabb007/MHS-DOWNLOAD-MANAGER/...`,
    /// `github.com/sshihabb007/MHS-DOWNLOAD-MANAGER/...`, `objects.githubusercontent.com`, `release-assets.githubusercontent.com`).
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

    /// Queries GitHub Releases API (falling back to HTML `/releases/latest` + `SHA256SUMS.txt` on
    /// `403`/`429` or API unavailability), applying semver comparison and trusted-origin filtering.
    pub async fn check_for_updates(
        &self,
        cfg: &AppConfig,
        opts: ReleaseCheckOptions,
    ) -> MhsResult<UpdateCheckResult> {
        let current_ver = self.current_version();
        let install_mode = detect_current_install_mode();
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
            let parsed_sums = parse_sha256_sums_text(&sums_text);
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
                for (name, hex) in parsed_sums.entries {
                    assets.push(GitHubReleaseAsset {
                        name: name.clone(),
                        size: 0,
                        browser_download_url: format!(
                            "{web_origin}/{slug}/releases/download/{tag}/{name}"
                        ),
                        content_type: String::new(),
                        digest: format!("sha256:{hex}"),
                    });
                }
            }
        }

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

        self.select_matching_assets(rel, res);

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

    fn select_matching_assets(&self, release: &RawGitHubRelease, result: &mut UpdateCheckResult) {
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

        result.sha256_sums_asset = sums_asset;
        result.extension_zip_asset = ext_zip_asset;
        result.primary_asset = match result.install_mode {
            InstallMode::InstalledSetup => setup_asset,
            InstallMode::Portable => portable_asset.or(setup_asset),
        };
    }

    /// Downloads the update EXE + `SHA256SUMS.txt` into `<data_dir>\updates\stage_<uuid>`, verifies
    /// SHA-256 in constant time, applies restricted user ACL, pins the file with a non-inheritable
    /// `FILE_SHARE_READ`-only handle (`SEC-10`), and re-verifies the hash over the pinned handle.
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
    /// progress callbacks, verifies SHA-256 in constant time, applies restricted user ACL, and
    /// pins the installer under a non-inheritable `FILE_SHARE_READ` lock (`SEC-10`).
    pub async fn download_and_verify_with_progress(
        &self,
        check_res: &UpdateCheckResult,
        _cfg: &AppConfig,
        data_dir: &Path,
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

        // Strict anti-downgrade guard: reject remote <= current!
        let current_ver = self.current_version();
        let candidate_ver = if check_res.latest_version.trim().is_empty() {
            &check_res.tag_name
        } else {
            &check_res.latest_version
        };
        if !is_newer_version(candidate_ver, &current_ver) {
            return Err(MhsError::Internal(format!(
                "Security check refused update: remote version ({candidate_ver}) is not newer than current ({current_ver})"
            )));
        }

        let updates_dir = data_dir.join("updates");
        if has_reparse_point_in_path(&updates_dir) {
            return Err(MhsError::PathUnsafe(format!(
                "Security check refused update: reparse point in {}",
                updates_dir.display()
            )));
        }
        std::fs::create_dir_all(&updates_dir)?;
        let stage_dir = resolve_path_strictly_under_root(
            &updates_dir,
            &format!("stage_{}", generate_secure_random_hex_token(16)),
        )?;
        std::fs::create_dir_all(&stage_dir)?;

        // Fetch SHA256SUMS.txt when present.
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
        let actual_pinned_sha = compute_file_sha256_hex(&mut pinned_file)?;
        if !verify_hex_constant_time(&expected_primary_sha, &actual_pinned_sha) {
            return Err(MhsError::ChecksumMismatch {
                algo: ChecksumAlgo::Sha256.display_name().to_string(),
                expected: expected_primary_sha,
                actual: actual_pinned_sha,
            });
        }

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
            "MHS-Download-Manager/{} (+https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER)",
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

/// Normalizes a release tag or version string (`v2.1.0+build` -> `2.1.0`).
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

fn detect_current_install_mode() -> InstallMode {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
        && dir.join("Uninstall.exe").is_file()
    {
        return InstallMode::InstalledSetup;
    }
    InstallMode::Portable
}

fn resolve_repo_slug(cfg: &AppConfig) -> String {
    #[cfg(debug_assertions)]
    {
        let trimmed = cfg.update_repo_slug.trim().trim_matches('/');
        if !trimmed.is_empty() {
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

fn select_release_from_json_bytes(
    clean_bytes: &[u8],
    include_prereleases: bool,
) -> MhsResult<Option<RawGitHubRelease>> {
    let trimmed = std::str::from_utf8(clean_bytes)
        .map_err(|e| MhsError::Internal(format!("invalid UTF-8 in release metadata: {e}")))?
        .trim_start();

    if trimmed.starts_with('[') {
        let list: Vec<RawGitHubRelease> = serde_json::from_str(trimmed)?;
        let mut chosen: Option<RawGitHubRelease> = None;
        for cand in list {
            if cand.draft || cand.tag_name.trim().is_empty() {
                continue;
            }
            if !include_prereleases && cand.prerelease {
                continue;
            }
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
    } else {
        let single: RawGitHubRelease = serde_json::from_str(trimmed)?;
        if single.draft
            || single.tag_name.trim().is_empty()
            || (!include_prereleases && single.prerelease)
        {
            Ok(None)
        } else {
            Ok(Some(single))
        }
    }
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

pub fn tidy_old_update_artifacts(exe_path: &Path, data_dir: &Path) -> usize {
    let mut removed = 0usize;
    let mut dirs = Vec::new();
    if let Some(parent) = exe_path.parent() {
        dirs.push(parent.to_path_buf());
    }
    dirs.push(data_dir.join("updates"));

    for dir in dirs {
        if !dir.is_dir() || has_reparse_point_in_path(&dir) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if has_reparse_point_in_path(&path) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            let is_stale_update_file = name.ends_with(".old")
                || name.contains(".exe.old")
                || (dir.ends_with("updates")
                    && (name.ends_with(".tmp") || name.ends_with(".part")));
            if is_stale_update_file
                && let Ok(meta) = std::fs::symlink_metadata(&path)
                && meta.is_file()
                && !meta.file_type().is_symlink()
                && std::fs::remove_file(&path).is_ok()
            {
                removed += 1;
            }
        }
    }
    removed
}
