//! Layer 3 AppKernel composition root, command bus, 60Hz ArcSwap UI snapshots, and unified legacy/modern CLI parser.

pub mod cli_args;
pub mod kernel;
pub mod snapshot;

pub use cli_args::{CliCommand, CliSubcommand, LaunchMode, ParsedCliArgs};
pub use kernel::{
    ActionOutcome, AddDownloadRequest, AppKernel, BatchCaptureRequest, BatchLinkEntry,
    StatusFilter, StatusItemView, TorrentInspectFileSummary, TorrentInspectSummary,
    build_verified_update_launch_args_for_dir, check_for_updates_blocking, create_torrent_blocking,
    create_torrent_with_options, delete_item_files_safely,
    download_verify_and_apply_update_blocking, inspect_torrent_target_blocking,
    install_media_helper_blocking, normalize_safe_capture_save_directory,
    probe_video_info_blocking, resolve_youtube_streams_blocking,
    try_validate_local_torrent_file_path, validate_torrent_payload_bytes,
};
pub use mhs_media::{
    GitHubReleaseAsset, InstallMode, ReleaseCheckOptions, UpdateCheckResult, YouTubeResolvedStream,
    YouTubeStreamsReply,
};
pub use snapshot::{
    CommandOutcome, DownloadRowView, EngineCommand, GrabbedUrlView, MIN_SNAPSHOT_INTERVAL,
    NetworkAdapterView, NetworkDiagnosticsReport, QueueSummaryView, RssEntryView, SnapshotBus,
    SnapshotWakeupHook, TorrentFileRowView, TorrentPeerRowView, TorrentTrackerRowView, UiEvent,
    UiSnapshot, UpdateInstallState, UpdateStatusView,
};
