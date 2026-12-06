use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::path::Path;

use mhs_core::checksum::{ChecksumAlgo, compute_reader_checksum, verify_hex_constant_time};
use mhs_core::error::{MhsError, MhsResult};
use mhs_core::path_safety::sanitize_file_name;
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;
use tokio_util::sync::CancellationToken;

/// Validates that `candidate` is strictly a 64-character ASCII hexadecimal SHA-256 digest.
pub(crate) fn is_valid_sha256_hex(candidate: &str) -> bool {
    let trimmed = candidate.trim();
    trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Strips ASCII control characters (`< 0x20` or `0x7F`), preserving valid non-ASCII UTF-8 text.
pub(crate) fn strip_control_chars(raw: &str) -> String {
    raw.chars().filter(|&c| c >= ' ' && c != '\u{7F}').collect()
}

/// Parsed `SHA256SUMS` / `.sha256sum` manifest tracking both valid digests and permanently
/// conflicted basenames (including 3+ entries for the same asset).
#[derive(Debug, Clone, Default)]
pub(crate) struct ParsedSha256Sums {
    pub entries: BTreeMap<String, String>,
    pub conflicted: HashSet<String>,
}

impl ParsedSha256Sums {
    /// Looks up the expected SHA-256 hex digest for `asset_name`, failing closed if the manifest
    /// contained conflicting digests for that basename.
    pub fn resolve_asset(&self, asset_name: &str) -> MhsResult<Option<String>> {
        let key = sanitize_file_name(asset_name).to_ascii_lowercase();
        if self.conflicted.contains(&key) {
            return Err(MhsError::InvalidChecksumSpec(format!(
                "conflicting SHA-256 entries for {asset_name} in SHA256SUMS manifest"
            )));
        }
        Ok(self
            .entries
            .get(&key)
            .filter(|h| is_valid_sha256_hex(h))
            .map(|h| h.to_ascii_lowercase()))
    }
}

/// Parses a `SHA256SUMS` / `SHA2-256SUMS` / `.sha256sum` manifest into lowercase basename -> hex.
///
/// Marks conflicting digests for the same sanitized basename in `conflicted` permanently so 3+
/// entries for that basename can never re-insert a digest or silently fall back.
pub(crate) fn parse_sha256_sums_text(content: &str) -> ParsedSha256Sums {
    let mut entries: BTreeMap<String, String> = BTreeMap::new();
    let mut conflicted: HashSet<String> = HashSet::new();
    let clean = content.trim_start_matches('\u{FEFF}');
    for raw_line in clean.lines() {
        let line = raw_line.trim_matches(|c: char| matches!(c, '\u{FEFF}' | ' ' | '\t'));
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.splitn(2, |c: char| c.is_ascii_whitespace());
        let Some(hex_raw) = parts.next() else {
            continue;
        };
        let Some(rest_raw) = parts.next() else {
            continue;
        };
        if !is_valid_sha256_hex(hex_raw) {
            continue;
        }
        let hash = hex_raw.to_ascii_lowercase();
        let file_token = rest_raw.trim_start().trim_start_matches('*').trim();
        let leaf = Path::new(file_token)
            .file_name()
            .and_then(|s| s.to_str())
            .map(|n| sanitize_file_name(n).to_ascii_lowercase())
            .unwrap_or_default();
        if leaf.is_empty() {
            continue;
        }
        if conflicted.contains(&leaf) {
            continue;
        }
        if let Some(existing) = entries.get(&leaf) {
            if !existing.eq_ignore_ascii_case(&hash) {
                entries.remove(&leaf);
                conflicted.insert(leaf);
            }
            continue;
        }
        entries.insert(leaf, hash);
    }
    ParsedSha256Sums {
        entries,
        conflicted,
    }
}

/// Reads an HTTP response body into memory while enforcing a hard byte limit.
pub(crate) async fn read_bounded_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> MhsResult<Vec<u8>> {
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Err(MhsError::Internal(format!(
            "{label} response exceeds maximum allowed size ({max_bytes} bytes)"
        )));
    }
    let cap = resp
        .content_length()
        .and_then(|n| usize::try_from(n).ok())
        .map_or(16 * 1024, |n| n.min(max_bytes));
    let mut out = Vec::with_capacity(cap);
    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        MhsError::Io(std::io::Error::other(format!(
            "{label} HTTP stream read error: {e}"
        )))
    })? {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(MhsError::Internal(format!(
                "{label} response exceeded maximum safe size ({max_bytes} bytes)"
            )));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// RAII temporary-file guard that deletes the unverified `.tmp`/`.download` file on drop if not disarmed.
pub(crate) struct TempFileCleanupGuard<'a> {
    path: &'a Path,
    armed: bool,
}

impl<'a> TempFileCleanupGuard<'a> {
    pub fn new(path: &'a Path) -> Self {
        Self { path, armed: true }
    }

    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileCleanupGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(self.path);
        }
    }
}

/// Streams `resp` to `temp_path`, computes SHA-256 in a single pass, verifies size and digest in
/// constant time, and flushes cleanly before closing.
pub(crate) async fn stream_response_to_verified_temp(
    mut resp: reqwest::Response,
    temp_path: &Path,
    expected_sha256: &str,
    known_size_bytes: i64,
    max_bytes: u64,
    cancel: Option<&CancellationToken>,
    progress_cb: Option<&(dyn Fn(u64, u64) + Send + Sync)>,
) -> MhsResult<u64> {
    if !is_valid_sha256_hex(expected_sha256) {
        return Err(MhsError::InvalidChecksumSpec(
            "missing or invalid expected SHA-256 digest".to_string(),
        ));
    }

    let content_len = resp.content_length().unwrap_or(0);
    let total_expected = if content_len > 0 {
        content_len
    } else if known_size_bytes > 0 {
        known_size_bytes as u64
    } else {
        0
    };
    if total_expected > max_bytes {
        return Err(MhsError::Internal(format!(
            "download asset exceeds maximum allowed {max_bytes} bytes"
        )));
    }

    let _ = tokio::fs::remove_file(temp_path).await;

    let mut guard = TempFileCleanupGuard::new(temp_path);
    let file = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(temp_path)
        .await?;
    let mut writer = tokio::io::BufWriter::with_capacity(256 * 1024, file);
    let mut hasher = Sha256::new();
    let mut written: u64 = 0;

    loop {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(MhsError::Cancelled);
        }
        let chunk = match cancel {
            Some(tok) => tokio::select! {
                () = tok.cancelled() => return Err(MhsError::Cancelled),
                res = resp.chunk() => res,
            },
            None => resp.chunk().await,
        }
        .map_err(|e| MhsError::Io(std::io::Error::other(format!("HTTP download error: {e}"))))?;

        let Some(bytes) = chunk else {
            break;
        };
        let next_total = written.saturating_add(bytes.len() as u64);
        if next_total > max_bytes {
            return Err(MhsError::Internal(format!(
                "download exceeded maximum allowed {max_bytes} bytes"
            )));
        }
        writer.write_all(&bytes).await?;
        hasher.update(&bytes);
        written = next_total;
        if let Some(cb) = progress_cb {
            cb(written, total_expected);
        }
    }

    writer.flush().await?;
    let file = writer.into_inner();
    file.sync_all().await?;
    drop(file);

    if known_size_bytes > 0 && written != known_size_bytes as u64 {
        return Err(MhsError::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!("downloaded size mismatch: expected {known_size_bytes} bytes, got {written}"),
        )));
    }

    let actual_hex = encode_lower_hex(&hasher.finalize());
    let expected_lower = expected_sha256.trim().to_ascii_lowercase();
    if !verify_hex_constant_time(&expected_lower, &actual_hex) {
        return Err(MhsError::ChecksumMismatch {
            algo: ChecksumAlgo::Sha256.display_name().to_string(),
            expected: expected_lower,
            actual: actual_hex,
        });
    }

    guard.disarm();
    Ok(written)
}

/// Computes lowercase SHA-256 hex digest over an already-opened [`File`] starting from current offset 0.
pub(crate) fn compute_file_sha256_hex(file: &mut File) -> MhsResult<String> {
    use std::io::{Seek as _, SeekFrom};
    file.seek(SeekFrom::Start(0))?;
    let hex = compute_reader_checksum(&mut *file, ChecksumAlgo::Sha256)?;
    file.seek(SeekFrom::Start(0))?;
    Ok(hex)
}

pub(crate) fn encode_lower_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}
