use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const LANG_EN_US: u16 = 1033;
const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_VERSION: u16 = 16;
const RT_MANIFEST: u16 = 24;

fn main() {
    println!("cargo:rerun-if-changed=uninstall.manifest");
    println!("cargo:rerun-if-changed=../../assets/mdm.ico");
    println!("cargo:rerun-if-changed=../../resources/app.ico");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));

    let mut res = Vec::with_capacity(256 * 1024);
    // 32-byte Win32 .res file header (empty dummy resource entry)
    write_res_header(&mut res, 0, 0, 0, 0, 0, 0);

    // 1. RT_MANIFEST (type 24, ID 1, LCID 1033)
    let manifest_path = manifest_dir.join("uninstall.manifest");
    let manifest_bytes = fs::read(&manifest_path).expect("read uninstall.manifest");
    push_res_entry(
        &mut res,
        RT_MANIFEST,
        1,
        LANG_EN_US,
        0x0030,
        &manifest_bytes,
    );

    // 2. RT_VERSION (type 16, ID 1, LCID 1033)
    let version_bytes = build_vs_version_info();
    push_res_entry(&mut res, RT_VERSION, 1, LANG_EN_US, 0x0030, &version_bytes);

    // 3. RT_ICON (type 3) + RT_GROUP_ICON (type 14, ID 1, LCID 1033)
    if let Some(ico_path) = resolve_icon_path(&manifest_dir) {
        let ico_bytes = fs::read(&ico_path).expect("read application .ico");
        append_ico_resources(&mut res, &ico_bytes);
    }

    let res_path = out_dir.join("uninstall.res");
    fs::write(&res_path, &res).expect("write uninstall.res");

    println!("cargo:rustc-link-arg-bins=/SUBSYSTEM:WINDOWS,6.00");
    println!("cargo:rustc-link-arg-bins=/ENTRY:mainCRTStartup");
    println!("cargo:rustc-link-arg-bins=/DYNAMICBASE");
    println!("cargo:rustc-link-arg-bins=/NXCOMPAT");
    println!("cargo:rustc-link-arg-bins=/HIGHENTROPYVA");
    println!("cargo:rustc-link-arg-bins={}", res_path.display());
}

fn resolve_icon_path(manifest_dir: &Path) -> Option<PathBuf> {
    let candidates = [
        manifest_dir.join("../../assets/mdm.ico"),
        manifest_dir.join("../../resources/app.ico"),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

fn pad4(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

fn write_res_header(
    buf: &mut Vec<u8>,
    data_size: u32,
    res_type: u16,
    res_id: u16,
    memory_flags: u16,
    lang_id: u16,
    _reserved: u32,
) {
    buf.extend_from_slice(&data_size.to_le_bytes());
    buf.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize when TYPE & NAME are ordinal IDs
    buf.extend_from_slice(&0xFFFFu16.to_le_bytes());
    buf.extend_from_slice(&res_type.to_le_bytes());
    buf.extend_from_slice(&0xFFFFu16.to_le_bytes());
    buf.extend_from_slice(&res_id.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    buf.extend_from_slice(&memory_flags.to_le_bytes());
    buf.extend_from_slice(&lang_id.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes()); // Version
    buf.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
}

fn push_res_entry(
    buf: &mut Vec<u8>,
    res_type: u16,
    res_id: u16,
    lang_id: u16,
    memory_flags: u16,
    data: &[u8],
) {
    pad4(buf);
    let data_size = u32::try_from(data.len()).expect("resource fits in u32");
    write_res_header(buf, data_size, res_type, res_id, memory_flags, lang_id, 0);
    buf.extend_from_slice(data);
    pad4(buf);
}

fn append_ico_resources(res: &mut Vec<u8>, ico: &[u8]) {
    if ico.len() < 6 {
        return;
    }
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let ico_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if reserved != 0 || ico_type != 1 || count == 0 || ico.len() < 6 + count * 16 {
        return;
    }

    let mut entries_to_embed = Vec::with_capacity(count);
    for idx in 0..count {
        let entry_off = 6 + idx * 16;
        let width = ico[entry_off];
        let height = ico[entry_off + 1];
        let color_count = ico[entry_off + 2];
        let entry_reserved = ico[entry_off + 3];
        let planes = u16::from_le_bytes([ico[entry_off + 4], ico[entry_off + 5]]);
        let bit_count = u16::from_le_bytes([ico[entry_off + 6], ico[entry_off + 7]]);
        let bytes_in_res =
            u32::from_le_bytes(ico[entry_off + 8..entry_off + 12].try_into().unwrap());
        let img_offset =
            u32::from_le_bytes(ico[entry_off + 12..entry_off + 16].try_into().unwrap());

        let start = img_offset as usize;
        let end = start.saturating_add(bytes_in_res as usize);
        if end > ico.len() {
            return;
        }
        // Keep crisp 16..128 px frames and skip oversized 256x256 PNG blobs (> 64 KiB) so
        // static-CRT Uninstall.exe stays comfortably under the 450 KB release-small budget.
        if ico.len() > 96 * 1024 && width == 0 && height == 0 && bytes_in_res > 65_536 {
            continue;
        }
        entries_to_embed.push((
            width,
            height,
            color_count,
            entry_reserved,
            planes,
            bit_count,
            bytes_in_res,
            start,
            end,
        ));
    }

    if entries_to_embed.is_empty() {
        return;
    }

    let mut group_data = Vec::with_capacity(6 + entries_to_embed.len() * 14);
    group_data.extend_from_slice(&0u16.to_le_bytes()); // idReserved
    group_data.extend_from_slice(&1u16.to_le_bytes()); // idType = ICO
    group_data.extend_from_slice(&(entries_to_embed.len() as u16).to_le_bytes());

    for (idx, e) in entries_to_embed.iter().enumerate() {
        let icon_id = u16::try_from(idx + 1).expect("icon ID fits in u16");
        push_res_entry(res, RT_ICON, icon_id, LANG_EN_US, 0x1010, &ico[e.7..e.8]);

        // GRPICONDIRENTRY is 14 bytes (note: nID replaces dwImageOffset)
        group_data.push(e.0);
        group_data.push(e.1);
        group_data.push(e.2);
        group_data.push(e.3);
        group_data.extend_from_slice(&e.4.to_le_bytes());
        group_data.extend_from_slice(&e.5.to_le_bytes());
        group_data.extend_from_slice(&e.6.to_le_bytes());
        group_data.extend_from_slice(&icon_id.to_le_bytes());
    }

    push_res_entry(res, RT_GROUP_ICON, 1, LANG_EN_US, 0x1030, &group_data);
}

fn push_utf16_null(buf: &mut Vec<u8>, s: &str) {
    for unit in s.encode_utf16() {
        buf.extend_from_slice(&unit.to_le_bytes());
    }
    buf.extend_from_slice(&0u16.to_le_bytes());
}

fn build_version_block(
    key: &str,
    value_len_field: u16,
    w_type: u16,
    write_payload: impl FnOnce(&mut Vec<u8>),
) -> Vec<u8> {
    let mut block = Vec::new();
    block.extend_from_slice(&0u16.to_le_bytes()); // wLength placeholder
    block.extend_from_slice(&value_len_field.to_le_bytes());
    block.extend_from_slice(&w_type.to_le_bytes());
    push_utf16_null(&mut block, key);
    pad4(&mut block);
    write_payload(&mut block);
    let len = u16::try_from(block.len()).expect("VS_VERSIONINFO block fits in u16");
    block[0..2].copy_from_slice(&len.to_le_bytes());
    block
}

fn parse_version_words(ver: &str) -> (u32, u32, String) {
    let mut parts = [0u16; 4];
    for (idx, part) in ver.split(['.', '-', '+']).take(4).enumerate() {
        parts[idx] = part.parse::<u16>().unwrap_or(0);
    }
    let ms = ((parts[0] as u32) << 16) | (parts[1] as u32);
    let ls = ((parts[2] as u32) << 16) | (parts[3] as u32);
    let quad = format!("{}.{}.{}.{}", parts[0], parts[1], parts[2], parts[3]);
    (ms, ls, quad)
}

fn build_vs_version_info() -> Vec<u8> {
    let (ver_ms, ver_ls, ver_quad) = parse_version_words(env!("CARGO_PKG_VERSION"));
    let entries = [
        ("CompanyName", "Shihab Mehedi"),
        ("FileDescription", "MHS Download Manager Uninstaller"),
        ("FileVersion", ver_quad.as_str()),
        ("InternalName", "Uninstall.exe"),
        ("LegalCopyright", "Copyright (c) 2026 Mehedi Hasan Shihab"),
        ("OriginalFilename", "Uninstall.exe"),
        ("ProductName", "MHS Download Manager"),
        ("ProductVersion", ver_quad.as_str()),
    ];

    let string_table = build_version_block("040904b0", 0, 1, |table| {
        for (k, v) in entries {
            pad4(table);
            let value_wchars = u16::try_from(v.encode_utf16().count() + 1).unwrap();
            let entry_block = build_version_block(k, value_wchars, 1, |entry| {
                push_utf16_null(entry, v);
            });
            table.extend_from_slice(&entry_block);
        }
    });

    let string_file_info = build_version_block("StringFileInfo", 0, 1, |sfi| {
        pad4(sfi);
        sfi.extend_from_slice(&string_table);
    });

    let var_entry = build_version_block("Translation", 4, 0, |var| {
        // US English (0x0409) + Unicode CP 1200 (0x04B0)
        var.extend_from_slice(&0x0409u16.to_le_bytes());
        var.extend_from_slice(&0x04B0u16.to_le_bytes());
    });

    let var_file_info = build_version_block("VarFileInfo", 0, 1, |vfi| {
        pad4(vfi);
        vfi.extend_from_slice(&var_entry);
    });

    build_version_block("VS_VERSION_INFO", 52, 0, |root| {
        let fixed_file_info: [u32; 13] = [
            0xFEEF_04BD, // dwSignature
            0x0001_0000, // dwStrucVersion
            ver_ms,      // dwFileVersionMS
            ver_ls,      // dwFileVersionLS
            ver_ms,      // dwProductVersionMS
            ver_ls,      // dwProductVersionLS
            0x0000_003F, // dwFileFlagsMask
            0x0000_0000, // dwFileFlags
            0x0004_0004, // dwFileOS = VOS_NT_WINDOWS32
            0x0000_0001, // dwFileType = VFT_APP
            0x0000_0000, // dwFileSubtype
            0x0000_0000, // dwFileDateMS
            0x0000_0000, // dwFileDateLS
        ];
        for word in fixed_file_info {
            root.extend_from_slice(&word.to_le_bytes());
        }
        pad4(root);
        root.extend_from_slice(&string_file_info);
        pad4(root);
        root.extend_from_slice(&var_file_info);
    })
}
