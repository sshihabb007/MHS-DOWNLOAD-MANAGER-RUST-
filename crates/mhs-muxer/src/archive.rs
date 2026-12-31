use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use flate2::bufread::MultiGzDecoder;
use mhs_core::error::{MhsError, MhsResult};
use mhs_core::path_safety::{sanitize_file_name, validate_relative_path_segments};
use tar::{Archive as TarArchive, EntryType, PaxExtensions};
use uuid::Uuid;
use zeroize::Zeroizing;
use zip::ZipArchive;
use zip::read::HasZipMetadata;
use zip::result::ZipError;

use crate::{ensure_safe_path, map_win32};

/// Maximum decompressed bytes permitted per extraction by default (20 GiB).
pub const DEFAULT_MAX_DECOMPRESSED_BYTES: u64 = 20 * 1024 * 1024 * 1024;
/// Grace threshold below which compression-ratio bomb checks do not trigger (10 MiB).
pub const RATIO_GRACE_BYTES: u64 = 10 * 1024 * 1024;
/// Maximum permitted decompressed-to-compressed ratio strictly above [`RATIO_GRACE_BYTES`].
pub const MAX_COMPRESSION_RATIO: f64 = 200.0;
/// Maximum number of archive entries permitted in a single extraction.
pub const MAX_EXTRACTED_ENTRIES: usize = 100_000;
/// Maximum directory/path segment depth permitted inside an archive.
pub const MAX_DIRECTORY_DEPTH: usize = 64;

const MIN_DISK_BUDGET_FLOOR_BYTES: u64 = 64 * 1024 * 1024;
const MAX_TAR_METADATA_BLOCK_BYTES: u64 = 65_536;
const STREAM_COPY_BUFFER_BYTES: usize = 64 * 1024;
const MAX_COLLISION_RETRIES: usize = 10_000;

// Unix file type bits in the upper 16 bits of ZIP `external_file_attributes`
const S_IFMT_TOP: u32 = 0xF000;
const S_IFIFO_TOP: u32 = 0x1000;
const S_IFCHR_TOP: u32 = 0x2000;
const S_IFBLK_TOP: u32 = 0x6000;
const S_IFLNK_TOP: u32 = 0xA000;
const S_IFSOCK_TOP: u32 = 0xC000;
// Windows `FILE_ATTRIBUTE_REPARSE_POINT` in lower 16 bits of `external_file_attributes`
const WIN_ATTR_REPARSE_POINT: u32 = 0x0400;

/// Controls whether extracted files are wrapped in a subfolder under `dest_dir`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SubfolderMode {
    /// Unwraps single-root archives directly into `dest_dir`; wraps multi-root archives under `<dest_dir>/<stem>`.
    #[default]
    Smart,
    /// Always extracts into `<dest_dir>/<stem>`.
    Always,
    /// Always extracts directly into `dest_dir`.
    Never,
}

/// Request specification for [`SafeArchiveExtractor::extract`] / [`extract_archive`].
#[derive(Clone)]
pub struct ExtractRequest {
    pub archive_path: PathBuf,
    pub dest_dir: PathBuf,
    pub subfolder_mode: SubfolderMode,
    pub passwords: Vec<Zeroizing<String>>,
    pub write_motw: bool,
    pub host_url: String,
    pub referrer_url: String,
    pub delete_archive_on_success: bool,
    pub max_decompressed_bytes: u64,
    pub use_hatch_zip_in_place: bool,
}

impl Default for ExtractRequest {
    fn default() -> Self {
        Self {
            archive_path: PathBuf::new(),
            dest_dir: PathBuf::new(),
            subfolder_mode: SubfolderMode::Smart,
            passwords: Vec::new(),
            write_motw: true,
            host_url: String::new(),
            referrer_url: String::new(),
            delete_archive_on_success: false,
            max_decompressed_bytes: DEFAULT_MAX_DECOMPRESSED_BYTES,
            use_hatch_zip_in_place: false,
        }
    }
}

impl fmt::Debug for ExtractRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExtractRequest")
            .field("archive_path", &self.archive_path)
            .field("dest_dir", &self.dest_dir)
            .field("subfolder_mode", &self.subfolder_mode)
            .field("passwords_count", &self.passwords.len())
            .field("write_motw", &self.write_motw)
            .field("host_url", &self.host_url)
            .field("referrer_url", &self.referrer_url)
            .field("delete_archive_on_success", &self.delete_archive_on_success)
            .field("max_decompressed_bytes", &self.max_decompressed_bytes)
            .finish()
    }
}

/// Result summary returned upon successful archive extraction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractResult {
    pub output_root: PathBuf,
    pub extracted_files: usize,
    pub total_bytes: u64,
    pub matched_password_index: Option<usize>,
}

/// In-process safe archive extractor with fail-closed Zip-Slip, symlink/reparse,
/// zip-bomb, disk-budget, and NTFS Mark-of-the-Web protections.
pub struct SafeArchiveExtractor;

impl SafeArchiveExtractor {
    /// Extracts an archive safely in-process without spawning any external binary.
    pub fn extract(req: ExtractRequest) -> MhsResult<ExtractResult> {
        extract_archive(req)
    }

    /// Returns `true` when `path` is a split-archive volume whose primary or sibling
    /// parts are missing or still present in `active_downloads`.
    pub fn is_incomplete_split_volume(path: &Path, active_downloads: &[PathBuf]) -> bool {
        is_incomplete_split_volume(path, active_downloads)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveFormat {
    Zip,
    Tar,
    TarGz,
    Gz,
    SevenZipExternal,
}

struct StagingDirGuard {
    path: PathBuf,
    armed: bool,
}

impl StagingDirGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        if self.armed && !self.path.as_os_str().is_empty() {
            let _ = mhs_win32::safe_delete_dir_no_follow(&self.path);
        }
    }
}

struct CountingReader<R> {
    inner: R,
    bytes_read: Arc<AtomicU64>,
}

impl<R> CountingReader<R> {
    fn new(inner: R, bytes_read: Arc<AtomicU64>) -> Self {
        Self { inner, bytes_read }
    }
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.bytes_read.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

struct TarBombGuardReader<R> {
    inner: R,
    decompressed_read: u64,
    compressed_counter: Option<Arc<AtomicU64>>,
    archive_file_len: u64,
    budget_bytes: u64,
    stream_cap_bytes: u64,
    recorded_error: Rc<RefCell<Option<MhsError>>>,
}

impl<R: Read> Read for TarBombGuardReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(err) = self.recorded_error.borrow().as_ref() {
            return Err(io::Error::new(ErrorKind::InvalidData, err.to_string()));
        }
        let n = self.inner.read(buf)?;
        if n == 0 {
            return Ok(0);
        }
        self.decompressed_read = self.decompressed_read.saturating_add(n as u64);

        let compressed_bytes = match &self.compressed_counter {
            Some(c) => c.load(Ordering::Relaxed).min(self.archive_file_len),
            None => self.archive_file_len,
        };
        if let Err(err) = check_ratio_only(self.decompressed_read, compressed_bytes) {
            let msg = err.to_string();
            *self.recorded_error.borrow_mut() = Some(err);
            return Err(io::Error::new(ErrorKind::InvalidData, msg));
        }
        if self.decompressed_read > self.stream_cap_bytes {
            let err = MhsError::ArchiveUnsafe(format!(
                "aborted archive extraction: TAR stream ({} bytes) exceeds budget limit ({} bytes)",
                self.decompressed_read, self.budget_bytes
            ));
            let msg = err.to_string();
            *self.recorded_error.borrow_mut() = Some(err);
            return Err(io::Error::new(ErrorKind::InvalidData, msg));
        }
        Ok(n)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SplitVolumeKind {
    /// `<prefix>.part<digits>.rar` (case-insensitive)
    RarPart { prefix: String, part_num: u32 },
    /// `<prefix>.zip.<3digits>` or `<prefix>.7z.<3digits>`
    NumericSplit {
        prefix: String,
        ext: String,
        part_num: u32,
        raw_digits: String,
    },
    /// `<prefix>.r<2digits>` (old-style RAR secondary volume)
    OldRarSecondary { prefix: String },
    /// `<prefix>.rar` (potential primary for `.rNN` or `.partN.rar` siblings)
    PlainRarPrimary { prefix: String },
}

fn strip_in_progress_suffix(name: &str) -> &str {
    let lower = name.to_ascii_lowercase();
    for suffix in [".mhs.part", ".part"] {
        if lower.ends_with(suffix) {
            return &name[..name.len() - suffix.len()];
        }
    }
    if let Some(idx) = lower.rfind(".part") {
        let after = &lower[idx + 5..];
        // Match `.rar.part*` or `.001.part*` style in-progress temp suffixes without stripping `.part2.rar`
        if !after.contains('.') {
            return &name[..idx];
        }
    }
    name
}

fn parse_split_volume(file_name: &str) -> Option<SplitVolumeKind> {
    let clean = strip_in_progress_suffix(file_name.trim());
    let lower = clean.to_ascii_lowercase();

    // 1. `<prefix>.part<digits>.rar`
    if lower.ends_with(".rar") {
        let before_rar = &clean[..clean.len() - 4];
        let before_rar_lower = &lower[..lower.len() - 4];
        if let Some(part_pos) = before_rar_lower.rfind(".part") {
            let digits = &before_rar[part_pos + 5..];
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                let prefix = before_rar[..part_pos].to_string();
                let part_num = digits.parse::<u32>().unwrap_or(0);
                if !prefix.is_empty() {
                    return Some(SplitVolumeKind::RarPart { prefix, part_num });
                }
            }
        }
        let prefix = before_rar.to_string();
        if !prefix.is_empty() {
            return Some(SplitVolumeKind::PlainRarPrimary { prefix });
        }
    }

    // 2. `<prefix>.zip.<3digits>` or `<prefix>.7z.<3digits>`
    if let Some(dot_pos) = lower.rfind('.') {
        let tail = &lower[dot_pos + 1..];
        if tail.len() == 3 && tail.bytes().all(|b| b.is_ascii_digit()) {
            let base = &clean[..dot_pos];
            let base_lower = &lower[..dot_pos];
            for ext in [".zip", ".7z"] {
                if base_lower.ends_with(ext) {
                    let prefix = base[..base.len() - ext.len()].to_string();
                    if !prefix.is_empty() {
                        let part_num = tail.parse::<u32>().unwrap_or(0);
                        return Some(SplitVolumeKind::NumericSplit {
                            prefix,
                            ext: ext[1..].to_string(),
                            part_num,
                            raw_digits: tail.to_string(),
                        });
                    }
                }
            }
        }

        // 3. `<prefix>.r<2digits>`
        if tail.len() == 3 && tail.starts_with('r') && tail[1..].bytes().all(|b| b.is_ascii_digit())
        {
            let prefix = clean[..dot_pos].to_string();
            if !prefix.is_empty() {
                return Some(SplitVolumeKind::OldRarSecondary { prefix });
            }
        }
    }

    None
}

fn normalized_parent_for_compare(path: &Path) -> String {
    let stripped = mhs_win32::strip_verbatim_prefix(path);
    match stripped.parent() {
        Some(p) => {
            let s = p.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
            if s == "." { String::new() } else { s }
        }
        None => String::new(),
    }
}

fn same_parent_dir(a: &Path, b: &Path) -> bool {
    let pa = normalized_parent_for_compare(a);
    let pb = normalized_parent_for_compare(b);
    pa == pb
}

fn same_split_group(target_kind: &SplitVolumeKind, candidate_kind: &SplitVolumeKind) -> bool {
    match (target_kind, candidate_kind) {
        (
            SplitVolumeKind::RarPart { prefix: p1, .. },
            SplitVolumeKind::RarPart { prefix: p2, .. },
        )
        | (
            SplitVolumeKind::RarPart { prefix: p1, .. },
            SplitVolumeKind::PlainRarPrimary { prefix: p2 },
        )
        | (
            SplitVolumeKind::PlainRarPrimary { prefix: p1 },
            SplitVolumeKind::RarPart { prefix: p2, .. },
        ) => p1.eq_ignore_ascii_case(p2),
        (
            SplitVolumeKind::NumericSplit {
                prefix: p1,
                ext: e1,
                ..
            },
            SplitVolumeKind::NumericSplit {
                prefix: p2,
                ext: e2,
                ..
            },
        ) => p1.eq_ignore_ascii_case(p2) && e1.eq_ignore_ascii_case(e2),
        (
            SplitVolumeKind::OldRarSecondary { prefix: p1 },
            SplitVolumeKind::OldRarSecondary { prefix: p2 },
        )
        | (
            SplitVolumeKind::OldRarSecondary { prefix: p1 },
            SplitVolumeKind::PlainRarPrimary { prefix: p2 },
        )
        | (
            SplitVolumeKind::PlainRarPrimary { prefix: p1 },
            SplitVolumeKind::OldRarSecondary { prefix: p2 },
        ) => p1.eq_ignore_ascii_case(p2),
        _ => false,
    }
}

fn primary_exists_on_disk(path: &Path, kind: &SplitVolumeKind) -> bool {
    let Some(dir) = path.parent() else {
        return false;
    };
    if !dir.exists() {
        return false;
    }
    match kind {
        SplitVolumeKind::RarPart { prefix, part_num } => {
            if *part_num == 1 {
                return path.exists();
            }
            [".part1.rar", ".part01.rar", ".part001.rar", ".part0001.rar"]
                .iter()
                .any(|s| dir.join(format!("{prefix}{s}")).exists())
        }
        SplitVolumeKind::NumericSplit {
            prefix,
            ext,
            raw_digits,
            ..
        } => {
            if raw_digits == "001" {
                path.exists()
            } else {
                dir.join(format!("{prefix}.{ext}.001")).exists()
            }
        }
        SplitVolumeKind::OldRarSecondary { prefix } => dir.join(format!("{prefix}.rar")).exists(),
        SplitVolumeKind::PlainRarPrimary { .. } => path.exists(),
    }
}

fn dir_has_in_progress_sibling(path: &Path, kind: &SplitVolumeKind) -> bool {
    let Some(dir) = path.parent() else {
        return false;
    };
    if dir.as_os_str().is_empty() || mhs_win32::has_reparse_point_in_path(dir) {
        return false;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if strip_in_progress_suffix(&name).len() == name.len() {
            continue;
        }
        if let Some(cand_kind) = parse_split_volume(&name)
            && same_split_group(kind, &cand_kind)
        {
            return true;
        }
    }
    false
}

/// Returns `true` if `path` is part of a split archive (`.partN.rar`, `.zip.NNN`, `.7z.NNN`, `.rNN`)
/// whose primary volume is missing or whose sibling volumes remain in `active_downloads`.
pub fn is_incomplete_split_volume(path: &Path, active_downloads: &[PathBuf]) -> bool {
    let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let Some(kind) = parse_split_volume(file_name) else {
        return false;
    };

    for active in active_downloads {
        if !same_parent_dir(path, active) {
            continue;
        }
        let Some(active_name) = active.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Some(active_kind) = parse_split_volume(active_name)
            && same_split_group(&kind, &active_kind)
        {
            return true;
        }
    }

    if dir_has_in_progress_sibling(path, &kind) {
        return true;
    }

    match &kind {
        SplitVolumeKind::RarPart { part_num, .. } => {
            *part_num != 1 && !primary_exists_on_disk(path, &kind)
        }
        SplitVolumeKind::NumericSplit { raw_digits, .. } => {
            raw_digits != "001" && !primary_exists_on_disk(path, &kind)
        }
        SplitVolumeKind::OldRarSecondary { .. } => !primary_exists_on_disk(path, &kind),
        SplitVolumeKind::PlainRarPrimary { .. } => false,
    }
}

/// Extracts an archive safely into `req.dest_dir` via a scoped staging folder.
pub fn extract_archive(req: ExtractRequest) -> MhsResult<ExtractResult> {
    if req.archive_path.as_os_str().is_empty() {
        return Err(MhsError::PathUnsafe("empty archive path".to_string()));
    }
    if req.dest_dir.as_os_str().is_empty() {
        return Err(MhsError::PathUnsafe(
            "empty destination directory".to_string(),
        ));
    }

    ensure_safe_path(&req.archive_path)?;
    let archive_meta = fs::symlink_metadata(&req.archive_path).map_err(|err| {
        if err.kind() == ErrorKind::NotFound {
            MhsError::NotFound(format!(
                "archive file not found: {}",
                req.archive_path.display()
            ))
        } else {
            MhsError::Io(err)
        }
    })?;
    if archive_meta.file_type().is_symlink() || !archive_meta.is_file() {
        return Err(MhsError::PathUnsafe(format!(
            "archive path is not a safe regular file: {}",
            req.archive_path.display()
        )));
    }
    let archive_file_len = archive_meta.len();
    if archive_file_len == 0 {
        return Err(MhsError::ArchiveUnsafe(format!(
            "archive file is empty: {}",
            req.archive_path.display()
        )));
    }

    if is_incomplete_split_volume(&req.archive_path, &[]) {
        return Err(MhsError::ArchiveUnsafe(format!(
            "incomplete or secondary split archive volume cannot be extracted: {}",
            req.archive_path.display()
        )));
    }

    ensure_safe_path(&req.dest_dir)?;
    fs::create_dir_all(&req.dest_dir)?;
    ensure_safe_path(&req.dest_dir)?;

    let avail_disk = mhs_win32::get_available_disk_bytes(&req.dest_dir).map_err(map_win32)?;
    let min_required =
        MIN_DISK_BUDGET_FLOOR_BYTES.saturating_add(mhs_win32::DISK_SAFETY_MARGIN_BYTES);
    if avail_disk < min_required {
        return Err(MhsError::MuxerError(format!(
            "insufficient free disk space for extraction: {avail_disk} bytes available, {min_required} bytes required"
        )));
    }
    let disk_cap = avail_disk
        .saturating_sub(mhs_win32::DISK_SAFETY_MARGIN_BYTES)
        .max(MIN_DISK_BUDGET_FLOOR_BYTES);
    let requested_cap = if req.max_decompressed_bytes == 0 {
        DEFAULT_MAX_DECOMPRESSED_BYTES
    } else {
        req.max_decompressed_bytes
            .min(DEFAULT_MAX_DECOMPRESSED_BYTES)
    };
    let effective_budget = requested_cap.min(disk_cap);

    let format = detect_archive_format(&req.archive_path)?;
    let stem = get_archive_stem(&req.archive_path);

    let staging_name = format!(".mdm-extract-{}", &Uuid::new_v4().simple().to_string()[..8]);
    let staging_dir = req.dest_dir.join(staging_name);
    ensure_safe_path(&staging_dir)?;
    fs::create_dir(&staging_dir)?;
    let mut staging_guard = StagingDirGuard::new(staging_dir.clone());
    ensure_safe_path(&staging_dir)?;

    let outcome = if req.use_hatch_zip_in_place
        && let Some(hatch_exe) = find_hatchzip_executable()
        && let Ok(hz_out) = try_extract_with_hatchzip_in_place(
            &hatch_exe,
            &req,
            &staging_dir,
            archive_file_len,
            effective_budget,
        ) {
        hz_out
    } else {
        match format {
            ArchiveFormat::Zip => match extract_zip_to_staging(
                &req,
                &staging_dir,
                &stem,
                archive_file_len,
                effective_budget,
            ) {
                Ok(ok) => ok,
                Err(zip_err) => {
                    let is_unsupported_compression = matches!(
                        &zip_err,
                        MhsError::ArchiveUnsafe(msg)
                            if msg.starts_with("unsupported Zip archive:")
                    );
                    if is_unsupported_compression && find_seven_zip_executable().is_some() {
                        reset_staging_dir(&staging_dir)?;
                        extract_with_seven_zip_candidates(
                            &req,
                            &staging_dir,
                            &stem,
                            archive_file_len,
                            effective_budget,
                        )
                        .map_err(|_| zip_err)?
                    } else {
                        return Err(zip_err);
                    }
                }
            },
            ArchiveFormat::Tar => extract_tar_to_staging(
                &req,
                &staging_dir,
                &stem,
                archive_file_len,
                effective_budget,
                false,
            )?,
            ArchiveFormat::TarGz => extract_tar_to_staging(
                &req,
                &staging_dir,
                &stem,
                archive_file_len,
                effective_budget,
                true,
            )?,
            ArchiveFormat::Gz => extract_gz_to_staging(
                &req,
                &staging_dir,
                &stem,
                archive_file_len,
                effective_budget,
            )?,
            ArchiveFormat::SevenZipExternal => extract_with_seven_zip_candidates(
                &req,
                &staging_dir,
                &stem,
                archive_file_len,
                effective_budget,
            )?,
        }
    };

    if req.write_motw {
        for file_path in &outcome.staged_files {
            ensure_safe_path(file_path)?;
            mhs_win32::write_zone_identifier(file_path, &req.host_url, &req.referrer_url)
                .map_err(map_win32)?;
        }
    }

    let output_root = promote_staging_contents(
        &staging_dir,
        &req.dest_dir,
        &stem,
        req.subfolder_mode,
        &mut staging_guard,
    )?;

    if req.delete_archive_on_success {
        delete_archive_file_safely(&req.archive_path);
    }

    Ok(ExtractResult {
        output_root,
        extracted_files: outcome.staged_files.len(),
        total_bytes: outcome.total_bytes,
        matched_password_index: outcome.matched_password_index,
    })
}

struct StagedOutcome {
    staged_files: Vec<PathBuf>,
    total_bytes: u64,
    matched_password_index: Option<usize>,
}

fn detect_archive_format(path: &Path) -> MhsResult<ArchiveFormat> {
    let mut file = File::open(path)?;
    let mut magic = [0u8; 264];
    let mut read_total = 0usize;
    while read_total < magic.len() {
        let n = file.read(&mut magic[read_total..])?;
        if n == 0 {
            break;
        }
        read_total += n;
    }
    let slice = &magic[..read_total];
    let lower_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    if slice.len() >= 4
        && slice[0] == 0x50
        && slice[1] == 0x4B
        && matches!(slice[2], 0x03 | 0x05 | 0x07)
    {
        return Ok(ArchiveFormat::Zip);
    }
    if slice.len() >= 6 && slice[..6] == [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C] {
        return Ok(ArchiveFormat::SevenZipExternal);
    }
    if slice.len() >= 6 && slice[..6] == [0x52, 0x61, 0x72, 0x21, 0x1A, 0x07] {
        return Ok(ArchiveFormat::SevenZipExternal);
    }
    if slice.len() >= 6 && slice[..6] == [0xFD, 0x37, 0x7A, 0x58, 0x5A, 0x00] {
        return Ok(ArchiveFormat::SevenZipExternal);
    }
    if slice.len() >= 3 && slice[..3] == [0x42, 0x5A, 0x68] {
        return Ok(ArchiveFormat::SevenZipExternal);
    }
    if slice.len() >= 262 && &slice[257..262] == b"ustar" {
        return Ok(ArchiveFormat::Tar);
    }
    if slice.len() >= 2 && slice[0] == 0x1F && slice[1] == 0x8B {
        if lower_name.ends_with(".tar.gz") || lower_name.ends_with(".tgz") {
            return Ok(ArchiveFormat::TarGz);
        }
        return Ok(ArchiveFormat::Gz);
    }

    if lower_name.ends_with(".zip") {
        return Ok(ArchiveFormat::Zip);
    }
    if lower_name.ends_with(".tar.gz") || lower_name.ends_with(".tgz") {
        return Ok(ArchiveFormat::TarGz);
    }
    if lower_name.ends_with(".tar") {
        return Ok(ArchiveFormat::Tar);
    }
    if lower_name.ends_with(".gz") {
        return Ok(ArchiveFormat::Gz);
    }
    if lower_name.ends_with(".7z")
        || lower_name.ends_with(".rar")
        || lower_name.ends_with(".xz")
        || lower_name.ends_with(".txz")
        || lower_name.ends_with(".tar.xz")
        || lower_name.ends_with(".bz2")
        || lower_name.ends_with(".tar.bz2")
        || lower_name.ends_with(".7z.001")
        || lower_name.ends_with(".zip.001")
    {
        return Ok(ArchiveFormat::SevenZipExternal);
    }

    Err(MhsError::ArchiveUnsafe(format!(
        "unrecognized or unsupported archive format: {}",
        path.display()
    )))
}

fn get_archive_stem(archive_path: &Path) -> String {
    let file_name = archive_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("archive");
    let lower = file_name.to_ascii_lowercase();

    let raw_stem = if lower.ends_with(".tar.gz") && file_name.len() > 7 {
        &file_name[..file_name.len() - 7]
    } else if let Some(split) = parse_split_volume(file_name) {
        match split {
            SplitVolumeKind::RarPart { prefix, .. }
            | SplitVolumeKind::NumericSplit { prefix, .. }
            | SplitVolumeKind::OldRarSecondary { prefix }
            | SplitVolumeKind::PlainRarPrimary { prefix } => {
                return sanitize_file_name(&prefix);
            }
        }
    } else {
        Path::new(file_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("archive")
    };

    if raw_stem.is_empty() {
        "archive".to_string()
    } else {
        sanitize_file_name(raw_stem)
    }
}

fn validate_entry_path(
    raw_name: &str,
    staging_dir: &Path,
    dest_dir: &Path,
    subfolder_mode: SubfolderMode,
    stem: &str,
) -> MhsResult<(PathBuf, PathBuf)> {
    if raw_name.contains('\0') {
        return Err(MhsError::PathUnsafe(format!(
            "archive entry contains NUL byte: {raw_name:?}"
        )));
    }
    let segments = validate_relative_path_segments(raw_name)?;
    if segments.len() > MAX_DIRECTORY_DEPTH {
        return Err(MhsError::ArchiveUnsafe(format!(
            "archive entry exceeds maximum directory depth ({MAX_DIRECTORY_DEPTH}): {raw_name}"
        )));
    }

    let mut rel = PathBuf::new();
    for seg in &segments {
        rel.push(seg);
    }

    let staged_path = staging_dir.join(&rel);
    ensure_safe_path(&staged_path)?;

    match subfolder_mode {
        SubfolderMode::Always => {
            ensure_safe_path(&dest_dir.join(stem).join(&rel))?;
        }
        SubfolderMode::Smart | SubfolderMode::Never => {
            ensure_safe_path(&dest_dir.join(&rel))?;
        }
    }

    Ok((rel, staged_path))
}

fn check_ratio_only(decompressed_bytes: u64, compressed_bytes: u64) -> MhsResult<()> {
    if decompressed_bytes > RATIO_GRACE_BYTES {
        if compressed_bytes == 0 {
            return Err(MhsError::ArchiveUnsafe(
                "aborted archive extraction: zero compressed bytes for >10 MiB payload".to_string(),
            ));
        }
        let ratio = decompressed_bytes as f64 / compressed_bytes as f64;
        if ratio > MAX_COMPRESSION_RATIO {
            return Err(MhsError::ArchiveUnsafe(format!(
                "aborted archive extraction: decompression bomb detected ({ratio:.1}:1 ratio exceeds {MAX_COMPRESSION_RATIO:.0}:1 limit)"
            )));
        }
    }
    Ok(())
}

fn check_bomb_limits(
    decompressed_bytes: u64,
    compressed_bytes: u64,
    budget_bytes: u64,
) -> MhsResult<()> {
    if decompressed_bytes > budget_bytes {
        return Err(MhsError::ArchiveUnsafe(format!(
            "aborted archive extraction: decompressed size ({decompressed_bytes} bytes) exceeds budget limit ({budget_bytes} bytes)"
        )));
    }
    check_ratio_only(decompressed_bytes, compressed_bytes)
}

fn copy_bounded<R: Read>(
    reader: &mut R,
    writer: &mut File,
    buf: &mut [u8],
    total_extracted: &mut u64,
    compressed_basis: &dyn Fn() -> u64,
    entry_compressed_basis: Option<u64>,
    budget_bytes: u64,
) -> MhsResult<u64> {
    let mut entry_bytes = 0u64;
    loop {
        let n = reader.read(buf).map_err(map_reader_error)?;
        if n == 0 {
            break;
        }
        let n64 = n as u64;
        *total_extracted = total_extracted
            .checked_add(n64)
            .ok_or_else(|| MhsError::ArchiveUnsafe("decompressed size overflow".to_string()))?;
        entry_bytes = entry_bytes
            .checked_add(n64)
            .ok_or_else(|| MhsError::ArchiveUnsafe("entry size overflow".to_string()))?;

        check_bomb_limits(*total_extracted, compressed_basis(), budget_bytes)?;
        if let Some(entry_comp) = entry_compressed_basis {
            check_bomb_limits(entry_bytes, entry_comp, budget_bytes)?;
        }

        writer.write_all(&buf[..n])?;
    }
    writer.flush()?;
    Ok(entry_bytes)
}

fn map_reader_error(err: io::Error) -> MhsError {
    if (err.raw_os_error().is_none()
        && matches!(
            err.kind(),
            ErrorKind::InvalidData
                | ErrorKind::UnexpectedEof
                | ErrorKind::InvalidInput
                | ErrorKind::Other
        ))
        || matches!(
            err.kind(),
            ErrorKind::InvalidData | ErrorKind::UnexpectedEof
        )
    {
        MhsError::ArchiveUnsafe(err.to_string())
    } else {
        MhsError::Io(err)
    }
}

fn map_zip_error(err: ZipError) -> MhsError {
    match err {
        ZipError::Io(e) => map_reader_error(e),
        ZipError::InvalidPassword => {
            MhsError::ArchiveUnsafe("incorrect archive password".to_string())
        }
        ZipError::UnsupportedArchive(msg) if msg == ZipError::PASSWORD_REQUIRED => {
            MhsError::ArchiveUnsafe("archive requires a password".to_string())
        }
        other => MhsError::ArchiveUnsafe(other.to_string()),
    }
}

fn is_zip_password_retryable_error(err: &ZipError) -> bool {
    match err {
        ZipError::InvalidPassword => true,
        ZipError::UnsupportedArchive(msg) => *msg == ZipError::PASSWORD_REQUIRED,
        ZipError::Io(io_err) => matches!(
            io_err.kind(),
            ErrorKind::InvalidData | ErrorKind::UnexpectedEof | ErrorKind::InvalidInput
        ),
        _ => false,
    }
}

fn reset_staging_dir(staging_dir: &Path) -> MhsResult<()> {
    ensure_safe_path(staging_dir)?;
    mhs_win32::safe_delete_dir_no_follow(staging_dir).map_err(map_win32)?;
    ensure_safe_path(staging_dir)?;
    fs::create_dir(staging_dir)?;
    ensure_safe_path(staging_dir)?;
    Ok(())
}

fn check_zip_external_attributes(
    name: &str,
    external_attrs: u32,
    is_symlink: bool,
) -> MhsResult<()> {
    if is_symlink {
        return Err(MhsError::ArchiveUnsafe(format!(
            "blocked symbolic link entry in ZIP archive: {name}"
        )));
    }
    let unix_type = (external_attrs >> 16) & S_IFMT_TOP;
    if unix_type == S_IFLNK_TOP {
        return Err(MhsError::ArchiveUnsafe(format!(
            "blocked Unix symbolic link entry in ZIP archive: {name}"
        )));
    }
    if matches!(
        unix_type,
        S_IFIFO_TOP | S_IFCHR_TOP | S_IFBLK_TOP | S_IFSOCK_TOP
    ) {
        return Err(MhsError::ArchiveUnsafe(format!(
            "blocked special Unix device/FIFO/socket entry in ZIP archive: {name}"
        )));
    }
    if (external_attrs & WIN_ATTR_REPARSE_POINT) != 0 {
        return Err(MhsError::ArchiveUnsafe(format!(
            "blocked Windows reparse-point entry in ZIP archive: {name}"
        )));
    }
    Ok(())
}

struct ZipEntryPlan {
    index: usize,
    staged_path: PathBuf,
    is_dir: bool,
    encrypted: bool,
    compressed_size: u64,
}

fn build_zip_password_candidates<'a>(
    passwords: &'a [Zeroizing<String>],
    any_encrypted: bool,
) -> Vec<(Option<usize>, &'a str)> {
    if !any_encrypted {
        return vec![(None, "")];
    }
    let mut candidates: Vec<(Option<usize>, &'a str)> = Vec::with_capacity(passwords.len() + 1);
    let mut push_unique = |idx: Option<usize>, pwd: &'a str| {
        if !candidates.iter().any(|(_, existing)| *existing == pwd) {
            candidates.push((idx, pwd));
        }
    };

    if let Some(first) = passwords.first() {
        push_unique(Some(0), first.as_str());
    }
    // Try empty password before scanning saved MRU passwords (matching C# `[explicit, "", ...mru]`)
    if let Some(empty_idx) = passwords.iter().position(|p| p.is_empty()) {
        push_unique(Some(empty_idx), "");
    } else {
        push_unique(None, "");
    }
    for (idx, pwd) in passwords.iter().enumerate().skip(1) {
        push_unique(Some(idx), pwd.as_str());
    }
    candidates
}

fn extract_zip_to_staging(
    req: &ExtractRequest,
    staging_dir: &Path,
    stem: &str,
    archive_file_len: u64,
    budget_bytes: u64,
) -> MhsResult<StagedOutcome> {
    let file = File::open(&req.archive_path)?;
    let mut archive = ZipArchive::new(BufReader::new(file)).map_err(map_zip_error)?;

    if archive.len() > MAX_EXTRACTED_ENTRIES {
        return Err(MhsError::ArchiveUnsafe(format!(
            "archive exceeds maximum entry count limit ({MAX_EXTRACTED_ENTRIES})"
        )));
    }

    let mut plans = Vec::with_capacity(archive.len());
    let mut total_declared_uncompressed = 0u64;
    let mut total_declared_compressed = 0u64;
    let mut any_encrypted = false;

    for idx in 0..archive.len() {
        let entry = archive.by_index_raw(idx).map_err(map_zip_error)?;
        if entry.name_raw().contains(&0) {
            return Err(MhsError::PathUnsafe(format!(
                "ZIP entry contains raw NUL byte: {:?}",
                entry.name()
            )));
        }

        let ext_attrs = entry.get_metadata().external_attributes;
        check_zip_external_attributes(entry.name(), ext_attrs, entry.is_symlink())?;

        let (_rel, staged_path) = validate_entry_path(
            entry.name(),
            staging_dir,
            &req.dest_dir,
            req.subfolder_mode,
            stem,
        )?;

        let is_dir = entry.is_dir();
        if !is_dir {
            let uncomp = entry.size();
            let comp = entry.compressed_size();
            total_declared_uncompressed = total_declared_uncompressed
                .checked_add(uncomp)
                .ok_or_else(|| {
                    MhsError::ArchiveUnsafe("declared archive size overflow".to_string())
                })?;
            total_declared_compressed = total_declared_compressed.saturating_add(comp);

            check_bomb_limits(uncomp, comp, budget_bytes)?;
            check_bomb_limits(
                total_declared_uncompressed,
                total_declared_compressed.min(archive_file_len),
                budget_bytes,
            )?;
            if entry.encrypted() {
                any_encrypted = true;
            }
        }

        plans.push(ZipEntryPlan {
            index: idx,
            staged_path,
            is_dir,
            encrypted: entry.encrypted(),
            compressed_size: entry.compressed_size(),
        });
    }

    let archive_compressed_basis = if total_declared_compressed > 0 {
        total_declared_compressed.min(archive_file_len)
    } else {
        archive_file_len
    };

    let candidates = build_zip_password_candidates(&req.passwords, any_encrypted);
    let mut copy_buf = vec![0u8; STREAM_COPY_BUFFER_BYTES];
    let mut last_password_err: Option<MhsError> = None;

    for (attempt_idx, (orig_pwd_idx, pwd)) in candidates.iter().enumerate() {
        if attempt_idx > 0 {
            reset_staging_dir(staging_dir)?;
        }

        let mut total_bytes = 0u64;
        let mut staged_files = Vec::new();
        let mut retry_next_password = false;

        for plan in &plans {
            ensure_safe_path(&plan.staged_path)?;
            if plan.is_dir {
                fs::create_dir_all(&plan.staged_path)?;
                ensure_safe_path(&plan.staged_path)?;
                continue;
            }

            if let Some(parent) = plan.staged_path.parent() {
                ensure_safe_path(parent)?;
                fs::create_dir_all(parent)?;
                ensure_safe_path(parent)?;
            }
            ensure_safe_path(&plan.staged_path)?;

            let opened = if plan.encrypted {
                archive.by_index_decrypt(plan.index, pwd.as_bytes())
            } else {
                archive.by_index(plan.index)
            };

            let mut entry_reader = match opened {
                Ok(r) => r,
                Err(zip_err) => {
                    if any_encrypted && is_zip_password_retryable_error(&zip_err) {
                        last_password_err = Some(map_zip_error(zip_err));
                        retry_next_password = true;
                        break;
                    }
                    return Err(map_zip_error(zip_err));
                }
            };

            let mut out_file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&plan.staged_path)?;

            let mut read_err: Option<io::Error> = None;
            let mut copy_res: MhsResult<u64> = Ok(0);
            let mut entry_bytes = 0u64;
            loop {
                match entry_reader.read(&mut copy_buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let n64 = n as u64;
                        total_bytes = match total_bytes.checked_add(n64) {
                            Some(v) => v,
                            None => {
                                copy_res = Err(MhsError::ArchiveUnsafe(
                                    "decompressed size overflow".to_string(),
                                ));
                                break;
                            }
                        };
                        entry_bytes = match entry_bytes.checked_add(n64) {
                            Some(v) => v,
                            None => {
                                copy_res =
                                    Err(MhsError::ArchiveUnsafe("entry size overflow".to_string()));
                                break;
                            }
                        };
                        if let Err(e) =
                            check_bomb_limits(total_bytes, archive_compressed_basis, budget_bytes)
                        {
                            copy_res = Err(e);
                            break;
                        }
                        if plan.compressed_size > 0
                            && let Err(e) =
                                check_bomb_limits(entry_bytes, plan.compressed_size, budget_bytes)
                        {
                            copy_res = Err(e);
                            break;
                        }
                        if let Err(e) = out_file.write_all(&copy_buf[..n]) {
                            copy_res = Err(MhsError::Io(e));
                            break;
                        }
                    }
                    Err(e) => {
                        read_err = Some(e);
                        break;
                    }
                }
            }

            copy_res?;
            if let Some(io_err) = read_err {
                // ZipCrypto can pass the 1-byte header check on a wrong password and fail on CRC/deflate.
                if any_encrypted
                    && matches!(
                        io_err.kind(),
                        ErrorKind::InvalidData | ErrorKind::UnexpectedEof | ErrorKind::InvalidInput
                    )
                {
                    last_password_err = Some(map_reader_error(io_err));
                    retry_next_password = true;
                    break;
                }
                return Err(map_reader_error(io_err));
            }

            out_file.flush()?;
            staged_files.push(plan.staged_path.clone());
        }

        if !retry_next_password {
            return Ok(StagedOutcome {
                staged_files,
                total_bytes,
                matched_password_index: if any_encrypted { *orig_pwd_idx } else { None },
            });
        }
    }

    Err(last_password_err.unwrap_or_else(|| {
        MhsError::ArchiveUnsafe(
            "failed to decrypt archive with provided password candidates".to_string(),
        )
    }))
}

struct PendingPaxMeta {
    path: Option<String>,
    size: Option<u64>,
}

fn read_bounded_tar_metadata(
    entry: &mut tar::Entry<'_, Box<dyn Read>>,
    max_bytes: u64,
    label: &str,
    recorded_error: &Rc<RefCell<Option<MhsError>>>,
) -> MhsResult<Vec<u8>> {
    let declared = entry.size();
    if declared > max_bytes {
        return Err(MhsError::ArchiveUnsafe(format!(
            "TAR {label} metadata block ({declared} bytes) exceeds {max_bytes}-byte limit"
        )));
    }
    let mut buf = Vec::with_capacity(declared as usize);
    let mut limited = entry.take(max_bytes + 1);
    if let Err(io_err) = limited.read_to_end(&mut buf) {
        if let Some(bomb_err) = recorded_error.borrow_mut().take() {
            return Err(bomb_err);
        }
        return Err(map_reader_error(io_err));
    }
    let actual = buf.len() as u64;
    if actual > max_bytes {
        return Err(MhsError::ArchiveUnsafe(format!(
            "TAR {label} metadata block exceeded {max_bytes}-byte limit"
        )));
    }
    if actual != declared {
        return Err(MhsError::ArchiveUnsafe(format!(
            "truncated TAR {label} metadata block: expected {declared} bytes, got {actual}"
        )));
    }
    Ok(buf)
}

fn parse_pax_metadata_block(
    buf: &[u8],
    is_global: bool,
    staging_dir: &Path,
    dest_dir: &Path,
    subfolder_mode: SubfolderMode,
    stem: &str,
    budget_bytes: u64,
) -> MhsResult<PendingPaxMeta> {
    let mut pax_path: Option<String> = None;
    let mut pax_size: Option<u64> = None;

    for ext_res in PaxExtensions::new(buf) {
        let ext = ext_res.map_err(map_reader_error)?;
        let key = ext.key_bytes();
        if key == b"linkpath" || key.starts_with(b"GNU.sparse.") {
            return Err(MhsError::ArchiveUnsafe(
                "blocked unsafe linkpath/sparse PAX attribute in TAR archive".to_string(),
            ));
        }
        if key == b"path" {
            if is_global {
                return Err(MhsError::ArchiveUnsafe(
                    "blocked path override in TAR global PAX header".to_string(),
                ));
            }
            if pax_path.is_some() {
                return Err(MhsError::ArchiveUnsafe(
                    "blocked duplicate PAX path attribute in TAR entry".to_string(),
                ));
            }
            let s = std::str::from_utf8(ext.value_bytes()).map_err(|_| {
                MhsError::PathUnsafe("non-UTF-8 PAX path in TAR archive".to_string())
            })?;
            let _ = validate_entry_path(s, staging_dir, dest_dir, subfolder_mode, stem)?;
            pax_path = Some(s.to_string());
        } else if key == b"size" {
            if is_global {
                return Err(MhsError::ArchiveUnsafe(
                    "blocked size override in TAR global PAX header".to_string(),
                ));
            }
            if pax_size.is_some() {
                return Err(MhsError::ArchiveUnsafe(
                    "blocked duplicate PAX size attribute in TAR entry".to_string(),
                ));
            }
            let sz_str = std::str::from_utf8(ext.value_bytes()).map_err(|_| {
                MhsError::ArchiveUnsafe("non-UTF-8 PAX size in TAR archive".to_string())
            })?;
            let sz = sz_str.parse::<u64>().map_err(|_| {
                MhsError::ArchiveUnsafe(format!("invalid PAX size attribute: {sz_str:?}"))
            })?;
            if sz > budget_bytes {
                return Err(MhsError::ArchiveUnsafe(format!(
                    "TAR PAX declared size ({sz} bytes) exceeds budget limit ({budget_bytes} bytes)"
                )));
            }
            pax_size = Some(sz);
        }
    }

    Ok(PendingPaxMeta {
        path: pax_path,
        size: pax_size,
    })
}

fn extract_tar_to_staging(
    req: &ExtractRequest,
    staging_dir: &Path,
    stem: &str,
    archive_file_len: u64,
    budget_bytes: u64,
    gzip_compressed: bool,
) -> MhsResult<StagedOutcome> {
    let file = File::open(&req.archive_path)?;
    let recorded_error: Rc<RefCell<Option<MhsError>>> = Rc::new(RefCell::new(None));
    let stream_slack = (budget_bytes / 16).clamp(1024 * 1024, 52 * 1024 * 1024);
    let stream_cap_bytes = budget_bytes.saturating_add(stream_slack);

    let compressed_counter = Arc::new(AtomicU64::new(0));
    let reader: Box<dyn Read> = if gzip_compressed {
        let counting = CountingReader::new(file, Arc::clone(&compressed_counter));
        let gz = MultiGzDecoder::new(BufReader::with_capacity(8192, counting));
        Box::new(TarBombGuardReader {
            inner: gz,
            decompressed_read: 0,
            compressed_counter: Some(Arc::clone(&compressed_counter)),
            archive_file_len,
            budget_bytes,
            stream_cap_bytes,
            recorded_error: Rc::clone(&recorded_error),
        })
    } else {
        Box::new(TarBombGuardReader {
            inner: BufReader::with_capacity(64 * 1024, file),
            decompressed_read: 0,
            compressed_counter: None,
            archive_file_len,
            budget_bytes,
            stream_cap_bytes,
            recorded_error: Rc::clone(&recorded_error),
        })
    };

    let mut archive = TarArchive::new(reader);
    let entries = archive
        .entries()
        .map_err(|e| {
            recorded_error
                .borrow_mut()
                .take()
                .unwrap_or_else(|| map_reader_error(e))
        })?
        .raw(true);

    let mut entries_seen = 0usize;
    let mut total_bytes = 0u64;
    let mut staged_files = Vec::new();
    let mut copy_buf = vec![0u8; STREAM_COPY_BUFFER_BYTES];
    let mut pending_gnu_longname: Option<String> = None;
    let mut pending_pax: Option<PendingPaxMeta> = None;

    for entry_res in entries {
        let mut entry = match entry_res {
            Ok(e) => e,
            Err(io_err) => {
                if let Some(bomb_err) = recorded_error.borrow_mut().take() {
                    return Err(bomb_err);
                }
                return Err(map_reader_error(io_err));
            }
        };

        entries_seen += 1;
        if entries_seen > MAX_EXTRACTED_ENTRIES {
            return Err(MhsError::ArchiveUnsafe(format!(
                "TAR archive exceeds maximum entry count limit ({MAX_EXTRACTED_ENTRIES})"
            )));
        }

        let entry_type = entry.header().entry_type();
        let entry_size = entry.size();

        match entry_type {
            EntryType::GNULongLink => {
                return Err(MhsError::ArchiveUnsafe(
                    "blocked GNU long link entry in TAR archive".to_string(),
                ));
            }
            EntryType::GNULongName => {
                if pending_gnu_longname.is_some() {
                    return Err(MhsError::ArchiveUnsafe(
                        "blocked duplicate GNU long name header in TAR archive".to_string(),
                    ));
                }
                let buf = read_bounded_tar_metadata(
                    &mut entry,
                    MAX_TAR_METADATA_BLOCK_BYTES,
                    "GNULongName",
                    &recorded_error,
                )?;
                let trimmed = buf.strip_suffix(b"\0").unwrap_or(&buf);
                let name = std::str::from_utf8(trimmed)
                    .map_err(|_| {
                        MhsError::PathUnsafe("non-UTF-8 GNU long name in TAR archive".to_string())
                    })?
                    .to_string();
                let _ = validate_entry_path(
                    &name,
                    staging_dir,
                    &req.dest_dir,
                    req.subfolder_mode,
                    stem,
                )?;
                pending_gnu_longname = Some(name);
                continue;
            }
            EntryType::XHeader => {
                if pending_pax.is_some() {
                    return Err(MhsError::ArchiveUnsafe(
                        "blocked duplicate PAX extended header in TAR archive".to_string(),
                    ));
                }
                let buf = read_bounded_tar_metadata(
                    &mut entry,
                    MAX_TAR_METADATA_BLOCK_BYTES,
                    "XHeader",
                    &recorded_error,
                )?;
                let pax = parse_pax_metadata_block(
                    &buf,
                    false,
                    staging_dir,
                    &req.dest_dir,
                    req.subfolder_mode,
                    stem,
                    budget_bytes,
                )?;
                pending_pax = Some(pax);
                continue;
            }
            EntryType::XGlobalHeader => {
                if pending_gnu_longname.is_some() || pending_pax.is_some() {
                    return Err(MhsError::ArchiveUnsafe(
                        "dangling TAR extension header before global PAX header".to_string(),
                    ));
                }
                let buf = read_bounded_tar_metadata(
                    &mut entry,
                    MAX_TAR_METADATA_BLOCK_BYTES,
                    "XGlobalHeader",
                    &recorded_error,
                )?;
                let _ = parse_pax_metadata_block(
                    &buf,
                    true,
                    staging_dir,
                    &req.dest_dir,
                    req.subfolder_mode,
                    stem,
                    budget_bytes,
                )?;
                continue;
            }
            EntryType::Symlink => {
                return Err(MhsError::ArchiveUnsafe(
                    "blocked symbolic link in TAR archive".to_string(),
                ));
            }
            EntryType::Link => {
                return Err(MhsError::ArchiveUnsafe(
                    "blocked hard link in TAR archive".to_string(),
                ));
            }
            EntryType::Char | EntryType::Block | EntryType::Fifo => {
                return Err(MhsError::ArchiveUnsafe(
                    "blocked special device or FIFO in TAR archive".to_string(),
                ));
            }
            EntryType::GNUSparse => {
                return Err(MhsError::ArchiveUnsafe(
                    "blocked unsupported GNU sparse entry in TAR archive".to_string(),
                ));
            }
            EntryType::Regular | EntryType::Continuous | EntryType::Directory => {}
            _ => {
                return Err(MhsError::ArchiveUnsafe(format!(
                    "blocked unsupported TAR entry type ({:?})",
                    entry_type.as_byte()
                )));
            }
        }

        let gnu_name = pending_gnu_longname.take();
        let pax_meta = pending_pax.take();

        if let Some(link_bytes) = entry.header().link_name_bytes()
            && !link_bytes.is_empty()
        {
            return Err(MhsError::ArchiveUnsafe(
                "blocked TAR entry carrying link target".to_string(),
            ));
        }

        let effective_size = match pax_meta.as_ref().and_then(|p| p.size) {
            Some(pax_sz) => {
                if pax_sz != entry_size {
                    return Err(MhsError::ArchiveUnsafe(format!(
                        "blocked conflicting TAR PAX size ({pax_sz}) vs header size ({entry_size})"
                    )));
                }
                pax_sz
            }
            None => entry_size,
        };
        if effective_size > budget_bytes {
            return Err(MhsError::ArchiveUnsafe(format!(
                "TAR entry declared size ({effective_size} bytes) exceeds budget limit ({budget_bytes} bytes)"
            )));
        }

        let pax_path = pax_meta.and_then(|p| p.path);
        let raw_str = match (gnu_name, pax_path) {
            (Some(g), Some(p)) => {
                if g != p {
                    return Err(MhsError::ArchiveUnsafe(format!(
                        "blocked conflicting PAX path ({p:?}) vs GNU long name ({g:?})"
                    )));
                }
                g
            }
            (Some(g), None) => g,
            (None, Some(p)) => p,
            (None, None) => {
                let hdr_bytes = entry.header().path_bytes();
                std::str::from_utf8(&hdr_bytes)
                    .map_err(|_| {
                        MhsError::PathUnsafe("non-UTF-8 entry path in TAR archive".to_string())
                    })?
                    .to_string()
            }
        };

        let (_rel, staged_path) = validate_entry_path(
            &raw_str,
            staging_dir,
            &req.dest_dir,
            req.subfolder_mode,
            stem,
        )?;

        let is_dir =
            entry_type == EntryType::Directory || raw_str.ends_with('/') || raw_str.ends_with('\\');
        if is_dir {
            ensure_safe_path(&staged_path)?;
            fs::create_dir_all(&staged_path)?;
            ensure_safe_path(&staged_path)?;
            continue;
        }

        if let Some(parent) = staged_path.parent() {
            ensure_safe_path(parent)?;
            fs::create_dir_all(parent)?;
            ensure_safe_path(parent)?;
        }
        ensure_safe_path(&staged_path)?;

        let mut out_file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&staged_path)?;

        let compressed_fn = || {
            if gzip_compressed {
                compressed_counter
                    .load(Ordering::Relaxed)
                    .min(archive_file_len)
            } else {
                archive_file_len
            }
        };

        let written = match copy_bounded(
            &mut entry,
            &mut out_file,
            &mut copy_buf,
            &mut total_bytes,
            &compressed_fn,
            None,
            budget_bytes,
        ) {
            Ok(w) => w,
            Err(err) => {
                if let Some(bomb_err) = recorded_error.borrow_mut().take() {
                    return Err(bomb_err);
                }
                return Err(err);
            }
        };
        if written != effective_size {
            return Err(MhsError::ArchiveUnsafe(format!(
                "truncated TAR entry {raw_str:?}: expected {effective_size} bytes, got {written}"
            )));
        }

        staged_files.push(staged_path);
    }

    if pending_gnu_longname.is_some() || pending_pax.is_some() {
        return Err(MhsError::ArchiveUnsafe(
            "dangling TAR metadata extension header at EOF".to_string(),
        ));
    }

    Ok(StagedOutcome {
        staged_files,
        total_bytes,
        matched_password_index: None,
    })
}

fn extract_gz_to_staging(
    req: &ExtractRequest,
    staging_dir: &Path,
    stem: &str,
    archive_file_len: u64,
    budget_bytes: u64,
) -> MhsResult<StagedOutcome> {
    let file_name = req
        .archive_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("archive.gz");
    let lower = file_name.to_ascii_lowercase();
    let out_leaf = if lower.ends_with(".gz") && file_name.len() > 3 {
        file_name[..file_name.len() - 3].to_string()
    } else {
        format!("{stem}.extracted")
    };

    let (_rel, staged_path) = validate_entry_path(
        &out_leaf,
        staging_dir,
        &req.dest_dir,
        req.subfolder_mode,
        stem,
    )?;
    if let Some(parent) = staged_path.parent() {
        ensure_safe_path(parent)?;
        fs::create_dir_all(parent)?;
        ensure_safe_path(parent)?;
    }

    let file = File::open(&req.archive_path)?;
    let compressed_counter = Arc::new(AtomicU64::new(0));
    let counting = CountingReader::new(file, Arc::clone(&compressed_counter));
    let mut gz = MultiGzDecoder::new(BufReader::with_capacity(8192, counting));

    let mut out_file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&staged_path)?;

    let mut copy_buf = vec![0u8; STREAM_COPY_BUFFER_BYTES];
    let mut total_bytes = 0u64;
    let compressed_fn = || {
        compressed_counter
            .load(Ordering::Relaxed)
            .min(archive_file_len)
    };
    copy_bounded(
        &mut gz,
        &mut out_file,
        &mut copy_buf,
        &mut total_bytes,
        &compressed_fn,
        None,
        budget_bytes,
    )?;

    Ok(StagedOutcome {
        staged_files: vec![staged_path],
        total_bytes,
        matched_password_index: None,
    })
}

fn claim_key(path: &Path) -> String {
    mhs_win32::strip_verbatim_prefix(path)
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase()
}

fn is_already_exists_win32(err: &mhs_win32::Win32Error) -> bool {
    matches!(
        err,
        mhs_win32::Win32Error::Io { source, .. } if source.kind() == ErrorKind::AlreadyExists
    )
}

fn next_unique_dir_candidate(parent_dir: &Path, safe_name: &str, attempt: usize) -> PathBuf {
    if attempt == 0 {
        parent_dir.join(safe_name)
    } else {
        parent_dir.join(format!("{safe_name}_{}", attempt + 1))
    }
}

fn next_unique_file_candidate(parent_dir: &Path, safe_name: &str, attempt: usize) -> PathBuf {
    if attempt == 0 {
        return parent_dir.join(safe_name);
    }
    let (stem, ext) = match safe_name.rfind('.') {
        Some(dot) if dot > 0 => (&safe_name[..dot], &safe_name[dot..]),
        _ => (safe_name, ""),
    };
    parent_dir.join(format!("{stem} ({}){ext}", attempt + 1))
}

fn move_unique_no_replace(
    src: &Path,
    dest_dir: &Path,
    raw_name: &str,
    is_dir: bool,
    claimed: &mut HashSet<String>,
) -> MhsResult<PathBuf> {
    let safe = sanitize_file_name(raw_name);
    for attempt in 0..MAX_COLLISION_RETRIES {
        let candidate = if is_dir {
            next_unique_dir_candidate(dest_dir, &safe, attempt)
        } else {
            next_unique_file_candidate(dest_dir, &safe, attempt)
        };
        ensure_safe_path(&candidate)?;
        let key = claim_key(&candidate);
        if claimed.contains(&key) || fs::symlink_metadata(&candidate).is_ok() {
            continue;
        }
        match mhs_win32::move_file_no_replace(src, &candidate) {
            Ok(()) => {
                claimed.insert(key);
                return Ok(candidate);
            }
            Err(err) if is_already_exists_win32(&err) => {
                claimed.insert(key);
                continue;
            }
            Err(err) => return Err(map_win32(err)),
        }
    }
    Err(MhsError::ArchiveUnsafe(format!(
        "exhausted {MAX_COLLISION_RETRIES} unique destination attempts for {raw_name:?}"
    )))
}

fn promote_entries_non_colliding_first(
    mut entries: Vec<PathBuf>,
    dest_dir: &Path,
    fallback_name: &str,
    is_dir: bool,
    claimed: &mut HashSet<String>,
) -> MhsResult<()> {
    entries.sort();
    let mut deferred = Vec::new();
    for src in entries {
        let leaf = src
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(fallback_name);
        let safe = sanitize_file_name(leaf);
        let exact = dest_dir.join(&safe);
        ensure_safe_path(&exact)?;
        let key = claim_key(&exact);
        if claimed.contains(&key) || fs::symlink_metadata(&exact).is_ok() {
            deferred.push(src);
        } else {
            match mhs_win32::move_file_no_replace(&src, &exact) {
                Ok(()) => {
                    claimed.insert(key);
                }
                Err(err) if is_already_exists_win32(&err) => {
                    claimed.insert(key);
                    deferred.push(src);
                }
                Err(err) => return Err(map_win32(err)),
            }
        }
    }

    for src in deferred {
        let leaf = src
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(fallback_name);
        let _ = move_unique_no_replace(&src, dest_dir, leaf, is_dir, claimed)?;
    }
    Ok(())
}

fn promote_staging_contents(
    staging_dir: &Path,
    dest_dir: &Path,
    stem: &str,
    mode: SubfolderMode,
    staging_guard: &mut StagingDirGuard,
) -> MhsResult<PathBuf> {
    ensure_safe_path(dest_dir)?;
    ensure_safe_path(staging_dir)?;

    let mut top_dirs = Vec::new();
    let mut top_files = Vec::new();
    for entry_res in fs::read_dir(staging_dir)? {
        let entry = entry_res?;
        let path = entry.path();
        ensure_safe_path(&path)?;
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            return Err(MhsError::PathUnsafe(format!(
                "blocked symlink in staging directory: {}",
                path.display()
            )));
        }
        if meta.is_dir() {
            top_dirs.push(path);
        } else {
            top_files.push(path);
        }
    }
    let top_count = top_dirs.len() + top_files.len();
    let mut claimed: HashSet<String> = HashSet::with_capacity(top_count.max(1));

    if mode == SubfolderMode::Always || (mode == SubfolderMode::Smart && top_count > 1) {
        let target_subfolder =
            move_unique_no_replace(staging_dir, dest_dir, stem, true, &mut claimed)?;
        staging_guard.disarm();
        return Ok(target_subfolder);
    }

    if mode == SubfolderMode::Smart && top_count == 1 {
        if let Some(src_dir) = top_dirs.first() {
            let leaf = src_dir.file_name().and_then(|s| s.to_str()).unwrap_or(stem);
            return move_unique_no_replace(src_dir, dest_dir, leaf, true, &mut claimed);
        }
        if let Some(src_file) = top_files.first() {
            let leaf = src_file
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("extracted");
            return move_unique_no_replace(src_file, dest_dir, leaf, false, &mut claimed);
        }
    }

    promote_entries_non_colliding_first(top_dirs, dest_dir, stem, true, &mut claimed)?;
    promote_entries_non_colliding_first(top_files, dest_dir, "extracted", false, &mut claimed)?;

    Ok(dest_dir.to_path_buf())
}

fn delete_archive_file_safely(archive_path: &Path) {
    if !archive_path.exists() || mhs_win32::has_reparse_point_in_path(archive_path) {
        return;
    }
    if mhs_win32::move_to_recycle_bin(archive_path).is_err() {
        let _ = fs::remove_file(archive_path);
    }
}

fn find_tool_in_candidates_or_path(
    exe_name: &str,
    extra_candidates: &[PathBuf],
) -> Option<PathBuf> {
    for cand in extra_candidates {
        if cand.is_file() && !mhs_win32::has_reparse_point_in_path(cand) {
            return Some(cand.clone());
        }
    }
    if let Ok(cur_exe) = std::env::current_exe()
        && let Some(dir) = cur_exe.parent()
    {
        let beside = dir.join(exe_name);
        if beside.is_file() && !mhs_win32::has_reparse_point_in_path(&beside) {
            return Some(beside);
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(exe_name);
            if cand.is_file() && !mhs_win32::has_reparse_point_in_path(&cand) {
                return Some(cand);
            }
        }
    }
    None
}

pub fn find_seven_zip_executable() -> Option<PathBuf> {
    let mut cands = Vec::new();
    if let Some(pf) = std::env::var_os("ProgramFiles") {
        cands.push(PathBuf::from(&pf).join("7-Zip").join("7z.exe"));
    }
    if let Some(pf86) = std::env::var_os("ProgramFiles(x86)") {
        cands.push(PathBuf::from(&pf86).join("7-Zip").join("7z.exe"));
    }
    if let Some(lad) = std::env::var_os("LOCALAPPDATA") {
        cands.push(
            PathBuf::from(&lad)
                .join("Programs")
                .join("7-Zip")
                .join("7z.exe"),
        );
    }
    cands.push(PathBuf::from(r"C:\Program Files\7-Zip\7z.exe"));
    cands.push(PathBuf::from(r"C:\Program Files (x86)\7-Zip\7z.exe"));
    find_tool_in_candidates_or_path("7z.exe", &cands)
}

pub fn find_hatchzip_executable() -> Option<PathBuf> {
    let mut cands = Vec::new();
    if let Some(lad) = std::env::var_os("LOCALAPPDATA") {
        cands.push(
            PathBuf::from(&lad)
                .join("Programs")
                .join("HatchZip")
                .join("hatchzip.exe"),
        );
    }
    find_tool_in_candidates_or_path("hatchzip.exe", &cands)
}

fn run_managed_archive_tool(
    exe: &Path,
    args: &[String],
    env_overrides: &[(String, String)],
    working_dir: &Path,
    timeout_ms: u32,
    max_output_bytes: usize,
) -> MhsResult<(u32, String, String)> {
    let job = mhs_win32::ScopedJobObject::new().map_err(map_win32)?;
    let mut child = job
        .spawn_command_in_job(exe, args, env_overrides, Some(working_dir))
        .map_err(map_win32)?;
    drop(child.take_stdin());

    let stdout_pipe = child.take_stdout();
    let stderr_pipe = child.take_stderr();

    let stdout_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut f) = stdout_pipe {
            let mut limited = std::io::Read::by_ref(&mut f).take(max_output_bytes as u64);
            let _ = limited.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut f) = stderr_pipe {
            let mut limited = std::io::Read::by_ref(&mut f).take(512 * 1024);
            let _ = limited.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let code = match child.wait_timeout(timeout_ms).map_err(map_win32)? {
        Some(c) => c,
        None => {
            let _ = job.terminate(1);
            let _ = stdout_thread.join();
            let _ = stderr_thread.join();
            return Err(MhsError::ArchiveUnsafe(format!(
                "external archive tool {} timed out",
                exe.display()
            )));
        }
    };
    let stdout_str = stdout_thread.join().unwrap_or_default();
    let stderr_str = stderr_thread.join().unwrap_or_default();
    Ok((code, stdout_str, stderr_str))
}

fn has_seven_zip_symlink_attr(attrs: &str) -> bool {
    let trimmed = attrs.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with('l') {
        return true;
    }
    trimmed.contains('L') || trimmed.contains('l')
}

fn audit_seven_zip_listing(
    seven_zip_exe: &Path,
    req: &ExtractRequest,
    staging_dir: &Path,
    stem: &str,
    password: &str,
    compressed_bytes: u64,
    budget_bytes: u64,
) -> MhsResult<()> {
    let clean_pwd: String = password
        .chars()
        .filter(|&c| c != '\r' && c != '\n' && c != '\0')
        .collect();
    let mut args = vec![
        "l".to_string(),
        "-slt".to_string(),
        "-y".to_string(),
        if clean_pwd.is_empty() {
            "-p".to_string()
        } else {
            format!("-p{clean_pwd}")
        },
        "--".to_string(),
        req.archive_path.to_string_lossy().into_owned(),
    ];
    let (code, stdout_str, stderr_str) = run_managed_archive_tool(
        seven_zip_exe,
        &args,
        &[],
        staging_dir,
        120_000,
        16 * 1024 * 1024,
    )?;
    args.clear();
    if code != 0 {
        let msg = if !stderr_str.trim().is_empty() {
            stderr_str.trim().to_string()
        } else {
            format!("7z.exe pre-extraction listing failed with code {code}")
        };
        return Err(MhsError::ArchiveUnsafe(msg));
    }

    let mut entries_count: usize = 0;
    let mut total_declared_bytes: u64 = 0;
    let mut cur_path = String::new();
    let mut cur_attrs = String::new();
    let mut cur_symlink = String::new();
    let mut cur_hardlink = String::new();
    let mut cur_size: u64 = 0;
    let mut in_entry = false;
    let mut past_header_sep = false;

    for raw_line in stdout_str.lines().chain(std::iter::once("")) {
        let line = raw_line.trim();
        if line == "----------" {
            past_header_sep = true;
            cur_path.clear();
            cur_attrs.clear();
            cur_symlink.clear();
            cur_hardlink.clear();
            cur_size = 0;
            in_entry = false;
            continue;
        }
        if !past_header_sep {
            continue;
        }
        if line.is_empty() {
            if in_entry {
                entries_count += 1;
                if entries_count > MAX_EXTRACTED_ENTRIES {
                    return Err(MhsError::ArchiveUnsafe(format!(
                        "archive exceeds maximum entry count limit ({MAX_EXTRACTED_ENTRIES}) during 7z audit"
                    )));
                }
                if !cur_symlink.is_empty()
                    || !cur_hardlink.is_empty()
                    || has_seven_zip_symlink_attr(&cur_attrs)
                {
                    return Err(MhsError::PathUnsafe(format!(
                        "blocked symbolic link, hard link, or reparse entry in archive: {cur_path}"
                    )));
                }
                if cur_path.is_empty() {
                    return Err(MhsError::ArchiveUnsafe(
                        "archive entry has empty path during 7z pre-extraction audit".to_string(),
                    ));
                }
                if cur_path.starts_with('/') || cur_path.starts_with('\\') || cur_path.contains(':')
                {
                    return Err(MhsError::PathUnsafe(format!(
                        "blocked rooted or drive-qualified path in archive: {cur_path}"
                    )));
                }
                let _ = validate_entry_path(
                    &cur_path,
                    staging_dir,
                    &req.dest_dir,
                    req.subfolder_mode,
                    stem,
                )?;
                total_declared_bytes =
                    total_declared_bytes.checked_add(cur_size).ok_or_else(|| {
                        MhsError::ArchiveUnsafe(
                            "archive total uncompressed size overflowed".to_string(),
                        )
                    })?;
                check_bomb_limits(total_declared_bytes, compressed_bytes, budget_bytes)?;

                cur_path.clear();
                cur_attrs.clear();
                cur_symlink.clear();
                cur_hardlink.clear();
                cur_size = 0;
                in_entry = false;
            }
            continue;
        }

        if let Some(eq) = line.find('=') {
            let key = line[..eq].trim();
            let val = line[eq + 1..].trim();
            if key.eq_ignore_ascii_case("Path") {
                cur_path = val.to_string();
                in_entry = true;
            } else if key.eq_ignore_ascii_case("Size") {
                in_entry = true;
                if let Ok(sz) = val.parse::<u64>() {
                    cur_size = sz;
                }
            } else if key.eq_ignore_ascii_case("Attributes") {
                in_entry = true;
                cur_attrs = val.to_string();
            } else if key.eq_ignore_ascii_case("Symbolic Link") {
                in_entry = true;
                cur_symlink = val.to_string();
            } else if key.eq_ignore_ascii_case("Hard Link") {
                in_entry = true;
                cur_hardlink = val.to_string();
            }
        }
    }

    Ok(())
}

fn audit_and_collect_staged_files(
    staging_dir: &Path,
    compressed_bytes: u64,
    budget_bytes: u64,
) -> MhsResult<(Vec<PathBuf>, u64)> {
    let mut staged_files = Vec::new();
    let mut total_bytes: u64 = 0;
    let mut stack = vec![(staging_dir.to_path_buf(), 0usize)];
    let mut total_entries: usize = 0;

    while let Some((dir, depth)) = stack.pop() {
        if depth > MAX_DIRECTORY_DEPTH {
            return Err(MhsError::ArchiveUnsafe(format!(
                "extracted directory exceeds maximum depth ({MAX_DIRECTORY_DEPTH})"
            )));
        }
        ensure_safe_path(&dir)?;
        for entry_res in fs::read_dir(&dir)? {
            let entry = entry_res?;
            let path = entry.path();
            total_entries += 1;
            if total_entries > MAX_EXTRACTED_ENTRIES {
                return Err(MhsError::ArchiveUnsafe(format!(
                    "extracted archive exceeds maximum entry count ({MAX_EXTRACTED_ENTRIES})"
                )));
            }
            ensure_safe_path(&path)?;
            let meta = fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                return Err(MhsError::PathUnsafe(format!(
                    "blocked symbolic link in extracted staging directory: {}",
                    path.display()
                )));
            }
            if meta.is_dir() {
                stack.push((path, depth + 1));
            } else if meta.is_file() {
                total_bytes = total_bytes.checked_add(meta.len()).ok_or_else(|| {
                    MhsError::ArchiveUnsafe("extracted file size overflowed".to_string())
                })?;
                check_bomb_limits(total_bytes, compressed_bytes, budget_bytes)?;
                staged_files.push(path);
            }
        }
    }
    Ok((staged_files, total_bytes))
}

fn extract_with_seven_zip_candidates(
    req: &ExtractRequest,
    staging_dir: &Path,
    stem: &str,
    compressed_bytes: u64,
    budget_bytes: u64,
) -> MhsResult<StagedOutcome> {
    let seven_zip_exe = find_seven_zip_executable().ok_or_else(|| {
        MhsError::ArchiveUnsafe(
            "7-Zip (7z.exe) is required to extract .7z/.rar/.xz/encrypted archives. Install 7-Zip and retry."
                .to_string(),
        )
    })?;

    let mut candidates: Vec<(Option<usize>, String)> = Vec::with_capacity(req.passwords.len() + 1);
    candidates.push((None, String::new()));
    for (idx, p) in req.passwords.iter().enumerate() {
        if !p.is_empty() {
            candidates.push((Some(idx), p.as_str().to_string()));
        }
    }

    let mut last_err: Option<MhsError> = None;
    for (attempt_idx, (pwd_idx, pwd)) in candidates.iter().enumerate() {
        if attempt_idx > 0 {
            reset_staging_dir(staging_dir)?;
        }
        if let Err(e) = audit_seven_zip_listing(
            &seven_zip_exe,
            req,
            staging_dir,
            stem,
            pwd,
            compressed_bytes,
            budget_bytes,
        ) {
            if matches!(e, MhsError::PathUnsafe(_)) {
                return Err(e);
            }
            last_err = Some(e);
            continue;
        }

        let clean_pwd: String = pwd
            .chars()
            .filter(|&c| c != '\r' && c != '\n' && c != '\0')
            .collect();
        let args = vec![
            "x".to_string(),
            "-y".to_string(),
            "-snl-".to_string(),
            if clean_pwd.is_empty() {
                "-p".to_string()
            } else {
                format!("-p{clean_pwd}")
            },
            format!("-o{}", staging_dir.display()),
            "--".to_string(),
            req.archive_path.to_string_lossy().into_owned(),
        ];

        match run_managed_archive_tool(
            &seven_zip_exe,
            &args,
            &[],
            staging_dir,
            600_000,
            4 * 1024 * 1024,
        ) {
            Ok((0, _, _)) => {
                let (staged_files, total_bytes) =
                    audit_and_collect_staged_files(staging_dir, compressed_bytes, budget_bytes)?;
                return Ok(StagedOutcome {
                    staged_files,
                    total_bytes,
                    matched_password_index: *pwd_idx,
                });
            }
            Ok((code, _, stderr_str)) => {
                let msg = if !stderr_str.trim().is_empty() {
                    stderr_str.trim().to_string()
                } else {
                    format!("7z.exe exited with code {code}")
                };
                last_err = Some(MhsError::ArchiveUnsafe(msg));
            }
            Err(e) => {
                last_err = Some(e);
            }
        }
    }

    Err(last_err
        .unwrap_or_else(|| MhsError::ArchiveUnsafe("7z.exe failed to extract archive".to_string())))
}

fn try_extract_with_hatchzip_in_place(
    hatch_exe: &Path,
    req: &ExtractRequest,
    staging_dir: &Path,
    compressed_bytes: u64,
    budget_bytes: u64,
) -> MhsResult<StagedOutcome> {
    let mut candidates: Vec<(Option<usize>, String)> = Vec::with_capacity(req.passwords.len() + 1);
    candidates.push((None, String::new()));
    for (idx, p) in req.passwords.iter().enumerate() {
        if !p.is_empty() {
            candidates.push((Some(idx), p.as_str().to_string()));
        }
    }

    let mut last_err = None;
    for (attempt_idx, (pwd_idx, pwd)) in candidates.iter().enumerate() {
        if attempt_idx > 0 {
            reset_staging_dir(staging_dir)?;
        }
        let clean_pwd: String = pwd
            .chars()
            .filter(|&c| c != '\r' && c != '\n' && c != '\0')
            .collect();
        let env_overrides = if clean_pwd.is_empty() {
            Vec::new()
        } else {
            vec![("HATCHZIP_PASSWORD".to_string(), clean_pwd)]
        };
        let args = vec![
            "extract".to_string(),
            "--in-place".to_string(),
            "--output".to_string(),
            staging_dir.to_string_lossy().into_owned(),
            "--".to_string(),
            req.archive_path.to_string_lossy().into_owned(),
        ];

        match run_managed_archive_tool(
            hatch_exe,
            &args,
            &env_overrides,
            staging_dir,
            600_000,
            2 * 1024 * 1024,
        ) {
            Ok((0, _, _)) => {
                let (staged_files, total_bytes) =
                    audit_and_collect_staged_files(staging_dir, compressed_bytes, budget_bytes)?;
                return Ok(StagedOutcome {
                    staged_files,
                    total_bytes,
                    matched_password_index: *pwd_idx,
                });
            }
            Ok((code, _, stderr_str)) => {
                let msg = if !stderr_str.trim().is_empty() {
                    stderr_str.trim().to_string()
                } else {
                    format!("hatchzip exited with code {code}")
                };
                last_err = Some(MhsError::ArchiveUnsafe(msg));
            }
            Err(e) => {
                last_err = Some(e);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| {
        MhsError::ArchiveUnsafe("hatchzip failed to extract archive".to_string())
    }))
}
