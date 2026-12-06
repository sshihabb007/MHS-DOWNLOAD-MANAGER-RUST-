use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use mhs_core::error::{MhsError, MhsResult};
use uuid::Uuid;

use crate::detect::inspect_media_file;
use crate::{ensure_safe_path, map_win32};

/// Maximum `Info` (`0x1549A966`) element payload accepted (1 MiB).
pub const MAX_WEBM_INFO_BYTES: usize = 1024 * 1024;
/// Maximum `Tracks` (`0x1654AE6B`) element payload accepted (8 MiB).
pub const MAX_WEBM_TRACKS_BYTES: usize = 8 * 1024 * 1024;
/// Maximum EBML `SimpleBlock`/`Block` size accepted (32 MiB).
pub const MAX_EBML_BLOCK_BYTES: usize = 32 * 1024 * 1024;
/// Maximum sample/frame references indexed per track (5,000,000).
pub const MAX_MUXER_SAMPLES_PER_TRACK: usize = 5_000_000;
/// Maximum EBML container nesting depth inside clusters/tracks (32).
pub const MAX_EBML_RECURSION_DEPTH: usize = 32;
/// Reusable streaming I/O buffer size for Pass 2 frame payload copies (256 KiB).
pub const STREAM_COPY_BUFFER_BYTES: usize = 256 * 1024;

const MAX_CLUSTER_REL_MS: i64 = 2500;
const SEGMENT_UNKNOWN_SIZE: [u8; 8] = [0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];

// EBML / Matroska / WebM element IDs
const ID_EBML: u32 = 0x1A45_DFA3;
const ID_EBML_VERSION: u32 = 0x4286;
const ID_EBML_READ_VERSION: u32 = 0x42F7;
const ID_EBML_MAX_ID_LEN: u32 = 0x42F2;
const ID_EBML_MAX_SIZE_LEN: u32 = 0x42F3;
const ID_DOC_TYPE: u32 = 0x4282;
const ID_DOC_TYPE_VERSION: u32 = 0x4287;
const ID_DOC_TYPE_READ_VERSION: u32 = 0x4285;

const ID_SEGMENT: u32 = 0x1853_8067;
const ID_SEEK_HEAD: u32 = 0x114D_9B74;
const ID_INFO: u32 = 0x1549_A966;
const ID_TIMECODE_SCALE: u32 = 0x002A_D7B1;
const ID_MUXING_APP: u32 = 0x4D80;
const ID_WRITING_APP: u32 = 0x5741;

const ID_TRACKS: u32 = 0x1654_AE6B;
const ID_TRACK_ENTRY: u32 = 0xAE;
const ID_TRACK_NUMBER: u32 = 0xD7;
const ID_TRACK_UID: u32 = 0x73C5;
const ID_TRACK_TYPE: u32 = 0x83;
const ID_CODEC_ID: u32 = 0x86;
const ID_CODEC_PRIVATE: u32 = 0x63A2;
const ID_VIDEO: u32 = 0xE0;
const ID_PIXEL_WIDTH: u32 = 0xB0;
const ID_PIXEL_HEIGHT: u32 = 0xBA;
const ID_AUDIO: u32 = 0xE1;
const ID_CHANNELS: u32 = 0x9F;
const ID_SAMPLING_FREQ: u32 = 0xB5;
const ID_CONTENT_ENCODINGS: u32 = 0x6D80;
const ID_CONTENT_ENCODING: u32 = 0x6240;
const ID_CONTENT_ENCRYPTION: u32 = 0x5035;

const ID_CLUSTER: u32 = 0x1F43_B675;
const ID_CLUSTER_TIMECODE: u32 = 0xE7;
const ID_BLOCK_GROUP: u32 = 0xA0;
const ID_BLOCK: u32 = 0xA1;
const ID_SIMPLE_BLOCK: u32 = 0xA3;
const ID_REFERENCE_BLOCK: u32 = 0xFB;

const ID_CUES: u32 = 0x1C53_BB6B;
const ID_ATTACHMENTS: u32 = 0x1941_A469;
const ID_CHAPTERS: u32 = 0x1043_A770;
const ID_TAGS: u32 = 0x1254_C367;

/// Zero-payload-buffering reference to a single media frame inside a source container file.
///
/// Exact packed C layout: 24 bytes total (`8 + 8 + 4 + 1 + 1 + 1 + 1 = 24`, zero compiler padding).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EbmlFrameRef {
    pub file_offset: u64,
    pub ts_ms: i64,
    pub size: u32,
    pub source_idx: u8,
    pub track_num: u8,
    pub flags: u8,
    pub _pad: u8,
}

const _: () = assert!(std::mem::size_of::<EbmlFrameRef>() == 24);

/// Parsed track metadata from an EBML `TrackEntry` (`0xAE`).
#[derive(Debug, Clone, PartialEq)]
pub struct EbmlTrackInfo {
    pub track_number: u64,
    pub track_uid: Option<u64>,
    pub track_type: u8,
    pub codec_id: String,
    pub codec_private: Option<Vec<u8>>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub channels: Option<u8>,
    pub sample_rate_hz: Option<f64>,
    pub raw_track_entry: Vec<u8>,
}

/// Complete zero-payload index of an EBML/WebM/MKV stream.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedEbmlStream {
    pub doc_type: String,
    pub timecode_scale_ns: u64,
    pub is_encrypted_drm: bool,
    pub video_track: Option<EbmlTrackInfo>,
    pub audio_track: Option<EbmlTrackInfo>,
    pub frames: Vec<EbmlFrameRef>,
}

/// Extracted WebM `A_OPUS` metadata and frame byte-offset index for ISO-BMFF cross-muxing.
#[derive(Debug, Clone, PartialEq)]
pub struct WebmOpusIndex {
    pub codec_private: Vec<u8>,
    pub sample_rate_hz: f64,
    pub channels: u8,
    pub frames: Vec<EbmlFrameRef>,
}

pub(crate) struct EbmlStreamInspection {
    pub is_encrypted_drm: bool,
    pub has_video: bool,
    pub has_audio: bool,
}

#[derive(Debug, Clone, Copy)]
enum TrackSelection {
    All,
    VideoOnly,
    AudioOnly,
}

struct TempFileGuard {
    path: PathBuf,
    active: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, active: true }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Parses an EBML/WebM/MKV file without buffering frame payloads and returns track metadata + frame index.
pub fn parse_ebml_index(path: &Path) -> MhsResult<ParsedEbmlStream> {
    ensure_safe_path(path)?;
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    parse_ebml_from_file(&mut file, file_len, TrackSelection::All, true)
}

/// Indexes an `A_OPUS` WebM file's `OpusHead` CodecPrivate and frame byte offsets with zero payload RAM.
pub fn extract_webm_opus_frames(webm_path: &Path) -> MhsResult<WebmOpusIndex> {
    extract_webm_opus_frames_opt(webm_path)?.ok_or_else(|| {
        MhsError::MuxerError(format!(
            "WebM audio track in {} is not Opus",
            webm_path.display()
        ))
    })
}

pub(crate) fn extract_webm_opus_frames_opt(webm_path: &Path) -> MhsResult<Option<WebmOpusIndex>> {
    ensure_safe_path(webm_path)?;
    let mut file = File::open(webm_path)?;
    let file_len = file.metadata()?.len();
    let parsed = parse_ebml_from_file(&mut file, file_len, TrackSelection::AudioOnly, true)?;

    if parsed.is_encrypted_drm {
        return Err(MhsError::DrmProtected(format!(
            "DRM-encrypted WebM stream cannot be extracted: {}",
            webm_path.display()
        )));
    }

    let audio = parsed.audio_track.ok_or_else(|| {
        MhsError::MuxerError(format!(
            "no audio track found in WebM stream: {}",
            webm_path.display()
        ))
    })?;

    if !audio.codec_id.to_ascii_uppercase().contains("OPUS") {
        return Ok(None);
    }

    let codec_private = audio.codec_private.unwrap_or_default();
    let sample_rate_hz = audio.sample_rate_hz.unwrap_or(48_000.0);
    let channels = audio.channels.unwrap_or(2);

    Ok(Some(WebmOpusIndex {
        codec_private,
        sample_rate_hz,
        channels,
        frames: parsed.frames,
    }))
}

/// Muxes separate WebM video and WebM audio streams into a single interleaved `.webm` with zero payload buffering.
pub fn mux_webm_video_and_audio(
    video_path: &Path,
    audio_path: &Path,
    out_path: &Path,
) -> MhsResult<()> {
    ensure_safe_path(video_path)?;
    ensure_safe_path(audio_path)?;
    ensure_safe_path(out_path)?;

    let mut vid_file = File::open(video_path)?;
    let vid_len = vid_file.metadata()?.len();
    let vid_parsed = parse_ebml_from_file(&mut vid_file, vid_len, TrackSelection::VideoOnly, true)?;
    if vid_parsed.is_encrypted_drm {
        return Err(MhsError::DrmProtected(format!(
            "DRM-encrypted WebM video stream rejected: {}",
            video_path.display()
        )));
    }

    let mut aud_file = File::open(audio_path)?;
    let aud_len = aud_file.metadata()?.len();
    let aud_parsed = parse_ebml_from_file(&mut aud_file, aud_len, TrackSelection::AudioOnly, true)?;
    if aud_parsed.is_encrypted_drm {
        return Err(MhsError::DrmProtected(format!(
            "DRM-encrypted WebM audio stream rejected: {}",
            audio_path.display()
        )));
    }

    let vid_track = vid_parsed.video_track.ok_or_else(|| {
        MhsError::MuxerError(format!("no video track found in {}", video_path.display()))
    })?;
    let aud_track = aud_parsed.audio_track.ok_or_else(|| {
        MhsError::MuxerError(format!("no audio track found in {}", audio_path.display()))
    })?;

    if vid_parsed.frames.is_empty() {
        return Err(MhsError::MuxerError(format!(
            "no video frames found in {}",
            video_path.display()
        )));
    }
    if aud_parsed.frames.is_empty() {
        return Err(MhsError::MuxerError(format!(
            "no audio frames found in {}",
            audio_path.display()
        )));
    }

    let track1_entry = rewrite_ebml_track_entry_number(&vid_track.raw_track_entry, 1)?;
    let track2_entry = rewrite_ebml_track_entry_number(&aud_track.raw_track_entry, 2)?;

    let mut merged = Vec::with_capacity(vid_parsed.frames.len() + aud_parsed.frames.len());
    for mut f in vid_parsed.frames {
        f.source_idx = 0;
        f.track_num = 1;
        merged.push(f);
    }
    for mut f in aud_parsed.frames {
        f.source_idx = 1;
        f.track_num = 2;
        merged.push(f);
    }

    drop(vid_file);
    drop(aud_file);

    write_interleaved_ebml_streaming(
        video_path,
        audio_path,
        out_path,
        "webm",
        &track1_entry,
        &track2_entry,
        merged,
    )
}

/// Muxes WebM video with MP4 AAC audio frames into a Matroska (`.mkv`, `A_AAC`) file with zero payload buffering.
pub fn mux_webm_video_with_mp4_aac_to_mkv(
    webm_video_path: &Path,
    mp4_audio_path: &Path,
    out_path: &Path,
    aac_codec_private: &[u8],
    sample_rate_hz: f64,
    channels: u8,
    audio_frames: &[EbmlFrameRef],
) -> MhsResult<()> {
    ensure_safe_path(webm_video_path)?;
    ensure_safe_path(mp4_audio_path)?;
    ensure_safe_path(out_path)?;

    if audio_frames.len() > MAX_MUXER_SAMPLES_PER_TRACK {
        return Err(MhsError::MuxerError(format!(
            "audio frame count {} exceeds MAX_MUXER_SAMPLES_PER_TRACK ({MAX_MUXER_SAMPLES_PER_TRACK})",
            audio_frames.len()
        )));
    }
    if audio_frames.is_empty() {
        return Err(MhsError::MuxerError(
            "no AAC audio frames supplied for MKV mux".to_string(),
        ));
    }

    let mp4_inspection = inspect_media_file(mp4_audio_path)?;
    if mp4_inspection.is_encrypted_drm {
        return Err(MhsError::DrmProtected(format!(
            "DRM-encrypted MP4 audio stream rejected: {}",
            mp4_audio_path.display()
        )));
    }

    let mut vid_file = File::open(webm_video_path)?;
    let vid_len = vid_file.metadata()?.len();
    let vid_parsed = parse_ebml_from_file(&mut vid_file, vid_len, TrackSelection::VideoOnly, true)?;
    if vid_parsed.is_encrypted_drm {
        return Err(MhsError::DrmProtected(format!(
            "DRM-encrypted WebM video stream rejected: {}",
            webm_video_path.display()
        )));
    }

    let vid_track = vid_parsed.video_track.ok_or_else(|| {
        MhsError::MuxerError(format!(
            "no video track found in {}",
            webm_video_path.display()
        ))
    })?;
    if vid_parsed.frames.is_empty() {
        return Err(MhsError::MuxerError(format!(
            "no video frames found in {}",
            webm_video_path.display()
        )));
    }

    let track1_entry = rewrite_ebml_track_entry_number(&vid_track.raw_track_entry, 1)?;
    let asc = if aac_codec_private.is_empty() {
        &[0x11u8, 0x90u8][..]
    } else {
        aac_codec_private
    };
    let track2_entry = build_matroska_aac_track_entry(2, sample_rate_hz, channels, asc)?;

    let mut merged = Vec::with_capacity(vid_parsed.frames.len() + audio_frames.len());
    for mut f in vid_parsed.frames {
        f.source_idx = 0;
        f.track_num = 1;
        merged.push(f);
    }
    for &f in audio_frames {
        let mut normalized = f;
        normalized.source_idx = 1;
        normalized.track_num = 2;
        merged.push(normalized);
    }

    drop(vid_file);

    write_interleaved_ebml_streaming(
        webm_video_path,
        mp4_audio_path,
        out_path,
        "matroska",
        &track1_entry,
        &track2_entry,
        merged,
    )
}

pub(crate) fn inspect_ebml_stream_metadata(
    file: &mut File,
    file_len: u64,
) -> MhsResult<EbmlStreamInspection> {
    let parsed = parse_ebml_from_file(file, file_len, TrackSelection::All, false)?;
    Ok(EbmlStreamInspection {
        is_encrypted_drm: parsed.is_encrypted_drm,
        has_video: parsed.video_track.is_some(),
        has_audio: parsed.audio_track.is_some(),
    })
}

// ---------------------------------------------------------------------------
// Pass 1: Buffered Streaming Indexer (Zero Payload Allocation)
// ---------------------------------------------------------------------------

struct EbmlReader<R: Read + Seek> {
    inner: BufReader<R>,
    pos: u64,
}

impl<R: Read + Seek> EbmlReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner: BufReader::with_capacity(64 * 1024, inner),
            pos: 0,
        }
    }

    #[inline]
    fn pos(&self) -> u64 {
        self.pos
    }

    fn read_exact_stack(&mut self, buf: &mut [u8]) -> MhsResult<()> {
        self.inner.read_exact(buf)?;
        self.pos += buf.len() as u64;
        Ok(())
    }

    fn read_vec(&mut self, len: usize) -> MhsResult<Vec<u8>> {
        let mut buf = vec![0u8; len];
        self.read_exact_stack(&mut buf)?;
        Ok(buf)
    }

    fn seek_to(&mut self, target: u64) -> MhsResult<()> {
        if target == self.pos {
            return Ok(());
        }
        if target > self.pos {
            let delta = target - self.pos;
            if let Ok(signed) = i64::try_from(delta) {
                self.inner.seek_relative(signed)?;
            } else {
                self.inner.seek(SeekFrom::Start(target))?;
            }
        } else {
            let back = self.pos - target;
            if let Ok(signed) = i64::try_from(back) {
                self.inner.seek_relative(-signed)?;
            } else {
                self.inner.seek(SeekFrom::Start(target))?;
            }
        }
        self.pos = target;
        Ok(())
    }

    fn read_header(&mut self, limit: u64) -> MhsResult<Option<(u32, Option<u64>)>> {
        if self.pos >= limit {
            return Ok(None);
        }

        let mut b0 = [0u8; 1];
        self.read_exact_stack(&mut b0)?;
        if b0[0] == 0 {
            return Err(MhsError::MuxerError(
                "malformed EBML element ID VINT (leading zero byte)".to_string(),
            ));
        }
        let id_len = b0[0].leading_zeros() as usize + 1;
        if id_len > 4 {
            return Err(MhsError::MuxerError(format!(
                "malformed EBML element ID VINT length {id_len} > 4"
            )));
        }
        if self.pos.saturating_add((id_len - 1) as u64) >= limit {
            return Err(MhsError::MuxerError(
                "truncated EBML element header".to_string(),
            ));
        }

        let mut id = b0[0] as u32;
        if id_len > 1 {
            let mut rest = [0u8; 3];
            self.read_exact_stack(&mut rest[..id_len - 1])?;
            for &b in &rest[..id_len - 1] {
                id = (id << 8) | (b as u32);
            }
        }

        let mut s0 = [0u8; 1];
        self.read_exact_stack(&mut s0)?;
        if s0[0] == 0 {
            return Err(MhsError::MuxerError(
                "malformed EBML element size VINT (leading zero byte)".to_string(),
            ));
        }
        let sz_len = s0[0].leading_zeros() as usize + 1;
        if sz_len > 8 {
            return Err(MhsError::MuxerError(format!(
                "malformed EBML element size VINT length {sz_len} > 8"
            )));
        }
        if self.pos.saturating_add((sz_len - 1) as u64) > limit {
            return Err(MhsError::MuxerError(
                "truncated EBML element size VINT".to_string(),
            ));
        }

        let mask = if sz_len == 8 {
            0u64
        } else {
            (1u64 << (8 - sz_len)) - 1
        };
        let mut val = (s0[0] as u64) & mask;
        let mut all_ones = val == mask;

        if sz_len > 1 {
            let mut rest = [0u8; 7];
            self.read_exact_stack(&mut rest[..sz_len - 1])?;
            for &b in &rest[..sz_len - 1] {
                if b != 0xFF {
                    all_ones = false;
                }
                val = (val << 8) | (b as u64);
            }
        }

        if all_ones {
            return Ok(Some((id, None)));
        }
        if val > i64::MAX as u64 {
            return Err(MhsError::MuxerError(format!(
                "EBML element size {val} overflows i64"
            )));
        }
        Ok(Some((id, Some(val))))
    }
}

struct ClusterState {
    selection: TrackSelection,
    orig_video_track_num: Option<u64>,
    orig_audio_track_num: Option<u64>,
    timecode_scale_ns: u64,
    cluster_timecode: u64,
    video_count: usize,
    audio_count: usize,
    frames: Vec<EbmlFrameRef>,
}

fn parse_ebml_from_file(
    file: &mut File,
    file_len: u64,
    selection: TrackSelection,
    parse_clusters: bool,
) -> MhsResult<ParsedEbmlStream> {
    file.seek(SeekFrom::Start(0))?;
    let mut reader = EbmlReader::new(file);

    let mut doc_type = String::from("webm");
    let mut saw_ebml_hdr = false;
    let mut saw_segment = false;

    let mut timecode_scale_ns = 1_000_000u64;
    let mut is_encrypted_drm = false;
    let mut video_track: Option<EbmlTrackInfo> = None;
    let mut audio_track: Option<EbmlTrackInfo> = None;
    let mut frames = Vec::new();

    while reader.pos() < file_len {
        let Some((id, size_opt)) = reader.read_header(file_len)? else {
            break;
        };
        let content_start = reader.pos();

        if id == ID_EBML {
            let sz = require_bounded_size(
                size_opt,
                content_start,
                file_len,
                MAX_WEBM_INFO_BYTES,
                "EBML header",
            )?;
            let hdr_buf = reader.read_vec(sz)?;
            doc_type = parse_ebml_header_doc_type(&hdr_buf)?;
            saw_ebml_hdr = true;
            continue;
        }

        if id == ID_SEGMENT {
            if !saw_ebml_hdr {
                return Err(MhsError::MuxerError(
                    "EBML Segment encountered before EBML header".to_string(),
                ));
            }
            saw_segment = true;
            let seg_end = match size_opt {
                Some(sz) => content_start
                    .checked_add(sz)
                    .filter(|&end| end <= file_len)
                    .ok_or_else(|| {
                        MhsError::MuxerError("EBML Segment size overflows file bounds".to_string())
                    })?,
                None => file_len,
            };

            let mut cluster_state = ClusterState {
                selection,
                orig_video_track_num: None,
                orig_audio_track_num: None,
                timecode_scale_ns,
                cluster_timecode: 0,
                video_count: 0,
                audio_count: 0,
                frames: Vec::new(),
            };

            while reader.pos() < seg_end {
                let Some((child_id, child_size_opt)) = reader.read_header(seg_end)? else {
                    break;
                };
                let child_start = reader.pos();

                match child_id {
                    ID_INFO => {
                        let sz = require_bounded_size(
                            child_size_opt,
                            child_start,
                            seg_end,
                            MAX_WEBM_INFO_BYTES,
                            "EBML Info",
                        )?;
                        let buf = reader.read_vec(sz)?;
                        if let Some(scale) = parse_ebml_info(&buf)? {
                            timecode_scale_ns = scale;
                            cluster_state.timecode_scale_ns = scale;
                        }
                    }
                    ID_TRACKS => {
                        let sz = require_bounded_size(
                            child_size_opt,
                            child_start,
                            seg_end,
                            MAX_WEBM_TRACKS_BYTES,
                            "EBML Tracks",
                        )?;
                        let buf = reader.read_vec(sz)?;
                        parse_ebml_tracks(
                            &buf,
                            &mut video_track,
                            &mut audio_track,
                            &mut is_encrypted_drm,
                        )?;
                        cluster_state.orig_video_track_num =
                            video_track.as_ref().map(|t| t.track_number);
                        cluster_state.orig_audio_track_num =
                            audio_track.as_ref().map(|t| t.track_number);

                        if !parse_clusters {
                            break;
                        }
                        if is_encrypted_drm {
                            return Err(MhsError::DrmProtected(
                                "DRM-encrypted WebM/MKV track detected (ContentEncoding/ContentEncryption)".to_string(),
                            ));
                        }
                    }
                    ID_CLUSTER if parse_clusters => {
                        let cluster_end = match child_size_opt {
                            Some(sz) => Some(
                                child_start
                                    .checked_add(sz)
                                    .filter(|&end| end <= seg_end)
                                    .ok_or_else(|| {
                                        MhsError::MuxerError(
                                            "EBML Cluster size overflows Segment bounds"
                                                .to_string(),
                                        )
                                    })?,
                            ),
                            None => None,
                        };
                        cluster_state.cluster_timecode = 0;
                        let mut dummy_group_state = GroupFrameState::default();
                        parse_ebml_cluster(
                            &mut reader,
                            cluster_end,
                            seg_end,
                            &mut cluster_state,
                            &mut dummy_group_state,
                            0,
                        )?;
                        if let Some(end) = cluster_end {
                            reader.seek_to(end)?;
                        }
                    }
                    ID_CONTENT_ENCODING | ID_CONTENT_ENCRYPTION => {
                        is_encrypted_drm = true;
                        if parse_clusters {
                            return Err(MhsError::DrmProtected(
                                "DRM encryption element detected in EBML Segment".to_string(),
                            ));
                        }
                        let sz = require_finite_in_bounds(child_size_opt, child_start, seg_end)?;
                        reader.seek_to(child_start + sz)?;
                    }
                    _ => {
                        let sz = require_finite_in_bounds(child_size_opt, child_start, seg_end)?;
                        reader.seek_to(child_start + sz)?;
                    }
                }
            }

            frames = cluster_state.frames;
            break;
        }

        let sz = require_finite_in_bounds(size_opt, content_start, file_len)?;
        reader.seek_to(content_start + sz)?;
    }

    if !saw_ebml_hdr || !saw_segment {
        return Err(MhsError::MuxerError(
            "invalid EBML stream: missing EBML header or Segment".to_string(),
        ));
    }

    Ok(ParsedEbmlStream {
        doc_type,
        timecode_scale_ns,
        is_encrypted_drm,
        video_track,
        audio_track,
        frames,
    })
}

fn require_finite_in_bounds(size_opt: Option<u64>, start: u64, limit: u64) -> MhsResult<u64> {
    let sz = size_opt
        .ok_or_else(|| MhsError::MuxerError("unexpected unknown-size EBML element".to_string()))?;
    let end = start
        .checked_add(sz)
        .ok_or_else(|| MhsError::MuxerError("EBML element size offset overflow".to_string()))?;
    if end > limit {
        return Err(MhsError::MuxerError(format!(
            "EBML element end {end} exceeds container limit {limit}"
        )));
    }
    Ok(sz)
}

fn require_bounded_size(
    size_opt: Option<u64>,
    start: u64,
    limit: u64,
    max_bytes: usize,
    label: &str,
) -> MhsResult<usize> {
    let sz = size_opt
        .ok_or_else(|| MhsError::MuxerError(format!("{label} must have a known finite size")))?;
    if sz > max_bytes as u64 {
        return Err(MhsError::MuxerError(format!(
            "{label} size {sz} exceeds limit {max_bytes}"
        )));
    }
    let end = start
        .checked_add(sz)
        .ok_or_else(|| MhsError::MuxerError(format!("{label} size overflow")))?;
    if end > limit {
        return Err(MhsError::MuxerError(format!(
            "{label} extends past container bounds"
        )));
    }
    Ok(sz as usize)
}

fn read_ebml_header_slice(buf: &[u8], off: &mut usize) -> MhsResult<Option<(u32, usize)>> {
    if *off >= buf.len() {
        return Ok(None);
    }

    let b0 = buf[*off];
    *off += 1;
    if b0 == 0 {
        return Err(MhsError::MuxerError(
            "malformed EBML element ID VINT in metadata".to_string(),
        ));
    }
    let id_len = b0.leading_zeros() as usize + 1;
    if id_len > 4 || id_len - 1 > buf.len() - *off {
        return Err(MhsError::MuxerError(
            "invalid or truncated EBML element ID in metadata".to_string(),
        ));
    }
    let mut id = b0 as u32;
    for _ in 1..id_len {
        id = (id << 8) | (buf[*off] as u32);
        *off += 1;
    }

    if *off >= buf.len() {
        return Err(MhsError::MuxerError(
            "truncated EBML element size in metadata".to_string(),
        ));
    }
    let s0 = buf[*off];
    *off += 1;
    if s0 == 0 {
        return Err(MhsError::MuxerError(
            "malformed EBML element size VINT in metadata".to_string(),
        ));
    }
    let sz_len = s0.leading_zeros() as usize + 1;
    if sz_len > 8 || sz_len - 1 > buf.len() - *off {
        return Err(MhsError::MuxerError(
            "invalid or truncated EBML element size in metadata".to_string(),
        ));
    }

    let mask = if sz_len == 8 {
        0u64
    } else {
        (1u64 << (8 - sz_len)) - 1
    };
    let mut val = (s0 as u64) & mask;
    let mut all_ones = val == mask;
    for _ in 1..sz_len {
        let b = buf[*off];
        *off += 1;
        if b != 0xFF {
            all_ones = false;
        }
        val = (val << 8) | (b as u64);
    }
    if all_ones {
        return Err(MhsError::MuxerError(
            "unknown-size element not permitted inside bounded metadata".to_string(),
        ));
    }
    let sz = usize::try_from(val)
        .ok()
        .filter(|&n| n <= buf.len() - *off)
        .ok_or_else(|| {
            MhsError::MuxerError("EBML metadata child element exceeds parent buffer".to_string())
        })?;
    Ok(Some((id, sz)))
}

fn read_ebml_uint(slice: &[u8]) -> MhsResult<u64> {
    if slice.is_empty() {
        return Ok(0);
    }
    if slice.len() > 8 {
        return Err(MhsError::MuxerError(format!(
            "invalid EBML unsigned integer width {}",
            slice.len()
        )));
    }
    let mut val = 0u64;
    for &b in slice {
        val = (val << 8) | (b as u64);
    }
    Ok(val)
}

fn parse_ebml_header_doc_type(buf: &[u8]) -> MhsResult<String> {
    let mut doc_type = String::from("matroska");
    let mut off = 0usize;
    while let Some((id, sz)) = read_ebml_header_slice(buf, &mut off)? {
        if id == ID_DOC_TYPE {
            let raw = &buf[off..off + sz];
            let trimmed = raw
                .iter()
                .position(|&b| b == 0)
                .map_or(raw, |nul| &raw[..nul]);
            doc_type = String::from_utf8_lossy(trimmed).into_owned();
        }
        off += sz;
    }
    Ok(doc_type)
}

fn parse_ebml_info(buf: &[u8]) -> MhsResult<Option<u64>> {
    let mut scale_ns = None;
    let mut off = 0usize;
    while let Some((id, sz)) = read_ebml_header_slice(buf, &mut off)? {
        if id == ID_TIMECODE_SCALE {
            let val = read_ebml_uint(&buf[off..off + sz])?;
            if val > 0 && val <= i64::MAX as u64 {
                scale_ns = Some(val);
            }
        }
        off += sz;
    }
    Ok(scale_ns)
}

fn parse_ebml_tracks(
    buf: &[u8],
    video_track: &mut Option<EbmlTrackInfo>,
    audio_track: &mut Option<EbmlTrackInfo>,
    is_encrypted_drm: &mut bool,
) -> MhsResult<()> {
    let mut off = 0usize;
    while let Some((id, sz)) = read_ebml_header_slice(buf, &mut off)? {
        let slice = &buf[off..off + sz];
        if id == ID_TRACK_ENTRY {
            let info = inspect_single_track_entry(slice, is_encrypted_drm)?;
            if info.track_type == 1 && video_track.is_none() {
                *video_track = Some(info);
            } else if info.track_type == 2 && audio_track.is_none() {
                *audio_track = Some(info);
            }
        } else if id == ID_CONTENT_ENCODING || id == ID_CONTENT_ENCRYPTION {
            *is_encrypted_drm = true;
        } else if id == ID_CONTENT_ENCODINGS {
            scan_content_encodings_for_drm(slice, is_encrypted_drm, 1)?;
        }
        off += sz;
    }
    Ok(())
}

fn inspect_single_track_entry(
    entry: &[u8],
    is_encrypted_drm: &mut bool,
) -> MhsResult<EbmlTrackInfo> {
    let mut track_number = 0u64;
    let mut track_uid = None;
    let mut track_type = 0u8;
    let mut codec_id = String::new();
    let mut codec_private = None;
    let mut width = None;
    let mut height = None;
    let mut channels = None;
    let mut sample_rate_hz = None;

    let mut off = 0usize;
    while let Some((id, sz)) = read_ebml_header_slice(entry, &mut off)? {
        let sub = &entry[off..off + sz];
        match id {
            ID_TRACK_NUMBER => track_number = read_ebml_uint(sub)?,
            ID_TRACK_UID => track_uid = Some(read_ebml_uint(sub)?),
            ID_TRACK_TYPE => {
                let t = read_ebml_uint(sub)?;
                track_type = u8::try_from(t).unwrap_or(0);
            }
            ID_CODEC_ID => {
                let trimmed = sub
                    .iter()
                    .position(|&b| b == 0)
                    .map_or(sub, |nul| &sub[..nul]);
                codec_id = String::from_utf8_lossy(trimmed).into_owned();
            }
            ID_CODEC_PRIVATE => {
                codec_private = Some(sub.to_vec());
            }
            ID_VIDEO => {
                let mut v_off = 0usize;
                while let Some((vid_id, vid_sz)) = read_ebml_header_slice(sub, &mut v_off)? {
                    let v_sub = &sub[v_off..v_off + vid_sz];
                    if vid_id == ID_PIXEL_WIDTH {
                        width = u32::try_from(read_ebml_uint(v_sub)?).ok();
                    } else if vid_id == ID_PIXEL_HEIGHT {
                        height = u32::try_from(read_ebml_uint(v_sub)?).ok();
                    }
                    v_off += vid_sz;
                }
            }
            ID_AUDIO => {
                let mut a_off = 0usize;
                while let Some((aud_id, aud_sz)) = read_ebml_header_slice(sub, &mut a_off)? {
                    let a_sub = &sub[a_off..a_off + aud_sz];
                    if aud_id == ID_CHANNELS {
                        channels = u8::try_from(read_ebml_uint(a_sub)?).ok();
                    } else if aud_id == ID_SAMPLING_FREQ {
                        if a_sub.len() == 4 {
                            let val = f32::from_be_bytes(a_sub.try_into().expect("4 bytes"));
                            sample_rate_hz = Some(val as f64);
                        } else if a_sub.len() == 8 {
                            let val = f64::from_be_bytes(a_sub.try_into().expect("8 bytes"));
                            sample_rate_hz = Some(val);
                        }
                    }
                    a_off += aud_sz;
                }
            }
            ID_CONTENT_ENCODING | ID_CONTENT_ENCRYPTION => {
                *is_encrypted_drm = true;
            }
            ID_CONTENT_ENCODINGS => {
                scan_content_encodings_for_drm(sub, is_encrypted_drm, 1)?;
            }
            _ => {}
        }
        off += sz;
    }

    Ok(EbmlTrackInfo {
        track_number,
        track_uid,
        track_type,
        codec_id,
        codec_private,
        width,
        height,
        channels,
        sample_rate_hz,
        raw_track_entry: entry.to_vec(),
    })
}

fn scan_content_encodings_for_drm(
    buf: &[u8],
    is_encrypted_drm: &mut bool,
    depth: usize,
) -> MhsResult<()> {
    if depth > MAX_EBML_RECURSION_DEPTH {
        return Err(MhsError::MuxerError(format!(
            "EBML ContentEncodings recursion depth {depth} exceeds MAX_EBML_RECURSION_DEPTH ({MAX_EBML_RECURSION_DEPTH})"
        )));
    }
    let mut off = 0usize;
    while let Some((id, sz)) = read_ebml_header_slice(buf, &mut off)? {
        let sub = &buf[off..off + sz];
        if id == ID_CONTENT_ENCODING || id == ID_CONTENT_ENCRYPTION {
            *is_encrypted_drm = true;
        } else if id == ID_CONTENT_ENCODINGS {
            scan_content_encodings_for_drm(sub, is_encrypted_drm, depth + 1)?;
        }
        off += sz;
    }
    Ok(())
}

fn is_segment_level_id(id: u32) -> bool {
    matches!(
        id,
        ID_EBML
            | ID_SEGMENT
            | ID_SEEK_HEAD
            | ID_INFO
            | ID_TRACKS
            | ID_CLUSTER
            | ID_CUES
            | ID_ATTACHMENTS
            | ID_CHAPTERS
            | ID_TAGS
    )
}

#[derive(Default)]
struct GroupFrameState {
    frame_idx: Option<usize>,
    saw_reference: bool,
}

fn parse_ebml_cluster<R: Read + Seek>(
    reader: &mut EbmlReader<R>,
    cluster_end: Option<u64>,
    seg_end: u64,
    state: &mut ClusterState,
    group_state: &mut GroupFrameState,
    depth: usize,
) -> MhsResult<()> {
    if depth > MAX_EBML_RECURSION_DEPTH {
        return Err(MhsError::MuxerError(format!(
            "EBML recursion depth {depth} exceeds MAX_EBML_RECURSION_DEPTH ({MAX_EBML_RECURSION_DEPTH})"
        )));
    }

    let limit = cluster_end.unwrap_or(seg_end);

    while reader.pos() < limit {
        let before_hdr = reader.pos();
        let Some((id, size_opt)) = reader.read_header(limit)? else {
            break;
        };

        if depth == 0 && cluster_end.is_none() && is_segment_level_id(id) {
            reader.seek_to(before_hdr)?;
            return Ok(());
        }

        let content_start = reader.pos();

        match id {
            ID_CLUSTER_TIMECODE => {
                let sz =
                    require_bounded_size(size_opt, content_start, limit, 8, "Cluster Timecode")?;
                let mut tc_buf = [0u8; 8];
                reader.read_exact_stack(&mut tc_buf[..sz])?;
                let tc = read_ebml_uint(&tc_buf[..sz])?;
                if tc > i64::MAX as u64 {
                    return Err(MhsError::MuxerError(
                        "Cluster timecode overflows i64".to_string(),
                    ));
                }
                state.cluster_timecode = tc;
            }
            ID_SIMPLE_BLOCK | ID_BLOCK => {
                let sz = require_bounded_size(
                    size_opt,
                    content_start,
                    limit,
                    MAX_EBML_BLOCK_BYTES,
                    "EBML Block",
                )?;
                if sz < 4 {
                    return Err(MhsError::MuxerError(format!(
                        "EBML block size {sz} shorter than minimum 4-byte block header"
                    )));
                }

                let hdr_len = sz.min(11);
                let mut hdr = [0u8; 11];
                reader.read_exact_stack(&mut hdr[..hdr_len])?;

                let (blk_track_num, vint_len) = parse_block_track_vint(&hdr[..hdr_len])?;
                if vint_len + 3 > hdr_len {
                    return Err(MhsError::MuxerError(
                        "EBML block truncated before relative timecode and flags".to_string(),
                    ));
                }
                let rel_tc = i16::from_be_bytes([hdr[vint_len], hdr[vint_len + 1]]);
                let raw_flags = hdr[vint_len + 2];

                let blk_hdr_bytes = vint_len + 3;
                let payload_offset = content_start + blk_hdr_bytes as u64;
                let payload_size = (sz - blk_hdr_bytes) as u32;
                let abs_ms =
                    compute_abs_ms(state.cluster_timecode, rel_tc, state.timecode_scale_ns)?;
                let flags = if id == ID_SIMPLE_BLOCK {
                    raw_flags
                } else if depth > 0 && group_state.saw_reference {
                    raw_flags & !0x80
                } else {
                    raw_flags | 0x80
                };

                let is_video = state.orig_video_track_num == Some(blk_track_num)
                    && !matches!(state.selection, TrackSelection::AudioOnly);
                let is_audio = state.orig_audio_track_num == Some(blk_track_num)
                    && !matches!(state.selection, TrackSelection::VideoOnly);

                if is_video {
                    if state.video_count >= MAX_MUXER_SAMPLES_PER_TRACK {
                        return Err(MhsError::MuxerError(format!(
                            "video frame count exceeds MAX_MUXER_SAMPLES_PER_TRACK ({MAX_MUXER_SAMPLES_PER_TRACK})"
                        )));
                    }
                    state.video_count += 1;
                    let idx = state.frames.len();
                    state.frames.push(EbmlFrameRef {
                        file_offset: payload_offset,
                        ts_ms: abs_ms,
                        size: payload_size,
                        source_idx: 0,
                        track_num: u8::try_from(blk_track_num).unwrap_or(1),
                        flags,
                        _pad: 0,
                    });
                    if id == ID_BLOCK && depth > 0 {
                        group_state.frame_idx = Some(idx);
                    }
                } else if is_audio {
                    if state.audio_count >= MAX_MUXER_SAMPLES_PER_TRACK {
                        return Err(MhsError::MuxerError(format!(
                            "audio frame count exceeds MAX_MUXER_SAMPLES_PER_TRACK ({MAX_MUXER_SAMPLES_PER_TRACK})"
                        )));
                    }
                    state.audio_count += 1;
                    let idx = state.frames.len();
                    state.frames.push(EbmlFrameRef {
                        file_offset: payload_offset,
                        ts_ms: abs_ms,
                        size: payload_size,
                        source_idx: 0,
                        track_num: u8::try_from(blk_track_num).unwrap_or(2),
                        flags,
                        _pad: 0,
                    });
                    if id == ID_BLOCK && depth > 0 {
                        group_state.frame_idx = Some(idx);
                    }
                }

                reader.seek_to(content_start + sz as u64)?;
            }
            ID_BLOCK_GROUP => {
                let sz = require_bounded_size(
                    size_opt,
                    content_start,
                    limit,
                    MAX_EBML_BLOCK_BYTES + 65_536,
                    "EBML BlockGroup",
                )?;
                let group_end = content_start + sz as u64;
                let mut inner_group_state = GroupFrameState::default();
                parse_ebml_cluster(
                    reader,
                    Some(group_end),
                    seg_end,
                    state,
                    &mut inner_group_state,
                    depth + 1,
                )?;
                reader.seek_to(group_end)?;
            }
            ID_CLUSTER if cluster_end.is_some() => {
                let sz = require_finite_in_bounds(size_opt, content_start, limit)?;
                let nested_end = content_start + sz;
                let mut inner_group_state = GroupFrameState::default();
                parse_ebml_cluster(
                    reader,
                    Some(nested_end),
                    seg_end,
                    state,
                    &mut inner_group_state,
                    depth + 1,
                )?;
                reader.seek_to(nested_end)?;
            }
            ID_REFERENCE_BLOCK => {
                let sz = require_finite_in_bounds(size_opt, content_start, limit)?;
                if depth > 0 {
                    group_state.saw_reference = true;
                    if let Some(idx) = group_state.frame_idx
                        && let Some(frame) = state.frames.get_mut(idx)
                    {
                        frame.flags &= !0x80;
                    }
                }
                reader.seek_to(content_start + sz)?;
            }
            ID_CONTENT_ENCODING | ID_CONTENT_ENCRYPTION => {
                return Err(MhsError::DrmProtected(
                    "DRM encryption element encountered inside EBML Cluster".to_string(),
                ));
            }
            _ => {
                let sz = require_finite_in_bounds(size_opt, content_start, limit)?;
                reader.seek_to(content_start + sz)?;
            }
        }
    }

    Ok(())
}

fn parse_block_track_vint(hdr: &[u8]) -> MhsResult<(u64, usize)> {
    let b0 = *hdr
        .first()
        .ok_or_else(|| MhsError::MuxerError("empty EBML block header".to_string()))?;
    if b0 == 0 {
        return Err(MhsError::MuxerError(
            "malformed track number VINT in EBML block".to_string(),
        ));
    }
    let len = b0.leading_zeros() as usize + 1;
    if len > 8 || len > hdr.len() {
        return Err(MhsError::MuxerError(
            "invalid or truncated track number VINT in EBML block".to_string(),
        ));
    }
    let mask = if len == 8 {
        0u64
    } else {
        (1u64 << (8 - len)) - 1
    };
    let mut val = (b0 as u64) & mask;
    for &b in &hdr[1..len] {
        val = (val << 8) | (b as u64);
    }
    Ok((val, len))
}

fn compute_abs_ms(cluster_tc: u64, rel_tc: i16, timecode_scale_ns: u64) -> MhsResult<i64> {
    let total_tc = (cluster_tc as i128) + (rel_tc as i128);
    let scaled_ms = total_tc
        .checked_mul(timecode_scale_ns as i128)
        .map(|ns| ns / 1_000_000)
        .ok_or_else(|| MhsError::MuxerError("EBML timestamp arithmetic overflow".to_string()))?;
    i64::try_from(scaled_ms)
        .map_err(|_| MhsError::MuxerError("EBML timestamp exceeds i64 range".to_string()))
}

// ---------------------------------------------------------------------------
// Track Entry Rewriter & AAC Synthesizer
// ---------------------------------------------------------------------------

fn rewrite_ebml_track_entry_number(orig_entry: &[u8], new_track_num: u8) -> MhsResult<Vec<u8>> {
    let mut out = Vec::with_capacity(orig_entry.len() + 16);
    let mut off = 0usize;
    let mut saw_track_num = false;
    let mut saw_track_uid = false;

    while let Some((id, sz)) = read_ebml_header_slice(orig_entry, &mut off)? {
        let sub = &orig_entry[off..off + sz];
        if id == ID_TRACK_NUMBER {
            write_ebml_element(&mut out, ID_TRACK_NUMBER, &[new_track_num])?;
            saw_track_num = true;
        } else if id == ID_TRACK_UID {
            write_ebml_element(&mut out, ID_TRACK_UID, &[0, 0, 0, new_track_num])?;
            saw_track_uid = true;
        } else {
            write_ebml_element(&mut out, id, sub)?;
        }
        off += sz;
    }

    if !saw_track_num {
        write_ebml_element(&mut out, ID_TRACK_NUMBER, &[new_track_num])?;
    }
    if !saw_track_uid {
        write_ebml_element(&mut out, ID_TRACK_UID, &[0, 0, 0, new_track_num])?;
    }

    Ok(out)
}

fn build_matroska_aac_track_entry(
    track_num: u8,
    sample_rate_hz: f64,
    channels: u8,
    asc: &[u8],
) -> MhsResult<Vec<u8>> {
    let rate = if sample_rate_hz.is_finite() && sample_rate_hz > 0.0 {
        sample_rate_hz
    } else {
        44_100.0
    };
    let ch = channels.max(1);

    let mut audio_sub = Vec::with_capacity(24);
    write_ebml_element(&mut audio_sub, ID_SAMPLING_FREQ, &rate.to_be_bytes())?;
    write_ebml_element(&mut audio_sub, ID_CHANNELS, &[ch])?;

    let mut entry = Vec::with_capacity(64 + asc.len());
    write_ebml_element(&mut entry, ID_TRACK_NUMBER, &[track_num])?;
    write_ebml_element(&mut entry, ID_TRACK_UID, &[0, 0, 0, track_num])?;
    write_ebml_element(&mut entry, ID_TRACK_TYPE, &[2])?;
    write_ebml_element(&mut entry, ID_CODEC_ID, b"A_AAC")?;
    write_ebml_element(&mut entry, ID_CODEC_PRIVATE, asc)?;
    write_ebml_element(&mut entry, ID_AUDIO, &audio_sub)?;
    Ok(entry)
}

// ---------------------------------------------------------------------------
// Pass 2: Zero-Buffering Streaming Mux Writer & Atomic Promotion
// ---------------------------------------------------------------------------

fn write_interleaved_ebml_streaming(
    src0_path: &Path,
    src1_path: &Path,
    out_path: &Path,
    doc_type: &str,
    track1_entry: &[u8],
    track2_entry: &[u8],
    mut merged: Vec<EbmlFrameRef>,
) -> MhsResult<()> {
    merged.sort_by(|a, b| {
        a.ts_ms
            .cmp(&b.ts_ms)
            .then_with(|| a.track_num.cmp(&b.track_num))
    });

    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_safe_path(parent)?;
        fs::create_dir_all(parent)?;
        ensure_safe_path(parent)?;
    }

    let mut temp_os = out_path.as_os_str().to_os_string();
    temp_os.push(format!(".{}.mux.tmp", Uuid::new_v4().simple()));
    let temp_path = PathBuf::from(temp_os);
    ensure_safe_path(&temp_path)?;

    let temp_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)?;
    let mut temp_guard = TempFileGuard::new(temp_path.clone());

    {
        let src0 = File::open(src0_path)?;
        let src1 = File::open(src1_path)?;
        let src_lens = [src0.metadata()?.len(), src1.metadata()?.len()];
        let mut src_readers = [
            BufReader::with_capacity(STREAM_COPY_BUFFER_BYTES, src0),
            BufReader::with_capacity(STREAM_COPY_BUFFER_BYTES, src1),
        ];
        let mut src_cursors = [0u64, 0u64];

        for frame in &merged {
            let si = frame.source_idx as usize;
            if si >= 2 {
                return Err(MhsError::MuxerError(format!(
                    "invalid frame source index {}",
                    frame.source_idx
                )));
            }
            if frame.size as usize > MAX_EBML_BLOCK_BYTES {
                return Err(MhsError::MuxerError(format!(
                    "frame size {} exceeds MAX_EBML_BLOCK_BYTES ({MAX_EBML_BLOCK_BYTES})",
                    frame.size
                )));
            }
            let end = frame
                .file_offset
                .checked_add(frame.size as u64)
                .ok_or_else(|| MhsError::MuxerError("frame byte range overflow".to_string()))?;
            if end > src_lens[si] {
                return Err(MhsError::MuxerError(format!(
                    "frame range {}..{} exceeds source file {} length {}",
                    frame.file_offset, end, si, src_lens[si]
                )));
            }
        }

        let mut writer = BufWriter::with_capacity(STREAM_COPY_BUFFER_BYTES, temp_file);
        write_ebml_file_preamble(&mut writer, doc_type, track1_entry, track2_entry)?;

        let mut copy_buf = vec![0u8; STREAM_COPY_BUFFER_BYTES];
        let mut idx = 0usize;
        while idx < merged.len() {
            let cluster_base_ms = merged[idx].ts_ms.max(0);
            let mut tc_buf = [0u8; 8];
            let tc_len = encode_uint_be(cluster_base_ms as u64, &mut tc_buf);
            let (tc_sz_len, tc_sz_buf) = encode_ebml_size(tc_len as u64)?;
            let mut cluster_payload_len = (1 + tc_sz_len + tc_len) as u64;

            let start_idx = idx;
            while idx < merged.len() {
                let rel_ms = i128::from(merged[idx].ts_ms) - i128::from(cluster_base_ms);
                if rel_ms > i128::from(MAX_CLUSTER_REL_MS) && idx > start_idx {
                    break;
                }
                let blk_payload_len = 4u64 + merged[idx].size as u64;
                let (blk_sz_len, _) = encode_ebml_size(blk_payload_len)?;
                cluster_payload_len = cluster_payload_len
                    .checked_add(1 + blk_sz_len as u64 + blk_payload_len)
                    .ok_or_else(|| {
                        MhsError::MuxerError("Cluster payload size overflow".to_string())
                    })?;
                idx += 1;
            }

            write_ebml_id(&mut writer, ID_CLUSTER)?;
            write_ebml_size(&mut writer, cluster_payload_len)?;
            write_ebml_id(&mut writer, ID_CLUSTER_TIMECODE)?;
            writer.write_all(&tc_sz_buf[..tc_sz_len])?;
            writer.write_all(&tc_buf[..tc_len])?;

            for frame in &merged[start_idx..idx] {
                let rel_ms = i128::from(frame.ts_ms) - i128::from(cluster_base_ms);
                let rel_i16 = i16::try_from(rel_ms).map_err(|_| {
                    MhsError::MuxerError(format!(
                        "EBML SimpleBlock relative timestamp {rel_ms} ms exceeds i16 range ({}..={})",
                        i16::MIN,
                        i16::MAX
                    ))
                })?;
                let blk_payload_len = 4u64 + frame.size as u64;
                let (blk_sz_len, blk_sz_buf) = encode_ebml_size(blk_payload_len)?;

                writer.write_all(&[ID_SIMPLE_BLOCK as u8])?;
                writer.write_all(&blk_sz_buf[..blk_sz_len])?;

                let rel_be = rel_i16.to_be_bytes();
                let out_flags = frame.flags & 0x8F;
                let sb_hdr = [
                    0x80 | (frame.track_num & 0x7F),
                    rel_be[0],
                    rel_be[1],
                    out_flags,
                ];
                writer.write_all(&sb_hdr)?;

                if frame.size > 0 {
                    let si = frame.source_idx as usize;
                    seek_buffered(
                        &mut src_readers[si],
                        &mut src_cursors[si],
                        frame.file_offset,
                    )?;
                    let mut remaining = frame.size as usize;
                    while remaining > 0 {
                        let ask = remaining.min(copy_buf.len());
                        match src_readers[si].read(&mut copy_buf[..ask]) {
                            Ok(0) => {
                                return Err(MhsError::MuxerError(
                                    "unexpected EOF while streaming frame payload".to_string(),
                                ));
                            }
                            Ok(n) => {
                                writer.write_all(&copy_buf[..n])?;
                                src_cursors[si] += n as u64;
                                remaining -= n;
                            }
                            Err(ref e) if e.kind() == ErrorKind::Interrupted => continue,
                            Err(e) => return Err(MhsError::Io(e)),
                        }
                    }
                }
            }
        }

        writer.flush()?;
        let raw_temp = writer
            .into_inner()
            .map_err(|e| MhsError::Io(e.into_error()))?;
        raw_temp.sync_all()?;
    }

    ensure_safe_path(out_path)?;
    ensure_safe_path(&temp_path)?;
    mhs_win32::move_file_atomic(&temp_path, out_path).map_err(map_win32)?;
    temp_guard.disarm();
    Ok(())
}

fn seek_buffered(
    reader: &mut BufReader<File>,
    pos: &mut u64,
    target_offset: u64,
) -> io::Result<()> {
    if *pos == target_offset {
        return Ok(());
    }
    let delta = i128::from(target_offset) - i128::from(*pos);
    if let Ok(rel) = i64::try_from(delta)
        && rel != i64::MIN
    {
        reader.seek_relative(rel)?;
    } else {
        reader.seek(SeekFrom::Start(target_offset))?;
    }
    *pos = target_offset;
    Ok(())
}

fn write_ebml_file_preamble<W: Write>(
    writer: &mut W,
    doc_type: &str,
    track1_entry: &[u8],
    track2_entry: &[u8],
) -> MhsResult<()> {
    let mut ebml_hdr = Vec::with_capacity(48 + doc_type.len());
    write_ebml_element(&mut ebml_hdr, ID_EBML_VERSION, &[1])?;
    write_ebml_element(&mut ebml_hdr, ID_EBML_READ_VERSION, &[1])?;
    write_ebml_element(&mut ebml_hdr, ID_EBML_MAX_ID_LEN, &[4])?;
    write_ebml_element(&mut ebml_hdr, ID_EBML_MAX_SIZE_LEN, &[8])?;
    write_ebml_element(&mut ebml_hdr, ID_DOC_TYPE, doc_type.as_bytes())?;
    write_ebml_element(&mut ebml_hdr, ID_DOC_TYPE_VERSION, &[4])?;
    write_ebml_element(&mut ebml_hdr, ID_DOC_TYPE_READ_VERSION, &[2])?;
    write_ebml_element(writer, ID_EBML, &ebml_hdr)?;

    write_ebml_id(writer, ID_SEGMENT)?;
    writer.write_all(&SEGMENT_UNKNOWN_SIZE)?;

    let muxing_app = format!("MHS Download Manager {}", env!("CARGO_PKG_VERSION"));
    let mut info_buf = Vec::with_capacity(64 + muxing_app.len());
    write_ebml_element(&mut info_buf, ID_TIMECODE_SCALE, &[0x0F, 0x42, 0x40])?;
    write_ebml_element(&mut info_buf, ID_MUXING_APP, muxing_app.as_bytes())?;
    write_ebml_element(&mut info_buf, ID_WRITING_APP, b"mdm.exe")?;
    write_ebml_element(writer, ID_INFO, &info_buf)?;

    let mut tracks_buf = Vec::with_capacity(16 + track1_entry.len() + track2_entry.len());
    write_ebml_element(&mut tracks_buf, ID_TRACK_ENTRY, track1_entry)?;
    write_ebml_element(&mut tracks_buf, ID_TRACK_ENTRY, track2_entry)?;
    write_ebml_element(writer, ID_TRACKS, &tracks_buf)?;

    Ok(())
}

// ---------------------------------------------------------------------------
// EBML Low-Level Writers
// ---------------------------------------------------------------------------

fn encode_uint_be(val: u64, out: &mut [u8; 8]) -> usize {
    let mut len = 1usize;
    let mut probe = val >> 8;
    while probe > 0 {
        len += 1;
        probe >>= 8;
    }
    let mut v = val;
    for i in (0..len).rev() {
        out[i] = (v & 0xFF) as u8;
        v >>= 8;
    }
    len
}

fn encode_ebml_size(size: u64) -> MhsResult<(usize, [u8; 8])> {
    let mut buf = [0u8; 8];
    if size < 127 {
        buf[0] = (0x80 | size) as u8;
        Ok((1, buf))
    } else if size < 16_383 {
        buf[0] = (0x40 | (size >> 8)) as u8;
        buf[1] = (size & 0xFF) as u8;
        Ok((2, buf))
    } else if size < 2_097_151 {
        buf[0] = (0x20 | (size >> 16)) as u8;
        buf[1] = ((size >> 8) & 0xFF) as u8;
        buf[2] = (size & 0xFF) as u8;
        Ok((3, buf))
    } else if size < 268_435_455 {
        buf[0] = (0x10 | (size >> 24)) as u8;
        buf[1] = ((size >> 16) & 0xFF) as u8;
        buf[2] = ((size >> 8) & 0xFF) as u8;
        buf[3] = (size & 0xFF) as u8;
        Ok((4, buf))
    } else if size < ((1u64 << 56) - 1) {
        buf[0] = 0x01;
        buf[1] = ((size >> 48) & 0xFF) as u8;
        buf[2] = ((size >> 40) & 0xFF) as u8;
        buf[3] = ((size >> 32) & 0xFF) as u8;
        buf[4] = ((size >> 24) & 0xFF) as u8;
        buf[5] = ((size >> 16) & 0xFF) as u8;
        buf[6] = ((size >> 8) & 0xFF) as u8;
        buf[7] = (size & 0xFF) as u8;
        Ok((8, buf))
    } else {
        Err(MhsError::MuxerError(format!(
            "EBML size {size} exceeds 56-bit VINT limit"
        )))
    }
}

fn write_ebml_id<W: Write>(writer: &mut W, id: u32) -> MhsResult<()> {
    if id <= 0xFF {
        writer.write_all(&[id as u8])?;
    } else if id <= 0xFFFF {
        writer.write_all(&[(id >> 8) as u8, id as u8])?;
    } else if id <= 0xFF_FFFF {
        writer.write_all(&[(id >> 16) as u8, (id >> 8) as u8, id as u8])?;
    } else {
        writer.write_all(&id.to_be_bytes())?;
    }
    Ok(())
}

fn write_ebml_size<W: Write>(writer: &mut W, size: u64) -> MhsResult<()> {
    let (len, buf) = encode_ebml_size(size)?;
    writer.write_all(&buf[..len])?;
    Ok(())
}

fn write_ebml_element<W: Write>(writer: &mut W, id: u32, payload: &[u8]) -> MhsResult<()> {
    write_ebml_id(writer, id)?;
    write_ebml_size(writer, payload.len() as u64)?;
    if !payload.is_empty() {
        writer.write_all(payload)?;
    }
    Ok(())
}
