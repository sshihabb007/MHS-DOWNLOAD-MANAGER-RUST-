use std::fmt::Write as _;
use std::io::Read;

use crc32fast::Hasher as Crc32Hasher;
use md5::Md5;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use subtle::ConstantTimeEq;

use crate::error::{MhsError, MhsResult};

const IO_BUFFER_SIZE: usize = 512 * 1024;

/// Supported file integrity checksum algorithms matching `v1.2.4`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChecksumAlgo {
    Crc32,
    Md5,
    Sha1,
    Sha256,
    Sha512,
}

impl ChecksumAlgo {
    /// Expected lowercase hex digest length in characters.
    pub fn hex_len(self) -> usize {
        match self {
            Self::Crc32 => 8,
            Self::Md5 => 32,
            Self::Sha1 => 40,
            Self::Sha256 => 64,
            Self::Sha512 => 128,
        }
    }

    /// Canonical display name (`CRC32`, `MD5`, `SHA-1`, `SHA-256`, `SHA-512`).
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Crc32 => "CRC32",
            Self::Md5 => "MD5",
            Self::Sha1 => "SHA-1",
            Self::Sha256 => "SHA-256",
            Self::Sha512 => "SHA-512",
        }
    }

    /// Canonical wire/prefix label (`crc32`, `md5`, `sha1`, `sha256`, `sha512`).
    pub fn prefix_name(self) -> &'static str {
        match self {
            Self::Crc32 => "crc32",
            Self::Md5 => "md5",
            Self::Sha1 => "sha1",
            Self::Sha256 => "sha256",
            Self::Sha512 => "sha512",
        }
    }
}

/// Parsed expected checksum algorithm and normalized lowercase hex digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedChecksum {
    pub algo: ChecksumAlgo,
    pub hex: String,
}

fn parse_algo_prefix(raw_prefix: &str) -> Option<ChecksumAlgo> {
    let normalized = raw_prefix.trim().to_ascii_uppercase().replace('-', "");
    match normalized.as_str() {
        "CRC32" | "CRC" => Some(ChecksumAlgo::Crc32),
        "MD5" => Some(ChecksumAlgo::Md5),
        "SHA1" => Some(ChecksumAlgo::Sha1),
        "SHA256" => Some(ChecksumAlgo::Sha256),
        "SHA512" => Some(ChecksumAlgo::Sha512),
        _ => None,
    }
}

fn encode_lower_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn decode_base64_char(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn decode_standard_base64(input: &str) -> Option<Vec<u8>> {
    let compact: Vec<u8> = input
        .bytes()
        .filter(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .collect();
    if compact.is_empty() || !compact.len().is_multiple_of(4) {
        return None;
    }

    let mut out = Vec::with_capacity((compact.len() / 4) * 3);
    let (chunks, _) = compact.as_chunks::<4>();
    let total_chunks = chunks.len();
    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = idx + 1 == total_chunks;
        let pad_count = chunk.iter().rev().take_while(|&&b| b == b'=').count();
        if pad_count > 2 || (!is_last && pad_count > 0) {
            return None;
        }
        let a = decode_base64_char(chunk[0])?;
        let b = decode_base64_char(chunk[1])?;
        out.push((a << 2) | (b >> 4));

        if pad_count < 2 {
            let c = decode_base64_char(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if pad_count == 0 {
                let d = decode_base64_char(chunk[3])?;
                out.push((c << 6) | d);
            }
        } else if chunk[2] != b'=' {
            return None;
        }
    }
    Some(out)
}

fn normalize_hex_or_base64(val: &str, algo: ChecksumAlgo) -> Option<String> {
    let clean = val.trim().trim_matches(':');
    if clean.is_empty() {
        return None;
    }
    let expected_hex_len = algo.hex_len();
    if clean.len() == expected_hex_len && clean.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(clean.to_ascii_lowercase());
    }
    let decoded = decode_standard_base64(clean)?;
    if decoded.len() * 2 == expected_hex_len {
        Some(encode_lower_hex(&decoded))
    } else {
        None
    }
}

fn try_parse_bsd_format(s: &str) -> Option<(ChecksumAlgo, &str)> {
    let open_paren = s.find('(')?;
    let algo_raw = s[..open_paren].trim();
    let algo_upper = algo_raw.to_ascii_uppercase().replace('-', "");
    let algo = match algo_upper.as_str() {
        "CRC32" => ChecksumAlgo::Crc32,
        "MD5" => ChecksumAlgo::Md5,
        "SHA1" => ChecksumAlgo::Sha1,
        "SHA256" => ChecksumAlgo::Sha256,
        "SHA512" => ChecksumAlgo::Sha512,
        _ => return None,
    };

    let after_open = &s[open_paren + 1..];
    let close_paren = after_open.find(')')?;
    if close_paren == 0 {
        return None;
    }
    let after_close = after_open[close_paren + 1..].trim_start();
    let eq_rest = after_close.strip_prefix('=')?.trim();
    if !(8..=128).contains(&eq_rest.len()) || !eq_rest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((algo, eq_rest))
}

/// Parses BSD (`SHA256 (file) = <hex>`), `algo:hex|base64`, `algo=hex|base64`, or bare
/// hex lengths (`8`/`32`/`40`/`64`/`128`, ignoring trailing filename). Fail-closed on invalid specs.
pub fn parse_expected_checksum(spec: &str) -> MhsResult<ExpectedChecksum> {
    let s = spec.trim();
    if s.is_empty() {
        return Err(MhsError::InvalidChecksumSpec(
            "empty checksum specification".into(),
        ));
    }

    if let Some((algo, bsd_hex)) = try_parse_bsd_format(s) {
        let hex = normalize_hex_or_base64(bsd_hex, algo).ok_or_else(|| {
            MhsError::InvalidChecksumSpec(format!(
                "invalid digest length for {}",
                algo.display_name()
            ))
        })?;
        return Ok(ExpectedChecksum { algo, hex });
    }

    let sep = match s.find(':') {
        Some(idx) if idx > 0 => Some(idx),
        _ => match s.find('=') {
            Some(idx) if idx > 0 => Some(idx),
            _ => None,
        },
    };

    if let Some(idx) = sep {
        let algo = parse_algo_prefix(&s[..idx]).ok_or_else(|| {
            MhsError::InvalidChecksumSpec(format!("unknown checksum algorithm in {s:?}"))
        })?;
        let mut rest = s[idx + 1..].trim().trim_matches(|c| c == '"' || c == '\'');
        if let Some(ws) = rest.find([' ', '\t'])
            && ws > 0
        {
            rest = &rest[..ws];
        }
        let hex = normalize_hex_or_base64(rest, algo).ok_or_else(|| {
            MhsError::InvalidChecksumSpec(format!(
                "invalid hex or base64 digest for {}",
                algo.display_name()
            ))
        })?;
        return Ok(ExpectedChecksum { algo, hex });
    }

    let mut token = s.trim_matches(|c| c == '"' || c == '\'');
    if let Some(ws) = token.find([' ', '\t'])
        && ws >= 8
    {
        token = &token[..ws];
    }

    let clean_hex: String = token
        .chars()
        .filter(|&c| c != ' ')
        .collect::<String>()
        .to_ascii_lowercase();
    if !clean_hex
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(MhsError::InvalidChecksumSpec(format!(
            "non-hex bare checksum: {s:?}"
        )));
    }

    let algo = match clean_hex.len() {
        8 => ChecksumAlgo::Crc32,
        32 => ChecksumAlgo::Md5,
        40 => ChecksumAlgo::Sha1,
        64 => ChecksumAlgo::Sha256,
        128 => ChecksumAlgo::Sha512,
        _ => {
            return Err(MhsError::InvalidChecksumSpec(format!(
                "unsupported bare hex checksum length {}",
                clean_hex.len()
            )));
        }
    };

    Ok(ExpectedChecksum {
        algo,
        hex: clean_hex,
    })
}

fn find_header_joined(headers: &[(String, String)], target: &str) -> Option<String> {
    let mut joined = String::new();
    for (name, val) in headers {
        if name.trim().eq_ignore_ascii_case(target) && !val.trim().is_empty() {
            if !joined.is_empty() {
                joined.push_str(", ");
            }
            joined.push_str(val.trim());
        }
    }
    if joined.is_empty() {
        None
    } else {
        Some(joined)
    }
}

/// Extracts the strongest server-advertised digest from HTTP response headers.
///
/// Mirrors `ShihabChecksumVerifier.ExtractServerDigestSpec`: ignores HTTP `206` except
/// for `x-goog-hash`, and applies priority `Repr-Digest`/`Digest` (`sha-512` > `sha-256`
/// > `sha`/`sha-1` > `md5` > `crc32`) > `Content-MD5` > `x-goog-hash` > strong 32-hex `ETag`.
pub fn extract_server_digest_spec(
    status_code: u16,
    headers: &[(String, String)],
) -> Option<ExpectedChecksum> {
    if status_code != 206
        && let Some(repr) = find_header_joined(headers, "Repr-Digest")
            .or_else(|| find_header_joined(headers, "Digest"))
    {
        let priority = ["sha-512", "sha-256", "sha", "sha-1", "md5", "crc32"];
        for target in priority {
            for part in repr.split(',') {
                let token = part.trim();
                if let Some(eq) = token.find('=')
                    && eq > 0
                {
                    let key = token[..eq].trim().to_ascii_lowercase();
                    if key == target {
                        let val = token[eq + 1..]
                            .trim()
                            .trim_matches(|c| matches!(c, ':' | '"' | '\''));
                        let algo = match key.as_str() {
                            "sha-512" => ChecksumAlgo::Sha512,
                            "sha-256" => ChecksumAlgo::Sha256,
                            "sha" | "sha-1" => ChecksumAlgo::Sha1,
                            "md5" => ChecksumAlgo::Md5,
                            "crc32" => ChecksumAlgo::Crc32,
                            _ => continue,
                        };
                        if let Some(hex) = normalize_hex_or_base64(val, algo) {
                            return Some(ExpectedChecksum { algo, hex });
                        }
                    }
                }
            }
        }
    }

    if status_code != 206
        && let Some(content_md5) = find_header_joined(headers, "Content-MD5")
        && let Some(hex) = normalize_hex_or_base64(content_md5.trim(), ChecksumAlgo::Md5)
    {
        return Some(ExpectedChecksum {
            algo: ChecksumAlgo::Md5,
            hex,
        });
    }

    if let Some(goog_hash) = find_header_joined(headers, "x-goog-hash") {
        for part in goog_hash.split(',') {
            let t = part.trim();
            if let Some(prefix) = t.get(..4)
                && prefix.eq_ignore_ascii_case("md5=")
                && let Some(rest) = t.get(4..)
                && let Some(hex) = normalize_hex_or_base64(rest.trim(), ChecksumAlgo::Md5)
            {
                return Some(ExpectedChecksum {
                    algo: ChecksumAlgo::Md5,
                    hex,
                });
            }
        }
    }

    if status_code != 206
        && let Some(etag) = find_header_joined(headers, "ETag")
    {
        let trimmed_start = etag.trim_start();
        let is_weak = trimmed_start
            .get(..2)
            .is_some_and(|p| p.eq_ignore_ascii_case("W/"));
        if !is_weak {
            let clean = etag.trim().trim_matches('"');
            if clean.len() == 32
                && !clean.contains('-')
                && let Some(hex) = normalize_hex_or_base64(clean, ChecksumAlgo::Md5)
            {
                return Some(ExpectedChecksum {
                    algo: ChecksumAlgo::Md5,
                    hex,
                });
            }
        }
    }

    None
}

fn update_digest_from_reader<R: Read, D: Digest>(
    mut reader: R,
    mut hasher: D,
) -> MhsResult<String> {
    let mut buf = vec![0u8; IO_BUFFER_SIZE];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(encode_lower_hex(&hasher.finalize()))
}

/// Streams `reader` using a 64 KiB heap buffer and returns the lowercase hex digest.
pub fn compute_reader_checksum<R: Read>(mut reader: R, algo: ChecksumAlgo) -> MhsResult<String> {
    match algo {
        ChecksumAlgo::Crc32 => {
            let mut hasher = Crc32Hasher::new();
            let mut buf = vec![0u8; IO_BUFFER_SIZE];
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            Ok(format!("{:08x}", hasher.finalize()))
        }
        ChecksumAlgo::Md5 => update_digest_from_reader(reader, Md5::new()),
        ChecksumAlgo::Sha1 => update_digest_from_reader(reader, Sha1::new()),
        ChecksumAlgo::Sha256 => update_digest_from_reader(reader, Sha256::new()),
        ChecksumAlgo::Sha512 => update_digest_from_reader(reader, Sha512::new()),
    }
}

/// Constant-time ASCII case-insensitive hex comparison; returns `false` on empty strings.
pub fn verify_hex_constant_time(expected_hex: &str, actual_hex: &str) -> bool {
    if expected_hex.is_empty() || actual_hex.is_empty() || expected_hex.len() != actual_hex.len() {
        return false;
    }
    let exp_lower: Vec<u8> = expected_hex
        .bytes()
        .map(|b| b.to_ascii_lowercase())
        .collect();
    let act_lower: Vec<u8> = actual_hex.bytes().map(|b| b.to_ascii_lowercase()).collect();
    bool::from(exp_lower.as_slice().ct_eq(act_lower.as_slice()))
}
