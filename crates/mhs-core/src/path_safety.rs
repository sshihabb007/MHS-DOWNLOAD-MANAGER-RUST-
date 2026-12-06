use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::{MhsError, MhsResult};

const SANITIZE_FALLBACK: &str = "shihab_download.bin";

const WINDOWS_RESERVED_DEVICES: &[&str] = &[
    "CON",
    "PRN",
    "AUX",
    "NUL",
    "CLOCK$",
    "CONIN$",
    "CONOUT$",
    "COM1",
    "COM2",
    "COM3",
    "COM4",
    "COM5",
    "COM6",
    "COM7",
    "COM8",
    "COM9",
    "COM\u{00B9}",
    "COM\u{00B2}",
    "COM\u{00B3}",
    "LPT1",
    "LPT2",
    "LPT3",
    "LPT4",
    "LPT5",
    "LPT6",
    "LPT7",
    "LPT8",
    "LPT9",
    "LPT\u{00B9}",
    "LPT\u{00B2}",
    "LPT\u{00B3}",
];

fn is_reserved_device_token(token: &str) -> bool {
    let upper = token.to_ascii_uppercase();
    WINDOWS_RESERVED_DEVICES.contains(&upper.as_str())
}

fn is_invalid_windows_filename_char(ch: char) -> bool {
    let code = ch as u32;
    code < 0x20
        || code == 0x7F
        || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
}

/// Checks whether a filename or path segment matches a reserved Windows DOS device name,
/// including superscripts (`COM¹..³`, `LPT¹..³`), trailing spaces/dots, and dotted stems.
pub fn is_windows_reserved_device_name(name: &str) -> bool {
    if name.trim().is_empty() {
        return false;
    }
    let trimmed = name.trim().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        return false;
    }
    if is_reserved_device_token(trimmed) {
        return true;
    }
    if let Some(first_dot) = trimmed.find('.')
        && first_dot > 0
    {
        let first_stem = trimmed[..first_dot].trim_end_matches(' ');
        if is_reserved_device_token(first_stem) {
            return true;
        }
    }
    if let Some(last_dot) = trimmed.rfind('.')
        && last_dot > 0
    {
        let last_stem = trimmed[..last_dot].trim_end_matches(' ');
        if is_reserved_device_token(last_stem) {
            return true;
        }
    }
    false
}

/// Sanitizes an untrusted filename for Windows NTFS/FAT storage, preserving up to 160 chars
/// (keeping extensions `<= 24` chars) and guarding against reserved DOS device names.
pub fn sanitize_file_name(raw: &str) -> String {
    if raw.trim().is_empty() {
        return SANITIZE_FALLBACK.to_string();
    }

    let trimmed = raw.trim().trim_matches(|c| c == '"' || c == '\'');
    let mut sanitized = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        if is_invalid_windows_filename_char(ch) {
            sanitized.push('_');
        } else {
            sanitized.push(ch);
        }
    }

    let mut cleaned = sanitized.trim().trim_end_matches(['.', ' ']).to_string();

    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return SANITIZE_FALLBACK.to_string();
    }

    if is_windows_reserved_device_name(&cleaned) {
        cleaned.insert(0, '_');
    }

    if cleaned.chars().count() > 160 {
        let mut ext = match cleaned.rfind('.') {
            Some(dot_idx) => &cleaned[dot_idx..],
            None => "",
        };
        if ext.chars().count() > 24 {
            ext = "";
        }
        let stem = if ext.is_empty() {
            cleaned.as_str()
        } else {
            &cleaned[..cleaned.len() - ext.len()]
        };
        let ext_chars = ext.chars().count();
        let max_stem_len = 160usize.saturating_sub(ext_chars).max(16);
        let stem_truncated: String = stem.chars().take(max_stem_len).collect();
        let combined = format!("{}{}", stem_truncated.trim_end_matches(['.', ' ']), ext);
        cleaned = combined.trim_end_matches(['.', ' ']).to_string();

        if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
            return SANITIZE_FALLBACK.to_string();
        }
        if is_windows_reserved_device_name(&cleaned) {
            cleaned.insert(0, '_');
        }
    }

    cleaned
}

/// Strips the Windows verbatim path prefix `\\?\` ONLY when not `\\?\UNC\`.
pub fn strip_verbatim_prefix(path: &str) -> &str {
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        let is_unc = rest
            .get(..4)
            .is_some_and(|p| p.eq_ignore_ascii_case(r"unc\"));
        if !is_unc {
            return rest;
        }
    }
    path
}

/// Returns `true` if `raw` is empty, a UNC path (`\\` / `//`), device path (`\\?\`, `\\.\`),
/// or a remote `file://server/share` UNC URI.
pub fn is_unc_or_device_path(raw: &str) -> bool {
    if raw.trim().is_empty() {
        return true;
    }
    let t = raw.trim().trim_matches('"');
    if t.starts_with(r"\\") || t.starts_with("//") {
        return true;
    }
    if let Ok(parsed) = url::Url::parse(t)
        && parsed.scheme().eq_ignore_ascii_case("file")
        && let Some(host) = parsed.host_str()
        && !host.is_empty()
        && !host.eq_ignore_ascii_case("localhost")
    {
        return true;
    }
    false
}

/// Validates every relative path segment against traversal, ADS (`:`), control chars,
/// trailing `.`/` `, invalid Windows filename characters, and reserved DOS device names.
pub fn validate_relative_path_segments(rel: &str) -> MhsResult<Vec<String>> {
    if rel.trim().is_empty() {
        return Err(MhsError::PathUnsafe("empty relative path".into()));
    }
    for ch in rel.chars() {
        let code = ch as u32;
        if code < 0x20 || code == 0x7F || ch == ':' {
            return Err(MhsError::PathUnsafe(format!(
                "disallowed character in relative path: {rel:?}"
            )));
        }
    }
    if rel.starts_with('/') || rel.starts_with('\\') {
        return Err(MhsError::PathUnsafe(format!(
            "leading path separator rejected: {rel:?}"
        )));
    }

    let mut safe_parts = Vec::new();
    for seg in rel.split(['/', '\\']) {
        if seg.is_empty() {
            continue;
        }
        if seg.trim().is_empty() || seg == "." || seg == ".." {
            return Err(MhsError::PathUnsafe(format!(
                "invalid relative segment {seg:?} in {rel:?}"
            )));
        }
        if seg.ends_with('.') || seg.ends_with(' ') {
            return Err(MhsError::PathUnsafe(format!(
                "segment ends with dot or space: {seg:?}"
            )));
        }
        if seg.chars().any(is_invalid_windows_filename_char) {
            return Err(MhsError::PathUnsafe(format!(
                "invalid Windows filename character in segment: {seg:?}"
            )));
        }
        if is_windows_reserved_device_name(seg) {
            return Err(MhsError::ReservedDeviceName(seg.to_string()));
        }
        safe_parts.push(seg.to_string());
    }

    if safe_parts.is_empty() {
        return Err(MhsError::PathUnsafe("no path segments found".into()));
    }
    Ok(safe_parts)
}

/// Resolves `rel` strictly beneath `root`, failing closed on traversal or unsafe segments.
pub fn resolve_path_strictly_under_root(root: &Path, rel: &str) -> MhsResult<PathBuf> {
    let root_raw = root
        .to_str()
        .ok_or_else(|| MhsError::PathUnsafe("non-UTF-8 root path".into()))?;
    if root_raw.trim().is_empty() || root_raw.contains('\0') {
        return Err(MhsError::PathUnsafe("invalid extraction root path".into()));
    }

    let root_no_verbatim = Path::new(strip_verbatim_prefix(root_raw.trim()));
    let abs_root = std::path::absolute(root_no_verbatim)
        .map_err(|e| MhsError::PathUnsafe(format!("failed to normalize root path: {e}")))?;
    let norm_root_str = abs_root
        .to_str()
        .map(strip_verbatim_prefix)
        .ok_or_else(|| MhsError::PathUnsafe("non-UTF-8 normalized root path".into()))?;
    let norm_root = PathBuf::from(norm_root_str);

    let segments = validate_relative_path_segments(rel)?;
    let mut resolved = norm_root.clone();
    for seg in &segments {
        resolved.push(seg);
    }

    if !resolved.starts_with(&norm_root) || resolved == norm_root {
        return Err(MhsError::PathUnsafe(format!(
            "resolved path escapes root: {}",
            resolved.display()
        )));
    }

    Ok(resolved)
}

fn path_components_match(a: &std::path::Component<'_>, b: &std::path::Component<'_>) -> bool {
    #[cfg(windows)]
    {
        match (a, b) {
            (std::path::Component::Prefix(pa), std::path::Component::Prefix(pb)) => pa
                .as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(&pb.as_os_str().to_string_lossy()),
            (std::path::Component::Normal(na), std::path::Component::Normal(nb)) => na
                .to_string_lossy()
                .eq_ignore_ascii_case(&nb.to_string_lossy()),
            _ => a == b,
        }
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn path_is_strictly_under_or_eq(candidate: &Path, root: &Path, allow_equal: bool) -> bool {
    let root_comps: Vec<_> = root.components().collect();
    let cand_comps: Vec<_> = candidate.components().collect();
    if root_comps.is_empty() {
        return false;
    }
    let len_ok = if allow_equal {
        cand_comps.len() >= root_comps.len()
    } else {
        cand_comps.len() > root_comps.len()
    };
    if !len_ok {
        return false;
    }
    root_comps
        .iter()
        .zip(cand_comps.iter())
        .all(|(r, c)| path_components_match(r, c))
}

fn strip_matched_root_tail(candidate: &Path, root: &Path) -> Option<Vec<String>> {
    let root_comps: Vec<_> = root.components().collect();
    let cand_comps: Vec<_> = candidate.components().collect();
    if root_comps.is_empty() || cand_comps.len() <= root_comps.len() {
        return None;
    }
    if !root_comps
        .iter()
        .zip(cand_comps.iter())
        .all(|(r, c)| path_components_match(r, c))
    {
        return None;
    }
    let mut tail = Vec::with_capacity(cand_comps.len() - root_comps.len());
    for comp in &cand_comps[root_comps.len()..] {
        match comp {
            std::path::Component::Normal(seg) => {
                tail.push(seg.to_str()?.to_string());
            }
            _ => return None,
        }
    }
    (!tail.is_empty()).then_some(tail)
}

fn verify_part_fs_containment(
    resolved: &Path,
    norm_root: &Path,
    canon_root: Option<&Path>,
) -> MhsResult<()> {
    if let Ok(meta) = std::fs::symlink_metadata(resolved)
        && (meta.file_type().is_symlink() || meta.is_dir())
    {
        return Err(MhsError::PathUnsafe(format!(
            "part file path must not be a symlink or directory: {}",
            resolved.display()
        )));
    }

    let mut cur = resolved.parent();
    while let Some(dir) = cur {
        if !path_is_strictly_under_or_eq(dir, norm_root, false) {
            break;
        }
        if let Ok(meta) = std::fs::symlink_metadata(dir)
            && meta.file_type().is_symlink()
        {
            return Err(MhsError::PathUnsafe(format!(
                "refusing symlink/reparse point in part file parent: {}",
                dir.display()
            )));
        }
        cur = dir.parent();
    }

    if let Some(cr) = canon_root {
        let resolved_exists = std::fs::symlink_metadata(resolved).is_ok();
        let mut probe: Option<&Path> = Some(resolved);
        while let Some(p) = probe {
            if std::fs::symlink_metadata(p).is_ok() {
                let canon = std::fs::canonicalize(p).map_err(|e| {
                    MhsError::PathUnsafe(format!("failed to canonicalize part path ancestor: {e}"))
                })?;
                let canon_str = canon.to_str().map(strip_verbatim_prefix).ok_or_else(|| {
                    MhsError::PathUnsafe("non-UTF-8 canonical part path ancestor".into())
                })?;
                let canon_path = PathBuf::from(canon_str);
                let allow_eq = !resolved_exists || p != resolved;
                if !path_is_strictly_under_or_eq(&canon_path, cr, allow_eq) {
                    return Err(MhsError::PathUnsafe(format!(
                        "canonical part file path escapes save directory: {}",
                        canon_path.display()
                    )));
                }
                break;
            }
            probe = p.parent();
        }
    }

    Ok(())
}

/// Resolves a download `.shihabpart`/`.mhs.part` file path strictly beneath `save_dir`.
///
/// When `raw_part_path` is empty, derives a sanitized `<file_name>.shihabpart` fallback under `save_dir`.
/// When non-empty, rejects traversal (`..`), alternate data streams (`:` outside a drive letter),
/// UNC/device prefixes (`\\?\`, `\\.\`, `\\server`), symlinks/junctions, and any path escaping `save_dir`.
pub fn resolve_part_file_strictly_under_dir(
    save_dir: &Path,
    raw_part_path: &str,
    file_name: &str,
) -> MhsResult<PathBuf> {
    let root_raw = save_dir
        .to_str()
        .ok_or_else(|| MhsError::PathUnsafe("non-UTF-8 save_dir path".into()))?;
    if root_raw.trim().is_empty() || root_raw.contains('\0') {
        return Err(MhsError::PathUnsafe("invalid save_dir path".into()));
    }

    let root_stripped = strip_verbatim_prefix(root_raw.trim());
    if is_unc_or_device_path(root_stripped) {
        return Err(MhsError::PathUnsafe(format!(
            "UNC or device save_dir rejected: {root_raw:?}"
        )));
    }
    let abs_root = std::path::absolute(Path::new(root_stripped))
        .map_err(|e| MhsError::PathUnsafe(format!("failed to normalize save_dir: {e}")))?;
    let norm_root_str = abs_root
        .to_str()
        .map(strip_verbatim_prefix)
        .ok_or_else(|| MhsError::PathUnsafe("non-UTF-8 normalized save_dir".into()))?;
    let norm_root = PathBuf::from(norm_root_str);

    let canon_root = std::fs::canonicalize(&norm_root)
        .ok()
        .and_then(|p| p.to_str().map(strip_verbatim_prefix).map(PathBuf::from));

    let trimmed_raw = raw_part_path.trim();
    if trimmed_raw.is_empty() {
        let trimmed_name = file_name.trim();
        let fallback_name = if trimmed_name.is_empty() {
            "shihab_download.bin.shihabpart".to_string()
        } else {
            format!("{}.shihabpart", sanitize_file_name(trimmed_name))
        };
        let resolved = resolve_path_strictly_under_root(&norm_root, &fallback_name)?;
        verify_part_fs_containment(&resolved, &norm_root, canon_root.as_deref())?;
        return Ok(resolved);
    }

    if trimmed_raw.contains('"')
        || trimmed_raw
            .chars()
            .any(|ch| (ch as u32) < 0x20 || ch as u32 == 0x7F)
    {
        return Err(MhsError::PathUnsafe(format!(
            "disallowed character in part path: {trimmed_raw:?}"
        )));
    }
    if is_unc_or_device_path(trimmed_raw) {
        return Err(MhsError::PathUnsafe(format!(
            "UNC or device part path rejected: {trimmed_raw:?}"
        )));
    }
    if trimmed_raw.starts_with('/')
        || trimmed_raw.starts_with('\\')
        || trimmed_raw.ends_with('/')
        || trimmed_raw.ends_with('\\')
    {
        return Err(MhsError::PathUnsafe(format!(
            "leading or trailing separator rejected in part path: {trimmed_raw:?}"
        )));
    }

    let raw_bytes = trimmed_raw.as_bytes();
    let has_drive_prefix = raw_bytes.len() >= 3
        && raw_bytes[0].is_ascii_alphabetic()
        && raw_bytes[1] == b':'
        && (raw_bytes[2] == b'\\' || raw_bytes[2] == b'/');
    let rest_after_drive = if has_drive_prefix {
        &trimmed_raw[3..]
    } else {
        trimmed_raw
    };
    if rest_after_drive.is_empty() || rest_after_drive.contains(':') {
        return Err(MhsError::PathUnsafe(format!(
            "alternate data stream or invalid colon rejected in part path: {trimmed_raw:?}"
        )));
    }
    for seg in rest_after_drive.split(['/', '\\']) {
        if seg == "." || seg == ".." {
            return Err(MhsError::PathUnsafe(format!(
                "path traversal segment rejected in part path: {trimmed_raw:?}"
            )));
        }
    }

    if !has_drive_prefix {
        let resolved = resolve_path_strictly_under_root(&norm_root, trimmed_raw)?;
        verify_part_fs_containment(&resolved, &norm_root, canon_root.as_deref())?;
        return Ok(resolved);
    }

    let abs_cand = std::path::absolute(Path::new(trimmed_raw))
        .map_err(|e| MhsError::PathUnsafe(format!("failed to normalize part path: {e}")))?;
    let norm_cand_str = abs_cand
        .to_str()
        .map(strip_verbatim_prefix)
        .ok_or_else(|| MhsError::PathUnsafe("non-UTF-8 normalized part path".into()))?;
    let norm_cand = PathBuf::from(norm_cand_str);

    let tail = strip_matched_root_tail(&norm_cand, &norm_root)
        .or_else(|| {
            canon_root
                .as_deref()
                .and_then(|cr| strip_matched_root_tail(&norm_cand, cr))
        })
        .ok_or_else(|| {
            MhsError::PathUnsafe(format!(
                "part file path escapes save directory: {}",
                norm_cand.display()
            ))
        })?;

    let rel_tail = tail.join("\\");
    let resolved = resolve_path_strictly_under_root(&norm_root, &rel_tail)?;
    verify_part_fs_containment(&resolved, &norm_root, canon_root.as_deref())?;
    Ok(resolved)
}

/// Computes the 32-character Chromium unpacked extension ID (`'a'..='p'`) matching
/// `ShihabProcessAndPathSafety.ComputeChromiumUnpackedExtensionId`.
pub fn compute_chromium_unpacked_ext_id(dir_path: &str) -> String {
    let stripped = strip_verbatim_prefix(dir_path.trim());
    let replaced = stripped.replace('/', "\\");

    // Collapse `.` and `..` lexically without querying disk or altering case.
    let mut prefix_root: Option<String> = None;
    let mut stack: Vec<&str> = Vec::new();
    let mut iter = replaced.split('\\').peekable();

    if let Some(first) = iter.peek().copied() {
        let bytes = first.as_bytes();
        if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            let mut drive = first.to_string();
            if bytes[0].is_ascii_lowercase() {
                drive = format!("{}:", (bytes[0] as char).to_ascii_uppercase());
            }
            prefix_root = Some(drive);
            iter.next();
        }
    }

    for seg in iter {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            let _ = stack.pop();
        } else {
            stack.push(seg);
        }
    }

    let mut norm = match prefix_root {
        Some(drive) => {
            if stack.is_empty() {
                drive
            } else {
                format!("{drive}\\{}", stack.join("\\"))
            }
        }
        None => {
            if replaced.starts_with(r"\\") {
                format!("\\\\{}", stack.join("\\"))
            } else {
                stack.join("\\")
            }
        }
    };
    norm = norm.trim_end_matches(['\\', '/']).to_string();

    let mut utf16_le = Vec::with_capacity(norm.len() * 2);
    for unit in norm.encode_utf16() {
        utf16_le.extend_from_slice(&unit.to_le_bytes());
    }

    let digest = Sha256::digest(&utf16_le);
    let mut out = String::with_capacity(32);
    for &b in &digest[..16] {
        out.push((b'a' + (b >> 4)) as char);
        out.push((b'a' + (b & 0x0F)) as char);
    }
    out
}
