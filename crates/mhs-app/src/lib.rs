//! Layer 3 AppKernel composition root, command bus, 60Hz ArcSwap UI snapshots, and unified legacy/modern CLI parser.

pub mod cli_args;
pub mod kernel;
pub mod snapshot;

pub use cli_args::{CliCommand, CliSubcommand, LaunchMode, ParsedCliArgs};
pub use kernel::{
    ActionOutcome, AddDownloadRequest, AppKernel, BatchCaptureRequest, BatchLinkEntry,
    StatusFilter, StatusItemView, TorrentInspectFileSummary, TorrentInspectSummary,
    build_verified_update_launch_args_for_dir, build_verified_update_launch_args_with_stage,
    check_for_updates_blocking, clean_update_staging_blocking, create_torrent_blocking,
    create_torrent_with_options, delete_item_files_safely,
    download_verify_and_apply_update_blocking, inspect_torrent_target_blocking,
    install_media_helper_blocking, list_releases_blocking, normalize_safe_capture_save_directory,
    probe_video_info_blocking, resolve_youtube_streams_blocking, switch_to_version_blocking,
    try_validate_local_torrent_file_path, validate_torrent_payload_bytes,
};
pub use mhs_media::{
    DEFAULT_REPO_SLUG, GitHubReleaseAsset, InstallMode, LATEST_USER_NOTIFICATION_GAP_SECS,
    ReleaseCatalogEntry, ReleaseCatalogResult, ReleaseCheckOptions, UpdateCheckResult,
    UpdateCleanupReport, UpdateIntent, UpdateNotificationDecision, VersionHistoryFile,
    VersionSwitchDirection, VersionSwitchRecord, YouTubeResolvedStream, YouTubeStreamsReply,
    classify_version_switch, compare_semver, detect_current_install_mode,
    evaluate_auto_update_notification, is_newer_version, load_version_history,
    measure_update_staging_bytes, normalize_version_string, previous_switch_version,
    record_version_switch, save_version_history, tidy_old_update_artifacts,
};
pub use snapshot::{
    CommandOutcome, DownloadRowView, EngineCommand, GrabbedUrlView, MIN_SNAPSHOT_INTERVAL,
    NetworkAdapterView, NetworkDiagnosticsReport, QueueSummaryView, RssEntryView, SnapshotBus,
    SnapshotWakeupHook, TorrentFileRowView, TorrentPeerRowView, TorrentTrackerRowView, UiEvent,
    UiSnapshot, UpdateInstallState, UpdateStatusView,
};
