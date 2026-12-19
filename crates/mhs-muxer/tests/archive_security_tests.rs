use std::fs::{self, File};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use flate2::Compression;
use flate2::write::GzEncoder;
use mhs_core::error::MhsError;
use mhs_muxer::archive::{
    DEFAULT_MAX_DECOMPRESSED_BYTES, ExtractRequest, ExtractResult, MAX_COMPRESSION_RATIO,
    MAX_DIRECTORY_DEPTH, MAX_EXTRACTED_ENTRIES, RATIO_GRACE_BYTES, SafeArchiveExtractor,
    SubfolderMode, extract_archive, is_incomplete_split_volume,
};
use tar::{Builder as TarBuilder, EntryType, Header as TarHeader};
use zeroize::Zeroizing;
use zip::write::SimpleFileOptions;
use zip::{AesMode, CompressionMethod, ZipWriter};

static JUNCTION_GATE: Mutex<()> = Mutex::new(());

fn create_junction(link_path: &Path, target_path: &Path) {
    let output = {
        let _guard = JUNCTION_GATE.lock().unwrap_or_else(|e| e.into_inner());
        Command::new("cmd.exe")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(link_path)
            .arg(target_path)
            .output()
            .expect("spawn cmd.exe mklink /J")
    };
    assert!(
        output.status.success(),
        "mklink /J failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn default_req(archive_path: PathBuf, dest_dir: PathBuf) -> ExtractRequest {
    ExtractRequest {
        archive_path,
        dest_dir,
        subfolder_mode: SubfolderMode::Smart,
        passwords: Vec::new(),
        write_motw: false,
        host_url: String::new(),
        referrer_url: String::new(),
        delete_archive_on_success: false,
        max_decompressed_bytes: DEFAULT_MAX_DECOMPRESSED_BYTES,
        use_hatch_zip_in_place: false,
    }
}

fn assert_no_staging_dirs(dir: &Path) {
    if !dir.exists() {
        return;
    }
    for entry in fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.starts_with(".mdm-extract-"),
            "leaked staging directory found: {name}"
        );
    }
}

fn build_zip_bytes(entries: &[(&str, &[u8], CompressionMethod)]) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut cursor);
        for &(name, data, method) in entries {
            let opts = SimpleFileOptions::default().compression_method(method);
            if name.ends_with('/') || name.ends_with('\\') {
                writer.add_directory(name, opts).unwrap();
            } else {
                writer.start_file(name, opts).unwrap();
                writer.write_all(data).unwrap();
            }
        }
        writer.finish().unwrap();
    }
    cursor.into_inner()
}

/// Patches `external_file_attributes` (offset +38) in every Central Directory header (`PK\x01\x02`)
/// matching `target_name` (or all entries if `target_name` is `None`).
fn patch_zip_cd_external_attrs(zip_bytes: &mut [u8], target_name: Option<&str>, new_attrs: u32) {
    let mut i = 0usize;
    let mut patched = 0usize;
    while i + 46 <= zip_bytes.len() {
        if &zip_bytes[i..i + 4] == b"PK\x01\x02" {
            let name_len = u16::from_le_bytes([zip_bytes[i + 28], zip_bytes[i + 29]]) as usize;
            let extra_len = u16::from_le_bytes([zip_bytes[i + 30], zip_bytes[i + 31]]) as usize;
            let comment_len = u16::from_le_bytes([zip_bytes[i + 32], zip_bytes[i + 33]]) as usize;
            if i + 46 + name_len <= zip_bytes.len() {
                let entry_name =
                    std::str::from_utf8(&zip_bytes[i + 46..i + 46 + name_len]).unwrap_or("");
                if target_name.is_none_or(|t| t == entry_name) {
                    zip_bytes[i + 38..i + 42].copy_from_slice(&new_attrs.to_le_bytes());
                    patched += 1;
                }
            }
            i += 46 + name_len + extra_len + comment_len;
        } else {
            i += 1;
        }
    }
    assert!(patched > 0, "failed to find matching CD entry to patch");
}

/// Spoofs `uncompressed_size` in both Local File Header (+22) and Central Directory (+24).
fn spoof_zip_uncompressed_sizes(zip_bytes: &mut [u8], fake_size: u32) {
    let mut i = 0usize;
    let mut touched_local = 0usize;
    let mut touched_cd = 0usize;
    while i + 30 <= zip_bytes.len() {
        if &zip_bytes[i..i + 4] == b"PK\x03\x04" {
            zip_bytes[i + 22..i + 26].copy_from_slice(&fake_size.to_le_bytes());
            touched_local += 1;
            i += 30;
        } else if i + 46 <= zip_bytes.len() && &zip_bytes[i..i + 4] == b"PK\x01\x02" {
            zip_bytes[i + 24..i + 28].copy_from_slice(&fake_size.to_le_bytes());
            touched_cd += 1;
            i += 46;
        } else {
            i += 1;
        }
    }
    assert!(touched_local > 0 && touched_cd > 0);
}

/// Builds a raw single-entry TAR buffer bypassing `tar::Builder::set_path` path sanitization so
/// traversal / ADS / reserved names / symlinks / hardlinks / devices can be tested directly.
fn build_raw_tar_bytes(raw_name: &[u8], entry_type: u8, link_name: &[u8], data: &[u8]) -> Vec<u8> {
    let mut hdr = [0u8; 512];
    let name_len = raw_name.len().min(100);
    hdr[..name_len].copy_from_slice(&raw_name[..name_len]);

    // mode = 0000644\0
    hdr[100..108].copy_from_slice(b"0000644\0");
    // uid/gid = 0
    hdr[108..116].copy_from_slice(b"0000000\0");
    hdr[116..124].copy_from_slice(b"0000000\0");
    // size in 11 octal digits + NUL
    let size_str = format!("{:011o}\0", data.len());
    hdr[124..136].copy_from_slice(size_str.as_bytes());
    // mtime
    hdr[136..148].copy_from_slice(b"00000000000\0");
    // checksum spaces while computing
    hdr[148..156].copy_from_slice(b"        ");
    hdr[156] = entry_type;
    let link_len = link_name.len().min(100);
    hdr[157..157 + link_len].copy_from_slice(&link_name[..link_len]);
    // ustar magic + version
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");

    let sum: u32 = hdr.iter().map(|&b| b as u32).sum();
    let cksum_str = format!("{sum:06o}\0 ");
    hdr[148..156].copy_from_slice(cksum_str.as_bytes());

    let mut out = Vec::with_capacity(512 + data.len() + 1536);
    out.extend_from_slice(&hdr);
    out.extend_from_slice(data);
    let rem = data.len() % 512;
    if rem != 0 {
        out.resize(out.len() + (512 - rem), 0);
    }
    out.resize(out.len() + 1024, 0);
    out
}

/// Builds a minimal stored ZipCrypto-encrypted single-file ZIP archive for testing ZipCrypto decryption.
fn build_zipcrypto_stored_zip(entry_name: &str, plaintext: &[u8], password: &str) -> Vec<u8> {
    let crc = crc32fast::hash(plaintext);
    let mut keys = [0x1234_5678u32, 0x2345_6789u32, 0x3456_7890u32];

    let update_keys = |k: &mut [u32; 3], b: u8| {
        k[0] = crc32_byte(k[0], b);
        k[1] = k[1].wrapping_add(k[0] & 0xFF);
        k[1] = k[1].wrapping_mul(134_775_813).wrapping_add(1);
        k[2] = crc32_byte(k[2], (k[1] >> 24) as u8);
    };
    let decrypt_byte = |k: &[u32; 3]| -> u8 {
        let temp = (k[2] & 0xFFFF) | 2;
        ((temp.wrapping_mul(temp ^ 1)) >> 8) as u8
    };

    for &b in password.as_bytes() {
        update_keys(&mut keys, b);
    }

    let mut encrypted = Vec::with_capacity(12 + plaintext.len());
    // 12-byte ZipCrypto header (last byte must match high byte of CRC32)
    let check_byte = ((crc >> 24) & 0xFF) as u8;
    let mut header_plain = [0x41u8; 12];
    header_plain[11] = check_byte;
    for b in header_plain {
        let t = decrypt_byte(&keys);
        update_keys(&mut keys, b);
        encrypted.push(b ^ t);
    }
    for &b in plaintext {
        let t = decrypt_byte(&keys);
        update_keys(&mut keys, b);
        encrypted.push(b ^ t);
    }

    let name_bytes = entry_name.as_bytes();
    let mut out = Vec::new();
    // Local file header
    out.extend_from_slice(b"PK\x03\x04");
    out.extend_from_slice(&20u16.to_le_bytes()); // version needed
    out.extend_from_slice(&0x0001u16.to_le_bytes()); // encrypted flag
    out.extend_from_slice(&0u16.to_le_bytes()); // stored
    out.extend_from_slice(&0u16.to_le_bytes()); // time
    out.extend_from_slice(&0x5421u16.to_le_bytes()); // date
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&(encrypted.len() as u32).to_le_bytes());
    out.extend_from_slice(&(plaintext.len() as u32).to_le_bytes());
    out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(name_bytes);
    out.extend_from_slice(&encrypted);

    let cd_offset = out.len() as u32;
    // Central directory header
    out.extend_from_slice(b"PK\x01\x02");
    out.extend_from_slice(&20u16.to_le_bytes()); // version made by (DOS)
    out.extend_from_slice(&20u16.to_le_bytes()); // version needed
    out.extend_from_slice(&0x0001u16.to_le_bytes()); // encrypted flag
    out.extend_from_slice(&0u16.to_le_bytes()); // stored
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0x5421u16.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&(encrypted.len() as u32).to_le_bytes());
    out.extend_from_slice(&(plaintext.len() as u32).to_le_bytes());
    out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0x20u32.to_le_bytes()); // normal DOS file attr
    out.extend_from_slice(&0u32.to_le_bytes()); // local header offset
    out.extend_from_slice(name_bytes);
    let cd_size = (out.len() as u32) - cd_offset;

    // EOCD
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn crc32_byte(crc: u32, b: u8) -> u32 {
    let mut c = crc ^ (b as u32);
    for _ in 0..8 {
        c = if (c & 1) != 0 {
            (c >> 1) ^ 0xEDB8_8320
        } else {
            c >> 1
        };
    }
    c
}

#[test]
fn sec08_1_zip_slip_and_tar_traversal_rejected_with_clean_staging() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("work");
    let dest = workspace.join("dest");
    fs::create_dir_all(&dest).unwrap();

    // 1. ZIP traversal payloads
    for (idx, bad_name) in [
        "../../evil.dll",
        "sub/../../evil.dll",
        r"C:\evil.exe",
        "/rooted/evil.txt",
        r"\rooted\evil.txt",
    ]
    .iter()
    .enumerate()
    {
        let zip_path = workspace.join(format!("slip_{idx}.zip"));
        let bytes = build_zip_bytes(&[
            ("safe/good.txt", b"ok", CompressionMethod::Stored),
            (bad_name, b"pwn", CompressionMethod::Stored),
        ]);
        fs::write(&zip_path, bytes).unwrap();

        let err = SafeArchiveExtractor::extract(default_req(zip_path, dest.clone())).unwrap_err();
        assert!(
            matches!(err, MhsError::PathUnsafe(_) | MhsError::ArchiveUnsafe(_)),
            "expected PathUnsafe/ArchiveUnsafe for {bad_name:?}, got {err:?}"
        );
        assert!(!tmp.path().join("evil.dll").exists());
        assert!(!workspace.join("evil.dll").exists());
        assert!(!dest.join("safe").exists());
        assert_no_staging_dirs(&dest);
    }

    // 2. Raw TAR traversal payload
    let tar_path = workspace.join("slip.tar");
    fs::write(
        &tar_path,
        build_raw_tar_bytes(b"../../evil.dll", b'0', b"", b"pwn"),
    )
    .unwrap();
    let err = extract_archive(default_req(tar_path, dest.clone())).unwrap_err();
    assert!(matches!(err, MhsError::PathUnsafe(_)));
    assert!(!workspace.join("evil.dll").exists());
    assert_no_staging_dirs(&dest);

    // 3. TAR GNU LongName ('L') traversal payload
    let gnu_tar_path = workspace.join("gnu_long_slip.tar");
    let mut gnu_tar = Vec::new();
    let long_evil = b"sub/../../../evil.dll\0";
    let mut l_hdr = build_raw_tar_bytes(b"././@LongLink", b'L', b"", long_evil);
    l_hdr.truncate(l_hdr.len() - 1024); // remove premature EOF blocks
    gnu_tar.extend_from_slice(&l_hdr);
    gnu_tar.extend_from_slice(&build_raw_tar_bytes(
        b"sub/truncated_ok.txt",
        b'0',
        b"",
        b"pwn",
    ));
    fs::write(&gnu_tar_path, gnu_tar).unwrap();
    let err = extract_archive(default_req(gnu_tar_path, dest.clone())).unwrap_err();
    assert!(matches!(err, MhsError::PathUnsafe(_)));
    assert_no_staging_dirs(&dest);

    // 4. TAR PAX ('x') path= traversal directly AND shadowed by benign GNU LongName ('L')
    let pax_direct_path = workspace.join("pax_direct_slip.tar");
    let pax_payload = b"23 path=../../evil.dll\n";
    let mut x_only = build_raw_tar_bytes(b"PaxHeaders/evil", b'x', b"", pax_payload);
    x_only.truncate(x_only.len() - 1024);
    x_only.extend_from_slice(&build_raw_tar_bytes(b"fallback.txt", b'0', b"", b"pwn"));
    fs::write(&pax_direct_path, x_only).unwrap();
    let err = extract_archive(default_req(pax_direct_path, dest.clone())).unwrap_err();
    assert!(matches!(err, MhsError::PathUnsafe(_)));
    assert_no_staging_dirs(&dest);

    let pax_trick_path = workspace.join("pax_shadow_slip.tar");
    let mut x_hdr = build_raw_tar_bytes(b"PaxHeaders/evil", b'x', b"", pax_payload);
    x_hdr.truncate(x_hdr.len() - 1024);
    let mut l_hdr2 = build_raw_tar_bytes(b"././@LongLink", b'L', b"", b"benign_shadow.txt\0");
    l_hdr2.truncate(l_hdr2.len() - 1024);
    let mut combined = Vec::new();
    combined.extend_from_slice(&x_hdr);
    combined.extend_from_slice(&l_hdr2);
    combined.extend_from_slice(&build_raw_tar_bytes(b"fallback.txt", b'0', b"", b"pwn"));
    fs::write(&pax_trick_path, combined).unwrap();
    let err = extract_archive(default_req(pax_trick_path, dest.clone())).unwrap_err();
    assert!(matches!(
        err,
        MhsError::PathUnsafe(_) | MhsError::ArchiveUnsafe(_)
    ));
    assert_no_staging_dirs(&dest);
}

#[test]
fn sec08_2_ads_and_reserved_windows_device_names_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("dest");
    fs::create_dir_all(&dest).unwrap();

    // ADS in ZIP
    let ads_zip = tmp.path().join("ads.zip");
    fs::write(
        &ads_zip,
        build_zip_bytes(&[("foo:bar.txt", b"ads", CompressionMethod::Stored)]),
    )
    .unwrap();
    assert!(matches!(
        extract_archive(default_req(ads_zip, dest.clone())),
        Err(MhsError::PathUnsafe(_))
    ));
    assert_no_staging_dirs(&dest);

    // Reserved device names in ZIP & TAR
    for (idx, bad_name) in [
        "COM\u{00B9}.txt",
        "LPT\u{00B3}.tar",
        "con .bin",
        "nested/NUL.txt",
        "PRN",
    ]
    .iter()
    .enumerate()
    {
        let zp = tmp.path().join(format!("res_{idx}.zip"));
        fs::write(
            &zp,
            build_zip_bytes(&[(bad_name, b"x", CompressionMethod::Stored)]),
        )
        .unwrap();
        assert!(
            matches!(
                extract_archive(default_req(zp, dest.clone())),
                Err(MhsError::ReservedDeviceName(_))
            ),
            "ZIP reserved device name {bad_name:?} must fail with ReservedDeviceName"
        );
        assert_no_staging_dirs(&dest);

        let tp = tmp.path().join(format!("res_{idx}.tar"));
        fs::write(
            &tp,
            build_raw_tar_bytes(bad_name.as_bytes(), b'0', b"", b"x"),
        )
        .unwrap();
        assert!(
            matches!(
                extract_archive(default_req(tp, dest.clone())),
                Err(MhsError::ReservedDeviceName(_))
            ),
            "TAR reserved device name {bad_name:?} must fail with ReservedDeviceName"
        );
        assert_no_staging_dirs(&dest);
    }

    // GZ whose decompressed output filename resolves to a reserved device name
    let gz_bad = tmp.path().join("COM\u{00B9}.txt.gz");
    {
        let mut enc = GzEncoder::new(File::create(&gz_bad).unwrap(), Compression::fast());
        enc.write_all(b"device").unwrap();
        enc.finish().unwrap();
    }
    assert!(matches!(
        extract_archive(default_req(gz_bad, dest.clone())),
        Err(MhsError::ReservedDeviceName(_))
    ));
    assert_no_staging_dirs(&dest);
}

#[test]
fn sec08_3_symlinks_hardlinks_fifos_devices_and_reparse_bits_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("dest");
    fs::create_dir_all(&dest).unwrap();

    // 1. ZIP Unix symlink (S_IFLNK = 0xA000 << 16)
    let zip_sym = tmp.path().join("zip_symlink.zip");
    {
        let mut zw = ZipWriter::new(File::create(&zip_sym).unwrap());
        zw.add_symlink("evil_link", "../target.txt", SimpleFileOptions::default())
            .unwrap();
        zw.finish().unwrap();
    }
    assert!(matches!(
        extract_archive(default_req(zip_sym, dest.clone())),
        Err(MhsError::ArchiveUnsafe(_))
    ));
    assert_no_staging_dirs(&dest);

    // 2. ZIP Unix FIFO / Char / Block / Socket modes
    for (label, mode_top) in [
        ("fifo", 0x1000u32),
        ("char", 0x2000u32),
        ("block", 0x6000u32),
        ("sock", 0xC000u32),
    ] {
        let mut zb = build_zip_bytes(&[("node.bin", b"dev", CompressionMethod::Stored)]);
        patch_zip_cd_external_attrs(&mut zb, Some("node.bin"), (mode_top | 0o644) << 16);
        let p = tmp.path().join(format!("zip_{label}.zip"));
        fs::write(&p, zb).unwrap();
        assert!(
            matches!(
                extract_archive(default_req(p, dest.clone())),
                Err(MhsError::ArchiveUnsafe(_))
            ),
            "expected ArchiveUnsafe for ZIP unix type {label}"
        );
        assert_no_staging_dirs(&dest);
    }

    // 3. ZIP Windows FILE_ATTRIBUTE_REPARSE_POINT (0x0400)
    let mut reparse_zip = build_zip_bytes(&[("win_reparse.txt", b"x", CompressionMethod::Stored)]);
    patch_zip_cd_external_attrs(&mut reparse_zip, Some("win_reparse.txt"), 0x0410);
    let reparse_path = tmp.path().join("zip_reparse.zip");
    fs::write(&reparse_path, reparse_zip).unwrap();
    assert!(matches!(
        extract_archive(default_req(reparse_path, dest.clone())),
        Err(MhsError::ArchiveUnsafe(_))
    ));
    assert_no_staging_dirs(&dest);

    // 4. TAR symlink, hardlink, char, block, fifo
    for (label, flag) in [
        ("symlink", EntryType::Symlink.as_byte()),
        ("hardlink", EntryType::Link.as_byte()),
        ("char", EntryType::Char.as_byte()),
        ("block", EntryType::Block.as_byte()),
        ("fifo", EntryType::Fifo.as_byte()),
    ] {
        let tp = tmp.path().join(format!("tar_{label}.tar"));
        fs::write(
            &tp,
            build_raw_tar_bytes(b"bad_entry", flag, b"/etc/passwd", b""),
        )
        .unwrap();
        assert!(
            matches!(
                extract_archive(default_req(tp, dest.clone())),
                Err(MhsError::ArchiveUnsafe(_))
            ),
            "expected ArchiveUnsafe for TAR {label}"
        );
        assert_no_staging_dirs(&dest);
    }
}

#[test]
fn sec08_4_depth_65_and_entry_count_and_byte_budget_enforced() {
    assert_eq!(DEFAULT_MAX_DECOMPRESSED_BYTES, 20 * 1024 * 1024 * 1024);
    assert_eq!(RATIO_GRACE_BYTES, 10 * 1024 * 1024);
    assert!((MAX_COMPRESSION_RATIO - 200.0).abs() < f64::EPSILON);
    assert_eq!(MAX_EXTRACTED_ENTRIES, 100_000);
    assert_eq!(MAX_DIRECTORY_DEPTH, 64);

    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("dest");
    fs::create_dir_all(&dest).unwrap();

    // Depth 64 succeeds (63 dirs + 1 file = 64 segments)
    let depth64_path = (1..=63)
        .map(|i| format!("d{i}"))
        .chain(std::iter::once("ok.txt".to_string()))
        .collect::<Vec<_>>()
        .join("/");
    let z64 = tmp.path().join("depth64.zip");
    fs::write(
        &z64,
        build_zip_bytes(&[(&depth64_path, b"deep-ok", CompressionMethod::Stored)]),
    )
    .unwrap();
    let res = extract_archive(default_req(z64, dest.clone())).unwrap();
    assert_eq!(res.extracted_files, 1);

    // Depth 65 rejected in ZIP and TAR
    let depth65_path = (1..=64)
        .map(|i| format!("d{i}"))
        .chain(std::iter::once("too_deep.txt".to_string()))
        .collect::<Vec<_>>()
        .join("/");
    let z65 = tmp.path().join("depth65.zip");
    fs::write(
        &z65,
        build_zip_bytes(&[(&depth65_path, b"nope", CompressionMethod::Stored)]),
    )
    .unwrap();
    assert!(matches!(
        extract_archive(default_req(z65, dest.clone())),
        Err(MhsError::ArchiveUnsafe(_))
    ));
    assert_no_staging_dirs(&dest);

    let t65 = tmp.path().join("depth65.tar");
    {
        let mut tb = TarBuilder::new(File::create(&t65).unwrap());
        let mut hdr = TarHeader::new_gnu();
        hdr.set_entry_type(EntryType::Regular);
        hdr.set_size(4);
        hdr.set_mode(0o644);
        tb.append_data(&mut hdr, &depth65_path, Cursor::new(b"nope"))
            .unwrap();
        tb.finish().unwrap();
    }
    assert!(matches!(
        extract_archive(default_req(t65, dest.clone())),
        Err(MhsError::ArchiveUnsafe(_))
    ));
    assert_no_staging_dirs(&dest);

    // Per-request byte budget cap enforced cleanly
    let big_zip = tmp.path().join("budget.zip");
    let payload = vec![0xABu8; 2 * 1024 * 1024];
    fs::write(
        &big_zip,
        build_zip_bytes(&[("big.bin", &payload, CompressionMethod::Stored)]),
    )
    .unwrap();
    let mut req = default_req(big_zip, dest.clone());
    req.max_decompressed_bytes = 512 * 1024;
    assert!(matches!(
        extract_archive(req),
        Err(MhsError::ArchiveUnsafe(_))
    ));
    assert_no_staging_dirs(&dest);

    // 100,001 entries rejected by MAX_EXTRACTED_ENTRIES
    let many_zip = tmp.path().join("many_entries.zip");
    {
        let mut zw = ZipWriter::new(File::create(&many_zip).unwrap());
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for i in 0..=MAX_EXTRACTED_ENTRIES {
            zw.start_file(format!("e{i}"), opts).unwrap();
        }
        zw.finish().unwrap();
    }
    assert!(matches!(
        extract_archive(default_req(many_zip, dest.clone())),
        Err(MhsError::ArchiveUnsafe(_))
    ));
    assert_no_staging_dirs(&dest);
}

#[test]
fn sec08_5_zip_bomb_and_gzip_bomb_aborted_mid_stream() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("dest");
    fs::create_dir_all(&dest).unwrap();

    // Build 12.5 MiB of zeros (compresses to ~13 KiB -> ~1000:1 ratio, >10 MiB grace)
    let zeros = vec![0u8; 12 * 1024 * 1024 + 512 * 1024];

    // 1. Honest-header ZIP bomb (caught by pre-flight AND/OR streaming guard)
    let zip_bomb = tmp.path().join("bomb.zip");
    fs::write(
        &zip_bomb,
        build_zip_bytes(&[("bomb.bin", &zeros, CompressionMethod::Deflated)]),
    )
    .unwrap();
    assert!(matches!(
        extract_archive(default_req(zip_bomb, dest.clone())),
        Err(MhsError::ArchiveUnsafe(_))
    ));
    assert_no_staging_dirs(&dest);

    // 2. Spoofed-header ZIP bomb (header lies uncompressed_size = 64 bytes -> forces mid-stream abort)
    let mut spoofed_zip_bytes =
        build_zip_bytes(&[("spoof_bomb.bin", &zeros, CompressionMethod::Deflated)]);
    spoof_zip_uncompressed_sizes(&mut spoofed_zip_bytes, 64);
    let spoof_zip = tmp.path().join("spoof_bomb.zip");
    fs::write(&spoof_zip, spoofed_zip_bytes).unwrap();
    assert!(matches!(
        extract_archive(default_req(spoof_zip, dest.clone())),
        Err(MhsError::ArchiveUnsafe(_))
    ));
    assert_no_staging_dirs(&dest);

    // 3. .tar.gz 250:1 bomb (44 KiB pseudo-random + 12.5 MiB zeros -> ~280:1 ratio, aborted mid-stream)
    let targz_bomb = tmp.path().join("bomb.tar.gz");
    {
        let gz = GzEncoder::new(File::create(&targz_bomb).unwrap(), Compression::default());
        let mut tb = TarBuilder::new(gz);
        let mut noise = vec![0u8; 44 * 1024];
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        for b in &mut noise {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = (x & 0xFF) as u8;
        }
        let mut hdr1 = TarHeader::new_gnu();
        hdr1.set_size(noise.len() as u64);
        hdr1.set_mode(0o644);
        tb.append_data(&mut hdr1, "noise.bin", Cursor::new(&noise))
            .unwrap();

        let mut hdr2 = TarHeader::new_gnu();
        hdr2.set_size(zeros.len() as u64);
        hdr2.set_mode(0o644);
        tb.append_data(&mut hdr2, "zeros.bin", Cursor::new(&zeros))
            .unwrap();
        let gz = tb.into_inner().unwrap();
        gz.finish().unwrap();
    }
    assert!(matches!(
        extract_archive(default_req(targz_bomb, dest.clone())),
        Err(MhsError::ArchiveUnsafe(_))
    ));
    assert_no_staging_dirs(&dest);

    // 4. Plain .gz bomb
    let gz_bomb = tmp.path().join("zeros.bin.gz");
    {
        let mut gz = GzEncoder::new(File::create(&gz_bomb).unwrap(), Compression::default());
        gz.write_all(&zeros).unwrap();
        gz.finish().unwrap();
    }
    assert!(matches!(
        extract_archive(default_req(gz_bomb, dest.clone())),
        Err(MhsError::ArchiveUnsafe(_))
    ));
    assert_no_staging_dirs(&dest);
}

#[test]
fn sec08_6_preplanted_ntfs_junction_rejected_fail_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let victim = tmp.path().join("victim");
    fs::create_dir_all(&victim).unwrap();
    let sentinel = victim.join("sentinel.txt");
    fs::write(&sentinel, b"do-not-touch").unwrap();

    let clean_zip = tmp.path().join("payload.zip");
    fs::write(
        &clean_zip,
        build_zip_bytes(&[("sub/pwned.txt", b"overwritten", CompressionMethod::Stored)]),
    )
    .unwrap();

    // (a) dest_dir itself is a junction
    let dest_junction = tmp.path().join("dest_junction");
    create_junction(&dest_junction, &victim);
    let err_a = extract_archive(default_req(clean_zip.clone(), dest_junction.clone())).unwrap_err();
    assert!(matches!(err_a, MhsError::PathUnsafe(_)));
    assert!(!victim.join("sub").exists());
    assert_eq!(fs::read(&sentinel).unwrap(), b"do-not-touch");
    let _ = mhs_win32::safe_delete_dir_no_follow(&dest_junction);

    // (b) dest_dir/sub is a pre-planted junction matching archive path `sub/pwned.txt`
    let real_dest = tmp.path().join("real_dest");
    fs::create_dir_all(&real_dest).unwrap();
    let sub_junction = real_dest.join("sub");
    create_junction(&sub_junction, &victim);

    for mode in [SubfolderMode::Never, SubfolderMode::Smart] {
        let mut req = default_req(clean_zip.clone(), real_dest.clone());
        req.subfolder_mode = mode;
        let err_b = extract_archive(req).unwrap_err();
        assert!(matches!(err_b, MhsError::PathUnsafe(_)));
        assert!(!victim.join("pwned.txt").exists());
        assert_eq!(fs::read(&sentinel).unwrap(), b"do-not-touch");
        assert_no_staging_dirs(&real_dest);
    }
    let _ = mhs_win32::safe_delete_dir_no_follow(&sub_junction);

    // (c) archive_path accessed through a junction
    let arc_holder = tmp.path().join("arc_holder");
    fs::create_dir_all(&arc_holder).unwrap();
    fs::copy(&clean_zip, arc_holder.join("payload.zip")).unwrap();
    let arc_junction = tmp.path().join("arc_junction");
    create_junction(&arc_junction, &arc_holder);
    let err_c =
        extract_archive(default_req(arc_junction.join("payload.zip"), real_dest)).unwrap_err();
    assert!(matches!(err_c, MhsError::PathUnsafe(_)));
    let _ = mhs_win32::safe_delete_dir_no_follow(&arc_junction);
}

#[test]
fn sec08_7_clean_zip_targz_gz_modes_motw_and_recycle_delete() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    fs::create_dir_all(&dest).unwrap();

    // 1. Smart mode with single root folder -> unwraps into <dest>/pkg
    let zip_single_root = tmp.path().join("archive_single.zip");
    fs::write(
        &zip_single_root,
        build_zip_bytes(&[
            ("pkg/", b"", CompressionMethod::Stored),
            ("pkg/readme.txt", b"hello zip", CompressionMethod::Deflated),
            (
                "pkg/nested/data.bin",
                b"binary-data",
                CompressionMethod::Stored,
            ),
        ]),
    )
    .unwrap();
    let mut req1 = default_req(zip_single_root.clone(), dest.clone());
    req1.subfolder_mode = SubfolderMode::Smart;
    req1.write_motw = true;
    req1.host_url = "https://user:secret@cdn.example.com/archive_single.zip".to_string();
    req1.referrer_url = "https://tok:pw@portal.example.com/dl".to_string();
    let res1: ExtractResult = SafeArchiveExtractor::extract(req1).unwrap();
    assert_eq!(res1.output_root, dest.join("pkg"));
    assert_eq!(res1.extracted_files, 2);
    assert_eq!(res1.total_bytes, 9 + 11);
    assert_eq!(res1.matched_password_index, None);
    assert_eq!(fs::read(dest.join("pkg/readme.txt")).unwrap(), b"hello zip");
    assert_eq!(
        fs::read(dest.join("pkg/nested/data.bin")).unwrap(),
        b"binary-data"
    );

    // Verify MotW :Zone.Identifier on extracted files with credentials stripped
    for rel in ["pkg/readme.txt", "pkg/nested/data.bin"] {
        let ads_path = format!("{}:Zone.Identifier", dest.join(rel).display());
        let ads = fs::read_to_string(&ads_path).expect("read :Zone.Identifier");
        assert!(ads.contains("[ZoneTransfer]"));
        assert!(ads.contains("ZoneId=3"));
        assert!(ads.contains("HostUrl=https://cdn.example.com/archive_single.zip"));
        assert!(ads.contains("ReferrerUrl=https://portal.example.com/dl"));
        assert!(!ads.contains("user:secret"));
        assert!(!ads.contains("tok:pw"));
    }

    // 2. Smart mode with >1 root items -> wraps into <dest>/<archive_stem>
    let zip_multi = tmp.path().join("multi_root.zip");
    fs::write(
        &zip_multi,
        build_zip_bytes(&[
            ("a.txt", b"alpha", CompressionMethod::Stored),
            ("b.txt", b"beta", CompressionMethod::Deflated),
        ]),
    )
    .unwrap();
    let mut req2 = default_req(zip_multi, dest.clone());
    req2.subfolder_mode = SubfolderMode::Smart;
    let res2 = extract_archive(req2).unwrap();
    assert_eq!(res2.output_root, dest.join("multi_root"));
    assert_eq!(fs::read(dest.join("multi_root/a.txt")).unwrap(), b"alpha");
    assert_eq!(fs::read(dest.join("multi_root/b.txt")).unwrap(), b"beta");
    // write_motw == false must NOT create :Zone.Identifier
    assert!(
        fs::read_to_string(format!(
            "{}:Zone.Identifier",
            dest.join("multi_root/a.txt").display()
        ))
        .is_err()
    );

    // 3. Always mode with single-root .tar.gz (including XGlobalHeader pax_global_header)
    let tgz_path = tmp.path().join("bundle.tar.gz");
    {
        let gz = GzEncoder::new(File::create(&tgz_path).unwrap(), Compression::fast());
        let mut tb = TarBuilder::new(gz);
        let mut g_hdr = TarHeader::new_ustar();
        g_hdr.set_entry_type(EntryType::XGlobalHeader);
        g_hdr.set_size(13);
        tb.append_data(
            &mut g_hdr,
            "pax_global_header",
            Cursor::new(b"13 comment=x\n"),
        )
        .unwrap();

        let mut f_hdr = TarHeader::new_gnu();
        f_hdr.set_size(8);
        f_hdr.set_mode(0o644);
        tb.append_data(&mut f_hdr, "inner/hello.md", Cursor::new(b"targz ok"))
            .unwrap();
        let gz = tb.into_inner().unwrap();
        gz.finish().unwrap();
    }
    let mut req3 = default_req(tgz_path, dest.clone());
    req3.subfolder_mode = SubfolderMode::Always;
    let res3 = extract_archive(req3).unwrap();
    assert_eq!(res3.output_root, dest.join("bundle"));
    assert_eq!(res3.extracted_files, 1);
    assert_eq!(
        fs::read(dest.join("bundle/inner/hello.md")).unwrap(),
        b"targz ok"
    );
    assert!(!dest.join("bundle/pax_global_header").exists());

    // 4. Never mode + .gz + delete_archive_on_success
    let gz_path = tmp.path().join("notes.txt.gz");
    {
        let mut gz = GzEncoder::new(File::create(&gz_path).unwrap(), Compression::fast());
        gz.write_all(b"gzipped notes").unwrap();
        gz.finish().unwrap();
    }
    let mut req4 = default_req(gz_path.clone(), dest.clone());
    req4.subfolder_mode = SubfolderMode::Never;
    req4.write_motw = true;
    req4.delete_archive_on_success = true;
    let res4 = extract_archive(req4).unwrap();
    assert_eq!(res4.output_root, dest);
    assert_eq!(res4.extracted_files, 1);
    assert_eq!(fs::read(dest.join("notes.txt")).unwrap(), b"gzipped notes");
    assert!(!gz_path.exists(), "archive should be deleted on success");
    let gz_ads = fs::read_to_string(format!(
        "{}:Zone.Identifier",
        dest.join("notes.txt").display()
    ))
    .unwrap();
    assert!(gz_ads.contains("ZoneId=3"));

    // 5. Smart mode with single top-level file + plain .tar + unsupported .7z magic
    let solo_zip = tmp.path().join("solo.zip");
    fs::write(
        &solo_zip,
        build_zip_bytes(&[("single.txt", b"only-one", CompressionMethod::Stored)]),
    )
    .unwrap();
    let res5 = extract_archive(default_req(solo_zip, dest.clone())).unwrap();
    assert_eq!(res5.output_root, dest.join("single.txt"));
    assert_eq!(fs::read(dest.join("single.txt")).unwrap(), b"only-one");

    let plain_tar = tmp.path().join("plain.tar");
    {
        let mut tb = TarBuilder::new(File::create(&plain_tar).unwrap());
        let mut hdr = TarHeader::new_gnu();
        hdr.set_size(9);
        hdr.set_mode(0o644);
        tb.append_data(&mut hdr, "plain.txt", Cursor::new(b"plain tar"))
            .unwrap();
        tb.finish().unwrap();
    }
    let mut tar_req = default_req(plain_tar, dest.clone());
    tar_req.subfolder_mode = SubfolderMode::Never;
    let res6 = extract_archive(tar_req).unwrap();
    assert_eq!(res6.output_root, dest);
    assert_eq!(fs::read(dest.join("plain.txt")).unwrap(), b"plain tar");

    let fake_7z = tmp.path().join("unsupported.7z");
    fs::write(&fake_7z, [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C, 0x00, 0x04]).unwrap();
    assert!(matches!(
        extract_archive(default_req(fake_7z, dest.clone())),
        Err(MhsError::ArchiveUnsafe(_))
    ));
    assert_no_staging_dirs(&dest);

    let empty_gz = tmp.path().join("empty.gz");
    fs::write(&empty_gz, b"").unwrap();
    assert!(matches!(
        extract_archive(default_req(empty_gz, dest.clone())),
        Err(MhsError::ArchiveUnsafe(_))
    ));
    assert_no_staging_dirs(&dest);

    // Collision safety: re-extracting `pkg/` creates `pkg_2` instead of overwriting
    let dup_zip = tmp.path().join("dup.zip");
    fs::write(
        &dup_zip,
        build_zip_bytes(&[("pkg/second.txt", b"v2", CompressionMethod::Stored)]),
    )
    .unwrap();
    let res_dup = extract_archive(default_req(dup_zip, dest.clone())).unwrap();
    assert_eq!(res_dup.output_root, dest.join("pkg_2"));
    assert_eq!(fs::read(dest.join("pkg_2/second.txt")).unwrap(), b"v2");
    assert!(dest.join("pkg/readme.txt").exists());
}

#[test]
fn sec08_8_encrypted_zip_mru_passwords_in_process_zero_spawn() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("dest");
    fs::create_dir_all(&dest).unwrap();

    // 1. WinZip AES-256 encrypted ZIP (with unencrypted directory + AES-encrypted file)
    let aes_zip = tmp.path().join("secret_aes.zip");
    {
        let mut zw = ZipWriter::new(File::create(&aes_zip).unwrap());
        zw.add_directory("vault/", SimpleFileOptions::default())
            .unwrap();
        let enc_opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .with_aes_encryption(AesMode::Aes256, "mru-pass-2");
        zw.start_file("vault/key.txt", enc_opts).unwrap();
        zw.write_all(b"aes256-secret-payload").unwrap();
        zw.finish().unwrap();
    }

    let mut req = default_req(aes_zip.clone(), dest.clone());
    req.subfolder_mode = SubfolderMode::Smart;
    req.write_motw = true;
    req.passwords = vec![
        Zeroizing::new("wrong-first".to_string()),
        Zeroizing::new("mru-pass-2".to_string()),
        Zeroizing::new("unused-third".to_string()),
    ];
    let dbg_str = format!("{req:?}");
    assert!(
        !dbg_str.contains("mru-pass-2"),
        "ExtractRequest Debug must redact passwords"
    );
    assert!(
        !dbg_str.contains("wrong-first"),
        "ExtractRequest Debug must redact passwords"
    );
    let res = SafeArchiveExtractor::extract(req).unwrap();
    assert_eq!(res.matched_password_index, Some(1));
    assert_eq!(res.extracted_files, 1);
    assert_eq!(
        fs::read(dest.join("vault/key.txt")).unwrap(),
        b"aes256-secret-payload"
    );
    let ads = fs::read_to_string(format!(
        "{}:Zone.Identifier",
        dest.join("vault/key.txt").display()
    ))
    .unwrap();
    assert!(ads.contains("ZoneId=3"));

    // Wrong passwords fail cleanly with staging removed
    let mut bad_req = default_req(aes_zip, dest.clone());
    bad_req.passwords = vec![Zeroizing::new("totally-wrong".to_string())];
    assert!(matches!(
        SafeArchiveExtractor::extract(bad_req),
        Err(MhsError::ArchiveUnsafe(_))
    ));
    assert_no_staging_dirs(&dest);

    // 2. ZipCrypto encrypted ZIP with MRU list
    let zc_zip = tmp.path().join("secret_zipcrypto.zip");
    fs::write(
        &zc_zip,
        build_zipcrypto_stored_zip("zc.txt", b"legacy-zipcrypto-ok", "zc-pass"),
    )
    .unwrap();
    let mut zc_req = default_req(zc_zip, dest.clone());
    zc_req.subfolder_mode = SubfolderMode::Never;
    zc_req.passwords = vec![
        Zeroizing::new("nope".to_string()),
        Zeroizing::new("zc-pass".to_string()),
    ];
    let zc_res = SafeArchiveExtractor::extract(zc_req).unwrap();
    assert_eq!(zc_res.matched_password_index, Some(1));
    assert_eq!(
        fs::read(dest.join("zc.txt")).unwrap(),
        b"legacy-zipcrypto-ok"
    );
}

#[test]
fn sec08_split_volume_detection_matches_all_legacy_patterns() {
    let active_rar = vec![PathBuf::from(r"C:\Downloads\game.part2.rar.mhs.part")];
    assert!(is_incomplete_split_volume(
        Path::new(r"C:\Downloads\game.part1.rar"),
        &active_rar
    ));
    assert!(!is_incomplete_split_volume(
        Path::new(r"C:\Downloads\unrelated.zip"),
        &active_rar
    ));

    let active_zip_split = vec![PathBuf::from(r"C:\Downloads\pkg.zip.002")];
    assert!(is_incomplete_split_volume(
        Path::new(r"C:\Downloads\pkg.zip.001"),
        &active_zip_split
    ));
    assert!(is_incomplete_split_volume(
        Path::new(r"C:\Downloads\pkg.zip.002"),
        &[]
    ));

    let active_7z_split = vec![PathBuf::from(r"C:\Downloads\data.7z.003")];
    assert!(is_incomplete_split_volume(
        Path::new(r"C:\Downloads\data.7z.001"),
        &active_7z_split
    ));
    assert!(is_incomplete_split_volume(
        Path::new(r"C:\Downloads\data.7z.002"),
        &[]
    ));

    let active_old_rar = vec![PathBuf::from(r"C:\Downloads\legacy.r01")];
    assert!(is_incomplete_split_volume(
        Path::new(r"C:\Downloads\legacy.rar"),
        &active_old_rar
    ));
    assert!(is_incomplete_split_volume(
        Path::new(r"C:\Downloads\legacy.r00"),
        &[]
    ));

    // When primary and secondary exist on disk with no active downloads, split set is ready
    let tmp = tempfile::tempdir().unwrap();
    let p1 = tmp.path().join("set.part1.rar");
    let p2 = tmp.path().join("set.part2.rar");
    fs::write(&p1, b"1").unwrap();
    fs::write(&p2, b"2").unwrap();
    assert!(!is_incomplete_split_volume(&p1, &[]));
    assert!(is_incomplete_split_volume(&p1, std::slice::from_ref(&p2)));

    // Non-split archive returns false
    assert!(!is_incomplete_split_volume(
        &tmp.path().join("normal.tar.gz"),
        &[]
    ));
}

#[test]
fn sec08_tar_raw_metadata_bounds_and_valid_pax_gnu() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("dest");
    fs::create_dir_all(&dest).unwrap();

    // 1. Oversized GNULongName ('L' > 64 KiB = 65,537 bytes) rejected before allocation
    let mut big_l_data = vec![b'a'; 65_537];
    big_l_data[65_536] = 0;
    let mut big_l_tar = build_raw_tar_bytes(b"././@LongLink", b'L', b"", &big_l_data);
    big_l_tar.truncate(big_l_tar.len() - 1024);
    big_l_tar.extend_from_slice(&build_raw_tar_bytes(b"short.txt", b'0', b"", b"ok"));
    let big_l_path = tmp.path().join("oversized_l.tar");
    fs::write(&big_l_path, big_l_tar).unwrap();
    assert!(matches!(
        extract_archive(default_req(big_l_path, dest.clone())),
        Err(MhsError::ArchiveUnsafe(_))
    ));
    assert_no_staging_dirs(&dest);

    // 2. Oversized XHeader ('x' > 64 KiB = 65,537 bytes) rejected before allocation
    let big_pax_val = "b".repeat(65_537);
    let big_pax_rec = format!(
        "{} comment={big_pax_val}\n",
        " comment=".len() + big_pax_val.len() + 6
    );
    let mut big_x_tar = build_raw_tar_bytes(b"PaxHeaders/x", b'x', b"", big_pax_rec.as_bytes());
    big_x_tar.truncate(big_x_tar.len() - 1024);
    big_x_tar.extend_from_slice(&build_raw_tar_bytes(b"short.txt", b'0', b"", b"ok"));
    let big_x_path = tmp.path().join("oversized_x.tar");
    fs::write(&big_x_path, big_x_tar).unwrap();
    assert!(matches!(
        extract_archive(default_req(big_x_path, dest.clone())),
        Err(MhsError::ArchiveUnsafe(_))
    ));
    assert_no_staging_dirs(&dest);

    // 3. GNULongLink ('K') rejected immediately
    let mut k_tar = build_raw_tar_bytes(b"././@LongLink", b'K', b"", b"../evil_target\0");
    k_tar.truncate(k_tar.len() - 1024);
    k_tar.extend_from_slice(&build_raw_tar_bytes(b"regular.txt", b'0', b"", b"ok"));
    let k_path = tmp.path().join("gnu_longlink.tar");
    fs::write(&k_path, k_tar).unwrap();
    assert!(matches!(
        extract_archive(default_req(k_path, dest.clone())),
        Err(MhsError::ArchiveUnsafe(_))
    ));
    assert_no_staging_dirs(&dest);

    // 4. Dangling GNULongName ('L') at EOF rejected
    let dangling_l_tar = build_raw_tar_bytes(b"././@LongLink", b'L', b"", b"valid_name.txt\0");
    let dangling_path = tmp.path().join("dangling_l.tar");
    fs::write(&dangling_path, dangling_l_tar).unwrap();
    assert!(matches!(
        extract_archive(default_req(dangling_path, dest.clone())),
        Err(MhsError::ArchiveUnsafe(_))
    ));
    assert_no_staging_dirs(&dest);

    // 5. Valid GNU long name (>120 chars) + valid PAX path & size extract cleanly
    let valid_tar_path = tmp.path().join("valid_long_and_pax.tar");
    let long_rel = format!("nested/{}_long_file.txt", "x".repeat(115));
    let mut tar_bytes = Vec::new();
    {
        let mut tb = TarBuilder::new(&mut tar_bytes);
        let mut hdr = TarHeader::new_gnu();
        hdr.set_size(12);
        hdr.set_mode(0o644);
        tb.append_data(&mut hdr, &long_rel, Cursor::new(b"gnu-long-ok!"))
            .unwrap();
        tb.finish().unwrap();
    }
    // Remove 1024-byte EOF trailer to append a valid PAX 'x' entry (path + size)
    tar_bytes.truncate(tar_bytes.len() - 1024);
    let pax_rel = format!("pax_dir/{}_pax.txt", "y".repeat(115));
    let make_pax_record = |k: &str, v: &str| -> String {
        let mut len = 1 + k.len() + 1 + v.len() + 1;
        loop {
            let digits = len.to_string().len();
            let total = digits + 1 + k.len() + 1 + v.len() + 1;
            if total == len {
                return format!("{len} {k}={v}\n");
            }
            len = total;
        }
    };
    let pax_rec = format!(
        "{}{}",
        make_pax_record("path", &pax_rel),
        make_pax_record("size", "9")
    );
    let mut x_hdr = build_raw_tar_bytes(b"PaxHeaders/y", b'x', b"", pax_rec.as_bytes());
    x_hdr.truncate(x_hdr.len() - 1024);
    tar_bytes.extend_from_slice(&x_hdr);
    tar_bytes.extend_from_slice(&build_raw_tar_bytes(b"pax_trunc", b'0', b"", b"pax-size9"));
    fs::write(&valid_tar_path, tar_bytes).unwrap();

    let mut req = default_req(valid_tar_path, dest.clone());
    req.subfolder_mode = SubfolderMode::Never;
    let res = extract_archive(req).unwrap();
    assert_eq!(res.extracted_files, 2);
    assert_eq!(fs::read(dest.join(&long_rel)).unwrap(), b"gnu-long-ok!");
    assert_eq!(fs::read(dest.join(&pax_rel)).unwrap(), b"pax-size9");
}

#[test]
fn sec08_promotion_collision_never_clobbers_files_or_dirs() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("dest");
    fs::create_dir_all(&dest).unwrap();

    // 1. Pre-existing `a.txt` + archive containing BOTH `a.txt` and `a (2).txt` in Never mode
    fs::write(dest.join("a.txt"), b"existing-a").unwrap();
    let file_col_zip = tmp.path().join("file_collision.zip");
    fs::write(
        &file_col_zip,
        build_zip_bytes(&[
            ("a.txt", b"archive-a", CompressionMethod::Stored),
            ("a (2).txt", b"archive-a2", CompressionMethod::Stored),
        ]),
    )
    .unwrap();
    let mut req1 = default_req(file_col_zip, dest.clone());
    req1.subfolder_mode = SubfolderMode::Never;
    let res1 = extract_archive(req1).unwrap();
    assert_eq!(res1.output_root, dest);
    assert_eq!(res1.extracted_files, 2);
    assert_eq!(fs::read(dest.join("a.txt")).unwrap(), b"existing-a");
    assert_eq!(fs::read(dest.join("a (2).txt")).unwrap(), b"archive-a2");
    assert_eq!(fs::read(dest.join("a (3).txt")).unwrap(), b"archive-a");
    assert_no_staging_dirs(&dest);

    // 2. Pre-existing `dir/` + archive containing BOTH `dir/` and `dir_2/` in Never mode
    fs::create_dir_all(dest.join("dir")).unwrap();
    fs::write(dest.join("dir/orig.txt"), b"existing-dir").unwrap();
    let dir_col_zip = tmp.path().join("dir_collision.zip");
    fs::write(
        &dir_col_zip,
        build_zip_bytes(&[
            ("dir/f1.txt", b"archive-d1", CompressionMethod::Stored),
            ("dir_2/f2.txt", b"archive-d2", CompressionMethod::Stored),
        ]),
    )
    .unwrap();
    let mut req2 = default_req(dir_col_zip, dest.clone());
    req2.subfolder_mode = SubfolderMode::Never;
    let res2 = extract_archive(req2).unwrap();
    assert_eq!(res2.output_root, dest);
    assert_eq!(
        fs::read(dest.join("dir/orig.txt")).unwrap(),
        b"existing-dir"
    );
    assert_eq!(fs::read(dest.join("dir_2/f2.txt")).unwrap(), b"archive-d2");
    assert_eq!(fs::read(dest.join("dir_3/f1.txt")).unwrap(), b"archive-d1");
    assert_no_staging_dirs(&dest);

    // 3. Smart single-file and single-dir collision avoids clobbering via move_file_no_replace
    let smart_file_zip = tmp.path().join("smart_file.zip");
    fs::write(
        &smart_file_zip,
        build_zip_bytes(&[("a.txt", b"smart-new", CompressionMethod::Stored)]),
    )
    .unwrap();
    let res3 = extract_archive(default_req(smart_file_zip, dest.clone())).unwrap();
    assert_eq!(res3.output_root, dest.join("a (4).txt"));
    assert_eq!(fs::read(dest.join("a (4).txt")).unwrap(), b"smart-new");
    assert_eq!(fs::read(dest.join("a.txt")).unwrap(), b"existing-a");
}
