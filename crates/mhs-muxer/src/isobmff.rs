use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use mhs_core::error::{MhsError, MhsResult};
use uuid::Uuid;

use crate::detect::{ContainerKind, inspect_media_file};
use crate::ebml::{
    EbmlFrameRef, MAX_MUXER_SAMPLES_PER_TRACK, STREAM_COPY_BUFFER_BYTES, WebmOpusIndex,
    extract_webm_opus_frames, extract_webm_opus_frames_opt, mux_webm_video_and_audio,
    mux_webm_video_with_mp4_aac_to_mkv,
};
use crate::{ensure_safe_path, map_win32};

/// Maximum metadata box (`moov` / single `moof`) buffer size accepted (128 MiB).
pub const MAX_METADATA_BUFFER_BYTES: usize = 128 * 1024 * 1024;
/// Maximum total buffered `moof` bytes awaiting `mdat` in fragmented MP4 streams (96 MiB).
pub const MAX_PENDING_MOOF_TOTAL_BYTES: usize = 96 * 1024 * 1024;
/// Maximum number of `trak` boxes accepted in a single ISO-BMFF container.
pub const MAX_MP4_TRACKS: usize = 32;
/// Maximum cumulative sample records accepted across all tracks and fragments.
pub const MAX_TOTAL_MUXER_SAMPLES: usize = 5_000_000;

const MAX_STSD_ENTRIES: u32 = 1024;
const MAX_CHUNK_SAMPLES: usize = 64;
const MAX_UPFRONT_RESERVE_SAMPLES: usize = 65_536;

/// Zero-heap-pointer compact sample reference for ISO-BMFF (`stbl` and `moof`/`trun`) tracks.
///
/// Exact packed C layout: 24 bytes total (`8 + 4 + 4 + 4 + 1 + 3 = 24`, zero implicit padding).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IsoSampleRecord {
    pub file_offset: u64,
    pub size: u32,
    pub duration: u32,
    pub cts_offset: i32,
    pub is_sync: u8,
    pub _pad: [u8; 3],
}

const _: () = assert!(std::mem::size_of::<IsoSampleRecord>() == 24);

/// Parsed ISO-BMFF track metadata and flat sample index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsoParsedTrack {
    pub track_id: u32,
    pub handler_type: String,
    pub sample_entry_fourcc: String,
    pub timescale: u32,
    pub width: u32,
    pub height: u32,
    pub channels: u16,
    pub raw_stsd_box: Vec<u8>,
    pub aac_audio_specific_config: Option<Vec<u8>>,
    pub trex_default_duration: u32,
    pub trex_default_size: u32,
    pub trex_default_flags: u32,
    pub samples: Vec<IsoSampleRecord>,
}

/// Complete parsed ISO-BMFF container metadata and per-track sample tables.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IsoParsedMedia {
    pub tracks: Vec<IsoParsedTrack>,
    pub is_fragmented: bool,
}

impl IsoParsedMedia {
    /// Returns the first track matching the 4-character handler type (`"vide"` or `"soun"`).
    pub fn find_track(&self, handler_type: &str) -> Option<&IsoParsedTrack> {
        self.tracks
            .iter()
            .find(|track| track.handler_type == handler_type)
    }

    /// Returns the first video (`"vide"`) track, if present.
    pub fn video_track(&self) -> Option<&IsoParsedTrack> {
        self.find_track("vide")
    }

    /// Returns the first audio (`"soun"`) track, if present.
    pub fn audio_track(&self) -> Option<&IsoParsedTrack> {
        self.find_track("soun")
    }
}

/// Routing strategy chosen by [`mux_media_auto`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MuxStrategy {
    FastStartMp4,
    FastStartMp4WithOpus,
    Webm,
    MatroskaWithAac,
    CopiedVideoUnchanged,
}

/// Result returned by [`mux_media_auto`] describing the final written path and mux strategy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MuxOutcome {
    pub output_path: PathBuf,
    pub strategy: MuxStrategy,
}

// ---------------------------------------------------------------------------
// RAII Temp Guard & Atomic Output Helpers
// ---------------------------------------------------------------------------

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

fn with_atomic_mux_output<F>(out_path: &Path, write_fn: F) -> MhsResult<()>
where
    F: FnOnce(File) -> MhsResult<File>,
{
    ensure_safe_path(out_path)?;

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

    let finished_file = write_fn(temp_file)?;
    finished_file.sync_all()?;
    drop(finished_file);

    ensure_safe_path(out_path)?;
    ensure_safe_path(&temp_path)?;
    mhs_win32::move_file_atomic(&temp_path, out_path).map_err(map_win32)?;
    temp_guard.disarm();
    Ok(())
}

fn safe_copy_if_distinct_paths(src_path: &Path, dst_path: &Path) -> MhsResult<()> {
    ensure_safe_path(src_path)?;
    ensure_safe_path(dst_path)?;

    if src_path.exists()
        && let (Ok(left), Ok(right)) = (
            mhs_win32::get_long_path_no_verbatim(src_path),
            mhs_win32::get_long_path_no_verbatim(dst_path),
        )
        && left
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&right.as_os_str().to_string_lossy())
    {
        return Ok(());
    }

    with_atomic_mux_output(dst_path, |temp_file| {
        ensure_safe_path(src_path)?;
        let mut src = File::open(src_path)?;
        let mut writer = BufWriter::with_capacity(STREAM_COPY_BUFFER_BYTES, temp_file);
        let mut copy_buf = vec![0u8; STREAM_COPY_BUFFER_BYTES];
        loop {
            match src.read(&mut copy_buf) {
                Ok(0) => break,
                Ok(n) => writer.write_all(&copy_buf[..n])?,
                Err(ref e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(MhsError::Io(e)),
            }
        }
        writer.flush()?;
        writer
            .into_inner()
            .map_err(|e| MhsError::Io(e.into_error()))
    })
}

// ---------------------------------------------------------------------------
// Public Parsing, Muxing & Auto-Routing Entrypoints
// ---------------------------------------------------------------------------

/// Parses progressive (`moov`/`stbl`) and fragmented (`moov`/`mvex` + `moof`/`mdat`) ISO-BMFF tracks.
///
/// Fails closed on NTFS reparse points (`MhsError::PathUnsafe`), DRM protection boxes/entries
/// (`pssh`, `encv`, `enca` -> `MhsError::DrmProtected`), and oversized/malformed tables (`MhsError::MuxerError`).
pub fn parse_isobmff_tracks(path: &Path) -> MhsResult<IsoParsedMedia> {
    ensure_safe_path(path)?;

    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut media = IsoParsedMedia::default();
    let mut track_idx_by_id: HashMap<u32, usize> = HashMap::new();
    let mut pending_moofs: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut pending_moof_total_bytes: u64 = 0;
    let mut total_samples: usize = 0;

    let mut pos: u64 = 0;
    while pos + 8 <= file_len {
        file.seek(SeekFrom::Start(pos))?;
        let Some((box_size, box_type, hdr_len)) =
            read_iso_box_header_from_file(&mut file, file_len - pos)?
        else {
            break;
        };
        let payload_size = box_size - hdr_len as u64;

        match &box_type {
            b"pssh" => {
                return Err(MhsError::DrmProtected(format!(
                    "DRM-protected MP4 stream rejected (top-level pssh box): {}",
                    path.display()
                )));
            }
            b"moov" => {
                let moov_len = usize::try_from(payload_size)
                    .ok()
                    .filter(|&n| n <= MAX_METADATA_BUFFER_BYTES)
                    .ok_or_else(|| {
                        MhsError::MuxerError(format!(
                            "MP4 moov box size ({payload_size} bytes) exceeds 128 MiB limit"
                        ))
                    })?;
                let mut moov_buf = vec![0u8; moov_len];
                file.read_exact(&mut moov_buf)?;
                parse_moov_buf(
                    &moov_buf,
                    file_len,
                    &mut media,
                    &mut track_idx_by_id,
                    &mut total_samples,
                    path,
                )?;
            }
            b"moof" => {
                media.is_fragmented = true;
                if payload_size > MAX_METADATA_BUFFER_BYTES as u64 {
                    return Err(MhsError::MuxerError(format!(
                        "MP4 moof box size ({payload_size} bytes) exceeds 128 MiB limit"
                    )));
                }
                let next_pending = pending_moof_total_bytes
                    .checked_add(payload_size)
                    .ok_or_else(|| {
                        MhsError::MuxerError("MP4 pending moof size overflow".to_string())
                    })?;
                if next_pending > MAX_PENDING_MOOF_TOTAL_BYTES as u64 {
                    return Err(MhsError::MuxerError(format!(
                        "MP4 pending moof total ({next_pending} bytes) exceeds 96 MiB limit"
                    )));
                }
                let moof_len = payload_size as usize;
                let mut moof_buf = vec![0u8; moof_len];
                file.read_exact(&mut moof_buf)?;
                if moof_contains_pssh(&moof_buf) {
                    return Err(MhsError::DrmProtected(format!(
                        "DRM-protected fMP4 stream rejected (pssh inside moof): {}",
                        path.display()
                    )));
                }
                pending_moofs.push((pos, moof_buf));
                pending_moof_total_bytes = next_pending;
            }
            b"mdat" if !pending_moofs.is_empty() => {
                let mdat_payload_start = pos
                    .checked_add(hdr_len as u64)
                    .ok_or_else(|| MhsError::MuxerError("MP4 mdat offset overflow".to_string()))?;
                for (moof_start, moof_buf) in pending_moofs.drain(..) {
                    parse_moof_fragment(
                        &moof_buf,
                        moof_start,
                        mdat_payload_start,
                        file_len,
                        &mut media.tracks,
                        &track_idx_by_id,
                        &mut total_samples,
                    )?;
                }
                pending_moof_total_bytes = 0;
            }
            _ => {}
        }

        pos = match pos.checked_add(box_size) {
            Some(next) if next > pos => next,
            _ => break,
        };
    }

    Ok(media)
}

/// Muxes separate progressive or fragmented MP4/M4A video and audio files into a flattened FastStart MP4.
///
/// Builds `moov` once in a single `Vec<u8>` buffer, patches 64-bit `co64` chunk offsets in-place,
/// and streams sample payloads via a single reusable 256 KiB copy buffer into `<out>.<uuid>.mux.tmp`.
pub fn mux_isobmff_to_faststart_mp4(
    video_path: &Path,
    audio_path: &Path,
    out_path: &Path,
) -> MhsResult<()> {
    ensure_safe_path(video_path)?;
    ensure_safe_path(audio_path)?;
    ensure_safe_path(out_path)?;

    let vid_media = parse_isobmff_tracks(video_path)?;
    let aud_media = parse_isobmff_tracks(audio_path)?;

    let vid_track = vid_media.video_track().ok_or_else(|| {
        MhsError::MuxerError(format!("no video track found in {}", video_path.display()))
    })?;
    if vid_track.samples.is_empty() || vid_track.raw_stsd_box.is_empty() {
        return Err(MhsError::MuxerError(format!(
            "no decodable video samples found in {}",
            video_path.display()
        )));
    }

    let aud_track = aud_media.audio_track().ok_or_else(|| {
        MhsError::MuxerError(format!("no audio track found in {}", audio_path.display()))
    })?;
    if aud_track.samples.is_empty() || aud_track.raw_stsd_box.is_empty() {
        return Err(MhsError::MuxerError(format!(
            "no decodable audio samples found in {}",
            audio_path.display()
        )));
    }

    write_faststart_dual_track_mp4(video_path, vid_track, audio_path, aud_track, out_path)
}

/// Muxes an MP4 video track with a WebM `A_OPUS` audio track into a FastStart MP4 (`Opus` + `dOps`).
///
/// Streams Opus payloads directly from the source WebM file offsets using zero intermediate payload files
/// and rejects laced WebM Opus frames (`(flags & 0x06) != 0`) cleanly with `MhsError::MuxerError`.
pub fn mux_mp4_video_with_webm_opus_to_mp4(
    mp4_video_path: &Path,
    webm_audio_path: &Path,
    out_path: &Path,
) -> MhsResult<()> {
    ensure_safe_path(mp4_video_path)?;
    ensure_safe_path(webm_audio_path)?;
    ensure_safe_path(out_path)?;

    let opus_index = extract_webm_opus_frames(webm_audio_path)?;
    mux_mp4_video_with_webm_opus_index_to_mp4(
        mp4_video_path,
        webm_audio_path,
        &opus_index,
        out_path,
    )
}

fn mux_mp4_video_with_webm_opus_index_to_mp4(
    mp4_video_path: &Path,
    webm_audio_path: &Path,
    opus_index: &WebmOpusIndex,
    out_path: &Path,
) -> MhsResult<()> {
    let vid_media = parse_isobmff_tracks(mp4_video_path)?;
    let vid_track = vid_media.video_track().ok_or_else(|| {
        MhsError::MuxerError(format!(
            "no video track found in {}",
            mp4_video_path.display()
        ))
    })?;
    if vid_track.samples.is_empty() || vid_track.raw_stsd_box.is_empty() {
        return Err(MhsError::MuxerError(format!(
            "no decodable video samples found in {}",
            mp4_video_path.display()
        )));
    }

    if opus_index.frames.is_empty() {
        return Err(MhsError::MuxerError(format!(
            "no Opus audio frames found in {}",
            webm_audio_path.display()
        )));
    }

    let mut opus_samples = Vec::with_capacity(opus_index.frames.len());
    for (idx, frame) in opus_index.frames.iter().enumerate() {
        if (frame.flags & 0x06) != 0 {
            return Err(MhsError::MuxerError(format!(
                "laced WebM Opus frame at index {idx} (flags=0x{:02x}) cannot be muxed into ISO-BMFF",
                frame.flags
            )));
        }
        let next_ts_ms = if idx + 1 < opus_index.frames.len() {
            opus_index.frames[idx + 1].ts_ms
        } else {
            frame.ts_ms.saturating_add(20)
        };
        let delta_ms = next_ts_ms.saturating_sub(frame.ts_ms).clamp(5, 120);
        let dur_ticks = ((delta_ms * 48_000) / 1000).max(1) as u32;

        opus_samples.push(IsoSampleRecord {
            file_offset: frame.file_offset,
            size: frame.size,
            duration: dur_ticks,
            cts_offset: 0,
            is_sync: 1,
            _pad: [0; 3],
        });
    }

    let (raw_stsd_box, out_channels) = build_isobmff_opus_stsd_box(
        &opus_index.codec_private,
        opus_index.channels,
        opus_index.sample_rate_hz,
    );

    let opus_track = IsoParsedTrack {
        track_id: 2,
        handler_type: String::from("soun"),
        sample_entry_fourcc: String::from("Opus"),
        timescale: 48_000,
        width: 0,
        height: 0,
        channels: u16::from(out_channels),
        raw_stsd_box,
        aac_audio_specific_config: None,
        trex_default_duration: 0,
        trex_default_size: 0,
        trex_default_flags: 0,
        samples: opus_samples,
    };

    write_faststart_dual_track_mp4(
        mp4_video_path,
        vid_track,
        webm_audio_path,
        &opus_track,
        out_path,
    )
}

/// Automatically routes video + audio muxing across MP4/M4A, WebM, Opus, and MKV/AAC combinations.
///
/// Matches `MehediMediaMuxer.MuxShihabVideoAndAudio`:
/// - Rejects DRM-protected inputs (`MhsError::DrmProtected`).
/// - Copies video unchanged when video already contains audio or the pair is unsupported.
/// - `MP4 + MP4` -> `<stem>.mp4` (FastStart MP4)
/// - `MP4 + WebM-Opus` -> `<stem>.mp4` (FastStart MP4 with `Opus`/`dOps`)
/// - `WebM + WebM` -> `<stem>.webm` (streaming WebM)
/// - `WebM + MP4-AAC` -> `<stem>.mkv` (Matroska `A_AAC`)
pub fn mux_media_auto(
    video_path: &Path,
    audio_path: &Path,
    out_path: &Path,
) -> MhsResult<MuxOutcome> {
    ensure_safe_path(video_path)?;
    ensure_safe_path(audio_path)?;
    ensure_safe_path(out_path)?;

    if out_path.file_name().is_none() || out_path.file_stem().is_none() {
        return Err(MhsError::MuxerError(format!(
            "requested mux output path must have a file name: {}",
            out_path.display()
        )));
    }

    let vid_info = inspect_media_file(video_path)?;
    let aud_info = inspect_media_file(audio_path)?;

    if vid_info.is_encrypted_drm || aud_info.is_encrypted_drm {
        return Err(MhsError::DrmProtected(
            "Encrypted DRM media stream cannot be muxed (DRM protections are respected)."
                .to_string(),
        ));
    }

    if (vid_info.has_video && vid_info.has_audio) || !vid_info.has_video || !aud_info.has_audio {
        safe_copy_if_distinct_paths(video_path, out_path)?;
        return Ok(MuxOutcome {
            output_path: out_path.to_path_buf(),
            strategy: MuxStrategy::CopiedVideoUnchanged,
        });
    }

    match (vid_info.container, aud_info.container) {
        (ContainerKind::Mp4, ContainerKind::Mp4) => {
            let final_mp4 = out_path.with_extension("mp4");
            mux_isobmff_to_faststart_mp4(video_path, audio_path, &final_mp4)?;
            Ok(MuxOutcome {
                output_path: final_mp4,
                strategy: MuxStrategy::FastStartMp4,
            })
        }
        (ContainerKind::Mp4, ContainerKind::Webm) => {
            if let Some(opus_index) = extract_webm_opus_frames_opt(audio_path)? {
                let final_mp4 = out_path.with_extension("mp4");
                mux_mp4_video_with_webm_opus_index_to_mp4(
                    video_path,
                    audio_path,
                    &opus_index,
                    &final_mp4,
                )?;
                Ok(MuxOutcome {
                    output_path: final_mp4,
                    strategy: MuxStrategy::FastStartMp4WithOpus,
                })
            } else {
                safe_copy_if_distinct_paths(video_path, out_path)?;
                Ok(MuxOutcome {
                    output_path: out_path.to_path_buf(),
                    strategy: MuxStrategy::CopiedVideoUnchanged,
                })
            }
        }
        (ContainerKind::Webm, ContainerKind::Webm) => {
            let final_webm = out_path.with_extension("webm");
            mux_webm_video_and_audio(video_path, audio_path, &final_webm)?;
            Ok(MuxOutcome {
                output_path: final_webm,
                strategy: MuxStrategy::Webm,
            })
        }
        (ContainerKind::Webm, ContainerKind::Mp4) => {
            let parsed_aud = parse_isobmff_tracks(audio_path)?;
            let Some(aac_track) = parsed_aud.audio_track() else {
                safe_copy_if_distinct_paths(video_path, out_path)?;
                return Ok(MuxOutcome {
                    output_path: out_path.to_path_buf(),
                    strategy: MuxStrategy::CopiedVideoUnchanged,
                });
            };
            if aac_track.samples.is_empty() || aac_track.sample_entry_fourcc != "mp4a" {
                safe_copy_if_distinct_paths(video_path, out_path)?;
                return Ok(MuxOutcome {
                    output_path: out_path.to_path_buf(),
                    strategy: MuxStrategy::CopiedVideoUnchanged,
                });
            }

            let scale = u64::from(aac_track.timescale.max(1));
            let mut accum_ticks: u128 = 0;
            let mut audio_frames = Vec::with_capacity(aac_track.samples.len());
            for smp in &aac_track.samples {
                let pts_ms_u128 = (accum_ticks * 1000) / u128::from(scale);
                let pts_ms = i64::try_from(pts_ms_u128).map_err(|_| {
                    MhsError::MuxerError("AAC timestamp overflows i64 milliseconds".to_string())
                })?;
                audio_frames.push(EbmlFrameRef {
                    file_offset: smp.file_offset,
                    ts_ms: pts_ms,
                    size: smp.size,
                    source_idx: 1,
                    track_num: 2,
                    flags: 0x80,
                    _pad: 0,
                });
                let dur = if smp.duration > 0 { smp.duration } else { 1024 };
                accum_ticks += u128::from(dur);
            }

            let asc = aac_track
                .aac_audio_specific_config
                .as_deref()
                .unwrap_or(&[0x11, 0x90]);
            let sample_rate_hz = f64::from(aac_track.timescale.max(1));
            let channels = u8::try_from(aac_track.channels.clamp(1, 255)).unwrap_or(2);
            let final_mkv = out_path.with_extension("mkv");

            mux_webm_video_with_mp4_aac_to_mkv(
                video_path,
                audio_path,
                &final_mkv,
                asc,
                sample_rate_hz,
                channels,
                &audio_frames,
            )?;

            Ok(MuxOutcome {
                output_path: final_mkv,
                strategy: MuxStrategy::MatroskaWithAac,
            })
        }
        _ => {
            safe_copy_if_distinct_paths(video_path, out_path)?;
            Ok(MuxOutcome {
                output_path: out_path.to_path_buf(),
                strategy: MuxStrategy::CopiedVideoUnchanged,
            })
        }
    }
}

// ---------------------------------------------------------------------------
// ISO-BMFF Box Readers & Metadata Parsers
// ---------------------------------------------------------------------------

#[inline]
fn read_be_u16(buf: &[u8], off: usize) -> Option<u16> {
    let bytes: [u8; 2] = buf.get(off..off + 2)?.try_into().ok()?;
    Some(u16::from_be_bytes(bytes))
}

#[inline]
fn read_be_u32(buf: &[u8], off: usize) -> Option<u32> {
    let bytes: [u8; 4] = buf.get(off..off + 4)?.try_into().ok()?;
    Some(u32::from_be_bytes(bytes))
}

#[inline]
fn read_be_u64(buf: &[u8], off: usize) -> Option<u64> {
    let bytes: [u8; 8] = buf.get(off..off + 8)?.try_into().ok()?;
    Some(u64::from_be_bytes(bytes))
}

fn read_iso_box_header_from_file(
    file: &mut File,
    max_rem: u64,
) -> MhsResult<Option<(u64, [u8; 4], usize)>> {
    if max_rem < 8 {
        return Ok(None);
    }
    let mut hdr = [0u8; 8];
    file.read_exact(&mut hdr)?;
    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let box_type = [hdr[4], hdr[5], hdr[6], hdr[7]];
    let is_meta_box = &box_type == b"moov" || &box_type == b"moof";

    if size32 == 1 {
        if max_rem < 16 {
            if is_meta_box {
                return Err(MhsError::MuxerError(format!(
                    "truncated extended 64-bit {} box header",
                    String::from_utf8_lossy(&box_type)
                )));
            }
            return Ok(None);
        }
        let mut ext = [0u8; 8];
        file.read_exact(&mut ext)?;
        let size64 = u64::from_be_bytes(ext);
        if size64 < 16 {
            return Ok(None);
        }
        let payload_size = size64 - 16;
        if is_meta_box && payload_size > MAX_METADATA_BUFFER_BYTES as u64 {
            return Err(MhsError::MuxerError(format!(
                "MP4 {} box size ({payload_size} bytes) exceeds 128 MiB limit",
                String::from_utf8_lossy(&box_type)
            )));
        }
        if size64 > max_rem {
            if is_meta_box {
                return Err(MhsError::MuxerError(format!(
                    "truncated MP4 {} box exceeds file length",
                    String::from_utf8_lossy(&box_type)
                )));
            }
            return Ok(None);
        }
        Ok(Some((size64, box_type, 16)))
    } else if size32 == 0 {
        let payload_size = max_rem - 8;
        if is_meta_box && payload_size > MAX_METADATA_BUFFER_BYTES as u64 {
            return Err(MhsError::MuxerError(format!(
                "MP4 {} box size ({payload_size} bytes) exceeds 128 MiB limit",
                String::from_utf8_lossy(&box_type)
            )));
        }
        Ok(Some((max_rem, box_type, 8)))
    } else {
        let size = u64::from(size32);
        if size < 8 {
            return Ok(None);
        }
        let payload_size = size - 8;
        if is_meta_box && payload_size > MAX_METADATA_BUFFER_BYTES as u64 {
            return Err(MhsError::MuxerError(format!(
                "MP4 {} box size ({payload_size} bytes) exceeds 128 MiB limit",
                String::from_utf8_lossy(&box_type)
            )));
        }
        if size > max_rem {
            if is_meta_box {
                return Err(MhsError::MuxerError(format!(
                    "truncated MP4 {} box exceeds file length",
                    String::from_utf8_lossy(&box_type)
                )));
            }
            return Ok(None);
        }
        Ok(Some((size, box_type, 8)))
    }
}

fn read_iso_box_from_slice(buf: &[u8], off: usize) -> Option<(usize, [u8; 4], usize)> {
    let rem = buf.len().checked_sub(off)?;
    if rem < 8 {
        return None;
    }
    let size32 = read_be_u32(buf, off)?;
    let box_type = [buf[off + 4], buf[off + 5], buf[off + 6], buf[off + 7]];

    if size32 == 1 {
        if rem < 16 {
            return None;
        }
        let size64 = read_be_u64(buf, off + 8)?;
        if size64 < 16 || size64 > rem as u64 {
            return None;
        }
        Some((size64 as usize, box_type, 16))
    } else if size32 == 0 {
        Some((rem, box_type, 8))
    } else {
        let size = size32 as usize;
        if size < 8 || size > rem {
            return None;
        }
        Some((size, box_type, 8))
    }
}

fn moof_contains_pssh(moof_buf: &[u8]) -> bool {
    let mut off = 0usize;
    while let Some((box_len, box_type, hdr_len)) = read_iso_box_from_slice(moof_buf, off) {
        if &box_type == b"pssh" {
            return true;
        }
        if &box_type == b"traf" {
            let traf = &moof_buf[off + hdr_len..off + box_len];
            let mut t_off = 0usize;
            while let Some((t_len, t_type, _)) = read_iso_box_from_slice(traf, t_off) {
                if &t_type == b"pssh" {
                    return true;
                }
                t_off += t_len;
            }
        }
        off += box_len;
    }
    false
}

struct TrexDefaults {
    track_id: u32,
    default_duration: u32,
    default_size: u32,
    default_flags: u32,
}

fn parse_moov_buf(
    moov_buf: &[u8],
    file_len: u64,
    media: &mut IsoParsedMedia,
    track_idx_by_id: &mut HashMap<u32, usize>,
    total_samples: &mut usize,
    source_path: &Path,
) -> MhsResult<()> {
    let mut deferred_trex = Vec::new();
    let mut off = 0usize;

    while let Some((box_len, box_type, hdr_len)) = read_iso_box_from_slice(moov_buf, off) {
        let payload = &moov_buf[off + hdr_len..off + box_len];
        match &box_type {
            b"pssh" => {
                return Err(MhsError::DrmProtected(format!(
                    "DRM-protected MP4 stream rejected (pssh inside moov): {}",
                    source_path.display()
                )));
            }
            b"trak" => {
                if media.tracks.len() >= MAX_MP4_TRACKS {
                    return Err(MhsError::MuxerError(format!(
                        "MP4 track count exceeds MAX_MP4_TRACKS ({MAX_MP4_TRACKS})"
                    )));
                }
                let track = parse_single_trak(payload, file_len, total_samples, source_path)?;
                let idx = media.tracks.len();
                if track.track_id > 0 {
                    track_idx_by_id.entry(track.track_id).or_insert(idx);
                }
                media.tracks.push(track);
            }
            b"mvex" => {
                media.is_fragmented = true;
                parse_mvex_buf(payload, &mut deferred_trex, source_path)?;
            }
            _ => {}
        }
        off += box_len;
    }

    for trex in deferred_trex {
        if let Some(&idx) = track_idx_by_id.get(&trex.track_id)
            && let Some(track) = media.tracks.get_mut(idx)
        {
            track.trex_default_duration = trex.default_duration;
            track.trex_default_size = trex.default_size;
            track.trex_default_flags = trex.default_flags;
        }
    }

    Ok(())
}

fn parse_mvex_buf(
    mvex_buf: &[u8],
    out_trex: &mut Vec<TrexDefaults>,
    source_path: &Path,
) -> MhsResult<()> {
    let mut off = 0usize;
    while let Some((box_len, box_type, hdr_len)) = read_iso_box_from_slice(mvex_buf, off) {
        let payload = &mvex_buf[off + hdr_len..off + box_len];
        if &box_type == b"pssh" {
            return Err(MhsError::DrmProtected(format!(
                "DRM-protected MP4 stream rejected (pssh inside mvex): {}",
                source_path.display()
            )));
        }
        if &box_type == b"trex" && payload.len() >= 24 {
            out_trex.push(TrexDefaults {
                track_id: read_be_u32(payload, 4).unwrap_or(0),
                default_duration: read_be_u32(payload, 12).unwrap_or(0),
                default_size: read_be_u32(payload, 16).unwrap_or(0),
                default_flags: read_be_u32(payload, 20).unwrap_or(0),
            });
        }
        off += box_len;
    }
    Ok(())
}

fn parse_single_trak(
    trak_buf: &[u8],
    file_len: u64,
    total_samples: &mut usize,
    source_path: &Path,
) -> MhsResult<IsoParsedTrack> {
    let mut track = IsoParsedTrack {
        track_id: 0,
        handler_type: String::new(),
        sample_entry_fourcc: String::new(),
        timescale: 1000,
        width: 0,
        height: 0,
        channels: 2,
        raw_stsd_box: Vec::new(),
        aac_audio_specific_config: None,
        trex_default_duration: 0,
        trex_default_size: 0,
        trex_default_flags: 0,
        samples: Vec::new(),
    };

    let mut off = 0usize;
    while let Some((box_len, box_type, hdr_len)) = read_iso_box_from_slice(trak_buf, off) {
        let payload = &trak_buf[off + hdr_len..off + box_len];
        if &box_type == b"tkhd" && payload.len() >= 84 {
            let version = payload[0];
            if version == 1 && payload.len() >= 96 {
                track.track_id = read_be_u32(payload, 20).unwrap_or(0);
                track.width = read_be_u32(payload, 88).unwrap_or(0) >> 16;
                track.height = read_be_u32(payload, 92).unwrap_or(0) >> 16;
            } else {
                track.track_id = read_be_u32(payload, 12).unwrap_or(0);
                track.width = read_be_u32(payload, 76).unwrap_or(0) >> 16;
                track.height = read_be_u32(payload, 80).unwrap_or(0) >> 16;
            }
        } else if &box_type == b"mdia" {
            parse_mdia_buf(payload, file_len, &mut track, total_samples, source_path)?;
        }
        off += box_len;
    }

    Ok(track)
}

fn parse_mdia_buf(
    mdia_buf: &[u8],
    file_len: u64,
    track: &mut IsoParsedTrack,
    total_samples: &mut usize,
    source_path: &Path,
) -> MhsResult<()> {
    let mut off = 0usize;
    while let Some((box_len, box_type, hdr_len)) = read_iso_box_from_slice(mdia_buf, off) {
        let payload = &mdia_buf[off + hdr_len..off + box_len];
        if &box_type == b"mdhd" && payload.len() >= 20 {
            let version = payload[0];
            let ts = if version == 1 && payload.len() >= 24 {
                read_be_u32(payload, 20).unwrap_or(1000)
            } else {
                read_be_u32(payload, 12).unwrap_or(1000)
            };
            if ts > 0 {
                track.timescale = ts;
            }
        } else if &box_type == b"hdlr" && payload.len() >= 12 {
            track.handler_type = String::from_utf8_lossy(&payload[8..12]).into_owned();
        } else if &box_type == b"minf" {
            parse_minf_buf(payload, file_len, track, total_samples, source_path)?;
        }
        off += box_len;
    }
    Ok(())
}

fn parse_minf_buf(
    minf_buf: &[u8],
    file_len: u64,
    track: &mut IsoParsedTrack,
    total_samples: &mut usize,
    source_path: &Path,
) -> MhsResult<()> {
    let mut off = 0usize;
    while let Some((box_len, box_type, hdr_len)) = read_iso_box_from_slice(minf_buf, off) {
        if &box_type == b"stbl" {
            parse_stbl_buf(
                &minf_buf[off + hdr_len..off + box_len],
                file_len,
                track,
                total_samples,
                source_path,
            )?;
        }
        off += box_len;
    }
    Ok(())
}

fn parse_stbl_buf(
    stbl_buf: &[u8],
    file_len: u64,
    track: &mut IsoParsedTrack,
    total_samples: &mut usize,
    source_path: &Path,
) -> MhsResult<()> {
    let mut durations: Vec<u32> = Vec::new();
    let mut cts_offsets: Vec<i32> = Vec::new();
    let mut sync_samples: Option<Vec<u32>> = None;
    let mut sample_sizes: Vec<u32> = Vec::new();
    let mut chunk_offsets: Vec<u64> = Vec::new();
    let mut stsc_entries: Vec<(u32, u32)> = Vec::new();

    let mut off = 0usize;
    while let Some((box_len, box_type, hdr_len)) = read_iso_box_from_slice(stbl_buf, off) {
        let payload = &stbl_buf[off + hdr_len..off + box_len];
        match &box_type {
            b"stsd" => {
                track.raw_stsd_box = stbl_buf[off..off + box_len].to_vec();
                if payload.len() >= 16 {
                    let entry_count = read_be_u32(payload, 4).unwrap_or(0).min(MAX_STSD_ENTRIES);
                    let mut e_off = 8usize;
                    for entry_idx in 0..entry_count {
                        let Some((entry_len, entry_fourcc, entry_hdr)) =
                            read_iso_box_from_slice(payload, e_off)
                        else {
                            break;
                        };
                        if &entry_fourcc == b"encv" || &entry_fourcc == b"enca" {
                            return Err(MhsError::DrmProtected(format!(
                                "DRM-protected sample entry '{}' in {}",
                                String::from_utf8_lossy(&entry_fourcc),
                                source_path.display()
                            )));
                        }
                        if entry_idx == 0 {
                            track.sample_entry_fourcc =
                                String::from_utf8_lossy(&entry_fourcc).into_owned();
                            let entry_pay = &payload[e_off + entry_hdr..e_off + entry_len];
                            if track.handler_type == "vide"
                                && (track.width == 0 || track.height == 0)
                                && entry_pay.len() >= 28
                            {
                                track.width = u32::from(read_be_u16(entry_pay, 24).unwrap_or(0));
                                track.height = u32::from(read_be_u16(entry_pay, 26).unwrap_or(0));
                            }
                            if track.handler_type == "soun" && entry_pay.len() >= 28 {
                                let ch = read_be_u16(entry_pay, 16).unwrap_or(2);
                                if ch > 0 {
                                    track.channels = ch;
                                }
                            }
                            if &entry_fourcc == b"mp4a" {
                                track.aac_audio_specific_config =
                                    Some(extract_esds_audio_specific_config(entry_pay));
                            }
                        }
                        e_off += entry_len;
                    }
                }
            }
            b"stts" if payload.len() >= 8 => {
                let entry_count = read_be_u32(payload, 4).unwrap_or(0);
                if u64::from(entry_count) * 8 > (payload.len() - 8) as u64 {
                    return Err(MhsError::MuxerError("truncated MP4 stts table".to_string()));
                }
                let mut cur = 8usize;
                for _ in 0..entry_count {
                    let count = read_be_u32(payload, cur).unwrap_or(0);
                    let delta = read_be_u32(payload, cur + 4).unwrap_or(0);
                    let next_len =
                        durations.len().checked_add(count as usize).ok_or_else(|| {
                            MhsError::MuxerError("MP4 stts count overflow".to_string())
                        })?;
                    if next_len > MAX_MUXER_SAMPLES_PER_TRACK
                        || total_samples.saturating_add(next_len) > MAX_TOTAL_MUXER_SAMPLES
                    {
                        return Err(MhsError::MuxerError(format!(
                            "MP4 stts sample count {next_len} exceeds muxer sample budget ({MAX_TOTAL_MUXER_SAMPLES})"
                        )));
                    }
                    durations.resize(next_len, delta);
                    cur += 8;
                }
            }
            b"ctts" if payload.len() >= 8 => {
                let entry_count = read_be_u32(payload, 4).unwrap_or(0);
                if u64::from(entry_count) * 8 > (payload.len() - 8) as u64 {
                    return Err(MhsError::MuxerError("truncated MP4 ctts table".to_string()));
                }
                let mut cur = 8usize;
                for _ in 0..entry_count {
                    let count = read_be_u32(payload, cur).unwrap_or(0);
                    let offset = read_be_u32(payload, cur + 4).unwrap_or(0) as i32;
                    let next_len =
                        cts_offsets
                            .len()
                            .checked_add(count as usize)
                            .ok_or_else(|| {
                                MhsError::MuxerError("MP4 ctts count overflow".to_string())
                            })?;
                    if next_len > MAX_MUXER_SAMPLES_PER_TRACK
                        || total_samples.saturating_add(next_len) > MAX_TOTAL_MUXER_SAMPLES
                    {
                        return Err(MhsError::MuxerError(format!(
                            "MP4 ctts sample count {next_len} exceeds muxer sample budget ({MAX_TOTAL_MUXER_SAMPLES})"
                        )));
                    }
                    cts_offsets.resize(next_len, offset);
                    cur += 8;
                }
            }
            b"stss" if payload.len() >= 8 => {
                let entry_count = read_be_u32(payload, 4).unwrap_or(0);
                if entry_count as usize > MAX_MUXER_SAMPLES_PER_TRACK {
                    return Err(MhsError::MuxerError(format!(
                        "MP4 stss entry count {entry_count} exceeds MAX_MUXER_SAMPLES_PER_TRACK ({MAX_MUXER_SAMPLES_PER_TRACK})"
                    )));
                }
                if u64::from(entry_count) * 4 > (payload.len() - 8) as u64 {
                    return Err(MhsError::MuxerError("truncated MP4 stss table".to_string()));
                }
                let mut list =
                    Vec::with_capacity((entry_count as usize).min(MAX_UPFRONT_RESERVE_SAMPLES));
                let mut cur = 8usize;
                for _ in 0..entry_count {
                    list.push(read_be_u32(payload, cur).unwrap_or(0));
                    cur += 4;
                }
                if !list.windows(2).all(|w| w[0] <= w[1]) {
                    list.sort_unstable();
                }
                sync_samples = Some(list);
            }
            b"stsz" if payload.len() >= 12 => {
                let uniform_size = read_be_u32(payload, 4).unwrap_or(0);
                let sample_count = read_be_u32(payload, 8).unwrap_or(0);
                if sample_count as usize > MAX_MUXER_SAMPLES_PER_TRACK {
                    return Err(MhsError::MuxerError(format!(
                        "MP4 stsz sample count {sample_count} exceeds MAX_MUXER_SAMPLES_PER_TRACK ({MAX_MUXER_SAMPLES_PER_TRACK})"
                    )));
                }
                let next_total = total_samples
                    .checked_add(sample_count as usize)
                    .ok_or_else(|| {
                        MhsError::MuxerError("MP4 total sample count overflow".to_string())
                    })?;
                if next_total > MAX_TOTAL_MUXER_SAMPLES {
                    return Err(MhsError::MuxerError(format!(
                        "MP4 total sample count {next_total} exceeds MAX_TOTAL_MUXER_SAMPLES ({MAX_TOTAL_MUXER_SAMPLES})"
                    )));
                }
                if uniform_size > 0 {
                    let claimed_bytes = u64::from(sample_count)
                        .checked_mul(u64::from(uniform_size))
                        .ok_or_else(|| {
                            MhsError::MuxerError("MP4 stsz uniform size overflow".to_string())
                        })?;
                    if claimed_bytes > file_len {
                        return Err(MhsError::MuxerError(format!(
                            "MP4 stsz uniform payload ({claimed_bytes} bytes) exceeds file length ({file_len} bytes)"
                        )));
                    }
                    sample_sizes.resize(sample_count as usize, uniform_size);
                } else {
                    if u64::from(sample_count) * 4 > (payload.len() - 12) as u64 {
                        return Err(MhsError::MuxerError("truncated MP4 stsz table".to_string()));
                    }
                    sample_sizes.reserve((sample_count as usize).min(MAX_UPFRONT_RESERVE_SAMPLES));
                    let mut cur = 12usize;
                    for _ in 0..sample_count {
                        sample_sizes.push(read_be_u32(payload, cur).unwrap_or(0));
                        cur += 4;
                    }
                }
            }
            b"stco" if payload.len() >= 8 => {
                let entry_count = read_be_u32(payload, 4).unwrap_or(0);
                if entry_count as usize > MAX_MUXER_SAMPLES_PER_TRACK {
                    return Err(MhsError::MuxerError(format!(
                        "MP4 stco chunk count {entry_count} exceeds MAX_MUXER_SAMPLES_PER_TRACK ({MAX_MUXER_SAMPLES_PER_TRACK})"
                    )));
                }
                if u64::from(entry_count) * 4 > (payload.len() - 8) as u64 {
                    return Err(MhsError::MuxerError("truncated MP4 stco table".to_string()));
                }
                chunk_offsets.reserve((entry_count as usize).min(MAX_UPFRONT_RESERVE_SAMPLES));
                let mut cur = 8usize;
                for _ in 0..entry_count {
                    chunk_offsets.push(u64::from(read_be_u32(payload, cur).unwrap_or(0)));
                    cur += 4;
                }
            }
            b"co64" if payload.len() >= 8 => {
                let entry_count = read_be_u32(payload, 4).unwrap_or(0);
                if entry_count as usize > MAX_MUXER_SAMPLES_PER_TRACK {
                    return Err(MhsError::MuxerError(format!(
                        "MP4 co64 chunk count {entry_count} exceeds MAX_MUXER_SAMPLES_PER_TRACK ({MAX_MUXER_SAMPLES_PER_TRACK})"
                    )));
                }
                if u64::from(entry_count) * 8 > (payload.len() - 8) as u64 {
                    return Err(MhsError::MuxerError("truncated MP4 co64 table".to_string()));
                }
                chunk_offsets.reserve((entry_count as usize).min(MAX_UPFRONT_RESERVE_SAMPLES));
                let mut cur = 8usize;
                for _ in 0..entry_count {
                    chunk_offsets.push(read_be_u64(payload, cur).unwrap_or(0));
                    cur += 8;
                }
            }
            b"stsc" if payload.len() >= 8 => {
                let entry_count = read_be_u32(payload, 4).unwrap_or(0);
                if entry_count as usize > MAX_MUXER_SAMPLES_PER_TRACK {
                    return Err(MhsError::MuxerError(format!(
                        "MP4 stsc entry count {entry_count} exceeds MAX_MUXER_SAMPLES_PER_TRACK ({MAX_MUXER_SAMPLES_PER_TRACK})"
                    )));
                }
                if u64::from(entry_count) * 12 > (payload.len() - 8) as u64 {
                    return Err(MhsError::MuxerError("truncated MP4 stsc table".to_string()));
                }
                stsc_entries.reserve((entry_count as usize).min(MAX_UPFRONT_RESERVE_SAMPLES));
                let mut cur = 8usize;
                for _ in 0..entry_count {
                    let first_chunk = read_be_u32(payload, cur).unwrap_or(0);
                    let samples_per_chunk = read_be_u32(payload, cur + 4).unwrap_or(0);
                    stsc_entries.push((first_chunk, samples_per_chunk));
                    cur += 12;
                }
            }
            _ => {}
        }
        off += box_len;
    }

    if !sample_sizes.is_empty() {
        if chunk_offsets.is_empty() || stsc_entries.is_empty() {
            return Err(MhsError::MuxerError(
                "MP4 stsz has samples but stco/co64 or stsc is missing".to_string(),
            ));
        }

        track
            .samples
            .reserve(sample_sizes.len().min(MAX_UPFRONT_RESERVE_SAMPLES));
        let mut sample_idx = 0usize;
        let mut stsc_ptr = 0usize;
        let mut sync_cursor = 0usize;
        let default_dur = default_sample_duration(&track.handler_type, track.timescale);

        for (chunk_idx, &chunk_offset) in chunk_offsets.iter().enumerate() {
            if sample_idx >= sample_sizes.len() {
                break;
            }
            let chunk_num_1based = (chunk_idx + 1) as u32;
            while stsc_ptr + 1 < stsc_entries.len()
                && chunk_num_1based >= stsc_entries[stsc_ptr + 1].0
            {
                stsc_ptr += 1;
            }
            let samples_in_chunk = stsc_entries[stsc_ptr].1;
            let mut byte_cursor = chunk_offset;

            for _ in 0..samples_in_chunk {
                if sample_idx >= sample_sizes.len() {
                    break;
                }
                let sz = sample_sizes[sample_idx];
                let end = byte_cursor.checked_add(u64::from(sz)).ok_or_else(|| {
                    MhsError::MuxerError("MP4 sample offset overflow".to_string())
                })?;
                if end > file_len {
                    return Err(MhsError::MuxerError(format!(
                        "MP4 sample {sample_idx} byte range {byte_cursor}..{end} exceeds file length {file_len}"
                    )));
                }

                let dur = durations.get(sample_idx).copied().unwrap_or(default_dur);
                let cto = cts_offsets.get(sample_idx).copied().unwrap_or(0);
                let sample_num_1based = (sample_idx + 1) as u32;
                let is_sync = match &sync_samples {
                    None => 1u8,
                    Some(sync_list) => {
                        while sync_cursor < sync_list.len()
                            && sync_list[sync_cursor] < sample_num_1based
                        {
                            sync_cursor += 1;
                        }
                        if sync_cursor < sync_list.len()
                            && sync_list[sync_cursor] == sample_num_1based
                        {
                            1u8
                        } else {
                            0u8
                        }
                    }
                };

                if *total_samples >= MAX_TOTAL_MUXER_SAMPLES {
                    return Err(MhsError::MuxerError(format!(
                        "MP4 total sample count exceeds MAX_TOTAL_MUXER_SAMPLES ({MAX_TOTAL_MUXER_SAMPLES})"
                    )));
                }
                track.samples.push(IsoSampleRecord {
                    file_offset: byte_cursor,
                    size: sz,
                    duration: dur,
                    cts_offset: cto,
                    is_sync,
                    _pad: [0; 3],
                });
                *total_samples += 1;

                byte_cursor = end;
                sample_idx += 1;
            }
        }

        if sample_idx < sample_sizes.len() {
            return Err(MhsError::MuxerError(format!(
                "MP4 chunk tables resolved only {sample_idx} of {} samples",
                sample_sizes.len()
            )));
        }
    }

    Ok(())
}

fn extract_esds_audio_specific_config(audio_entry_pay: &[u8]) -> Vec<u8> {
    let fallback = vec![0x11, 0x90];
    let try_offsets: &[usize] =
        if audio_entry_pay.len() >= 44 && read_be_u16(audio_entry_pay, 8) == Some(1) {
            &[28, 44]
        } else {
            &[28]
        };

    for &start_off in try_offsets {
        if start_off + 8 > audio_entry_pay.len() {
            continue;
        }
        let mut off = start_off;
        while let Some((box_len, box_type, hdr_len)) = read_iso_box_from_slice(audio_entry_pay, off)
        {
            if &box_type == b"esds" {
                let esds_pay = &audio_entry_pay[off + hdr_len..off + box_len];
                if esds_pay.len() > 4
                    && let Some(asc) = parse_esds_descriptor_tree(&esds_pay[4..])
                {
                    return asc;
                }
            } else if &box_type == b"wave" {
                let wave_pay = &audio_entry_pay[off + hdr_len..off + box_len];
                let mut w_off = 0usize;
                while let Some((w_len, w_type, w_hdr)) = read_iso_box_from_slice(wave_pay, w_off) {
                    if &w_type == b"esds" {
                        let esds_pay = &wave_pay[w_off + w_hdr..w_off + w_len];
                        if esds_pay.len() > 4
                            && let Some(asc) = parse_esds_descriptor_tree(&esds_pay[4..])
                        {
                            return asc;
                        }
                    }
                    w_off += w_len;
                }
            }
            off += box_len;
        }
    }

    fallback
}

fn read_mp4_descr_len(buf: &[u8], cursor: &mut usize) -> Option<usize> {
    let mut len = 0usize;
    for _ in 0..4 {
        let b = *buf.get(*cursor)?;
        *cursor += 1;
        len = (len << 7) | usize::from(b & 0x7F);
        if (b & 0x80) == 0 {
            return Some(len);
        }
    }
    Some(len)
}

fn parse_esds_descriptor_tree(buf: &[u8]) -> Option<Vec<u8>> {
    if let Some(asc) = parse_structured_esds(buf) {
        return Some(asc);
    }

    // Fallback scan matching C# TryExtractEsdsAudioSpecificConfig
    for p in 0..buf.len().saturating_sub(3) {
        if buf[p] == 0x05 {
            let mut c = p + 1;
            if let Some(desc_len) = read_mp4_descr_len(buf, &mut c)
                && (2..=32).contains(&desc_len)
                && c + desc_len <= buf.len()
            {
                return Some(buf[c..c + desc_len].to_vec());
            }
        }
    }

    None
}

fn parse_structured_esds(buf: &[u8]) -> Option<Vec<u8>> {
    let mut cur = 0usize;
    if buf.first() != Some(&0x03) {
        return None;
    }
    cur += 1;
    let es_len = read_mp4_descr_len(buf, &mut cur)?;
    let es_end = cur.checked_add(es_len)?.min(buf.len());
    cur = cur.checked_add(2)?; // ES_ID
    let flags = *buf.get(cur)?;
    cur += 1;
    if (flags & 0x80) != 0 {
        cur = cur.checked_add(2)?;
    }
    if (flags & 0x40) != 0 {
        let url_len = usize::from(*buf.get(cur)?);
        cur = cur.checked_add(1 + url_len)?;
    }
    if (flags & 0x20) != 0 {
        cur = cur.checked_add(2)?;
    }
    while cur < es_end {
        let tag = buf[cur];
        cur += 1;
        let len = read_mp4_descr_len(buf, &mut cur)?;
        let end = cur.checked_add(len)?.min(es_end);
        if tag == 0x04 && cur + 13 <= end {
            let mut inner = cur + 13;
            while inner < end {
                let sub_tag = buf[inner];
                inner += 1;
                let sub_len = read_mp4_descr_len(buf, &mut inner)?;
                let sub_end = inner.checked_add(sub_len)?.min(end);
                if sub_tag == 0x05 && (2..=32).contains(&sub_len) && inner + sub_len <= sub_end {
                    return Some(buf[inner..inner + sub_len].to_vec());
                }
                inner = sub_end;
            }
        }
        cur = end;
    }
    None
}

fn parse_moof_fragment(
    moof_buf: &[u8],
    moof_start_offset: u64,
    following_mdat_data_start: u64,
    file_len: u64,
    tracks: &mut [IsoParsedTrack],
    track_idx_by_id: &HashMap<u32, usize>,
    total_samples: &mut usize,
) -> MhsResult<()> {
    let mut implicit_cursor = following_mdat_data_start;
    let mut off = 0usize;

    while let Some((box_len, box_type, hdr_len)) = read_iso_box_from_slice(moof_buf, off) {
        if &box_type == b"traf" {
            parse_traf_fragment(
                &moof_buf[off + hdr_len..off + box_len],
                moof_start_offset,
                file_len,
                &mut implicit_cursor,
                tracks,
                track_idx_by_id,
                total_samples,
            )?;
        }
        off += box_len;
    }

    Ok(())
}

fn parse_traf_fragment(
    traf_buf: &[u8],
    moof_start_offset: u64,
    file_len: u64,
    implicit_data_cursor: &mut u64,
    tracks: &mut [IsoParsedTrack],
    track_idx_by_id: &HashMap<u32, usize>,
    total_samples: &mut usize,
) -> MhsResult<()> {
    let mut track_idx: Option<usize> = if tracks.len() == 1 { Some(0) } else { None };
    let mut base_data_offset = moof_start_offset;
    let mut has_explicit_base = false;
    let mut def_dur = 0u32;
    let mut def_size = 0u32;
    let mut def_flags = 0u32;

    let mut off = 0usize;
    while let Some((box_len, box_type, hdr_len)) = read_iso_box_from_slice(traf_buf, off) {
        let payload = &traf_buf[off + hdr_len..off + box_len];

        if &box_type == b"tfhd" && payload.len() >= 8 {
            let tf_flags = read_be_u32(payload, 0).unwrap_or(0) & 0x00FF_FFFF;
            let track_id = read_be_u32(payload, 4).unwrap_or(0);
            if let Some(&found_idx) = track_idx_by_id.get(&track_id) {
                track_idx = Some(found_idx);
            }
            if let Some(ti) = track_idx
                && let Some(t) = tracks.get(ti)
            {
                def_dur = t.trex_default_duration;
                def_size = t.trex_default_size;
                def_flags = t.trex_default_flags;
            }

            let mut cur = 8usize;
            if (tf_flags & 0x000001) != 0 {
                let base64 = read_be_u64(payload, cur).ok_or_else(|| {
                    MhsError::MuxerError("truncated tfhd base_data_offset".to_string())
                })?;
                base_data_offset = base64;
                has_explicit_base = true;
                cur += 8;
            }
            if (tf_flags & 0x000002) != 0 {
                if cur + 4 > payload.len() {
                    return Err(MhsError::MuxerError(
                        "truncated tfhd sample_description_index".to_string(),
                    ));
                }
                cur += 4;
            }
            if (tf_flags & 0x000008) != 0 {
                def_dur = read_be_u32(payload, cur).ok_or_else(|| {
                    MhsError::MuxerError("truncated tfhd default_sample_duration".to_string())
                })?;
                cur += 4;
            }
            if (tf_flags & 0x000010) != 0 {
                def_size = read_be_u32(payload, cur).ok_or_else(|| {
                    MhsError::MuxerError("truncated tfhd default_sample_size".to_string())
                })?;
                cur += 4;
            }
            if (tf_flags & 0x000020) != 0 {
                def_flags = read_be_u32(payload, cur).ok_or_else(|| {
                    MhsError::MuxerError("truncated tfhd default_sample_flags".to_string())
                })?;
            }
        } else if &box_type == b"trun"
            && let Some(ti) = track_idx
            && payload.len() >= 8
        {
            let trun_flags = read_be_u32(payload, 0).unwrap_or(0) & 0x00FF_FFFF;
            let sample_count = read_be_u32(payload, 4).unwrap_or(0);
            let track = &mut tracks[ti];

            let next_len = track
                .samples
                .len()
                .checked_add(sample_count as usize)
                .ok_or_else(|| {
                    MhsError::MuxerError("MP4 trun sample count overflow".to_string())
                })?;
            if next_len > MAX_MUXER_SAMPLES_PER_TRACK {
                return Err(MhsError::MuxerError(format!(
                    "fMP4 sample count {next_len} exceeds MAX_MUXER_SAMPLES_PER_TRACK ({MAX_MUXER_SAMPLES_PER_TRACK})"
                )));
            }

            let mut cur = 8usize;
            let mut sample_byte_cursor = *implicit_data_cursor;
            if (trun_flags & 0x000001) != 0 {
                let data_offset = read_be_u32(payload, cur)
                    .ok_or_else(|| MhsError::MuxerError("truncated trun data_offset".to_string()))?
                    as i32;
                cur += 4;
                let base = if has_explicit_base {
                    base_data_offset
                } else {
                    moof_start_offset
                };
                let resolved = i128::from(base) + i128::from(data_offset);
                sample_byte_cursor = u64::try_from(resolved).map_err(|_| {
                    MhsError::MuxerError(
                        "fMP4 trun data_offset resolves out of u64 bounds".to_string(),
                    )
                })?;
            }

            let mut first_sample_flags = def_flags;
            let mut has_first_flags = false;
            if (trun_flags & 0x000004) != 0 {
                first_sample_flags = read_be_u32(payload, cur).ok_or_else(|| {
                    MhsError::MuxerError("truncated trun first_sample_flags".to_string())
                })?;
                has_first_flags = true;
                cur += 4;
            }

            let per_sample_bytes = [0x000100u32, 0x000200, 0x000400, 0x000800]
                .into_iter()
                .filter(|&flag| (trun_flags & flag) != 0)
                .count()
                * 4;
            let needed = u64::from(sample_count) * (per_sample_bytes as u64);
            if needed > (payload.len() - cur) as u64 {
                return Err(MhsError::MuxerError(
                    "truncated fMP4 trun sample table".to_string(),
                ));
            }

            let has_sample_size = (trun_flags & 0x000200) != 0;
            if sample_count > 0 && !has_sample_size {
                if def_size == 0 {
                    return Err(MhsError::MuxerError(
                        "fMP4 trun declares zero-size samples with no sample_size_present flag"
                            .to_string(),
                    ));
                }
                let next_total = total_samples
                    .checked_add(sample_count as usize)
                    .ok_or_else(|| {
                        MhsError::MuxerError("fMP4 total sample count overflow".to_string())
                    })?;
                if next_total > MAX_TOTAL_MUXER_SAMPLES {
                    return Err(MhsError::MuxerError(format!(
                        "fMP4 total sample count {next_total} exceeds MAX_TOTAL_MUXER_SAMPLES ({MAX_TOTAL_MUXER_SAMPLES})"
                    )));
                }
                let claimed_bytes = u64::from(sample_count)
                    .checked_mul(u64::from(def_size))
                    .ok_or_else(|| {
                        MhsError::MuxerError("fMP4 trun default sample bytes overflow".to_string())
                    })?;
                let end = sample_byte_cursor
                    .checked_add(claimed_bytes)
                    .ok_or_else(|| {
                        MhsError::MuxerError("fMP4 sample byte offset overflow".to_string())
                    })?;
                if end > file_len {
                    return Err(MhsError::MuxerError(format!(
                        "fMP4 sample range {sample_byte_cursor}..{end} exceeds file length {file_len}"
                    )));
                }
            }

            track
                .samples
                .reserve((sample_count as usize).min(MAX_UPFRONT_RESERVE_SAMPLES));
            for i in 0..sample_count {
                let mut dur = def_dur;
                let mut sz = def_size;
                let mut smp_flags = if i == 0 && has_first_flags {
                    first_sample_flags
                } else {
                    def_flags
                };
                let mut cto = 0i32;

                if (trun_flags & 0x000100) != 0 {
                    dur = read_be_u32(payload, cur).expect("bounds checked");
                    cur += 4;
                }
                if (trun_flags & 0x000200) != 0 {
                    sz = read_be_u32(payload, cur).expect("bounds checked");
                    cur += 4;
                }
                if (trun_flags & 0x000400) != 0 {
                    smp_flags = read_be_u32(payload, cur).expect("bounds checked");
                    cur += 4;
                }
                if (trun_flags & 0x000800) != 0 {
                    cto = read_be_u32(payload, cur).expect("bounds checked") as i32;
                    cur += 4;
                }

                let is_sync =
                    u8::from(((smp_flags & 0x0001_0000) == 0) && (((smp_flags >> 24) & 0x3) != 1));
                if sz > 0 {
                    if *total_samples >= MAX_TOTAL_MUXER_SAMPLES {
                        return Err(MhsError::MuxerError(format!(
                            "fMP4 total sample count exceeds MAX_TOTAL_MUXER_SAMPLES ({MAX_TOTAL_MUXER_SAMPLES})"
                        )));
                    }
                    let end = sample_byte_cursor
                        .checked_add(u64::from(sz))
                        .ok_or_else(|| {
                            MhsError::MuxerError("fMP4 sample byte offset overflow".to_string())
                        })?;
                    if end > file_len {
                        return Err(MhsError::MuxerError(format!(
                            "fMP4 sample range {sample_byte_cursor}..{end} exceeds file length {file_len}"
                        )));
                    }
                    track.samples.push(IsoSampleRecord {
                        file_offset: sample_byte_cursor,
                        size: sz,
                        duration: dur,
                        cts_offset: cto,
                        is_sync,
                        _pad: [0; 3],
                    });
                    *total_samples += 1;
                    sample_byte_cursor = end;
                }
            }
            *implicit_data_cursor = sample_byte_cursor;
        }

        off += box_len;
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Opus -> ISO-BMFF `stsd` (`Opus` + `dOps`) Synthesizer
// ---------------------------------------------------------------------------

fn build_isobmff_opus_stsd_box(
    opus_head: &[u8],
    fallback_channels: u8,
    fallback_sample_rate_hz: f64,
) -> (Vec<u8>, u8) {
    let mut out_ch = fallback_channels.max(1);
    let mut pre_skip = 312u16;
    let mut in_rate = if fallback_sample_rate_hz.is_finite() && fallback_sample_rate_hz > 0.0 {
        fallback_sample_rate_hz.round() as u32
    } else {
        48_000u32
    };
    let mut gain = 0i16;
    let mut map_family = 0u8;
    let mut extra_map: &[u8] = &[];

    if opus_head.len() >= 19 && &opus_head[0..8] == b"OpusHead" {
        out_ch = opus_head[9].max(1);
        pre_skip = u16::from_le_bytes([opus_head[10], opus_head[11]]);
        in_rate = u32::from_le_bytes([opus_head[12], opus_head[13], opus_head[14], opus_head[15]]);
        gain = i16::from_le_bytes([opus_head[16], opus_head[17]]);
        map_family = opus_head[18];
        if map_family != 0 && opus_head.len() > 19 {
            extra_map = &opus_head[19..];
        }
    }

    let mut buf = Vec::with_capacity(96 + extra_map.len());
    let stsd_start = begin_box(&mut buf, b"stsd");
    buf.extend_from_slice(&0u32.to_be_bytes()); // version + flags
    buf.extend_from_slice(&1u32.to_be_bytes()); // entry_count = 1

    let opus_start = begin_box(&mut buf, b"Opus");
    buf.extend_from_slice(&[0u8; 6]); // reserved
    buf.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index = 1
    buf.extend_from_slice(&[0u8; 8]); // reserved
    buf.extend_from_slice(&u16::from(out_ch).to_be_bytes());
    buf.extend_from_slice(&16u16.to_be_bytes()); // samplesize = 16
    buf.extend_from_slice(&0u16.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());
    buf.extend_from_slice(&(48_000u32 << 16).to_be_bytes()); // 48000.0 fixed-point

    let dops_start = begin_box(&mut buf, b"dOps");
    buf.push(0); // Version 0 in ISO-BMFF dOps
    buf.push(out_ch);
    buf.extend_from_slice(&pre_skip.to_be_bytes());
    buf.extend_from_slice(&in_rate.to_be_bytes());
    buf.extend_from_slice(&(gain as u16).to_be_bytes());
    buf.push(map_family);
    if !extra_map.is_empty() {
        buf.extend_from_slice(extra_map);
    }
    end_box(&mut buf, dops_start).expect("dOps box fits u32");
    end_box(&mut buf, opus_start).expect("Opus entry fits u32");
    end_box(&mut buf, stsd_start).expect("stsd box fits u32");

    (buf, out_ch)
}

// ---------------------------------------------------------------------------
// Single-Buffer FastStart `moov` Writer with In-Place `co64` Patching
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct IsoChunkSpan {
    start: usize,
    len: usize,
    rel_mdat_offset: u64,
}

#[derive(Debug, Clone, Copy)]
enum ChunkTrack {
    Video(usize),
    Audio(usize),
}

#[inline]
fn default_sample_duration(handler_type: &str, timescale: u32) -> u32 {
    if handler_type == "vide" {
        (timescale.max(1) / 30).max(1)
    } else {
        1024
    }
}

#[inline]
fn effective_duration(raw_duration: u32, is_video: bool, timescale: u32) -> u32 {
    if raw_duration > 0 {
        raw_duration
    } else if is_video {
        (timescale.max(1) / 30).max(1)
    } else {
        1024
    }
}

#[inline]
fn begin_box(buf: &mut Vec<u8>, fourcc: &[u8; 4]) -> usize {
    let start = buf.len();
    buf.extend_from_slice(&[0u8; 4]);
    buf.extend_from_slice(fourcc);
    start
}

#[inline]
fn end_box(buf: &mut [u8], start: usize) -> MhsResult<()> {
    let len = buf.len() - start;
    let len_u32 = u32::try_from(len).map_err(|_| {
        MhsError::MuxerError(format!(
            "ISO-BMFF box '{}' length {len} exceeds 4 GiB u32 box limit",
            String::from_utf8_lossy(&buf[start + 4..start + 8])
        ))
    })?;
    buf[start..start + 4].copy_from_slice(&len_u32.to_be_bytes());
    Ok(())
}

fn write_identity_matrix(buf: &mut Vec<u8>) {
    const MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];
    for val in MATRIX {
        buf.extend_from_slice(&val.to_be_bytes());
    }
}

fn group_samples_into_half_second_chunks(
    samples: &[IsoSampleRecord],
    is_video: bool,
    timescale: u32,
) -> Vec<IsoChunkSpan> {
    let half_sec_ticks = u64::from((timescale.max(1) / 2).max(1));
    let mut chunks = Vec::with_capacity(samples.len() / 16 + 1);
    let mut chunk_start = 0usize;
    let mut chunk_len = 0usize;
    let mut accum_ticks = 0u64;

    for (idx, smp) in samples.iter().enumerate() {
        if chunk_len == 0 {
            chunk_start = idx;
        }
        chunk_len += 1;
        accum_ticks += u64::from(effective_duration(smp.duration, is_video, timescale));
        if accum_ticks >= half_sec_ticks || chunk_len >= MAX_CHUNK_SAMPLES {
            chunks.push(IsoChunkSpan {
                start: chunk_start,
                len: chunk_len,
                rel_mdat_offset: 0,
            });
            chunk_len = 0;
            accum_ticks = 0;
        }
    }
    if chunk_len > 0 {
        chunks.push(IsoChunkSpan {
            start: chunk_start,
            len: chunk_len,
            rel_mdat_offset: 0,
        });
    }
    chunks
}

fn build_standard_mp4_ftyp_box() -> [u8; 32] {
    let mut ftyp = [0u8; 32];
    ftyp[0..4].copy_from_slice(&32u32.to_be_bytes());
    ftyp[4..8].copy_from_slice(b"ftyp");
    ftyp[8..12].copy_from_slice(b"isom");
    ftyp[12..16].copy_from_slice(&0x0000_0200u32.to_be_bytes());
    ftyp[16..20].copy_from_slice(b"isom");
    ftyp[20..24].copy_from_slice(b"iso2");
    ftyp[24..28].copy_from_slice(b"avc1");
    ftyp[28..32].copy_from_slice(b"mp41");
    ftyp
}

fn sum_track_ticks(samples: &[IsoSampleRecord], is_video: bool, timescale: u32) -> MhsResult<u64> {
    let mut total = 0u64;
    for smp in samples {
        let dur = effective_duration(smp.duration, is_video, timescale);
        total = total
            .checked_add(u64::from(dur))
            .ok_or_else(|| MhsError::MuxerError("MP4 track duration ticks overflow".to_string()))?;
    }
    Ok(total)
}

fn write_moov_into_single_vec(
    vid_track: &IsoParsedTrack,
    vid_chunks: &[IsoChunkSpan],
    aud_track: &IsoParsedTrack,
    aud_chunks: &[IsoChunkSpan],
) -> MhsResult<(Vec<u8>, usize, usize)> {
    let vid_ts = vid_track.timescale.max(1);
    let aud_ts = aud_track.timescale.max(1);
    let vid_ticks = sum_track_ticks(&vid_track.samples, true, vid_ts)?;
    let aud_ticks = sum_track_ticks(&aud_track.samples, false, aud_ts)?;

    let vid_ms = u64::try_from((u128::from(vid_ticks) * 1000) / u128::from(vid_ts))
        .map_err(|_| MhsError::MuxerError("MP4 video movie duration overflow".to_string()))?;
    let aud_ms = u64::try_from((u128::from(aud_ticks) * 1000) / u128::from(aud_ts))
        .map_err(|_| MhsError::MuxerError("MP4 audio movie duration overflow".to_string()))?;
    let movie_ms = vid_ms.max(aud_ms);

    let est_cap = 2048
        + vid_track.raw_stsd_box.len()
        + aud_track.raw_stsd_box.len()
        + (vid_track.samples.len() + aud_track.samples.len()) * 4
        + (vid_chunks.len() + aud_chunks.len()) * 8;
    let mut buf = Vec::with_capacity(est_cap.min(16 * 1024 * 1024));

    let moov_start = begin_box(&mut buf, b"moov");
    write_mvhd_box(&mut buf, 1000, movie_ms, 3)?;
    let vid_co64_pos = write_trak_box(&mut buf, 1, true, vid_track, vid_ms, vid_ticks, vid_chunks)?;
    let aud_co64_pos =
        write_trak_box(&mut buf, 2, false, aud_track, aud_ms, aud_ticks, aud_chunks)?;
    end_box(&mut buf, moov_start)?;

    if buf.len() > MAX_METADATA_BUFFER_BYTES {
        return Err(MhsError::MuxerError(format!(
            "generated MP4 moov size ({} bytes) exceeds 128 MiB limit",
            buf.len()
        )));
    }

    Ok((buf, vid_co64_pos, aud_co64_pos))
}

fn write_mvhd_box(
    buf: &mut Vec<u8>,
    timescale: u32,
    duration: u64,
    next_track_id: u32,
) -> MhsResult<()> {
    let start = begin_box(buf, b"mvhd");
    let v1 = duration > u64::from(u32::MAX);
    buf.extend_from_slice(&(if v1 { 0x0100_0000u32 } else { 0u32 }).to_be_bytes());
    if v1 {
        buf.extend_from_slice(&0u64.to_be_bytes());
        buf.extend_from_slice(&0u64.to_be_bytes());
        buf.extend_from_slice(&timescale.to_be_bytes());
        buf.extend_from_slice(&duration.to_be_bytes());
    } else {
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&timescale.to_be_bytes());
        buf.extend_from_slice(&(duration as u32).to_be_bytes());
    }
    buf.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    buf.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    buf.extend_from_slice(&[0u8; 10]);
    write_identity_matrix(buf);
    buf.extend_from_slice(&[0u8; 24]);
    buf.extend_from_slice(&next_track_id.to_be_bytes());
    end_box(buf, start)
}

fn write_trak_box(
    buf: &mut Vec<u8>,
    track_id: u32,
    is_video: bool,
    track: &IsoParsedTrack,
    movie_dur_ms: u64,
    track_ticks: u64,
    chunks: &[IsoChunkSpan],
) -> MhsResult<usize> {
    let trak_start = begin_box(buf, b"trak");

    // tkhd
    let tkhd_start = begin_box(buf, b"tkhd");
    let tkhd_v1 = movie_dur_ms > u64::from(u32::MAX);
    let tkhd_vf = (if tkhd_v1 { 0x0100_0000u32 } else { 0u32 }) | 0x0000_0003u32;
    buf.extend_from_slice(&tkhd_vf.to_be_bytes());
    if tkhd_v1 {
        buf.extend_from_slice(&0u64.to_be_bytes());
        buf.extend_from_slice(&0u64.to_be_bytes());
        buf.extend_from_slice(&track_id.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&movie_dur_ms.to_be_bytes());
    } else {
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&track_id.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&(movie_dur_ms as u32).to_be_bytes());
    }
    buf.extend_from_slice(&[0u8; 8]);
    buf.extend_from_slice(&0u16.to_be_bytes()); // layer
    buf.extend_from_slice(&0u16.to_be_bytes()); // alternate_group
    buf.extend_from_slice(&(if is_video { 0u16 } else { 0x0100u16 }).to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());
    write_identity_matrix(buf);
    let fixed_w = if is_video {
        track.width.min(u32::from(u16::MAX)) << 16
    } else {
        0
    };
    let fixed_h = if is_video {
        track.height.min(u32::from(u16::MAX)) << 16
    } else {
        0
    };
    buf.extend_from_slice(&fixed_w.to_be_bytes());
    buf.extend_from_slice(&fixed_h.to_be_bytes());
    end_box(buf, tkhd_start)?;

    // mdia
    let mdia_start = begin_box(buf, b"mdia");

    // mdhd
    let mdhd_start = begin_box(buf, b"mdhd");
    let mdhd_v1 = track_ticks > u64::from(u32::MAX);
    let ts = track.timescale.max(1);
    buf.extend_from_slice(&(if mdhd_v1 { 0x0100_0000u32 } else { 0u32 }).to_be_bytes());
    if mdhd_v1 {
        buf.extend_from_slice(&0u64.to_be_bytes());
        buf.extend_from_slice(&0u64.to_be_bytes());
        buf.extend_from_slice(&ts.to_be_bytes());
        buf.extend_from_slice(&track_ticks.to_be_bytes());
    } else {
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&ts.to_be_bytes());
        buf.extend_from_slice(&(track_ticks as u32).to_be_bytes());
    }
    buf.extend_from_slice(&0x55C4u16.to_be_bytes()); // 'und'
    buf.extend_from_slice(&0u16.to_be_bytes());
    end_box(buf, mdhd_start)?;

    // hdlr
    let hdlr_start = begin_box(buf, b"hdlr");
    buf.extend_from_slice(&0u32.to_be_bytes());
    buf.extend_from_slice(&0u32.to_be_bytes());
    buf.extend_from_slice(if is_video { b"vide" } else { b"soun" });
    buf.extend_from_slice(&[0u8; 12]);
    buf.extend_from_slice(if is_video {
        b"VideoHandler\0"
    } else {
        b"SoundHandler\0"
    });
    end_box(buf, hdlr_start)?;

    // minf
    let minf_start = begin_box(buf, b"minf");

    if is_video {
        let vmhd_start = begin_box(buf, b"vmhd");
        buf.extend_from_slice(&1u32.to_be_bytes());
        buf.extend_from_slice(&[0u8; 8]);
        end_box(buf, vmhd_start)?;
    } else {
        let smhd_start = begin_box(buf, b"smhd");
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes());
        end_box(buf, smhd_start)?;
    }

    // dinf -> dref -> url
    let dinf_start = begin_box(buf, b"dinf");
    let dref_start = begin_box(buf, b"dref");
    buf.extend_from_slice(&0u32.to_be_bytes());
    buf.extend_from_slice(&1u32.to_be_bytes());
    let url_start = begin_box(buf, b"url ");
    buf.extend_from_slice(&1u32.to_be_bytes());
    end_box(buf, url_start)?;
    end_box(buf, dref_start)?;
    end_box(buf, dinf_start)?;

    // stbl
    let co64_pos = write_stbl_box(buf, is_video, track, chunks)?;

    end_box(buf, minf_start)?;
    end_box(buf, mdia_start)?;
    end_box(buf, trak_start)?;
    Ok(co64_pos)
}

fn write_stbl_box(
    buf: &mut Vec<u8>,
    is_video: bool,
    track: &IsoParsedTrack,
    chunks: &[IsoChunkSpan],
) -> MhsResult<usize> {
    let stbl_start = begin_box(buf, b"stbl");
    let ts = track.timescale.max(1);
    let samples = &track.samples;

    // 1. stsd (verbatim)
    buf.extend_from_slice(&track.raw_stsd_box);

    // 2. stts (run-length encoded in-place)
    let stts_start = begin_box(buf, b"stts");
    buf.extend_from_slice(&0u32.to_be_bytes());
    let stts_count_pos = buf.len();
    buf.extend_from_slice(&0u32.to_be_bytes());
    let mut stts_entries = 0u32;
    let mut run_len = 0u32;
    let mut run_dur = 0u32;
    for smp in samples {
        let dur = effective_duration(smp.duration, is_video, ts);
        if run_len > 0 && run_dur == dur {
            run_len += 1;
        } else {
            if run_len > 0 {
                buf.extend_from_slice(&run_len.to_be_bytes());
                buf.extend_from_slice(&run_dur.to_be_bytes());
                stts_entries += 1;
            }
            run_len = 1;
            run_dur = dur;
        }
    }
    if run_len > 0 {
        buf.extend_from_slice(&run_len.to_be_bytes());
        buf.extend_from_slice(&run_dur.to_be_bytes());
        stts_entries += 1;
    }
    buf[stts_count_pos..stts_count_pos + 4].copy_from_slice(&stts_entries.to_be_bytes());
    end_box(buf, stts_start)?;

    // 3. ctts (video only, when any cts_offset != 0)
    if is_video {
        let mut has_nonzero = false;
        let mut has_negative = false;
        for smp in samples {
            if smp.cts_offset != 0 {
                has_nonzero = true;
            }
            if smp.cts_offset < 0 {
                has_negative = true;
            }
        }
        if has_nonzero {
            let ctts_start = begin_box(buf, b"ctts");
            buf.extend_from_slice(
                &(if has_negative { 0x0100_0000u32 } else { 0u32 }).to_be_bytes(),
            );
            let ctts_count_pos = buf.len();
            buf.extend_from_slice(&0u32.to_be_bytes());
            let mut ctts_entries = 0u32;
            let mut c_len = 0u32;
            let mut c_val = 0i32;
            for smp in samples {
                if c_len > 0 && c_val == smp.cts_offset {
                    c_len += 1;
                } else {
                    if c_len > 0 {
                        buf.extend_from_slice(&c_len.to_be_bytes());
                        buf.extend_from_slice(&(c_val as u32).to_be_bytes());
                        ctts_entries += 1;
                    }
                    c_len = 1;
                    c_val = smp.cts_offset;
                }
            }
            if c_len > 0 {
                buf.extend_from_slice(&c_len.to_be_bytes());
                buf.extend_from_slice(&(c_val as u32).to_be_bytes());
                ctts_entries += 1;
            }
            buf[ctts_count_pos..ctts_count_pos + 4].copy_from_slice(&ctts_entries.to_be_bytes());
            end_box(buf, ctts_start)?;
        }
    }

    // 4. stss (video only, when sync subset is strict non-empty subset)
    if is_video {
        let sync_count = samples.iter().filter(|s| s.is_sync != 0).count();
        if sync_count > 0 && sync_count < samples.len() {
            let stss_start = begin_box(buf, b"stss");
            buf.extend_from_slice(&0u32.to_be_bytes());
            buf.extend_from_slice(&(sync_count as u32).to_be_bytes());
            for (idx, smp) in samples.iter().enumerate() {
                if smp.is_sync != 0 {
                    buf.extend_from_slice(&((idx + 1) as u32).to_be_bytes());
                }
            }
            end_box(buf, stss_start)?;
        }
    }

    // 5. stsc (run-length encoded in-place)
    let stsc_start = begin_box(buf, b"stsc");
    buf.extend_from_slice(&0u32.to_be_bytes());
    let stsc_count_pos = buf.len();
    buf.extend_from_slice(&0u32.to_be_bytes());
    let mut stsc_entries = 0u32;
    let mut prev_spc = 0u32;
    for (chunk_idx, chunk) in chunks.iter().enumerate() {
        let spc = chunk.len as u32;
        if stsc_entries == 0 || spc != prev_spc {
            buf.extend_from_slice(&((chunk_idx + 1) as u32).to_be_bytes());
            buf.extend_from_slice(&spc.to_be_bytes());
            buf.extend_from_slice(&1u32.to_be_bytes());
            prev_spc = spc;
            stsc_entries += 1;
        }
    }
    buf[stsc_count_pos..stsc_count_pos + 4].copy_from_slice(&stsc_entries.to_be_bytes());
    end_box(buf, stsc_start)?;

    // 6. stsz
    let stsz_start = begin_box(buf, b"stsz");
    buf.extend_from_slice(&0u32.to_be_bytes()); // version + flags
    buf.extend_from_slice(&0u32.to_be_bytes()); // variable sample sizes
    buf.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    for smp in samples {
        buf.extend_from_slice(&smp.size.to_be_bytes());
    }
    end_box(buf, stsz_start)?;

    // 7. co64 (64-bit offsets reserved in-place, patched once moov size is finalized)
    let co64_start = begin_box(buf, b"co64");
    buf.extend_from_slice(&0u32.to_be_bytes());
    buf.extend_from_slice(&(chunks.len() as u32).to_be_bytes());
    let co64_table_pos = buf.len();
    buf.resize(buf.len() + chunks.len() * 8, 0);
    end_box(buf, co64_start)?;

    end_box(buf, stbl_start)?;
    Ok(co64_table_pos)
}

fn write_faststart_dual_track_mp4(
    src0_path: &Path,
    vid_track: &IsoParsedTrack,
    src1_path: &Path,
    aud_track: &IsoParsedTrack,
    out_path: &Path,
) -> MhsResult<()> {
    let vid_ts = vid_track.timescale.max(1);
    let aud_ts = aud_track.timescale.max(1);

    let mut vid_chunks = group_samples_into_half_second_chunks(&vid_track.samples, true, vid_ts);
    let mut aud_chunks = group_samples_into_half_second_chunks(&aud_track.samples, false, aud_ts);

    let mut interleave_order = Vec::with_capacity(vid_chunks.len() + aud_chunks.len());
    let mut mdat_payload_len: u64 = 0;
    let mut vi = 0usize;
    let mut ai = 0usize;
    let mut vid_time_sec = 0.0f64;
    let mut aud_time_sec = 0.0f64;

    while vi < vid_chunks.len() || ai < aud_chunks.len() {
        let pick_video = if vi >= vid_chunks.len() {
            false
        } else if ai >= aud_chunks.len() {
            true
        } else {
            vid_time_sec <= aud_time_sec
        };

        if pick_video {
            vid_chunks[vi].rel_mdat_offset = mdat_payload_len;
            let span = vid_chunks[vi];
            let mut ticks = 0u64;
            for smp in &vid_track.samples[span.start..span.start + span.len] {
                mdat_payload_len = mdat_payload_len
                    .checked_add(u64::from(smp.size))
                    .ok_or_else(|| {
                        MhsError::MuxerError("MP4 mdat payload length overflow".to_string())
                    })?;
                ticks = ticks
                    .checked_add(u64::from(effective_duration(smp.duration, true, vid_ts)))
                    .ok_or_else(|| MhsError::MuxerError("MP4 video ticks overflow".to_string()))?;
            }
            vid_time_sec += ticks as f64 / f64::from(vid_ts);
            interleave_order.push(ChunkTrack::Video(vi));
            vi += 1;
        } else {
            aud_chunks[ai].rel_mdat_offset = mdat_payload_len;
            let span = aud_chunks[ai];
            let mut ticks = 0u64;
            for smp in &aud_track.samples[span.start..span.start + span.len] {
                mdat_payload_len = mdat_payload_len
                    .checked_add(u64::from(smp.size))
                    .ok_or_else(|| {
                        MhsError::MuxerError("MP4 mdat payload length overflow".to_string())
                    })?;
                ticks = ticks
                    .checked_add(u64::from(effective_duration(smp.duration, false, aud_ts)))
                    .ok_or_else(|| MhsError::MuxerError("MP4 audio ticks overflow".to_string()))?;
            }
            aud_time_sec += ticks as f64 / f64::from(aud_ts);
            interleave_order.push(ChunkTrack::Audio(ai));
            ai += 1;
        }
    }

    let ftyp = build_standard_mp4_ftyp_box();
    let mdat_min_end = mdat_payload_len
        .checked_add(8)
        .ok_or_else(|| MhsError::MuxerError("MP4 mdat box size overflow".to_string()))?;
    let use_64bit_mdat = mdat_min_end > u64::from(u32::MAX);
    let mdat_hdr_len: usize = if use_64bit_mdat { 16 } else { 8 };
    let mdat_total_u64 = mdat_payload_len
        .checked_add(mdat_hdr_len as u64)
        .ok_or_else(|| MhsError::MuxerError("MP4 mdat 64-bit box size overflow".to_string()))?;

    let (mut moov_buf, vid_co64_pos, aud_co64_pos) =
        write_moov_into_single_vec(vid_track, &vid_chunks, aud_track, &aud_chunks)?;

    let mdat_data_start = (ftyp.len() as u64)
        .checked_add(moov_buf.len() as u64)
        .and_then(|v| v.checked_add(mdat_hdr_len as u64))
        .ok_or_else(|| MhsError::MuxerError("MP4 mdat data start offset overflow".to_string()))?;

    for (i, chunk) in vid_chunks.iter().enumerate() {
        let abs_off = mdat_data_start
            .checked_add(chunk.rel_mdat_offset)
            .ok_or_else(|| MhsError::MuxerError("MP4 video co64 offset overflow".to_string()))?;
        let slot = vid_co64_pos + i * 8;
        moov_buf[slot..slot + 8].copy_from_slice(&abs_off.to_be_bytes());
    }
    for (i, chunk) in aud_chunks.iter().enumerate() {
        let abs_off = mdat_data_start
            .checked_add(chunk.rel_mdat_offset)
            .ok_or_else(|| MhsError::MuxerError("MP4 audio co64 offset overflow".to_string()))?;
        let slot = aud_co64_pos + i * 8;
        moov_buf[slot..slot + 8].copy_from_slice(&abs_off.to_be_bytes());
    }

    with_atomic_mux_output(out_path, |temp_file| {
        // Re-check source paths right before Pass 2 file opens
        ensure_safe_path(src0_path)?;
        ensure_safe_path(src1_path)?;

        let src0 = File::open(src0_path)?;
        let src1 = File::open(src1_path)?;
        let src_lens = [src0.metadata()?.len(), src1.metadata()?.len()];
        let mut src_readers = [
            BufReader::with_capacity(STREAM_COPY_BUFFER_BYTES, src0),
            BufReader::with_capacity(STREAM_COPY_BUFFER_BYTES, src1),
        ];

        for (si, samples) in [&vid_track.samples, &aud_track.samples]
            .into_iter()
            .enumerate()
        {
            for smp in samples {
                let end = smp
                    .file_offset
                    .checked_add(u64::from(smp.size))
                    .ok_or_else(|| {
                        MhsError::MuxerError("MP4 sample byte range overflow".to_string())
                    })?;
                if end > src_lens[si] {
                    return Err(MhsError::MuxerError(format!(
                        "MP4 sample range {}..{} exceeds source file {} length {}",
                        smp.file_offset, end, si, src_lens[si]
                    )));
                }
            }
        }

        let mut writer = BufWriter::with_capacity(STREAM_COPY_BUFFER_BYTES, temp_file);
        writer.write_all(&ftyp)?;
        writer.write_all(&moov_buf)?;

        if use_64bit_mdat {
            writer.write_all(&1u32.to_be_bytes())?;
            writer.write_all(b"mdat")?;
            writer.write_all(&mdat_total_u64.to_be_bytes())?;
        } else {
            writer.write_all(&(mdat_total_u64 as u32).to_be_bytes())?;
            writer.write_all(b"mdat")?;
        }

        let mut src_cursors = [0u64, 0u64];
        let mut copy_buf = vec![0u8; STREAM_COPY_BUFFER_BYTES];

        for step in interleave_order {
            let (si, chunk_samples) = match step {
                ChunkTrack::Video(idx) => {
                    let span = vid_chunks[idx];
                    (
                        0usize,
                        &vid_track.samples[span.start..span.start + span.len],
                    )
                }
                ChunkTrack::Audio(idx) => {
                    let span = aud_chunks[idx];
                    (
                        1usize,
                        &aud_track.samples[span.start..span.start + span.len],
                    )
                }
            };
            copy_chunk_samples(
                &mut src_readers[si],
                &mut src_cursors[si],
                chunk_samples,
                &mut writer,
                &mut copy_buf,
            )?;
        }

        writer.flush()?;
        writer
            .into_inner()
            .map_err(|e| MhsError::Io(e.into_error()))
    })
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

fn copy_chunk_samples<W: Write>(
    src_reader: &mut BufReader<File>,
    src_cursor: &mut u64,
    samples: &[IsoSampleRecord],
    writer: &mut W,
    copy_buf: &mut [u8],
) -> MhsResult<()> {
    for smp in samples {
        if smp.size == 0 {
            continue;
        }
        seek_buffered(src_reader, src_cursor, smp.file_offset)?;
        let mut remaining = smp.size as usize;
        while remaining > 0 {
            let ask = remaining.min(copy_buf.len());
            match src_reader.read(&mut copy_buf[..ask]) {
                Ok(0) => {
                    return Err(MhsError::MuxerError(
                        "unexpected EOF while streaming ISO-BMFF sample payload".to_string(),
                    ));
                }
                Ok(n) => {
                    writer.write_all(&copy_buf[..n])?;
                    *src_cursor += n as u64;
                    remaining -= n;
                }
                Err(ref e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(MhsError::Io(e)),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn box_wrap(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let len = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(len as usize);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(fourcc);
        out.extend_from_slice(payload);
        out
    }

    fn minimal_trak(track_id: u32) -> Vec<u8> {
        let mut tkhd = vec![0u8; 84];
        tkhd[12..16].copy_from_slice(&track_id.to_be_bytes());
        let mut hdlr = vec![0u8; 24];
        hdlr[8..12].copy_from_slice(b"vide");
        let mdia = box_wrap(b"mdia", &box_wrap(b"hdlr", &hdlr));
        let mut trak_pay = box_wrap(b"tkhd", &tkhd);
        trak_pay.extend_from_slice(&mdia);
        box_wrap(b"trak", &trak_pay)
    }

    #[test]
    fn rejects_fmp4_trun_zero_flags_zero_def_size_oom_bomb() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trun_bomb.mp4");

        // trex with track_id = 1, default_size = 0
        let mut trex = vec![0u8; 24];
        trex[4..8].copy_from_slice(&1u32.to_be_bytes());
        let mvex = box_wrap(b"mvex", &box_wrap(b"trex", &trex));

        let mut moov_pay = minimal_trak(1);
        moov_pay.extend_from_slice(&mvex);
        let moov = box_wrap(b"moov", &moov_pay);

        // tfhd: flags = 0, track_id = 1
        let mut tfhd = vec![0u8; 8];
        tfhd[4..8].copy_from_slice(&1u32.to_be_bytes());

        // trun: flags = 0 (no per-sample fields), sample_count = 5_000_000 (16-byte box OOM bomb!)
        let mut trun = vec![0u8; 8];
        trun[4..8].copy_from_slice(&5_000_000u32.to_be_bytes());

        let mut traf_pay = box_wrap(b"tfhd", &tfhd);
        traf_pay.extend_from_slice(&box_wrap(b"trun", &trun));
        let moof = box_wrap(b"moof", &box_wrap(b"traf", &traf_pay));
        let mdat = box_wrap(b"mdat", &[0u8; 16]);

        let mut raw = build_standard_mp4_ftyp_box().to_vec();
        raw.extend_from_slice(&moov);
        raw.extend_from_slice(&moof);
        raw.extend_from_slice(&mdat);
        fs::write(&path, &raw).unwrap();

        let err = parse_isobmff_tracks(&path).expect_err("zero-size trun bomb must be rejected");
        assert!(
            matches!(err, MhsError::MuxerError(_)),
            "expected MuxerError, got {err:?}"
        );
    }

    #[test]
    fn rejects_mp4_exceeding_max_tracks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("too_many_tracks.mp4");

        let mut moov_pay = Vec::new();
        for tid in 1..=(MAX_MP4_TRACKS as u32 + 1) {
            moov_pay.extend_from_slice(&minimal_trak(tid));
        }
        let mut raw = build_standard_mp4_ftyp_box().to_vec();
        raw.extend_from_slice(&box_wrap(b"moov", &moov_pay));
        fs::write(&path, &raw).unwrap();

        let err = parse_isobmff_tracks(&path).expect_err(">32 tracks must be rejected");
        assert!(
            matches!(err, MhsError::MuxerError(ref m) if m.contains("MAX_MP4_TRACKS")),
            "expected MAX_MP4_TRACKS MuxerError, got {err:?}"
        );
    }

    #[test]
    fn seek_buffered_preserves_exact_positions_across_jumps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seek_test.bin");
        let data: Vec<u8> = (0..(600 * 1024usize))
            .map(|i| ((i.wrapping_mul(31) ^ (i >> 7)) & 0xFF) as u8)
            .collect();
        fs::write(&path, &data).unwrap();

        let mut reader =
            BufReader::with_capacity(STREAM_COPY_BUFFER_BYTES, File::open(&path).unwrap());
        let mut pos = 0u64;
        let offsets = [0usize, 1024, 4096, 2048, 300_000, 304_096, 512, 599_000];
        let mut buf = [0u8; 256];
        for off in offsets {
            seek_buffered(&mut reader, &mut pos, off as u64).unwrap();
            reader.read_exact(&mut buf).unwrap();
            pos += buf.len() as u64;
            assert_eq!(&buf[..], &data[off..off + buf.len()]);
        }
    }
}
