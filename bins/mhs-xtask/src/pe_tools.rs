use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;
use std::thread;
use std::time::Duration;

use sha2::{Digest, Sha256};
use windows_sys::Win32::System::LibraryLoader::{
    BeginUpdateResourceW, EndUpdateResourceW, UpdateResourceW,
};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const RT_RCDATA: usize = 10;
const LANG_EN_US: u16 = 1033;

pub fn compute_pe_checksum(bytes: &[u8]) -> Result<u32, String> {
    if bytes.len() < 0x100 || bytes[0] != b'M' || bytes[1] != b'Z' {
        return Err("file is not a valid MZ/PE executable".to_string());
    }
    let pe_off = u32::from_le_bytes([bytes[0x3C], bytes[0x3D], bytes[0x3E], bytes[0x3F]]) as usize;
    if pe_off == 0 || pe_off + 24 + 68 > bytes.len() {
        return Err(format!("invalid PE header offset 0x{pe_off:X}"));
    }
    if &bytes[pe_off..pe_off + 4] != b"PE\0\0" {
        return Err("missing PE\\0\\0 signature".to_string());
    }
    let checksum_off = pe_off + 24 + 64;

    let mut sum: u64 = 0;
    let mut idx = 0usize;
    while idx + 2 <= bytes.len() {
        if idx == checksum_off || idx == checksum_off + 2 {
            idx += 2;
            continue;
        }
        let word = u16::from_le_bytes([bytes[idx], bytes[idx + 1]]) as u64;
        sum += word;
        sum = (sum & 0xFFFF) + (sum >> 16);
        idx += 2;
    }
    if idx < bytes.len() {
        sum += bytes[idx] as u64;
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    sum = (sum & 0xFFFF) + (sum >> 16);
    let final_sum = (sum as u32).wrapping_add(bytes.len() as u32);
    Ok(final_sum)
}

fn is_transient_win32_lock(err: &io::Error) -> bool {
    matches!(err.raw_os_error(), Some(5 | 32 | 33)) || err.kind() == io::ErrorKind::PermissionDenied
}

fn retry_transient_io<T>(mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut attempt = 0u32;
    loop {
        match op() {
            Ok(v) => return Ok(v),
            Err(err) if attempt < 16 && is_transient_win32_lock(&err) => {
                attempt += 1;
                thread::sleep(Duration::from_millis(150));
            }
            Err(err) => return Err(err),
        }
    }
}

pub fn stamp_pe_checksum(exe_path: &Path) -> Result<u32, String> {
    let mut bytes = retry_transient_io(|| fs::read(exe_path))
        .map_err(|e| format!("failed to read {}: {e}", exe_path.display()))?;
    let checksum = compute_pe_checksum(&bytes)?;
    if checksum == 0 {
        return Err(format!(
            "computed zero PE checksum for {}",
            exe_path.display()
        ));
    }
    let pe_off = u32::from_le_bytes([bytes[0x3C], bytes[0x3D], bytes[0x3E], bytes[0x3F]]) as usize;
    let checksum_off = pe_off + 24 + 64;
    bytes[checksum_off..checksum_off + 4].copy_from_slice(&checksum.to_le_bytes());
    retry_transient_io(|| fs::write(exe_path, &bytes)).map_err(|e| {
        format!(
            "failed to write stamped checksum to {}: {e}",
            exe_path.display()
        )
    })?;
    Ok(checksum)
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn embed_rcdata_resource(
    exe_path: &Path,
    resource_name: &str,
    payload: &[u8],
) -> Result<(), String> {
    let wide_path = to_wide_null(&exe_path.to_string_lossy());
    let wide_name = to_wide_null(resource_name);
    let payload_len = u32::try_from(payload.len())
        .map_err(|_| format!("resource payload exceeds 4 GiB ({} bytes)", payload.len()))?;

    retry_transient_io(|| unsafe {
        let handle = BeginUpdateResourceW(wide_path.as_ptr(), 0);
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }

        let updated = UpdateResourceW(
            handle,
            RT_RCDATA as *const u16,
            wide_name.as_ptr(),
            LANG_EN_US,
            payload.as_ptr().cast(),
            payload_len,
        );
        if updated == 0 {
            let err = io::Error::last_os_error();
            let _ = EndUpdateResourceW(handle, 1);
            return Err(err);
        }

        if EndUpdateResourceW(handle, 0) == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })
    .map_err(|err| {
        format!(
            "embed RT_RCDATA ({resource_name}) failed for {}: {err}",
            exe_path.display()
        )
    })
}

pub fn sha256_file_hex(path: &Path) -> Result<String, String> {
    let mut file = File::open(path)
        .map_err(|e| format!("failed to open {} for SHA-256: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 512 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("failed reading {} for SHA-256: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    Ok(hex)
}

pub fn create_zip_from_dir(src_dir: &Path, dst_zip: &Path) -> Result<(), String> {
    if let Some(parent) = dst_zip.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    let out_file = File::create(dst_zip)
        .map_err(|e| format!("failed to create zip {}: {e}", dst_zip.display()))?;
    let mut zip = ZipWriter::new(out_file);
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(9));

    let mut entries = Vec::new();
    collect_files_sorted(src_dir, src_dir, &mut entries)?;
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut buf = vec![0u8; 256 * 1024];
    for (rel_name, abs_path) in entries {
        zip.start_file(&rel_name, options)
            .map_err(|e| format!("zip start_file {rel_name}: {e}"))?;
        let mut f = File::open(&abs_path)
            .map_err(|e| format!("failed reading {}: {e}", abs_path.display()))?;
        loop {
            let n = f
                .read(&mut buf)
                .map_err(|e| format!("failed reading {}: {e}", abs_path.display()))?;
            if n == 0 {
                break;
            }
            zip.write_all(&buf[..n])
                .map_err(|e| format!("zip write {rel_name}: {e}"))?;
        }
    }
    zip.finish().map_err(|e| format!("zip finish: {e}"))?;
    Ok(())
}

fn collect_files_sorted(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, std::path::PathBuf)>,
) -> Result<(), String> {
    let mut items: Vec<_> = fs::read_dir(dir)
        .map_err(|e| format!("failed reading dir {}: {e}", dir.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("failed iterating dir {}: {e}", dir.display()))?;
    items.sort_by_key(|e| e.file_name());

    for entry in items {
        let path = entry.path();
        if path.is_dir() {
            collect_files_sorted(root, &path, out)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|e| format!("strip_prefix failed: {e}"))?;
            let normalized = rel.to_string_lossy().replace('\\', "/");
            out.push((normalized, path));
        }
    }
    Ok(())
}

pub fn verify_zip_entries(zip_path: &Path, required: &[&str]) -> Result<(), String> {
    let file = File::open(zip_path)
        .map_err(|e| format!("failed opening zip {}: {e}", zip_path.display()))?;
    let mut archive = ZipArchive::new(file)
        .map_err(|e| format!("failed reading zip {}: {e}", zip_path.display()))?;
    let mut names = HashSet::with_capacity(archive.len());
    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| format!("zip entry {i} error: {e}"))?;
        names.insert(entry.name().replace('\\', "/"));
    }
    for req in required {
        if !names.contains(*req) {
            return Err(format!(
                "installer payload zip missing required entry: {req}"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_skips_header_field_and_is_idempotent() {
        let mut fake_pe = vec![0u8; 0x200];
        fake_pe[0] = b'M';
        fake_pe[1] = b'Z';
        fake_pe[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        fake_pe[0x80..0x84].copy_from_slice(b"PE\0\0");
        fake_pe[0x120] = 0xAB;
        fake_pe[0x121] = 0xCD;

        let sum1 = compute_pe_checksum(&fake_pe).expect("checksum");
        assert_ne!(sum1, 0);
        fake_pe[0x80 + 24 + 64..0x80 + 24 + 68].copy_from_slice(&sum1.to_le_bytes());
        let sum2 = compute_pe_checksum(&fake_pe).expect("checksum after stamp");
        assert_eq!(sum1, sum2);
    }

    #[test]
    fn zip_round_trip_verifies_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("stage");
        fs::create_dir_all(src.join("extension/images")).expect("mkdir");
        fs::write(src.join("mdm.exe"), b"MZ-test").expect("write");
        fs::write(src.join("extension/manifest.json"), b"{}").expect("write");
        fs::write(src.join("extension/images/logo.png"), b"PNG").expect("write");

        let zip_path = dir.path().join("out.zip");
        create_zip_from_dir(&src, &zip_path).expect("zip");
        verify_zip_entries(
            &zip_path,
            &[
                "mdm.exe",
                "extension/manifest.json",
                "extension/images/logo.png",
            ],
        )
        .expect("verify");
    }
}
