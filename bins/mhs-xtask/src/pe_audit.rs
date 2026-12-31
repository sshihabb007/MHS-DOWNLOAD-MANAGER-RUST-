use std::fs;
use std::path::{Path, PathBuf};

use crate::pe_tools::compute_pe_checksum;

#[derive(Debug, Clone)]
pub struct PeAuditRow {
    pub file_name: String,
    pub size_bytes: u64,
    pub text_entropy: f64,
    pub header_checksum: u32,
    pub computed_checksum: u32,
    pub dll_characteristics: u16,
    pub has_as_invoker: bool,
    pub has_require_admin: bool,
    pub has_payload_resource: bool,
    pub dev_path_matches: usize,
    pub forbidden_matches: usize,
    pub is_debugger_present_in_text: bool,
    pub is_debugger_present_outside_iat: bool,
    pub passed: bool,
    pub failures: Vec<String>,
}

#[derive(Debug, Clone)]
struct PeSection {
    name: String,
    virtual_size: u32,
    virtual_address: u32,
    raw_size: u32,
    raw_ptr: u32,
}

fn read_u16(bytes: &[u8], off: usize) -> Option<u16> {
    let s = bytes.get(off..off + 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

fn read_u32(bytes: &[u8], off: usize) -> Option<u32> {
    let s = bytes.get(off..off + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_u64(bytes: &[u8], off: usize) -> Option<u64> {
    let s = bytes.get(off..off + 8)?;
    Some(u64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

fn rva_to_file_offset(rva: u32, sections: &[PeSection]) -> Option<usize> {
    for s in sections {
        let span = s.virtual_size.max(s.raw_size);
        if rva >= s.virtual_address && rva < s.virtual_address.saturating_add(span) {
            let delta = rva - s.virtual_address;
            if delta < s.raw_size {
                return Some((s.raw_ptr as usize).saturating_add(delta as usize));
            }
        }
    }
    None
}

fn compute_shannon_entropy(slice: &[u8]) -> f64 {
    if slice.is_empty() {
        return 0.0;
    }
    let mut counts = [0u64; 256];
    for &b in slice {
        counts[b as usize] += 1;
    }
    let len = slice.len() as f64;
    let mut entropy = 0.0f64;
    for c in counts {
        if c == 0 {
            continue;
        }
        let p = (c as f64) / len;
        entropy -= p * p.log2();
    }
    entropy
}

fn read_resource_name(bytes: &[u8], rsrc_base: usize, name_or_id: u32) -> String {
    if (name_or_id & 0x8000_0000) == 0 {
        return format!("#{name_or_id}");
    }
    let rel = (name_or_id & 0x7FFF_FFFF) as usize;
    let off = rsrc_base.saturating_add(rel);
    let Some(chars) = read_u16(bytes, off).map(usize::from) else {
        return String::new();
    };
    let byte_len = chars.saturating_mul(2);
    let Some(raw) = bytes.get(off + 2..off + 2 + byte_len) else {
        return String::new();
    };
    let units: Vec<u16> = raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    String::from_utf16_lossy(&units)
}

#[allow(clippy::too_many_arguments)]
fn walk_resource_dir(
    bytes: &[u8],
    rsrc_base: usize,
    dir_rel: usize,
    sections: &[PeSection],
    level: u8,
    type_key: &str,
    name_key: &str,
    found_manifest: &mut bool,
    manifest_xml: &mut String,
    found_payload: &mut bool,
) {
    let dir_off = rsrc_base.saturating_add(dir_rel);
    let Some(named_count) = read_u16(bytes, dir_off + 12) else {
        return;
    };
    let Some(id_count) = read_u16(bytes, dir_off + 14) else {
        return;
    };
    let total = usize::from(named_count) + usize::from(id_count);
    let entries_off = dir_off + 16;
    if entries_off.saturating_add(total * 8) > bytes.len() {
        return;
    }

    for i in 0..total {
        let e_off = entries_off + i * 8;
        let Some(name_or_id) = read_u32(bytes, e_off) else {
            continue;
        };
        let Some(data_or_sub) = read_u32(bytes, e_off + 4) else {
            continue;
        };
        let label = read_resource_name(bytes, rsrc_base, name_or_id);
        let is_subdir = (data_or_sub & 0x8000_0000) != 0;
        let target_rel = (data_or_sub & 0x7FFF_FFFF) as usize;

        match level {
            0 if is_subdir => walk_resource_dir(
                bytes,
                rsrc_base,
                target_rel,
                sections,
                1,
                &label,
                "",
                found_manifest,
                manifest_xml,
                found_payload,
            ),
            1 if is_subdir => {
                if (type_key == "#10" && label.eq_ignore_ascii_case("MHS_INSTALL_PAYLOAD"))
                    || (type_key == "#24" && !*found_manifest)
                {
                    walk_resource_dir(
                        bytes,
                        rsrc_base,
                        target_rel,
                        sections,
                        2,
                        type_key,
                        &label,
                        found_manifest,
                        manifest_xml,
                        found_payload,
                    );
                }
            }
            2 if !is_subdir => {
                let data_entry_off = rsrc_base.saturating_add(data_or_sub as usize);
                if let (Some(data_rva), Some(data_size)) = (
                    read_u32(bytes, data_entry_off),
                    read_u32(bytes, data_entry_off + 4),
                ) && let Some(file_off) = rva_to_file_offset(data_rva, sections)
                    && data_size > 0
                    && let Some(slice) = bytes.get(file_off..file_off + data_size as usize)
                {
                    if type_key == "#24" && !*found_manifest {
                        *found_manifest = true;
                        *manifest_xml = String::from_utf8_lossy(slice).into_owned();
                    } else if type_key == "#10"
                        && name_key.eq_ignore_ascii_case("MHS_INSTALL_PAYLOAD")
                        && label == "#1033"
                    {
                        *found_payload = true;
                    }
                }
            }
            _ => {}
        }
    }
}

fn collect_import_name_ranges(
    bytes: &[u8],
    import_dir_rva: u32,
    sections: &[PeSection],
) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    if import_dir_rva == 0 {
        return ranges;
    }
    let Some(mut desc_off) = rva_to_file_offset(import_dir_rva, sections) else {
        return ranges;
    };

    while desc_off + 20 <= bytes.len() {
        let ilt_rva = read_u32(bytes, desc_off).unwrap_or(0);
        let name_rva = read_u32(bytes, desc_off + 12).unwrap_or(0);
        let iat_rva = read_u32(bytes, desc_off + 16).unwrap_or(0);
        if ilt_rva == 0 && name_rva == 0 && iat_rva == 0 {
            break;
        }
        let lookup_rva = if ilt_rva != 0 { ilt_rva } else { iat_rva };
        if let Some(mut lookup_off) = rva_to_file_offset(lookup_rva, sections) {
            while let Some(entry) = read_u64(bytes, lookup_off) {
                if entry == 0 {
                    break;
                }
                if (entry & 0x8000_0000_0000_0000) == 0 {
                    let hint_rva = (entry & 0x7FFF_FFFF) as u32;
                    if let Some(hn_off) = rva_to_file_offset(hint_rva, sections)
                        && hn_off + 2 < bytes.len()
                    {
                        let start = hn_off + 2;
                        let mut end = start;
                        while end < bytes.len() && bytes[end] != 0 {
                            end += 1;
                        }
                        ranges.push((start, end));
                    }
                }
                lookup_off += 8;
            }
        }
        desc_off += 20;
    }
    ranges
}

fn find_ascii_ci(haystack: &[u8], needle: &[u8], start: usize) -> Option<usize> {
    if needle.is_empty() || start + needle.len() > haystack.len() {
        return None;
    }
    let first_lo = needle[0].to_ascii_lowercase();
    let first_hi = needle[0].to_ascii_uppercase();
    let last_start = haystack.len() - needle.len();
    for i in start..=last_start {
        let b = haystack[i];
        if (b == first_lo || b == first_hi)
            && haystack[i..i + needle.len()].eq_ignore_ascii_case(needle)
        {
            return Some(i);
        }
    }
    None
}

fn contains_utf16le_ci(haystack: &[u8], needle: &str) -> bool {
    let needle_bytes = needle.as_bytes();
    let byte_len = needle_bytes.len().saturating_mul(2);
    if byte_len == 0 || haystack.len() < byte_len {
        return false;
    }
    let first_lo = needle_bytes[0].to_ascii_lowercase();
    let first_hi = needle_bytes[0].to_ascii_uppercase();
    let limit = haystack.len() - byte_len;
    'outer: for i in 0..=limit {
        if haystack[i + 1] != 0 {
            continue;
        }
        let b0 = haystack[i];
        if b0 != first_lo && b0 != first_hi {
            continue;
        }
        for (k, &nb) in needle_bytes.iter().enumerate().skip(1) {
            let pos = i + k * 2;
            if haystack[pos + 1] != 0 || !haystack[pos].eq_ignore_ascii_case(&nb) {
                continue 'outer;
            }
        }
        return true;
    }
    false
}

fn contains_ascii_or_utf16_ci(haystack: &[u8], needle: &str) -> bool {
    find_ascii_ci(haystack, needle.as_bytes(), 0).is_some() || contains_utf16le_ci(haystack, needle)
}

pub fn audit_binary(
    path: &Path,
    expect_payload_resource: bool,
    forbid_payload_resource: bool,
    max_size_bytes: u64,
) -> PeAuditRow {
    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let mut row = PeAuditRow {
        file_name,
        size_bytes: 0,
        text_entropy: 0.0,
        header_checksum: 0,
        computed_checksum: 0,
        dll_characteristics: 0,
        has_as_invoker: false,
        has_require_admin: false,
        has_payload_resource: false,
        dev_path_matches: 0,
        forbidden_matches: 0,
        is_debugger_present_in_text: false,
        is_debugger_present_outside_iat: false,
        passed: false,
        failures: Vec::new(),
    };

    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            row.failures.push(format!("failed to read binary: {e}"));
            return row;
        }
    };
    row.size_bytes = bytes.len() as u64;
    if bytes.len() < 0x100 || bytes[0] != b'M' || bytes[1] != b'Z' {
        row.failures
            .push("Not a valid MZ/PE executable.".to_string());
        return row;
    }

    let pe_off = read_u32(&bytes, 0x3C).unwrap_or(0) as usize;
    if pe_off == 0 || pe_off + 24 + 240 > bytes.len() || &bytes[pe_off..pe_off + 4] != b"PE\0\0" {
        row.failures.push("Invalid PE header.".to_string());
        return row;
    }

    let num_sec = read_u16(&bytes, pe_off + 6).unwrap_or(0) as usize;
    let opt_size = read_u16(&bytes, pe_off + 20).unwrap_or(0) as usize;
    let opt_off = pe_off + 24;
    let magic = read_u16(&bytes, opt_off).unwrap_or(0);
    if magic != 0x020B {
        row.failures.push(format!(
            "Expected PE32+ x64 magic 0x020B, got 0x{magic:04X}."
        ));
    }

    let major_subsys = read_u16(&bytes, opt_off + 48).unwrap_or(0);
    let subsystem = read_u16(&bytes, opt_off + 68).unwrap_or(0);
    row.dll_characteristics = read_u16(&bytes, opt_off + 70).unwrap_or(0);
    row.header_checksum = read_u32(&bytes, opt_off + 64).unwrap_or(0);

    if subsystem != 2 || major_subsys < 6 {
        row.failures.push(format!(
            "Expected Windows GUI subsystem >= 6.0, got subsys={subsystem} major={major_subsys}."
        ));
    }
    if (row.dll_characteristics & 0x0040) == 0 {
        row.failures
            .push("Missing DYNAMIC_BASE (0x0040).".to_string());
    }
    if (row.dll_characteristics & 0x0100) == 0 {
        row.failures.push("Missing NX_COMPAT (0x0100).".to_string());
    }
    if (row.dll_characteristics & 0x0020) == 0 {
        row.failures
            .push("Missing HIGH_ENTROPY_VA (0x0020).".to_string());
    }

    row.computed_checksum = compute_pe_checksum(&bytes).unwrap_or(0);
    if row.header_checksum == 0 || row.header_checksum != row.computed_checksum {
        row.failures.push(format!(
            "PE CheckSum mismatch/zero (header=0x{:08X}, computed=0x{:08X}).",
            row.header_checksum, row.computed_checksum
        ));
    }

    let mut sections = Vec::with_capacity(num_sec);
    let sec_off = opt_off + opt_size;
    let mut text_sec_idx = None;
    let mut rsrc_sec_idx = None;
    for i in 0..num_sec {
        let s = sec_off + i * 40;
        if s + 40 > bytes.len() {
            break;
        }
        let name = String::from_utf8_lossy(&bytes[s..s + 8])
            .trim_end_matches('\0')
            .to_string();
        let sec = PeSection {
            virtual_size: read_u32(&bytes, s + 8).unwrap_or(0),
            virtual_address: read_u32(&bytes, s + 12).unwrap_or(0),
            raw_size: read_u32(&bytes, s + 16).unwrap_or(0),
            raw_ptr: read_u32(&bytes, s + 20).unwrap_or(0),
            name,
        };
        if sec.name == ".text" {
            text_sec_idx = Some(sections.len());
        } else if sec.name == ".rsrc" {
            rsrc_sec_idx = Some(sections.len());
        }
        sections.push(sec);
    }

    let text_slice = if let Some(idx) = text_sec_idx {
        let sec = &sections[idx];
        let start = sec.raw_ptr as usize;
        let len = (sec.raw_size as usize).min(bytes.len().saturating_sub(start));
        if len == 0 {
            row.failures
                .push(".text section has zero or out-of-bounds raw length.".to_string());
            None
        } else {
            let slice = &bytes[start..start + len];
            row.text_entropy = compute_shannon_entropy(slice);
            if row.text_entropy >= 6.5 {
                row.failures.push(format!(
                    ".text Shannon entropy {:.4} >= 6.5000.",
                    row.text_entropy
                ));
            }
            Some(slice)
        }
    } else {
        row.failures.push("Missing .text section.".to_string());
        None
    };

    let mut found_manifest = false;
    let mut manifest_xml = String::new();
    let mut found_payload = false;
    if let Some(idx) = rsrc_sec_idx {
        let rsrc_ptr = sections[idx].raw_ptr as usize;
        walk_resource_dir(
            &bytes,
            rsrc_ptr,
            0,
            &sections,
            0,
            "",
            "",
            &mut found_manifest,
            &mut manifest_xml,
            &mut found_payload,
        );
        if !found_manifest {
            row.failures
                .push("Missing RT_MANIFEST in .rsrc.".to_string());
        } else {
            let lower = manifest_xml.to_ascii_lowercase();
            row.has_as_invoker = lower.contains("level=\"asinvoker\"");
            row.has_require_admin = lower.contains("requireadministrator");
            if !row.has_as_invoker || row.has_require_admin {
                row.failures.push(
                    "Manifest must enforce level=\"asInvoker\" and never requireAdministrator."
                        .to_string(),
                );
            }
        }
    } else {
        row.failures.push("Missing .rsrc section.".to_string());
    }

    row.has_payload_resource = found_payload;
    if expect_payload_resource && !found_payload {
        row.failures
            .push("Missing RT_RCDATA \"MHS_INSTALL_PAYLOAD\" (LCID 1033) in .rsrc.".to_string());
    }
    if forbid_payload_resource && found_payload {
        row.failures
            .push("Uninstall.exe must NOT contain MHS_INSTALL_PAYLOAD.".to_string());
    }
    if max_size_bytes > 0 && row.size_bytes >= max_size_bytes {
        row.failures.push(format!(
            "Binary size {} bytes exceeds limit {} bytes.",
            row.size_bytes, max_size_bytes
        ));
    }

    for dev_path in [r"C:\Users\", r"D:\xampp\", r"\Shihab\"] {
        if contains_ascii_or_utf16_ci(&bytes, dev_path) {
            row.dev_path_matches += 1;
            row.failures
                .push(format!("Dev machine path leaked: {dev_path}"));
        }
    }

    for forbidden in [
        "cmd.exe /c",
        "powershell.exe",
        "powershell",
        "WScript.Shell",
        "VirtualAllocEx",
        "WriteProcessMemory",
        "CreateRemoteThread",
        "NtUnmapViewOfSection",
        "CreateProcessWithTokenW",
    ] {
        if contains_ascii_or_utf16_ci(&bytes, forbidden) {
            row.forbidden_matches += 1;
            row.failures
                .push(format!("Forbidden SEC-11 string present: {forbidden}"));
        }
    }

    if let Some(t_slice) = text_slice
        && contains_ascii_or_utf16_ci(t_slice, "IsDebuggerPresent")
    {
        row.is_debugger_present_in_text = true;
        row.failures
            .push("IsDebuggerPresent found inside .text.".to_string());
    }

    let import_dir_rva = read_u32(&bytes, opt_off + 112 + 8).unwrap_or(0);
    let iat_ranges = collect_import_name_ranges(&bytes, import_dir_rva, &sections);
    let dbg_needle = b"IsDebuggerPresent";
    let mut search_pos = 0usize;
    while let Some(idx) = find_ascii_ci(&bytes, dbg_needle, search_pos) {
        let end = idx + dbg_needle.len();
        let in_iat = iat_ranges.iter().any(|&(s, e)| idx >= s && end <= e);
        if !in_iat {
            row.is_debugger_present_outside_iat = true;
            row.failures.push(format!(
                "IsDebuggerPresent found outside PE Import Name Table at offset 0x{idx:X}."
            ));
            break;
        }
        search_pos = end;
    }
    if contains_utf16le_ci(&bytes, "IsDebuggerPresent") {
        row.is_debugger_present_outside_iat = true;
        row.failures
            .push("UTF-16 IsDebuggerPresent string found in binary.".to_string());
    }

    row.passed = row.failures.is_empty();
    row
}

pub fn run_audit(bin_dir: &Path, version: &str) -> Result<(), String> {
    if !bin_dir.is_dir() {
        return Err(format!("Bin directory not found: {}", bin_dir.display()));
    }
    let exact_setup = bin_dir.join(format!("MHS-Download-Manager-Setup-{version}-x64.exe"));
    let setup_path = if exact_setup.is_file() {
        exact_setup
    } else {
        find_setup_fallback(bin_dir)?
    };
    let mdm_path = bin_dir.join("mdm.exe");
    let uninst_path = bin_dir.join("Uninstall.exe");

    for req in [&mdm_path, &uninst_path, &setup_path] {
        if !req.is_file() {
            return Err(format!(
                "Required release binary missing: {}",
                req.display()
            ));
        }
    }

    let mut rows = vec![
        audit_binary(&mdm_path, false, false, 0),
        audit_binary(&uninst_path, false, true, 450 * 1024),
        audit_binary(&setup_path, true, false, 0),
    ];

    let uninst_size = rows[1].size_bytes;
    let setup_size = rows[2].size_bytes;
    if uninst_size >= setup_size {
        rows[1].failures.push(format!(
            "Uninstall.exe ({uninst_size} B) must be strictly smaller than Setup.exe ({setup_size} B)."
        ));
        rows[1].passed = false;
    }

    println!();
    println!("=== MHS Download Manager SEC-11 PE Hygiene Audit (Pure Rust) ===");
    println!(
        "{:<42} {:>10} {:>9} {:>10} {:>8} {:>9} {:>8} {:>9} {:>6}",
        "Binary",
        "Size(B)",
        "Entropy",
        "CheckSum",
        "DllChar",
        "Manifest",
        "DevPath",
        "Forbid",
        "Status"
    );
    println!("{}", "-".repeat(118));

    let mut all_passed = true;
    for r in &rows {
        let status = if r.passed {
            "PASS"
        } else {
            all_passed = false;
            "FAIL"
        };
        let man = if r.has_as_invoker && !r.has_require_admin {
            "asInvoker"
        } else {
            "INVALID"
        };
        println!(
            "{:<42} {:>10} {:>9.4} 0x{:08X}   0x{:04X} {:>9} {:>8} {:>9} {:>6}",
            r.file_name,
            r.size_bytes,
            r.text_entropy,
            r.header_checksum,
            r.dll_characteristics,
            man,
            r.dev_path_matches,
            r.forbidden_matches,
            status
        );
    }
    println!();

    if !all_passed {
        let mut msgs = Vec::new();
        for r in &rows {
            if !r.passed {
                msgs.push(format!(
                    "PE HYGIENE FAILURE [{}]: {}",
                    r.file_name,
                    r.failures.join(" | ")
                ));
            }
        }
        return Err(msgs.join("\n"));
    }

    println!("ALL SEC-11 PE HYGIENE CHECKS PASSED.");
    Ok(())
}

fn find_setup_fallback(bin_dir: &Path) -> Result<PathBuf, String> {
    let entries =
        fs::read_dir(bin_dir).map_err(|e| format!("failed reading {}: {e}", bin_dir.display()))?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("MHS-Download-Manager-Setup-") && name.ends_with("-x64.exe") {
            return Ok(entry.path());
        }
    }
    Err(format!("Setup EXE not found in {}", bin_dir.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16le_case_insensitive_finder_handles_even_and_odd_alignment() {
        let mut buf = vec![0x99u8]; // odd offset
        for u in "PowerShell.exe".encode_utf16() {
            buf.extend_from_slice(&u.to_le_bytes());
        }
        assert!(contains_utf16le_ci(&buf, "powershell"));
        assert!(!contains_utf16le_ci(&buf, "WScript.Shell"));
    }

    #[test]
    fn shannon_entropy_matches_known_bounds() {
        assert_eq!(compute_shannon_entropy(&[0u8; 64]), 0.0);
        let uniform: Vec<u8> = (0..=255u8).collect();
        assert!((compute_shannon_entropy(&uniform) - 8.0).abs() < 1e-6);
    }
}
