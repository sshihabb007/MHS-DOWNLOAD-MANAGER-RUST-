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
    AutoUpdater, DEFAULT_REPO_SLUG, GitHubReleaseAsset, InstallMode, PinnedVerifiedInstaller,
    ReleaseCheckOptions, UpdateCheckResult, compare_semver, is_newer_version,
    normalize_version_string, stamp_last_update_check_utc, tidy_old_update_artifacts,
};
