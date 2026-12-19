use std::fs::OpenOptions;
use std::io::{Read, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use chrono::Utc;
use mhs_core::error::{MhsError, MhsResult};
use mhs_core::format::format_bytes;
use mhs_core::models::{AppConfig, DownloadItem};
use mhs_core::path_safety::{resolve_path_strictly_under_root, sanitize_file_name};
use mhs_core::ssrf::{is_disallowed_hostname, is_official_github_https_url, validate_external_uri};
use mhs_muxer::{ExtractRequest, SafeArchiveExtractor, SubfolderMode};
use mhs_net::{
    HttpRequestSpec, MhsHttpClient, NetworkPolicyManager, SubprocessLoopbackProxy,
    extract_filename_from_url,
};
use mhs_storage::generate_secure_random_hex_token;
use mhs_win32::{
    ScopedJobObject, apply_restricted_file_acl, create_restricted_file, has_reparse_point_in_path,
    move_file_atomic, safe_delete_dir_no_follow,
};
use regex::Regex;
use reqwest::Method;
use reqwest::header::{ACCEPT, HeaderValue, LOCATION};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt as _;
use tokio_util::sync::CancellationToken;
use url::Url;
use zeroize::Zeroizing;

use crate::http_util::{
    is_valid_sha256_hex, parse_sha256_sums_text, read_bounded_bytes,
    stream_response_to_verified_temp, strip_control_chars,
};

pub const YTDLP_DOWNLOAD_URL: &str =
    "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe";
pub const YTDLP_SHA256SUMS_URL: &str =
    "https://github.com/yt-dlp/yt-dlp/releases/latest/download/SHA2-256SUMS";
pub const GALLERY_DL_DOWNLOAD_URL: &str =
    "https://github.com/mikf/gallery-dl/releases/latest/download/gallery-dl.exe";
pub const GALLERY_DL_RELEASE_API_URL: &str =
    "https://api.github.com/repos/mikf/gallery-dl/releases/latest";
pub const FFMPEG_DOWNLOAD_URL: &str = "https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-gpl.zip";
pub const FFMPEG_CHECKSUMS_URL: &str =
    "https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/checksums.sha256";
pub const DENO_DOWNLOAD_URL: &str =
    "https://github.com/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip";
pub const DENO_SHA256_URL: &str = "https://github.com/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip.sha256sum";
pub const DENO_RELEASE_API_URL: &str = "https://api.github.com/repos/denoland/deno/releases/latest";
pub const COMPATIBLE_FORMAT_SELECTOR: &str = "bv*[vcodec^=avc]+ba[acodec^=mp4a]/b[ext=mp4]/b";

const MAX_TEXT_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_HELPER_BINARY_BYTES: u64 = 512 * 1024 * 1024;
pub const MAX_STDOUT_BUFFER_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_STDOUT_LINE_BYTES: usize = 65_536;
const MAX_JSON_STDOUT_LINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_STDERR_BUFFER_BYTES: usize = 2 * 1024 * 1024;
const STDOUT_READ_CHUNK_BYTES: usize = 8192;
const LIVE_STOP_GRACE_WAIT: Duration = Duration::from_secs(3);

/// Supported managed external media tools installed under `<baseDataDir>\tools\`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HelperTool {
    YtDlp,
    Ffmpeg,
    Deno,
    GalleryDl,
}

impl HelperTool {
    /// Canonical tool key string matching CLI flags (`ytdlp`, `ffmpeg`, `deno`, `gallery-dl`).
    pub fn key(self) -> &'static str {
        match self {
            Self::YtDlp => "ytdlp",
            Self::Ffmpeg => "ffmpeg",
            Self::Deno => "deno",
            Self::GalleryDl => "gallery-dl",
        }
    }

    /// Parses a user/CLI helper tool name (`yt-dlp`, `ytdlp`, `ffmpeg`, `deno`, `gallery-dl`, `gallerydl`).
    pub fn from_name(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "yt-dlp" | "ytdlp" => Some(Self::YtDlp),
            "ffmpeg" => Some(Self::Ffmpeg),
            "deno" => Some(Self::Deno),
            "gallery-dl" | "gallerydl" => Some(Self::GalleryDl),
            _ => None,
        }
    }

    /// Primary Windows binary name under `tools\`.
    pub fn exe_name(self) -> &'static str {
        match self {
            Self::YtDlp => "yt-dlp.exe",
            Self::Ffmpeg => "ffmpeg.exe",
            Self::Deno => "deno.exe",
            Self::GalleryDl => "gallery-dl.exe",
        }
    }
}

/// Configurable release URLs and SHA-256 sidecar sources for helper installation (defaults to official GitHub releases).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperToolSources {
    pub ytdlp_url: String,
    pub ytdlp_sums_url: String,
    pub gallery_dl_url: String,
    pub gallery_dl_api_url: String,
    pub ffmpeg_url: String,
    pub ffmpeg_sums_url: String,
    pub deno_url: String,
    pub deno_sha_url: String,
    pub deno_api_url: String,
}

impl Default for HelperToolSources {
    fn default() -> Self {
        Self {
            ytdlp_url: YTDLP_DOWNLOAD_URL.to_string(),
            ytdlp_sums_url: YTDLP_SHA256SUMS_URL.to_string(),
            gallery_dl_url: GALLERY_DL_DOWNLOAD_URL.to_string(),
            gallery_dl_api_url: GALLERY_DL_RELEASE_API_URL.to_string(),
            ffmpeg_url: FFMPEG_DOWNLOAD_URL.to_string(),
            ffmpeg_sums_url: FFMPEG_CHECKSUMS_URL.to_string(),
            deno_url: DENO_DOWNLOAD_URL.to_string(),
            deno_sha_url: DENO_SHA256_URL.to_string(),
            deno_api_url: DENO_RELEASE_API_URL.to_string(),
        }
    }
}

/// RAII cookie/header config file (`create_restricted_file`) written for `yt-dlp --config-locations`
/// and securely overwritten with zeros + `sync_all()` before removal on drop.
pub struct TempSecretFile {
    path: PathBuf,
    byte_len: usize,
}

impl TempSecretFile {
    /// Creates an ACL-restricted temporary `yt-dlp` header config carrying HTTP `Cookie` without
    /// exposing cookie values on the process command line (`argv`).
    pub fn create_ytdlp_cookie_config(
        tools_dir: &Path,
        raw_cookies: &str,
    ) -> MhsResult<Option<Self>> {
        let clean_cookie = strip_control_chars(raw_cookies);
        if clean_cookie.trim().is_empty() {
            return Ok(None);
        }
        if has_reparse_point_in_path(tools_dir) {
            return Err(MhsError::PathUnsafe(format!(
                "refusing reparse point in tools directory: {}",
                tools_dir.display()
            )));
        }
        std::fs::create_dir_all(tools_dir)?;

        let escaped = clean_cookie.replace('\\', "\\\\").replace('"', "\\\"");
        let content = format!("--add-header \"Cookie:{escaped}\"\n");
        let leaf = format!(".ytdlp_hdr_{}.conf", generate_secure_random_hex_token(16));
        let path = resolve_path_strictly_under_root(tools_dir, &leaf)?;

        let mut file = create_restricted_file(&path)
            .map_err(|e| MhsError::Io(std::io::Error::other(e.to_string())))?;
        if let Err(err) = file
            .write_all(content.as_bytes())
            .and_then(|()| file.sync_all())
        {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(MhsError::Io(err));
        }

        Ok(Some(Self {
            path,
            byte_len: content.len(),
        }))
    }

    /// Returns the filesystem path of the restricted temporary config file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Overwrites every byte on disk with `0x00` and calls `sync_all()` (also called on [`Drop`]).
    pub fn zero_wipe_in_place_for_test(&self) -> MhsResult<usize> {
        use std::io::{Seek as _, SeekFrom};
        let mut file = OpenOptions::new().read(true).write(true).open(&self.path)?;
        let actual_len = usize::try_from(file.metadata()?.len()).unwrap_or(self.byte_len);
        let target_len = actual_len.max(self.byte_len);
        file.seek(SeekFrom::Start(0))?;
        let chunk = [0u8; 4096];
        let mut remaining = target_len;
        while remaining > 0 {
            let step = remaining.min(chunk.len());
            file.write_all(&chunk[..step])?;
            remaining -= step;
        }
        file.sync_all()?;
        Ok(target_len)
    }
}

impl Drop for TempSecretFile {
    fn drop(&mut self) {
        let _ = self.zero_wipe_in_place_for_test();
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Optional progress/live-telemetry callback during managed `yt-dlp`/`gallery-dl` execution.
#[derive(Debug, Clone, Default)]
pub struct HelperDownloadUpdate {
    pub total_bytes: Option<i64>,
    pub downloaded_bytes: Option<i64>,
    pub speed_bps: Option<f64>,
    pub is_live: bool,
    pub status_text: String,
}

/// Callback invoked for each captured line of managed subprocess `stdout`.
pub type StdoutLineCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// Callback invoked when managed helpers emit progress or live status updates.
pub type HelperUpdateCallback = Arc<dyn Fn(HelperDownloadUpdate) + Send + Sync>;

/// Result returned when executing a managed `yt-dlp` download job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YtDlpExecutionResult {
    pub final_file_path: PathBuf,
    pub file_name: String,
    pub total_bytes: i64,
}

/// Result returned when executing a `gallery-dl` (or built-in HTML fallback) gallery job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GalleryExecutionResult {
    pub target_folder: PathBuf,
    pub files_saved: usize,
    pub total_bytes: i64,
}

struct StagingDirGuard {
    path: PathBuf,
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        if !self.path.as_os_str().is_empty() {
            let _ = safe_delete_dir_no_follow(&self.path);
        }
    }
}

struct ActiveProxyGuard(Option<SubprocessLoopbackProxy>);

impl Drop for ActiveProxyGuard {
    fn drop(&mut self) {
        if let Some(proxy) = self.0.take() {
            proxy.stop();
        }
    }
}

/// Coordinates fail-closed SHA-256 installation of `yt-dlp`, `ffmpeg`, `deno`, and `gallery-dl`,
/// plus Win32 Job-Object + `SubprocessLoopbackProxy` execution and graceful live stream saving.
pub struct MediaHelpersManager {
    base_data_dir: PathBuf,
    policy: Arc<NetworkPolicyManager>,
    http: MhsHttpClient,
    sources: HelperToolSources,
    require_https_sources: bool,
}

impl MediaHelpersManager {
    /// Creates a production [`MediaHelpersManager`] rooted at `base_data_dir` enforcing HTTPS sources.
    pub fn new(base_data_dir: impl Into<PathBuf>, policy: Arc<NetworkPolicyManager>) -> Self {
        Self {
            base_data_dir: base_data_dir.into(),
            http: MhsHttpClient::new(policy.clone()),
            policy,
            sources: HelperToolSources::default(),
            require_https_sources: true,
        }
    }

    /// Creates a [`MediaHelpersManager`] with custom download URLs (for deterministic mock tests).
    pub fn with_sources(
        base_data_dir: impl Into<PathBuf>,
        policy: Arc<NetworkPolicyManager>,
        sources: HelperToolSources,
    ) -> Self {
        Self {
            base_data_dir: base_data_dir.into(),
            http: MhsHttpClient::new(policy.clone()),
            policy,
            sources,
            require_https_sources: false,
        }
    }

    /// Ensures and returns `<baseDataDir>\tools` after verifying no NTFS reparse point exists.
    pub fn tools_dir(&self) -> MhsResult<PathBuf> {
        let dir = self.base_data_dir.join("tools");
        if has_reparse_point_in_path(&dir) {
            return Err(MhsError::PathUnsafe(format!(
                "refusing reparse point in tools directory: {}",
                dir.display()
            )));
        }
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    /// Resolves `tool` under `<baseDataDir>\tools\<exe>` first, then safe `PATH` directories.
    pub fn tool_executable_path(&self, tool_name: &str) -> PathBuf {
        let tools_dir = self.base_data_dir.join("tools");
        let safe_base = sanitize_file_name(tool_name);
        let exe_name = if safe_base.to_ascii_lowercase().ends_with(".exe") {
            safe_base
        } else {
            format!("{safe_base}.exe")
        };

        let local = resolve_path_strictly_under_root(&tools_dir, &exe_name)
            .unwrap_or_else(|_| tools_dir.join("tool.exe"));
        if local.is_file() {
            return local;
        }

        if let Some(path_env) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_env) {
                let s = dir.to_string_lossy();
                if !dir.is_absolute() || s.starts_with(r"\\") {
                    continue;
                }
                if let Ok(cand) = resolve_path_strictly_under_root(&dir, &exe_name)
                    && cand.is_file()
                {
                    return cand;
                }
            }
        }

        local
    }

    /// Detects installed JS runtime spec (`deno:...`, `node:...`, or `quickjs:...`) for `yt-dlp`.
    pub fn detect_js_runtime_spec(&self) -> Option<String> {
        for (tool, prefix) in [("deno", "deno"), ("node", "node"), ("qjs", "quickjs")] {
            let p = self.tool_executable_path(tool);
            if p.is_file() {
                return Some(format!("{prefix}:{}", p.display()));
            }
        }
        None
    }

    /// Installs or updates `tool` with fail-closed SHA-256 verification and `SafeArchiveExtractor`
    /// handling for ZIP packages (`deno`, `ffmpeg`).
    pub async fn install_tool(
        &self,
        tool: HelperTool,
        on_status: Option<&(dyn Fn(&str) + Send + Sync)>,
    ) -> MhsResult<PathBuf> {
        let tools_dir = self.tools_dir()?;
        match tool {
            HelperTool::YtDlp => {
                if let Some(cb) = on_status {
                    cb("Downloading yt-dlp.exe + SHA2-256SUMS...");
                }
                let expected = self
                    .fetch_expected_sha256_from_sidecar(&self.sources.ytdlp_sums_url, "yt-dlp.exe")
                    .await?;
                let target = resolve_path_strictly_under_root(&tools_dir, "yt-dlp.exe")?;
                self.download_verified_binary(&self.sources.ytdlp_url, &target, &expected)
                    .await?;
                if let Some(cb) = on_status {
                    cb(&format!(
                        "yt-dlp.exe SHA-256 verified and installed at {}",
                        target.display()
                    ));
                }
                Ok(target)
            }
            HelperTool::GalleryDl => {
                if let Some(cb) = on_status {
                    cb("Downloading gallery-dl.exe from GitHub release...");
                }
                let expected = self
                    .fetch_expected_sha256_from_github_api(
                        &self.sources.gallery_dl_api_url,
                        "gallery-dl.exe",
                    )
                    .await?;
                let target = resolve_path_strictly_under_root(&tools_dir, "gallery-dl.exe")?;
                self.download_verified_binary(&self.sources.gallery_dl_url, &target, &expected)
                    .await?;
                if let Some(cb) = on_status {
                    cb(&format!(
                        "gallery-dl.exe SHA-256 verified and installed at {}",
                        target.display()
                    ));
                }
                Ok(target)
            }
            HelperTool::Deno => {
                if let Some(cb) = on_status {
                    cb("Downloading deno-x86_64-pc-windows-msvc.zip + sha256sum...");
                }
                let expected = match self
                    .fetch_expected_sha256_from_sidecar(
                        &self.sources.deno_sha_url,
                        "deno-x86_64-pc-windows-msvc.zip",
                    )
                    .await
                {
                    Ok(s) => s,
                    Err(err @ MhsError::InvalidChecksumSpec(_)) => return Err(err),
                    Err(_) => {
                        self.fetch_expected_sha256_from_github_api(
                            &self.sources.deno_api_url,
                            "deno-x86_64-pc-windows-msvc.zip",
                        )
                        .await?
                    }
                };
                self.install_verified_zip_executables(
                    &self.sources.deno_url,
                    &expected,
                    &tools_dir,
                    &["deno.exe"],
                    on_status,
                )
                .await?;
                resolve_path_strictly_under_root(&tools_dir, "deno.exe")
            }
            HelperTool::Ffmpeg => {
                if let Some(cb) = on_status {
                    cb("Downloading ffmpeg-win64-gpl.zip + checksums.sha256...");
                }
                let expected = self
                    .fetch_expected_sha256_from_sidecar(
                        &self.sources.ffmpeg_sums_url,
                        "ffmpeg-master-latest-win64-gpl.zip",
                    )
                    .await?;
                self.install_verified_zip_executables(
                    &self.sources.ffmpeg_url,
                    &expected,
                    &tools_dir,
                    &["ffmpeg.exe", "ffprobe.exe"],
                    on_status,
                )
                .await?;
                resolve_path_strictly_under_root(&tools_dir, "ffmpeg.exe")
            }
        }
    }

    async fn install_verified_zip_executables(
        &self,
        zip_url: &str,
        expected_sha256: &str,
        tools_dir: &Path,
        wanted_bins: &[&str],
        on_status: Option<&(dyn Fn(&str) + Send + Sync)>,
    ) -> MhsResult<()> {
        let stage_name = format!(".stage_{}", generate_secure_random_hex_token(16));
        let stage_dir = resolve_path_strictly_under_root(tools_dir, &stage_name)?;
        std::fs::create_dir_all(&stage_dir)?;
        let _stage_guard = StagingDirGuard {
            path: stage_dir.clone(),
        };

        let zip_path = resolve_path_strictly_under_root(&stage_dir, "package.zip")?;
        let unpack_dir = resolve_path_strictly_under_root(&stage_dir, "unpacked")?;
        std::fs::create_dir_all(&unpack_dir)?;

        self.download_verified_to_exact_temp(zip_url, &zip_path, expected_sha256)
            .await?;

        if let Some(cb) = on_status {
            cb("Extracting verified archive safely...");
        }

        let req = ExtractRequest {
            archive_path: zip_path.clone(),
            dest_dir: unpack_dir.clone(),
            subfolder_mode: SubfolderMode::Never,
            write_motw: false,
            max_decompressed_bytes: MAX_HELPER_BINARY_BYTES,
            ..ExtractRequest::default()
        };
        tokio::task::spawn_blocking(move || SafeArchiveExtractor::extract(req))
            .await
            .map_err(|e| MhsError::Internal(format!("archive extractor task panicked: {e}")))??;

        let mut installed_any = false;
        for wanted in wanted_bins {
            if let Some(found) = find_extracted_file_no_symlinks(&unpack_dir, wanted)? {
                let dst = resolve_path_strictly_under_root(tools_dir, wanted)?;
                if has_reparse_point_in_path(&dst) {
                    return Err(MhsError::PathUnsafe(format!(
                        "refusing reparse point at helper destination: {}",
                        dst.display()
                    )));
                }
                move_file_atomic(&found, &dst)
                    .map_err(|e| MhsError::Io(std::io::Error::other(e.to_string())))?;
                let _ = apply_restricted_file_acl(&dst);
                installed_any = true;
            }
        }
        if !installed_any {
            return Err(MhsError::ArchiveUnsafe(format!(
                "verified archive did not contain expected binary ({})",
                wanted_bins.join(", ")
            )));
        }
        Ok(())
    }

    async fn send_helper_origin_checked_redirects(
        &self,
        initial_url: &str,
        accept: Option<HeaderValue>,
    ) -> MhsResult<reqwest::Response> {
        const MAX_HELPER_REDIRECTS: usize = 5;
        let mut current = self.validate_helper_source_url(initial_url)?;
        for _hop in 0..=MAX_HELPER_REDIRECTS {
            let mut spec = HttpRequestSpec::new(Method::GET, current.to_string());
            if let Some(ref val) = accept {
                spec.headers.insert(ACCEPT, val.clone());
            }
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
                        MhsError::InvalidUrl("helper redirect missing Location header".into())
                    })?;
                let next = current.join(loc).map_err(|e| {
                    MhsError::InvalidUrl(format!("malformed helper redirect URI {loc:?}: {e}"))
                })?;
                current = self.validate_helper_source_url(next.as_str())?;
                continue;
            }
            return Ok(resp);
        }
        Err(MhsError::Io(std::io::Error::other(format!(
            "too many helper HTTP redirects (> {MAX_HELPER_REDIRECTS})"
        ))))
    }

    async fn fetch_expected_sha256_from_sidecar(
        &self,
        sums_url: &str,
        asset_name: &str,
    ) -> MhsResult<String> {
        let resp = self
            .send_helper_origin_checked_redirects(sums_url, None)
            .await?;
        let status = resp.status();
        let bytes = read_bounded_bytes(resp, MAX_TEXT_RESPONSE_BYTES, "helper sums").await?;
        if !status.is_success() {
            return Err(MhsError::HttpStatus {
                status: status.as_u16(),
                message: format!("SHA-256 sums endpoint returned HTTP {}", status.as_u16()),
            });
        }
        let body = String::from_utf8_lossy(&bytes);
        let parsed = parse_sha256_sums_text(&body);
        parsed.resolve_asset(asset_name)?.ok_or_else(|| {
            MhsError::InvalidChecksumSpec(format!(
                "missing valid SHA-256 entry for {asset_name} in {sums_url}"
            ))
        })
    }

    async fn fetch_expected_sha256_from_github_api(
        &self,
        api_url: &str,
        asset_name: &str,
    ) -> MhsResult<String> {
        let resp = self
            .send_helper_origin_checked_redirects(
                api_url,
                Some(HeaderValue::from_static("application/vnd.github+json")),
            )
            .await?;
        let status = resp.status();
        let bytes = read_bounded_bytes(resp, MAX_TEXT_RESPONSE_BYTES, "github release").await?;
        if !status.is_success() {
            return Err(MhsError::HttpStatus {
                status: status.as_u16(),
                message: format!("GitHub release API returned HTTP {}", status.as_u16()),
            });
        }
        let root: Value = serde_json::from_slice(&bytes)
            .map_err(|e| MhsError::Internal(format!("invalid helper release JSON: {e}")))?;
        let assets = root
            .get("assets")
            .and_then(Value::as_array)
            .ok_or_else(|| MhsError::NotFound("GitHub release metadata missing assets".into()))?;
        let mut found_digest: Option<String> = None;
        for asset in assets {
            let name = asset.get("name").and_then(Value::as_str).unwrap_or("");
            if !name.eq_ignore_ascii_case(asset_name) {
                continue;
            }
            if let Some(digest) = asset.get("digest").and_then(Value::as_str)
                && let Some(hex) = digest
                    .trim()
                    .strip_prefix("sha256:")
                    .or_else(|| digest.trim().strip_prefix("SHA256:"))
                && is_valid_sha256_hex(hex)
            {
                let norm = hex.trim().to_ascii_lowercase();
                if let Some(ref prev) = found_digest {
                    if !prev.eq_ignore_ascii_case(&norm) {
                        return Err(MhsError::InvalidChecksumSpec(format!(
                            "conflicting SHA-256 digest metadata for {asset_name}"
                        )));
                    }
                } else {
                    found_digest = Some(norm);
                }
            }
        }
        found_digest.ok_or_else(|| {
            MhsError::InvalidChecksumSpec(format!(
                "missing sha256 digest for {asset_name} in release metadata"
            ))
        })
    }

    async fn download_verified_binary(
        &self,
        url: &str,
        dest_path: &Path,
        expected_sha256: &str,
    ) -> MhsResult<()> {
        if has_reparse_point_in_path(dest_path) {
            return Err(MhsError::PathUnsafe(format!(
                "refusing reparse point in helper destination: {}",
                dest_path.display()
            )));
        }
        let tmp_name = format!(
            ".{}.{}.tmp",
            dest_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("helper"),
            generate_secure_random_hex_token(16)
        );
        let parent = dest_path
            .parent()
            .ok_or_else(|| MhsError::PathUnsafe("helper destination missing parent".into()))?;
        let tmp_path = resolve_path_strictly_under_root(parent, &tmp_name)?;
        self.download_verified_to_exact_temp(url, &tmp_path, expected_sha256)
            .await?;
        let move_res = move_file_atomic(&tmp_path, dest_path)
            .map_err(|e| MhsError::Io(std::io::Error::other(e.to_string())));
        if move_res.is_err() {
            let _ = std::fs::remove_file(&tmp_path);
        }
        move_res?;
        let _ = apply_restricted_file_acl(dest_path);
        Ok(())
    }

    async fn download_verified_to_exact_temp(
        &self,
        url: &str,
        temp_path: &Path,
        expected_sha256: &str,
    ) -> MhsResult<()> {
        if !is_valid_sha256_hex(expected_sha256) {
            return Err(MhsError::InvalidChecksumSpec(
                "refusing unverified helper download without SHA-256 digest".into(),
            ));
        }
        let resp = self.send_helper_origin_checked_redirects(url, None).await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(MhsError::HttpStatus {
                status: status.as_u16(),
                message: format!("helper download returned HTTP {}", status.as_u16()),
            });
        }
        stream_response_to_verified_temp(
            resp,
            temp_path,
            expected_sha256,
            -1,
            MAX_HELPER_BINARY_BYTES,
            None,
            None,
        )
        .await?;
        Ok(())
    }

    fn validate_helper_source_url(&self, raw_url: &str) -> MhsResult<Url> {
        let trimmed = raw_url.trim();
        let parsed = validate_external_uri(trimmed, false)?;
        if self.require_https_sources {
            if !parsed.scheme().eq_ignore_ascii_case("https")
                || !is_official_github_https_url(trimmed)
                || parsed.host_str().is_none_or(is_disallowed_hostname)
            {
                return Err(MhsError::SsrfBlocked(format!(
                    "disallowed helper download host or scheme in {raw_url}"
                )));
            }
        } else if !matches!(
            parsed.scheme().to_ascii_lowercase().as_str(),
            "http" | "https"
        ) {
            return Err(MhsError::InvalidUrl(format!(
                "disallowed helper URL scheme: {}",
                parsed.scheme()
            )));
        }
        Ok(parsed)
    }

    /// Probes video or playlist metadata via `yt-dlp --dump-single-json`, returning the exact JSON
    /// schema expected by `/shihab/video-info`, MCP `video_info`/`playlist_info`, and CLI.
    pub async fn query_video_or_playlist_info(
        &self,
        target_url: &str,
        is_playlist: bool,
        cfg: &AppConfig,
    ) -> MhsResult<Value> {
        let parsed = validate_external_uri(target_url.trim(), false)?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(MhsError::InvalidUrl(
                "empty or invalid HTTP/HTTPS media URL".into(),
            ));
        }
        if parsed.host_str().is_none_or(is_disallowed_hostname) {
            return Err(MhsError::SsrfBlocked(format!(
                "blocked media probe to local/internal host: {}",
                parsed.host_str().unwrap_or("")
            )));
        }

        let ytdlp_exe = self.tool_executable_path("yt-dlp");
        if !ytdlp_exe.is_file() {
            return Err(MhsError::NotFound(
                "yt-dlp.exe is not installed yet (run install-ytdlp or Options -> Media Helpers)"
                    .into(),
            ));
        }
        let tools_dir = self.tools_dir()?;

        let mut argv = vec![
            "--dump-single-json".to_string(),
            "--no-warnings".to_string(),
        ];
        if !cfg.use_user_ytdlp_config {
            argv.push("--ignore-config".to_string());
        }
        if let Some(js) = self.detect_js_runtime_spec() {
            argv.push("--js-runtimes".to_string());
            argv.push(js);
        }
        argv.push("--flat-playlist".to_string());
        argv.push("--".to_string());
        argv.push(parsed.to_string());

        let cancel = CancellationToken::new();
        let output = self
            .run_managed_subprocess_with_line_cap(
                &ytdlp_exe,
                &argv,
                Some(&tools_dir),
                Duration::from_secs(35),
                cfg,
                &cancel,
                None,
                None,
                MAX_JSON_STDOUT_LINE_BYTES,
            )
            .await?;

        if output.exit_code != 0 || output.stdout.trim().is_empty() {
            let msg = if output.stderr.trim().is_empty() {
                "yt-dlp returned no media metadata".to_string()
            } else {
                output.stderr.trim().to_string()
            };
            return Err(MhsError::Internal(msg));
        }

        let root: Value = serde_json::from_str(&output.stdout)
            .map_err(|e| MhsError::Internal(format!("invalid yt-dlp JSON output: {e}")))?;
        Ok(build_video_info_summary_json(&root, &parsed, is_playlist))
    }

    /// Executes a `yt-dlp` video/audio/live-stream download inside a `ScopedJobObject`, using an
    /// ACL-restricted temporary cookie file (`TempSecretFile`) and optional `SubprocessLoopbackProxy`.
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_ytdlp_download(
        &self,
        item: &DownloadItem,
        cfg: &AppConfig,
        cookies_plain: &str,
        per_task_rate_limit_bps: u64,
        live_stop_signal: Option<Arc<AtomicBool>>,
        cancel: &CancellationToken,
        on_update: Option<HelperUpdateCallback>,
    ) -> MhsResult<YtDlpExecutionResult> {
        let parsed = validate_external_uri(item.url.trim(), false)?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(MhsError::InvalidUrl("invalid HTTP/HTTPS media URL".into()));
        }
        if parsed.host_str().is_none_or(is_disallowed_hostname) {
            return Err(MhsError::SsrfBlocked(format!(
                "blocked media download from local/internal host: {}",
                parsed.host_str().unwrap_or("")
            )));
        }

        let tools_dir = self.tools_dir()?;
        let ytdlp_exe = self.tool_executable_path("yt-dlp");
        if !ytdlp_exe.is_file() {
            return Err(MhsError::NotFound(
                "yt-dlp.exe is required for this media stream".into(),
            ));
        }

        let save_dir = PathBuf::from(item.save_directory.trim());
        if save_dir.as_os_str().is_empty()
            || !save_dir.is_absolute()
            || has_reparse_point_in_path(&save_dir)
        {
            return Err(MhsError::PathUnsafe(format!(
                "invalid or unsafe save directory: {}",
                item.save_directory
            )));
        }
        std::fs::create_dir_all(&save_dir)?;
        if !save_dir.is_absolute() || has_reparse_point_in_path(&save_dir) {
            return Err(MhsError::PathUnsafe(format!(
                "unsafe save directory after creation: {}",
                save_dir.display()
            )));
        }

        let ffmpeg_exe = self.tool_executable_path("ffmpeg");
        let has_ffmpeg = ffmpeg_exe.is_file();
        let mut base_stem = Path::new(&sanitize_file_name(&item.file_name))
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        if base_stem.is_empty() || base_stem.eq_ignore_ascii_case("download") {
            base_stem = "%(title).120s".to_string();
        }
        if item.is_live_stream && !base_stem.contains("%(") {
            base_stem = next_unique_live_stem(&save_dir, &base_stem);
        }

        let out_template =
            resolve_path_strictly_under_root(&save_dir, &format!("{base_stem}.%(ext)s"))
                .unwrap_or_else(|_| save_dir.join("%(title).120s.%(ext)s"));

        let mut argv = vec!["--newline".to_string(), "--no-warnings".to_string()];
        if !cfg.use_user_ytdlp_config {
            argv.push("--ignore-config".to_string());
        }
        argv.push("--continue".to_string());
        argv.push("--no-playlist".to_string());
        let conc = item.max_connections.clamp(1, 8);
        if conc > 1 {
            argv.push("--concurrent-fragments".to_string());
            argv.push(conc.to_string());
        }
        if let Some(js) = self.detect_js_runtime_spec() {
            argv.push("--js-runtimes".to_string());
            argv.push(js);
        }
        if has_ffmpeg && let Some(ffmpeg_dir) = ffmpeg_exe.parent() {
            argv.push("--ffmpeg-location".to_string());
            argv.push(ffmpeg_dir.to_string_lossy().into_owned());
        }
        if per_task_rate_limit_bps > 0 {
            argv.push("--limit-rate".to_string());
            argv.push(per_task_rate_limit_bps.to_string());
        }

        let audio_fmt = strip_control_chars(&item.audio_extract_format)
            .trim()
            .to_ascii_lowercase();
        let audio_only_extra = item
            .extra
            .get("ShihabAudioOnlyExtract")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let eff_audio_fmt = if !audio_fmt.is_empty() {
            audio_fmt
        } else if audio_only_extra {
            "mp3".to_string()
        } else {
            String::new()
        };

        if !eff_audio_fmt.is_empty() && safe_audio_fmt_rx().is_match(&eff_audio_fmt) {
            argv.push("-x".to_string());
            argv.push("--audio-format".to_string());
            argv.push(eff_audio_fmt.clone());
            argv.push("--audio-quality".to_string());
            argv.push("0".to_string());
        } else {
            let mut sel = strip_control_chars(&item.ytdlp_format_selector)
                .trim()
                .to_string();
            if sel.eq_ignore_ascii_case("compatible") {
                sel = COMPATIBLE_FORMAT_SELECTOR.to_string();
            }
            if !sel.is_empty() {
                if sel.starts_with('-') {
                    return Err(MhsError::Internal(
                        "yt-dlp format selector must not start with '-'".into(),
                    ));
                }
                argv.push("-f".to_string());
                argv.push(sel);
            } else {
                argv.push("-f".to_string());
                argv.push("bv*+ba/b".to_string());
            }
            if has_ffmpeg {
                argv.push("--merge-output-format".to_string());
                argv.push("mp4".to_string());
            }
        }

        if item.embed_chapters && has_ffmpeg && eff_audio_fmt.is_empty() {
            argv.push("--embed-chapters".to_string());
        }
        let clean_subs = strip_control_chars(&item.subtitle_languages)
            .trim()
            .to_string();
        if !clean_subs.is_empty() {
            if clean_subs.starts_with('-') {
                return Err(MhsError::Internal(
                    "subtitle languages selector must not start with '-'".into(),
                ));
            }
            argv.push("--write-subs".to_string());
            argv.push("--write-auto-subs".to_string());
            argv.push("--sub-langs".to_string());
            argv.push(clean_subs);
            if item.embed_subtitles && has_ffmpeg {
                argv.push("--embed-subs".to_string());
            }
        }
        let clean_referer = strip_control_chars(&item.referer).trim().to_string();
        if !clean_referer.is_empty() {
            argv.push("--referer".to_string());
            argv.push(clean_referer);
        }
        let clean_ua = strip_control_chars(&item.user_agent).trim().to_string();
        if !clean_ua.is_empty() {
            argv.push("--user-agent".to_string());
            argv.push(clean_ua);
        }

        // Write cookies strictly via TempSecretFile (`--config-locations`), NEVER on argv!
        let cookie_file = if !cookies_plain.trim().is_empty() && !item.omit_cookies {
            TempSecretFile::create_ytdlp_cookie_config(&tools_dir, cookies_plain)?
        } else {
            None
        };
        if let Some(ref secret_cfg) = cookie_file {
            argv.push("--config-locations".to_string());
            argv.push(secret_cfg.path().to_string_lossy().into_owned());
        }

        argv.push("-P".to_string());
        argv.push(save_dir.to_string_lossy().into_owned());
        argv.push("-o".to_string());
        argv.push(out_template.to_string_lossy().into_owned());
        argv.push("--".to_string());
        argv.push(parsed.to_string());

        let started_at = SystemTime::now()
            .checked_sub(Duration::from_secs(2))
            .unwrap_or_else(SystemTime::now);
        let detected_file = Arc::new(std::sync::Mutex::new(Option::<PathBuf>::None));
        let is_live_flag = Arc::new(AtomicBool::new(item.is_live_stream));

        let detected_cb = detected_file.clone();
        let save_dir_cb = save_dir.clone();
        let live_cb = is_live_flag.clone();
        let line_handler: StdoutLineCallback = Arc::new(move |line: &str| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return;
            }
            let lower = trimmed.to_ascii_lowercase();
            if lower.contains("[live]")
                || lower.contains("live stream")
                || lower.contains("hlsnative")
            {
                live_cb.store(true, Ordering::Relaxed);
            }
            if lower.contains("[merger]")
                || lower.contains("[extractaudio]")
                || lower.contains("[fixup")
            {
                let is_live = live_cb.load(Ordering::Relaxed);
                if let Some(ref cb) = on_update {
                    cb(HelperDownloadUpdate {
                        total_bytes: None,
                        downloaded_bytes: None,
                        speed_bps: Some(0.0),
                        is_live,
                        status_text: "Merging formats...".to_string(),
                    });
                }
            }
            if let Some(caps) = ytdlp_dest_rx().captures(trimmed)
                && let Some(raw_path) = caps.get(1)
            {
                let clean_p = raw_path.as_str().trim().trim_matches('"');
                if let Some(leaf) = Path::new(clean_p).file_name().and_then(|s| s.to_str())
                    && let Ok(resolved) = resolve_path_strictly_under_root(&save_dir_cb, leaf)
                {
                    *detected_cb.lock().unwrap_or_else(|e| e.into_inner()) = Some(resolved);
                }
            }
            if let Some(caps) = ytdlp_progress_rx().captures(trimmed) {
                let pct: f64 = caps
                    .get(1)
                    .and_then(|m| m.as_str().parse().ok())
                    .unwrap_or(0.0);
                let total_num: f64 = caps
                    .get(2)
                    .and_then(|m| m.as_str().parse().ok())
                    .unwrap_or(0.0);
                let total_bytes = caps
                    .get(3)
                    .map_or(0, |u| parse_unit_bytes(total_num, u.as_str()));
                let speed_bps = caps.get(4).and_then(|s| {
                    let v: f64 = s.as_str().parse().ok()?;
                    let u = caps.get(5)?.as_str();
                    Some(parse_unit_bytes(v, u) as f64)
                });
                let dl_bytes = if total_bytes > 0 {
                    Some(((total_bytes as f64) * (pct / 100.0)).round() as i64)
                } else {
                    None
                };
                let is_live = live_cb.load(Ordering::Relaxed);
                let status_text = if is_live {
                    format!("Recording Live ({})", format_bytes(dl_bytes.unwrap_or(0)))
                } else {
                    format!("Downloading ({pct:.1}%)")
                };
                if let Some(ref cb) = on_update {
                    cb(HelperDownloadUpdate {
                        total_bytes: (total_bytes > 0).then_some(total_bytes),
                        downloaded_bytes: dl_bytes,
                        speed_bps,
                        is_live,
                        status_text,
                    });
                }
            }
        });

        let exec_res = self
            .run_managed_subprocess(
                &ytdlp_exe,
                &argv,
                Some(&tools_dir),
                Duration::ZERO,
                cfg,
                cancel,
                live_stop_signal.clone(),
                Some(line_handler),
            )
            .await;

        drop(cookie_file);

        let output = exec_res?;
        let stop_live_requested = live_stop_signal
            .as_ref()
            .is_some_and(|s| s.load(Ordering::Acquire));

        let detected_out = detected_file
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        if stop_live_requested {
            let recorded_part =
                find_newest_recorded_file(&save_dir, detected_out.as_deref(), started_at)
                    .ok_or_else(|| {
                        MhsError::NotFound(
                            "Stopped live recording, but no recorded segment file was found to save"
                                .into(),
                        )
                    })?;
            let final_path = if has_ffmpeg {
                match self
                    .try_remux_to_mp4(&ffmpeg_exe, &recorded_part, &save_dir)
                    .await
                {
                    Ok(mp4) => {
                        if mp4 != recorded_part {
                            let _ = std::fs::remove_file(&recorded_part);
                        }
                        mp4
                    }
                    Err(_) => recorded_part,
                }
            } else {
                recorded_part
            };
            let meta = std::fs::metadata(&final_path)?;
            let name = final_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&item.file_name)
                .to_string();
            return Ok(YtDlpExecutionResult {
                final_file_path: final_path,
                file_name: name,
                total_bytes: i64::try_from(meta.len()).unwrap_or(i64::MAX),
            });
        }

        if cancel.is_cancelled() {
            return Err(MhsError::Cancelled);
        }
        if output.exit_code != 0 {
            let msg = if output.stderr.trim().is_empty() {
                format!("yt-dlp exited with code {}", output.exit_code)
            } else {
                output.stderr.trim().to_string()
            };
            return Err(MhsError::Internal(msg));
        }

        let final_path = detected_out
            .filter(|p| p.is_file())
            .or_else(|| find_newest_completed_file(&save_dir))
            .ok_or_else(|| {
                MhsError::NotFound("yt-dlp finished but output file was not found".into())
            })?;
        let meta = std::fs::metadata(&final_path)?;
        let name = final_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&item.file_name)
            .to_string();
        Ok(YtDlpExecutionResult {
            final_file_path: final_path,
            file_name: name,
            total_bytes: i64::try_from(meta.len()).unwrap_or(i64::MAX),
        })
    }

    /// Executes a `gallery-dl` job inside a `ScopedJobObject`, falling back to built-in SSRF-safe
    /// HTML image/video extraction when `gallery-dl.exe` is not installed.
    pub async fn execute_gallery_download(
        &self,
        item: &DownloadItem,
        cfg: &AppConfig,
        cancel: &CancellationToken,
        on_update: Option<HelperUpdateCallback>,
    ) -> MhsResult<GalleryExecutionResult> {
        let parsed = validate_external_uri(item.url.trim(), false)?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(MhsError::InvalidUrl(
                "invalid HTTP/HTTPS gallery URL".into(),
            ));
        }
        if parsed.host_str().is_none_or(is_disallowed_hostname) {
            return Err(MhsError::SsrfBlocked(format!(
                "blocked gallery download from local/internal host: {}",
                parsed.host_str().unwrap_or("")
            )));
        }

        let save_dir = PathBuf::from(item.save_directory.trim());
        if save_dir.as_os_str().is_empty()
            || !save_dir.is_absolute()
            || has_reparse_point_in_path(&save_dir)
        {
            return Err(MhsError::PathUnsafe(
                "invalid gallery save directory".into(),
            ));
        }
        let stem = Path::new(&sanitize_file_name(&item.file_name))
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("Image_Gallery")
            .to_string();
        let target_folder = resolve_path_strictly_under_root(&save_dir, &stem)
            .unwrap_or_else(|_| save_dir.join("Image_Gallery"));
        std::fs::create_dir_all(&target_folder)?;
        if !save_dir.is_absolute()
            || has_reparse_point_in_path(&save_dir)
            || has_reparse_point_in_path(&target_folder)
        {
            return Err(MhsError::PathUnsafe(
                "unsafe gallery directory after creation".into(),
            ));
        }

        let tools_dir = self.tools_dir()?;
        let gdl_exe = self.tool_executable_path("gallery-dl");
        if gdl_exe.is_file() {
            let mut argv = vec![
                "--no-warnings".to_string(),
                "--ignore-config".to_string(),
                "--sleep".to_string(),
                "1".to_string(),
            ];
            if item.gallery_max_items > 0 {
                argv.push("--range".to_string());
                argv.push(format!("1-{}", item.gallery_max_items));
            }
            argv.push("--directory".to_string());
            argv.push(target_folder.to_string_lossy().into_owned());
            argv.push("--".to_string());
            argv.push(parsed.to_string());

            let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let line_cb: Option<StdoutLineCallback> = on_update.as_ref().map(|cb| {
                let c = counter.clone();
                let ucb = cb.clone();
                let func: StdoutLineCallback = Arc::new(move |line: &str| {
                    if !line.trim().is_empty() {
                        let count = c.fetch_add(1, Ordering::Relaxed) + 1;
                        ucb(HelperDownloadUpdate {
                            status_text: format!("Gallery ({count} files)"),
                            ..HelperDownloadUpdate::default()
                        });
                    }
                });
                func
            });

            let out = self
                .run_managed_subprocess(
                    &gdl_exe,
                    &argv,
                    Some(&tools_dir),
                    Duration::ZERO,
                    cfg,
                    cancel,
                    None,
                    line_cb,
                )
                .await?;
            if cancel.is_cancelled() {
                return Err(MhsError::Cancelled);
            }
            if out.exit_code != 0 {
                let msg = if out.stderr.trim().is_empty() {
                    format!("gallery-dl exited with code {}", out.exit_code)
                } else {
                    out.stderr.trim().to_string()
                };
                return Err(MhsError::Internal(msg));
            }
            let count_folder = target_folder.clone();
            let write_motw = cfg.write_zone_identifier;
            let host_url = item.url.clone();
            let ref_url = item.referer.clone();
            let (files_saved, total_bytes) = tokio::task::spawn_blocking(move || {
                let res = count_dir_files(&count_folder)?;
                if write_motw {
                    apply_motw_recursively(&count_folder, &host_url, &ref_url);
                }
                Ok::<(usize, i64), MhsError>(res)
            })
            .await
            .map_err(|e| MhsError::Internal(format!("gallery file count task panicked: {e}")))??;
            return Ok(GalleryExecutionResult {
                target_folder,
                files_saved,
                total_bytes,
            });
        }

        // Built-in HTML media extraction fallback when gallery-dl.exe is not installed
        let urls = self.extract_html_gallery_urls(&parsed).await?;
        if urls.is_empty() {
            return Err(MhsError::NotFound(
                "No gallery media URLs found (install gallery-dl helper for site-specific extractors)"
                    .into(),
            ));
        }

        let limit = if item.gallery_max_items > 0 {
            urls.len().min(item.gallery_max_items as usize)
        } else {
            urls.len()
        };
        let mut files_saved = 0usize;
        let mut total_bytes = 0i64;
        for url in urls.into_iter().take(limit) {
            if cancel.is_cancelled() {
                return Err(MhsError::Cancelled);
            }
            let leaf = sanitize_file_name(&extract_filename_from_url(&url));
            let Ok(dst) = resolve_unique_child_file(&target_folder, &leaf) else {
                continue;
            };
            let spec = HttpRequestSpec::new(Method::GET, url);
            let Ok(mut resp) = self.http.send(spec).await else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            let Ok(file) = tokio::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&dst)
                .await
            else {
                continue;
            };
            let mut writer = tokio::io::BufWriter::with_capacity(256 * 1024, file);
            let mut single_bytes: u64 = 0;
            while let Ok(Some(chunk)) = resp.chunk().await {
                if cancel.is_cancelled() {
                    let _ = writer.flush().await;
                    drop(writer);
                    let _ = tokio::fs::remove_file(&dst).await;
                    return Err(MhsError::Cancelled);
                }
                if single_bytes.saturating_add(chunk.len() as u64) > MAX_HELPER_BINARY_BYTES {
                    break;
                }
                if writer.write_all(&chunk).await.is_err() {
                    break;
                }
                single_bytes += chunk.len() as u64;
            }
            let _ = writer.flush().await;
            drop(writer);
            if cfg.write_zone_identifier {
                let _ = mhs_win32::write_zone_identifier(&dst, &item.url, &item.referer);
            }
            files_saved += 1;
            total_bytes = total_bytes.saturating_add(i64::try_from(single_bytes).unwrap_or(0));
            if let Some(ref cb) = on_update {
                cb(HelperDownloadUpdate {
                    downloaded_bytes: Some(total_bytes),
                    status_text: format!("Gallery ({files_saved}/{limit})"),
                    ..HelperDownloadUpdate::default()
                });
            }
        }

        if files_saved == 0 {
            return Err(MhsError::NotFound(
                "No gallery media items succeeded".into(),
            ));
        }
        Ok(GalleryExecutionResult {
            target_folder,
            files_saved,
            total_bytes,
        })
    }

    async fn extract_html_gallery_urls(&self, base_uri: &Url) -> MhsResult<Vec<String>> {
        let spec = HttpRequestSpec::new(Method::GET, base_uri.to_string());
        let resp = self.http.send(spec).await?;
        let status = resp.status();
        let bytes = read_bounded_bytes(resp, MAX_TEXT_RESPONSE_BYTES, "gallery page").await?;
        if !status.is_success() {
            return Err(MhsError::HttpStatus {
                status: status.as_u16(),
                message: format!("gallery page returned HTTP {}", status.as_u16()),
            });
        }
        let html = String::from_utf8_lossy(&bytes);
        let mut results = Vec::new();
        for caps in html_media_attr_rx().captures_iter(&html) {
            let Some(m) = caps.get(1) else {
                continue;
            };
            let decoded = m.as_str().replace("&amp;", "&");
            let Ok(abs) = base_uri.join(&decoded) else {
                continue;
            };
            if !matches!(abs.scheme(), "http" | "https") {
                continue;
            }
            if abs.host_str().is_none_or(is_disallowed_hostname) {
                continue;
            }
            let s = abs.to_string();
            if !results.contains(&s) {
                results.push(s);
            }
        }
        Ok(results)
    }

    async fn try_remux_to_mp4(
        &self,
        ffmpeg_exe: &Path,
        input_path: &Path,
        save_dir: &Path,
    ) -> MhsResult<PathBuf> {
        if !save_dir.is_absolute()
            || has_reparse_point_in_path(save_dir)
            || has_reparse_point_in_path(input_path)
        {
            return Err(MhsError::PathUnsafe(
                "refusing relative or reparse path for ffmpeg remux".into(),
            ));
        }
        let mut leaf = input_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("live_recording")
            .to_string();
        if leaf.to_ascii_lowercase().ends_with(".part") {
            leaf.truncate(leaf.len() - 5);
        }
        let stem = Path::new(&leaf)
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.trim_start_matches('-'))
            .filter(|s| !s.is_empty())
            .unwrap_or("live_recording");
        let target_mp4 = resolve_unique_child_file(save_dir, &format!("{stem}.mp4"))?;
        let in_arg = safe_ffmpeg_file_arg(input_path);
        let out_arg = safe_ffmpeg_file_arg(&target_mp4);
        let args = vec![
            "-y".to_string(),
            "-i".to_string(),
            in_arg,
            "-c".to_string(),
            "copy".to_string(),
            "-movflags".to_string(),
            "+faststart".to_string(),
            out_arg,
        ];
        let cfg = self.policy.config_snapshot();
        let cancel = CancellationToken::new();
        let out = self
            .run_managed_subprocess(
                ffmpeg_exe,
                &args,
                Some(save_dir),
                Duration::from_secs(60),
                &cfg,
                &cancel,
                None,
                None,
            )
            .await?;
        if out.exit_code == 0 && target_mp4.is_file() && std::fs::metadata(&target_mp4)?.len() > 0 {
            Ok(target_mp4)
        } else {
            let _ = std::fs::remove_file(&target_mp4);
            Err(MhsError::MuxerError("ffmpeg live remux failed".into()))
        }
    }

    /// Runs `exe` inside a `ScopedJobObject` with optional `SubprocessLoopbackProxy` env injection,
    /// concurrent bounded stdout/stderr draining, and graceful `q\n` live-stream shutdown support.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_managed_subprocess(
        &self,
        exe: &Path,
        args: &[String],
        working_dir: Option<&Path>,
        timeout: Duration,
        cfg: &AppConfig,
        cancel: &CancellationToken,
        live_stop_signal: Option<Arc<AtomicBool>>,
        on_stdout_line: Option<StdoutLineCallback>,
    ) -> MhsResult<SubprocessOutput> {
        self.run_managed_subprocess_with_line_cap(
            exe,
            args,
            working_dir,
            timeout,
            cfg,
            cancel,
            live_stop_signal,
            on_stdout_line,
            MAX_STDOUT_LINE_BYTES,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_managed_subprocess_with_line_cap(
        &self,
        exe: &Path,
        args: &[String],
        working_dir: Option<&Path>,
        timeout: Duration,
        _cfg: &AppConfig,
        cancel: &CancellationToken,
        live_stop_signal: Option<Arc<AtomicBool>>,
        on_stdout_line: Option<StdoutLineCallback>,
        max_line_bytes: usize,
    ) -> MhsResult<SubprocessOutput> {
        // Always route helper subprocesses through `SubprocessLoopbackProxy` regardless of proxy
        // mode so SSRF blocking, VPN NIC binding, DNS policy, and upstream proxy credentials stay
        // enforced inside Rust without exposing upstream proxy credentials in child env blocks.
        let proxy = SubprocessLoopbackProxy::start(self.policy.clone()).await?;
        let proxy_url: Zeroizing<String> = proxy.proxy_url();
        let _proxy_guard = ActiveProxyGuard(Some(proxy));

        let p = strip_control_chars(&proxy_url);
        let extra_env: Vec<(String, String)> = vec![
            ("HTTP_PROXY".to_string(), p.clone()),
            ("HTTPS_PROXY".to_string(), p.clone()),
            ("ALL_PROXY".to_string(), p.clone()),
            ("FTP_PROXY".to_string(), p),
            ("NO_PROXY".to_string(), String::new()),
        ];

        let exe_owned = exe.to_path_buf();
        let args_owned = args.to_vec();
        let wd_owned = working_dir.map(Path::to_path_buf);
        let cancel_cloned = cancel.clone();

        tokio::task::spawn_blocking(move || {
            run_job_object_process_blocking(
                &exe_owned,
                &args_owned,
                &extra_env,
                wd_owned.as_deref(),
                timeout,
                &cancel_cloned,
                live_stop_signal.as_deref(),
                on_stdout_line.as_deref(),
                max_line_bytes,
            )
        })
        .await
        .map_err(|e| MhsError::Internal(format!("subprocess worker panicked: {e}")))?
    }
}

/// Captured bounded stdout/stderr and exit code from a managed child subprocess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubprocessOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub stopped_gracefully: bool,
}

fn append_bounded_stdout(collected: &mut String, piece: &str) {
    if piece.is_empty() || collected.len() >= MAX_STDOUT_BUFFER_BYTES {
        return;
    }
    let remaining = MAX_STDOUT_BUFFER_BYTES - collected.len();
    if piece.len() <= remaining {
        collected.push_str(piece);
    } else {
        let mut cut = remaining;
        while cut > 0 && !piece.is_char_boundary(cut) {
            cut -= 1;
        }
        collected.push_str(&piece[..cut]);
    }
}

fn flush_stdout_line(
    line_buf: &mut Vec<u8>,
    delim: Option<u8>,
    collected: &mut String,
    on_stdout_line: Option<&(dyn Fn(&str) + Send + Sync)>,
) {
    let line_str = String::from_utf8_lossy(line_buf);
    if let Some(cb) = on_stdout_line {
        cb(&line_str);
    }
    append_bounded_stdout(collected, &line_str);
    if let Some(d) = delim {
        match d {
            b'\n' => append_bounded_stdout(collected, "\n"),
            b'\r' => append_bounded_stdout(collected, "\r"),
            _ => {}
        }
    }
    line_buf.clear();
}

#[allow(clippy::too_many_arguments)]
fn run_job_object_process_blocking(
    exe: &Path,
    args: &[String],
    extra_env: &[(String, String)],
    working_dir: Option<&Path>,
    timeout: Duration,
    cancel: &CancellationToken,
    live_stop_signal: Option<&AtomicBool>,
    on_stdout_line: Option<&(dyn Fn(&str) + Send + Sync)>,
    max_line_bytes: usize,
) -> MhsResult<SubprocessOutput> {
    if !exe.is_file() {
        return Err(MhsError::NotFound(format!(
            "subprocess binary does not exist: {}",
            exe.display()
        )));
    }
    let job =
        ScopedJobObject::new().map_err(|e| MhsError::Io(std::io::Error::other(e.to_string())))?;
    let mut child = job
        .spawn_command_in_job(exe, args, extra_env, working_dir)
        .map_err(|e| MhsError::Io(std::io::Error::other(e.to_string())))?;

    let mut stdin_pipe = child.take_stdin();
    let stdout_pipe = child.take_stdout();
    let stderr_pipe = child.take_stderr();

    std::thread::scope(|scope| {
        let out_handle = scope.spawn(move || -> String {
            let Some(mut pipe) = stdout_pipe else {
                return String::new();
            };
            let mut collected = String::new();
            let mut line_buf: Vec<u8> = Vec::new();
            let mut chunk = [0u8; STDOUT_READ_CHUNK_BYTES];
            let mut prev_was_cr = false;

            loop {
                let n = match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                let mut pos = 0usize;
                while pos < n {
                    let slice = &chunk[pos..n];
                    if let Some(rel_delim) = slice.iter().position(|&b| b == b'\n' || b == b'\r') {
                        let seg = &slice[..rel_delim];
                        if !seg.is_empty() {
                            prev_was_cr = false;
                            let avail = max_line_bytes.saturating_sub(line_buf.len());
                            let take = seg.len().min(avail);
                            if take > 0 {
                                line_buf.extend_from_slice(&seg[..take]);
                            }
                        }
                        let delim = slice[rel_delim];
                        if delim == b'\n' && prev_was_cr && line_buf.is_empty() {
                            append_bounded_stdout(&mut collected, "\n");
                            prev_was_cr = false;
                        } else {
                            flush_stdout_line(
                                &mut line_buf,
                                Some(delim),
                                &mut collected,
                                on_stdout_line,
                            );
                            prev_was_cr = delim == b'\r';
                        }
                        pos += rel_delim + 1;
                    } else {
                        if !slice.is_empty() {
                            prev_was_cr = false;
                            let avail = max_line_bytes.saturating_sub(line_buf.len());
                            let take = slice.len().min(avail);
                            if take > 0 {
                                line_buf.extend_from_slice(&slice[..take]);
                            }
                        }
                        break;
                    }
                }
            }

            if !line_buf.is_empty() {
                flush_stdout_line(&mut line_buf, None, &mut collected, on_stdout_line);
            }
            collected
        });

        let err_handle = scope.spawn(move || -> String {
            let Some(mut pipe) = stderr_pipe else {
                return String::new();
            };
            let mut buf = [0u8; STDOUT_READ_CHUNK_BYTES];
            let mut raw = Vec::new();
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let take = n.min(MAX_STDERR_BUFFER_BYTES.saturating_sub(raw.len()));
                        if take > 0 {
                            raw.extend_from_slice(&buf[..take]);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            String::from_utf8_lossy(&raw).into_owned()
        });

        let start = Instant::now();
        let mut sent_live_quit = false;
        let mut live_quit_deadline: Option<Instant> = None;
        let exit_code: i32 = loop {
            match child.wait_timeout(100) {
                Ok(Some(code)) => break code as i32,
                Ok(None) => {}
                Err(e) => {
                    let _ = job.terminate(1);
                    return Err(MhsError::Io(std::io::Error::other(e.to_string())));
                }
            }

            if cancel.is_cancelled() {
                let _ = job.terminate(1);
                let _ = child.wait_timeout(1000);
                let _ = out_handle.join();
                let _ = err_handle.join();
                return Err(MhsError::Cancelled);
            }

            if !timeout.is_zero() && start.elapsed() >= timeout {
                let _ = job.terminate(1);
                let _ = child.wait_timeout(1000);
                let stdout = out_handle.join().unwrap_or_default();
                let stderr = err_handle.join().unwrap_or_default();
                return Err(MhsError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("subprocess timed out: {stderr} {stdout}")
                        .trim()
                        .to_string(),
                )));
            }

            if !sent_live_quit && live_stop_signal.is_some_and(|s| s.load(Ordering::Acquire)) {
                sent_live_quit = true;
                if let Some(mut stdin) = stdin_pipe.take() {
                    let _ = stdin.write_all(b"q\n");
                    let _ = stdin.flush();
                }
                live_quit_deadline = Some(Instant::now() + LIVE_STOP_GRACE_WAIT);
            }

            if let Some(deadline) = live_quit_deadline
                && Instant::now() >= deadline
            {
                let _ = job.terminate(0);
                let _ = child.wait_timeout(1000);
                break 0;
            }
        };

        drop(stdin_pipe);
        let stdout = out_handle.join().unwrap_or_default();
        let stderr = err_handle.join().unwrap_or_default();

        Ok(SubprocessOutput {
            exit_code,
            stdout,
            stderr,
            stopped_gracefully: sent_live_quit,
        })
    })
}

fn find_extracted_file_no_symlinks(dir: &Path, target_name: &str) -> MhsResult<Option<PathBuf>> {
    for entry_res in std::fs::read_dir(dir)? {
        let entry = entry_res?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() || has_reparse_point_in_path(&path) {
            return Err(MhsError::ArchiveUnsafe(format!(
                "refusing symlink/reparse point in extracted archive: {}",
                path.display()
            )));
        }
        if meta.is_dir() {
            if let Some(found) = find_extracted_file_no_symlinks(&path, target_name)? {
                return Ok(Some(found));
            }
        } else if meta.is_file()
            && entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(target_name))
        {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

fn build_video_info_summary_json(root: &Value, parsed_target: &Url, is_playlist: bool) -> Value {
    let media_title = root.get("title").and_then(Value::as_str).unwrap_or("");
    let root_type = root.get("_type").and_then(Value::as_str).unwrap_or("");
    let root_is_live = root.get("is_live").and_then(Value::as_bool) == Some(true)
        || root
            .get("live_status")
            .and_then(Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case("is_live"));

    let mut entries_json = Vec::new();
    if let Some(raw_entries) = root.get("entries").and_then(Value::as_array) {
        let target_host = parsed_target.host_str().unwrap_or("").to_ascii_lowercase();
        let is_yt = target_host == "youtube.com"
            || target_host.ends_with(".youtube.com")
            || target_host == "youtu.be"
            || target_host.ends_with(".youtu.be");
        let mut idx = 1usize;
        for e_obj in raw_entries {
            let mut e_url = e_obj
                .get("url")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| e_obj.get("webpage_url").and_then(Value::as_str))
                .unwrap_or("")
                .to_string();
            let e_id = e_obj.get("id").and_then(Value::as_str).unwrap_or("");
            if e_url.is_empty() && !e_id.is_empty() && is_yt {
                let enc: String = url::form_urlencoded::byte_serialize(e_id.as_bytes()).collect();
                e_url = format!("https://www.youtube.com/watch?v={enc}");
            }
            if validate_external_uri(&e_url, false).is_ok() {
                let e_title = e_obj
                    .get("title")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("Video {idx}"));
                let dur_sec = e_obj.get("duration").and_then(Value::as_i64).unwrap_or(0);
                let dur_text = if dur_sec > 0 {
                    format!("{:02}:{:02}", dur_sec / 60, dur_sec % 60)
                } else {
                    String::new()
                };
                entries_json.push(json!({
                    "index": idx,
                    "title": e_title,
                    "url": e_url,
                    "duration": dur_text,
                }));
                idx += 1;
            }
        }
    }

    let mut formats_json = Vec::new();
    if let Some(raw_formats) = root.get("formats").and_then(Value::as_array) {
        for fmt in raw_formats {
            let fid = fmt.get("format_id").and_then(Value::as_str).unwrap_or("");
            if fid.is_empty() {
                continue;
            }
            let ext = fmt
                .get("ext")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("mp4");
            let res = fmt.get("resolution").and_then(Value::as_str).unwrap_or("");
            let note = fmt.get("format_note").and_then(Value::as_str).unwrap_or("");
            let height = fmt.get("height").and_then(Value::as_i64).unwrap_or(0);
            let vcodec = fmt.get("vcodec").and_then(Value::as_str).unwrap_or("");
            let acodec = fmt.get("acodec").and_then(Value::as_str).unwrap_or("");
            let fps = fmt
                .get("fps")
                .and_then(Value::as_f64)
                .map_or(0, |f| f.round() as i64);
            let dyn_range = fmt
                .get("dynamic_range")
                .and_then(Value::as_str)
                .unwrap_or("");
            let fsize = fmt
                .get("filesize")
                .and_then(Value::as_i64)
                .filter(|&n| n > 0)
                .or_else(|| fmt.get("filesize_approx").and_then(Value::as_i64))
                .unwrap_or(-1);
            let res_label = if height > 0 {
                format!("{height}p")
            } else if !res.is_empty() {
                res.to_string()
            } else if !note.is_empty() {
                note.to_string()
            } else {
                fid.to_string()
            };
            let has_video = !vcodec.is_empty() && !vcodec.eq_ignore_ascii_case("none");
            let has_audio = !acodec.is_empty() && !acodec.eq_ignore_ascii_case("none");
            let label = format_rich_quality_label(
                &res_label,
                ext,
                vcodec,
                acodec,
                has_video,
                has_audio,
                fps,
                dyn_range,
                root_is_live,
            );
            formats_json.push(json!({
                "id": fid,
                "ext": ext,
                "resolution": res_label,
                "label": label,
                "videoCodec": vcodec,
                "audioCodec": acodec,
                "fps": fps,
                "dynamicRange": dyn_range,
                "sizeBytes": fsize,
                "hasVideo": has_video,
                "hasAudio": has_audio,
            }));
        }
    }

    let is_pl =
        is_playlist || root_type.eq_ignore_ascii_case("playlist") || !entries_json.is_empty();
    json!({
        "ok": true,
        "title": media_title,
        "isPlaylist": is_pl,
        "isLive": root_is_live,
        "formats": formats_json,
        "entries": entries_json,
    })
}

#[allow(clippy::too_many_arguments)]
fn format_rich_quality_label(
    res: &str,
    ext: &str,
    vcodec: &str,
    acodec: &str,
    has_video: bool,
    has_audio: bool,
    fps: i64,
    dyn_range: &str,
    is_live: bool,
) -> String {
    let mut parts = vec![format!("{res} {}", ext.to_ascii_uppercase())];
    let v_label = if has_video && !vcodec.is_empty() && !vcodec.eq_ignore_ascii_case("none") {
        let lower = vcodec.trim().to_ascii_lowercase();
        if lower.starts_with("av01") {
            "AV1".to_string()
        } else if lower.starts_with("vp9") || lower.starts_with("vp09") {
            "VP9".to_string()
        } else if lower.starts_with("avc") || lower.starts_with("h264") {
            "H.264".to_string()
        } else if lower.starts_with("hev") || lower.starts_with("hvc") || lower.starts_with("h265")
        {
            "HEVC".to_string()
        } else {
            lower.split('.').next().unwrap_or("").to_ascii_uppercase()
        }
    } else {
        String::new()
    };
    let a_label = if has_audio && !acodec.is_empty() && !acodec.eq_ignore_ascii_case("none") {
        let lower = acodec.trim().to_ascii_lowercase();
        if lower.starts_with("mp4a") {
            "AAC".to_string()
        } else if lower.starts_with("opus") {
            "Opus".to_string()
        } else if lower.starts_with("mp3") {
            "MP3".to_string()
        } else {
            lower.split('.').next().unwrap_or("").to_ascii_uppercase()
        }
    } else {
        String::new()
    };
    if !v_label.is_empty() && !a_label.is_empty() {
        parts.push(format!("{v_label}+{a_label}"));
    } else if !v_label.is_empty() {
        parts.push(v_label);
    } else if !a_label.is_empty() {
        parts.push(a_label);
    }
    if fps >= 45 {
        parts.push(format!("{fps} fps"));
    }
    if !dyn_range.trim().is_empty() && !dyn_range.trim().eq_ignore_ascii_case("SDR") {
        parts.push(dyn_range.trim().to_ascii_uppercase());
    }
    if is_live {
        parts.push("LIVE".to_string());
    }
    parts.join(" · ")
}

fn next_unique_live_stem(save_dir: &Path, stem: &str) -> String {
    let mp4 = save_dir.join(format!("{stem}.mp4"));
    let ts = save_dir.join(format!("{stem}.ts"));
    if !mp4.exists() && !ts.exists() {
        return stem.to_string();
    }
    for n in 1..999 {
        let cand = format!("{stem} (recording {n})");
        if !save_dir.join(format!("{cand}.mp4")).exists()
            && !save_dir.join(format!("{cand}.ts")).exists()
        {
            return cand;
        }
    }
    format!("{stem}_{}", Utc::now().timestamp())
}

fn find_newest_recorded_file(
    save_dir: &Path,
    detected: Option<&Path>,
    since: SystemTime,
) -> Option<PathBuf> {
    if let Some(p) = detected {
        if p.is_file() {
            return Some(p.to_path_buf());
        }
        let mut part = p.as_os_str().to_os_string();
        part.push(".part");
        let part_path = PathBuf::from(part);
        if part_path.is_file() {
            return Some(part_path);
        }
    }
    let mut best: Option<(SystemTime, PathBuf)> = None;
    let Ok(entries) = std::fs::read_dir(save_dir) else {
        return None;
    };
    for e in entries.flatten() {
        let path = e.path();
        let Ok(meta) = e.metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 {
            continue;
        }
        let Ok(mtime) = meta.modified() else {
            continue;
        };
        if mtime >= since && best.as_ref().is_none_or(|(t, _)| mtime > *t) {
            best = Some((mtime, path));
        }
    }
    best.map(|(_, p)| p)
}

fn find_newest_completed_file(save_dir: &Path) -> Option<PathBuf> {
    let mut best: Option<(SystemTime, PathBuf)> = None;
    let Ok(entries) = std::fs::read_dir(save_dir) else {
        return None;
    };
    for e in entries.flatten() {
        let path = e.path();
        let Ok(meta) = e.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("part"))
        {
            continue;
        }
        let Ok(mtime) = meta.modified() else {
            continue;
        };
        if best.as_ref().is_none_or(|(t, _)| mtime > *t) {
            best = Some((mtime, path));
        }
    }
    best.map(|(_, p)| p)
}

fn count_dir_files(dir: &Path) -> MhsResult<(usize, i64)> {
    let mut count = 0usize;
    let mut bytes = 0i64;
    for e in std::fs::read_dir(dir)? {
        let entry = e?;
        let meta = std::fs::symlink_metadata(entry.path())?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            let (c, b) = count_dir_files(&entry.path())?;
            count += c;
            bytes = bytes.saturating_add(b);
        } else if meta.is_file() {
            count += 1;
            bytes = bytes.saturating_add(i64::try_from(meta.len()).unwrap_or(0));
        }
    }
    Ok((count, bytes))
}

fn apply_motw_recursively(dir: &Path, host_url: &str, referer_url: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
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
        if meta.is_dir() {
            apply_motw_recursively(&path, host_url, referer_url);
        } else if meta.is_file() {
            let _ = mhs_win32::write_zone_identifier(&path, host_url, referer_url);
        }
    }
}

fn resolve_unique_child_file(dir: &Path, file_name: &str) -> MhsResult<PathBuf> {
    let safe = sanitize_file_name(file_name);
    let cand = resolve_path_strictly_under_root(dir, &safe)?;
    if !cand.exists() {
        return Ok(cand);
    }
    let stem = Path::new(&safe)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let ext = Path::new(&safe)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    for i in 1..10_000 {
        let next = if ext.is_empty() {
            format!("{stem} ({i})")
        } else {
            format!("{stem} ({i}).{ext}")
        };
        let p = resolve_path_strictly_under_root(dir, &next)?;
        if !p.exists() {
            return Ok(p);
        }
    }
    Err(MhsError::Internal("too many filename collisions".into()))
}

fn safe_ffmpeg_file_arg(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if raw.starts_with('-') {
        format!(".{}{raw}", std::path::MAIN_SEPARATOR)
    } else {
        raw.into_owned()
    }
}

fn parse_unit_bytes(val: f64, unit: &str) -> i64 {
    let u = unit.trim().to_ascii_uppercase();
    if u.starts_with('K') {
        (val * 1024.0) as i64
    } else if u.starts_with('M') {
        (val * 1024.0 * 1024.0) as i64
    } else if u.starts_with('G') {
        (val * 1024.0 * 1024.0 * 1024.0) as i64
    } else if u.starts_with('T') {
        (val * 1024.0 * 1024.0 * 1024.0 * 1024.0) as i64
    } else {
        val as i64
    }
}

fn safe_audio_fmt_rx() -> &'static Regex {
    static RX: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RX.get_or_init(|| Regex::new(r"(?i)^[a-z0-9]{1,12}$").expect("audio fmt rx"))
}

fn ytdlp_dest_rx() -> &'static Regex {
    static RX: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RX.get_or_init(|| {
        Regex::new(
            r#"(?i)(?:\[download\] Destination:\s+|\[Merger\] Merging formats into\s+"?|\[ExtractAudio\] Destination:\s+)(.+?)"?$"#,
        )
        .expect("ytdlp dest rx")
    })
}

fn ytdlp_progress_rx() -> &'static Regex {
    static RX: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RX.get_or_init(|| {
        Regex::new(
            r"(?i)\[download\]\s+([0-9]+(?:\.[0-9]+)?)%\s+of\s+~?\s*([0-9]+(?:\.[0-9]+)?)([KMGTP]?i?B)(?:\s+at\s+([0-9]+(?:\.[0-9]+)?)([KMGTP]?i?B)/s)?",
        )
        .expect("ytdlp progress rx")
    })
}

fn html_media_attr_rx() -> &'static Regex {
    static RX: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RX.get_or_init(|| {
        Regex::new(
            r#"(?i)(?:src|data-src|href|content)\s*=\s*["']([^"']+\.(?:jpg|jpeg|png|webp|gif|avif|bmp|mp4)(?:\?[^"']*)?)["']"#,
        )
        .expect("html media rx")
    })
}
