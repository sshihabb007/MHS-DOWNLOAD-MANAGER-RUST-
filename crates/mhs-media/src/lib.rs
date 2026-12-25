//! Layer 2 YouTube InnerTube resolver, Job-Object managed yt-dlp/ffmpeg/deno/gallery-dl helpers, 5 Debrid providers, Google Drive, XXE-proof RSS, and TOCTOU-safe auto-updater.

pub mod debrid;
pub mod gdrive;
pub mod helpers;
mod http_util;
pub mod innertube;
pub mod rss;
pub mod updater;

pub use debrid::{DebridAccountCheck, DebridEndpoints, DebridManager, DebridUnlockResult};
pub use gdrive::{GoogleDriveResolvedUrl, GoogleDriveResolver};
pub use helpers::{
    COMPATIBLE_FORMAT_SELECTOR, GalleryExecutionResult, HelperDownloadUpdate, HelperTool,
    HelperToolSources, HelperUpdateCallback, MAX_STDOUT_BUFFER_BYTES, MAX_STDOUT_LINE_BYTES,
    MediaHelpersManager, StdoutLineCallback, SubprocessOutput, TempSecretFile,
    YtDlpExecutionResult,
};
pub use innertube::{
    YouTubeCaptionTrack, YouTubeInnerTubeResolver, YouTubeResolvedStream, YouTubeStoryboardSpec,
    YouTubeStreamsReply, infer_resolution_from_itag, is_poisoned_web_googlevideo_url,
    is_real_googlevideo_domain, parse_resolution_number, sanitize_googlevideo_url,
    select_best_stream_pair,
};
pub use rss::{
    MAX_FEED_BYTES, MatchedRssItem, ParsedRssFeed, RssEntryItem, RssFeedManager, RssPollOutcome,
    extract_episode_identity_key,
};
pub use updater::{
    AutoUpdater, DEFAULT_REPO_SLUG, GitHubReleaseAsset, InstallMode,
    LATEST_USER_NOTIFICATION_GAP_SECS, LEGACY_REPO_SLUG, MAX_VERSION_HISTORY_ENTRIES,
    PinnedVerifiedInstaller, ReleaseCatalogEntry, ReleaseCatalogResult, ReleaseCheckOptions,
    UpdateCheckResult, UpdateCleanupReport, UpdateIntent, UpdateNotificationDecision,
    VERSION_HISTORY_FILE_NAME, VersionHistoryFile, VersionSwitchDirection, VersionSwitchRecord,
    apply_portable_in_place_swap, classify_version_switch, compare_semver,
    detect_current_install_mode, evaluate_auto_update_notification, is_newer_version,
    load_version_history, measure_update_staging_bytes, normalize_version_string,
    previous_switch_version, purge_stale_update_staging, record_version_switch, resolve_repo_slug,
    save_version_history, schedule_delete_tree_on_reboot, stamp_last_update_check_utc,
    tidy_old_update_artifacts,
};
