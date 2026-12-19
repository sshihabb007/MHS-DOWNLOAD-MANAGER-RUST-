//! Layer 1 streaming zero-buffering EBML/WebM/MKV muxer, flat-Vec ISO-BMFF muxer, and safe in-process archive extractor.

pub mod archive;
pub mod detect;
pub mod ebml;
pub mod isobmff;

use std::path::Path;

use mhs_core::error::{MhsError, MhsResult};
use mhs_win32::Win32Error;

pub use archive::{
    DEFAULT_MAX_DECOMPRESSED_BYTES, ExtractRequest, ExtractResult, MAX_COMPRESSION_RATIO,
    MAX_DIRECTORY_DEPTH, MAX_EXTRACTED_ENTRIES, RATIO_GRACE_BYTES, SafeArchiveExtractor,
    SubfolderMode, extract_archive, find_hatchzip_executable, find_seven_zip_executable,
    is_incomplete_split_volume,
};
pub use detect::{ContainerKind, MediaInspection, inspect_media_file};
pub use ebml::{
    EbmlFrameRef, EbmlTrackInfo, MAX_EBML_BLOCK_BYTES, MAX_EBML_RECURSION_DEPTH,
    MAX_MUXER_SAMPLES_PER_TRACK, MAX_WEBM_INFO_BYTES, MAX_WEBM_TRACKS_BYTES, ParsedEbmlStream,
    STREAM_COPY_BUFFER_BYTES, WebmOpusIndex, extract_webm_opus_frames, mux_webm_video_and_audio,
    mux_webm_video_with_mp4_aac_to_mkv, parse_ebml_index,
};
pub use isobmff::{
    IsoParsedMedia, IsoParsedTrack, IsoSampleRecord, MAX_METADATA_BUFFER_BYTES,
    MAX_PENDING_MOOF_TOTAL_BYTES, MuxOutcome, MuxStrategy, mux_isobmff_to_faststart_mp4,
    mux_media_auto, mux_mp4_video_with_webm_opus_to_mp4, parse_isobmff_tracks,
};

pub(crate) fn map_win32(err: Win32Error) -> MhsError {
    match err {
        Win32Error::Io { source, .. } => MhsError::Io(source),
        Win32Error::ReparsePointDetected(p) => MhsError::PathUnsafe(format!(
            "unsafe NTFS reparse point or junction detected: {p}"
        )),
        Win32Error::PathUnsafe(msg) => MhsError::PathUnsafe(msg),
        Win32Error::Fat32FileTooLarge {
            filesystem,
            root,
            required_bytes,
        } => MhsError::MuxerError(format!(
            "file size ({required_bytes} bytes) exceeds 4 GiB-1 limit on {filesystem} volume {root}"
        )),
        Win32Error::InsufficientDiskSpace {
            root,
            available_bytes,
            required_with_margin_bytes,
        } => MhsError::MuxerError(format!(
            "insufficient disk space on {root}: {available_bytes} bytes available, {required_with_margin_bytes} bytes required"
        )),
        other => MhsError::Io(std::io::Error::other(other.to_string())),
    }
}

pub(crate) fn ensure_safe_path(path: &Path) -> MhsResult<()> {
    if mhs_win32::has_reparse_point_in_path(path) {
        return Err(MhsError::PathUnsafe(format!(
            "unsafe NTFS reparse point or invalid path rejected: {}",
            path.display()
        )));
    }
    Ok(())
}
