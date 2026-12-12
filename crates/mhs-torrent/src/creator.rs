use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::windows::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use chrono::Utc;
use mhs_core::error::{MhsError, MhsResult};
use mhs_core::path_safety::{is_unc_or_device_path, validate_relative_path_segments};
use mhs_win32::{Win32Error, has_reparse_point_in_path, move_file_atomic};
use rand::RngCore as _;
use sha1::{Digest as _, Sha1};

use crate::bencode::{
    BencodeNode, compute_info_hash_v1, compute_info_hash_v2, encode_bencode, hex_lower,
};

/// Minimum BitTorrent v1 piece length (`16 KiB`).
pub const MIN_PIECE_LENGTH_BYTES: u32 = 16 * 1024;
/// Maximum BitTorrent v1 piece length (`16 MiB`).
pub const MAX_PIECE_LENGTH_BYTES: u32 = 16 * 1024 * 1024;
/// Default `created by` string written into created `.torrent` files.
pub const CREATED_BY_LABEL: &str = concat!("MHS Download Manager ", env!("CARGO_PKG_VERSION"));

const FILE_ATTRIBUTE_REPARSE_POINT_U32: u32 = 0x0000_0400;

/// Request specification for [`create_torrent_file`].
#[derive(Debug, Clone, Default)]
pub struct CreateTorrentRequest {
    pub source_path: PathBuf,
    pub output_path: PathBuf,
    pub trackers: Vec<String>,
    pub tracker_tiers: Vec<Vec<String>>,
    pub web_seeds: Vec<String>,
    pub is_private: bool,
    pub piece_length: Option<u32>,
    pub comment: Option<String>,
    pub created_by: Option<String>,
}

/// Summary metadata returned after creating a `.torrent` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedTorrentResult {
    pub output_path: PathBuf,
    pub info_hash_hex: String,
    pub info_hash_bytes: [u8; 20],
    pub info_hash_v2_bytes: [u8; 32],
    pub piece_length: u32,
    pub piece_count: usize,
    pub total_bytes: u64,
}

/// Chooses an automatic power-of-two piece size in `[16 KiB, 16 MiB]` targeting `<= 1500` pieces.
pub fn auto_select_piece_length(total_bytes: u64) -> u32 {
    let mut piece_len = MIN_PIECE_LENGTH_BYTES;
    while piece_len < MAX_PIECE_LENGTH_BYTES && (total_bytes / u64::from(piece_len)) > 1500 {
        piece_len <<= 1;
    }
    piece_len
}

fn normalize_piece_length(requested: u32) -> u32 {
    let clamped = requested.clamp(MIN_PIECE_LENGTH_BYTES, MAX_PIECE_LENGTH_BYTES);
    let mut pow2 = MIN_PIECE_LENGTH_BYTES;
    while pow2 < clamped && pow2 < MAX_PIECE_LENGTH_BYTES {
        pow2 <<= 1;
    }
    pow2
}

struct CollectedSourceFile {
    disk_path: PathBuf,
    rel_segments: Vec<String>,
    size_bytes: u64,
}

fn validate_no_reparse_or_unc(path: &Path, label: &str) -> MhsResult<()> {
    let raw = path
        .to_str()
        .ok_or_else(|| MhsError::PathUnsafe(format!("non-UTF-8 {label} path")))?;
    if raw.trim().is_empty() || is_unc_or_device_path(raw) || has_reparse_point_in_path(path) {
        return Err(MhsError::PathUnsafe(format!(
            "unsafe, UNC, or reparse-point {label} path: {}",
            path.display()
        )));
    }
    Ok(())
}

fn collect_directory_files(
    root_dir: &Path,
    cur_dir: &Path,
    out: &mut Vec<CollectedSourceFile>,
) -> MhsResult<()> {
    let mut entries: Vec<_> = std::fs::read_dir(cur_dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|a| a.file_name());

    for entry in entries {
        let child_path = entry.path();
        let sym_meta = std::fs::symlink_metadata(&child_path)?;
        let is_reparse = sym_meta.file_type().is_symlink()
            || (sym_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT_U32) != 0;
        if is_reparse {
            return Err(MhsError::PathUnsafe(format!(
                "refusing symlink or reparse point inside torrent source: {}",
                child_path.display()
            )));
        }
        if sym_meta.is_dir() {
            collect_directory_files(root_dir, &child_path, out)?;
        } else if sym_meta.is_file() {
            let rel = child_path
                .strip_prefix(root_dir)
                .map_err(|e| MhsError::PathUnsafe(format!("relative path strip failed: {e}")))?;
            let rel_str = rel
                .to_str()
                .ok_or_else(|| MhsError::PathUnsafe("non-UTF-8 source file path".into()))?;
            let rel_segments = validate_relative_path_segments(rel_str)?;
            out.push(CollectedSourceFile {
                disk_path: child_path,
                rel_segments,
                size_bytes: sym_meta.len(),
            });
        }
    }
    Ok(())
}

fn map_win32_err(err: Win32Error) -> MhsError {
    match err {
        Win32Error::Io { source, .. } => MhsError::Io(source),
        Win32Error::ReparsePointDetected(p) => {
            MhsError::PathUnsafe(format!("unsafe NTFS reparse point detected: {p}"))
        }
        Win32Error::PathUnsafe(msg) => MhsError::PathUnsafe(msg),
        other => MhsError::Io(std::io::Error::other(other.to_string())),
    }
}

/// Builds and atomically writes a canonical `.torrent` file from a single file or directory.
pub fn create_torrent_file(req: &CreateTorrentRequest) -> MhsResult<CreatedTorrentResult> {
    validate_no_reparse_or_unc(&req.source_path, "source")?;
    validate_no_reparse_or_unc(&req.output_path, "output")?;

    let src_sym_meta = std::fs::symlink_metadata(&req.source_path)?;
    if src_sym_meta.file_type().is_symlink()
        || (src_sym_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT_U32) != 0
    {
        return Err(MhsError::PathUnsafe(format!(
            "refusing symlink or reparse point source: {}",
            req.source_path.display()
        )));
    }

    let raw_name = req
        .source_path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            MhsError::PathUnsafe(
                "torrent source path must have a valid file or directory name".into(),
            )
        })?;
    let name_segs = validate_relative_path_segments(raw_name)?;
    if name_segs.len() != 1 {
        return Err(MhsError::PathUnsafe(format!(
            "invalid torrent bundle name: {raw_name:?}"
        )));
    }
    let torrent_name = name_segs.into_iter().next().expect("1 segment");

    let is_dir = src_sym_meta.is_dir();
    let mut files = Vec::new();
    if is_dir {
        collect_directory_files(&req.source_path, &req.source_path, &mut files)?;
        if files.is_empty() {
            return Err(MhsError::ArchiveUnsafe(
                "cannot create .torrent from an empty directory".into(),
            ));
        }
        files.sort_by(|a, b| {
            let ja = a.rel_segments.join("/").to_ascii_lowercase();
            let jb = b.rel_segments.join("/").to_ascii_lowercase();
            ja.cmp(&jb)
                .then_with(|| a.rel_segments.cmp(&b.rel_segments))
        });
    } else if src_sym_meta.is_file() {
        files.push(CollectedSourceFile {
            disk_path: req.source_path.clone(),
            rel_segments: vec![torrent_name.clone()],
            size_bytes: src_sym_meta.len(),
        });
    } else {
        return Err(MhsError::NotFound(format!(
            "source path is neither file nor directory: {}",
            req.source_path.display()
        )));
    }

    let total_bytes: u64 = files
        .iter()
        .try_fold(0u64, |acc, f| acc.checked_add(f.size_bytes))
        .ok_or_else(|| MhsError::ArchiveUnsafe("total torrent size exceeds u64".into()))?;
    if total_bytes == 0 {
        return Err(MhsError::ArchiveUnsafe(
            "cannot create .torrent with 0 total bytes of content".into(),
        ));
    }

    let piece_length = match req.piece_length {
        Some(explicit) if explicit > 0 => normalize_piece_length(explicit),
        _ => auto_select_piece_length(total_bytes),
    };

    // Stream-hash all source files in piece_length chunks without buffering the entire payload.
    let piece_len_usize = piece_length as usize;
    let mut piece_buf = vec![0u8; piece_len_usize];
    let mut fill = 0usize;
    let mut pieces_sha1 = Vec::new();

    for f in &files {
        let mut file = File::open(&f.disk_path)?;
        loop {
            let n = file.read(&mut piece_buf[fill..piece_len_usize])?;
            if n == 0 {
                break;
            }
            fill += n;
            if fill == piece_len_usize {
                pieces_sha1.extend_from_slice(&Sha1::digest(&piece_buf));
                fill = 0;
            }
        }
    }
    if fill > 0 {
        pieces_sha1.extend_from_slice(&Sha1::digest(&piece_buf[..fill]));
    }
    let piece_count = pieces_sha1.len() / 20;

    // Canonical `info` dictionary.
    let mut info_map = BTreeMap::new();
    if is_dir {
        let mut file_nodes = Vec::with_capacity(files.len());
        for f in &files {
            let mut fdict = BTreeMap::new();
            let len_i64 = i64::try_from(f.size_bytes)
                .map_err(|_| MhsError::ArchiveUnsafe("file size exceeds i64::MAX".into()))?;
            fdict.insert(b"length".to_vec(), BencodeNode::int(len_i64));
            let path_nodes = f
                .rel_segments
                .iter()
                .map(|seg| BencodeNode::str(seg))
                .collect();
            fdict.insert(b"path".to_vec(), BencodeNode::list(path_nodes));
            file_nodes.push(BencodeNode::dict(fdict));
        }
        info_map.insert(b"files".to_vec(), BencodeNode::list(file_nodes));
    } else {
        let len_i64 = i64::try_from(files[0].size_bytes)
            .map_err(|_| MhsError::ArchiveUnsafe("file size exceeds i64::MAX".into()))?;
        info_map.insert(b"length".to_vec(), BencodeNode::int(len_i64));
    }
    info_map.insert(b"name".to_vec(), BencodeNode::str(&torrent_name));
    info_map.insert(
        b"piece length".to_vec(),
        BencodeNode::int(i64::from(piece_length)),
    );
    info_map.insert(b"pieces".to_vec(), BencodeNode::bytes(pieces_sha1));
    if req.is_private {
        info_map.insert(b"private".to_vec(), BencodeNode::int(1));
    }

    let info_node = BencodeNode::dict(info_map);
    let raw_info_bytes = encode_bencode(&info_node);
    let info_hash_bytes = compute_info_hash_v1(&raw_info_bytes);
    let info_hash_v2_bytes = compute_info_hash_v2(&raw_info_bytes);
    let info_hash_hex = hex_lower(&info_hash_bytes);

    // Deduplicate tracker tiers and flat tracker list.
    let mut clean_tiers: Vec<Vec<String>> = Vec::new();
    for tier in &req.tracker_tiers {
        let mut clean_tier = Vec::new();
        for tr in tier {
            let t = tr.trim();
            if !t.is_empty() && !clean_tier.iter().any(|x| x == t) {
                clean_tier.push(t.to_string());
            }
        }
        if !clean_tier.is_empty() {
            clean_tiers.push(clean_tier);
        }
    }
    let mut flat_trackers = Vec::new();
    for tr in &req.trackers {
        let t = tr.trim();
        if !t.is_empty() && !flat_trackers.iter().any(|x| x == t) {
            flat_trackers.push(t.to_string());
        }
    }
    if clean_tiers.is_empty() && !flat_trackers.is_empty() {
        clean_tiers = flat_trackers.iter().map(|t| vec![t.clone()]).collect();
    } else if !flat_trackers.is_empty() {
        for tr in flat_trackers {
            if !clean_tiers.iter().any(|tier| tier.contains(&tr)) {
                clean_tiers.push(vec![tr]);
            }
        }
    }

    let primary_announce = clean_tiers.first().and_then(|t| t.first()).cloned();

    let mut clean_webseeds = Vec::new();
    for ws in &req.web_seeds {
        let w = ws.trim();
        if !w.is_empty() && !clean_webseeds.iter().any(|x| x == w) {
            clean_webseeds.push(w.to_string());
        }
    }

    let mut root_map = BTreeMap::new();
    if let Some(announce) = primary_announce {
        root_map.insert(b"announce".to_vec(), BencodeNode::str(&announce));
        let tier_nodes = clean_tiers
            .iter()
            .map(|tier| BencodeNode::list(tier.iter().map(|t| BencodeNode::str(t)).collect()))
            .collect();
        root_map.insert(b"announce-list".to_vec(), BencodeNode::list(tier_nodes));
    }
    if let Some(comment) = req
        .comment
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        root_map.insert(b"comment".to_vec(), BencodeNode::str(comment));
    }
    let created_by = req
        .created_by
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(CREATED_BY_LABEL);
    root_map.insert(b"created by".to_vec(), BencodeNode::str(created_by));
    root_map.insert(
        b"creation date".to_vec(),
        BencodeNode::int(Utc::now().timestamp()),
    );
    root_map.insert(b"info".to_vec(), info_node);
    if !clean_webseeds.is_empty() {
        let ws_nodes = clean_webseeds.iter().map(|w| BencodeNode::str(w)).collect();
        root_map.insert(b"url-list".to_vec(), BencodeNode::list(ws_nodes));
    }

    let encoded_torrent = encode_bencode(&BencodeNode::dict(root_map));

    let out_parent = req
        .output_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| MhsError::PathUnsafe("missing output parent directory".into()))?;
    std::fs::create_dir_all(out_parent)?;
    validate_no_reparse_or_unc(&req.output_path, "output")?;

    let out_name = req
        .output_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| MhsError::PathUnsafe("invalid output .torrent file name".into()))?;
    let nonce = rand::thread_rng().next_u64();
    let tmp_path = out_parent.join(format!(".{out_name}.tmp.{nonce:016x}"));
    {
        let mut f = File::create(&tmp_path)?;
        if let Err(e) = f.write_all(&encoded_torrent).and_then(|_| f.sync_all()) {
            drop(f);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(MhsError::Io(e));
        }
    }
    if let Err(e) = move_file_atomic(&tmp_path, &req.output_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(map_win32_err(e));
    }

    Ok(CreatedTorrentResult {
        output_path: req.output_path.clone(),
        info_hash_hex,
        info_hash_bytes,
        info_hash_v2_bytes,
        piece_length,
        piece_count,
        total_bytes,
    })
}
