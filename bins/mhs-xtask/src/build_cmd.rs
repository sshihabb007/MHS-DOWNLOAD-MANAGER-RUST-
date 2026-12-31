use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::pe_tools::{
    create_zip_from_dir, embed_rcdata_resource, sha256_file_hex, stamp_pe_checksum,
    verify_zip_entries,
};

#[derive(Debug, Default)]
pub struct BuildArgs {
    pub out_dir: Option<PathBuf>,
    pub sign_cert_pfx: Option<String>,
    pub sign_cert_password: Option<String>,
    pub sign_cert_thumbprint: Option<String>,
    pub timestamp_url: String,
    pub sign_tool_path: Option<String>,
}

const REQUIRED_PAYLOAD_ENTRIES: &[&str] = &[
    "mdm.exe",
    "Uninstall.exe",
    "extension/manifest.json",
    "extension/manifest.firefox.json",
    "extension/mehedi_content.js",
    "extension/mehedi_page_hook.js",
    "extension/shihab_background.js",
    "extension/shihab_popup.html",
    "extension/shihab_popup.css",
    "extension/mehedi_popup.js",
    "extension/shihab_captured.html",
    "extension/mehedi_captured.js",
    "extension/images/shihab_logo16.png",
    "extension/images/shihab_logo24.png",
    "extension/images/shihab_logo32.png",
    "extension/images/shihab_logo48.png",
    "extension/images/shihab_logo128.png",
    "extension/images/author_shihab.jpg",
];

pub fn parse_workspace_version(repo_root: &Path) -> Result<String, String> {
    let cargo_path = repo_root.join("Cargo.toml");
    let raw = fs::read_to_string(&cargo_path)
        .map_err(|e| format!("failed to read {}: {e}", cargo_path.display()))?;
    let mut in_pkg = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_pkg = trimmed == "[workspace.package]";
            continue;
        }
        if in_pkg
            && let Some(rest) = trimmed.strip_prefix("version")
            && let Some(after_eq) = rest.trim_start().strip_prefix('=')
        {
            let v = after_eq.trim().trim_matches('"').trim();
            if is_valid_semver(v) {
                return Ok(v.to_string());
            }
            return Err(format!("invalid SemVer version in Cargo.toml: {v}"));
        }
    }
    Err(format!(
        "failed to parse [workspace.package].version from {}",
        cargo_path.display()
    ))
}

fn is_valid_semver(v: &str) -> bool {
    let main = v.split('-').next().unwrap_or("");
    let parts: Vec<&str> = main.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("mkdir {}: {e}", dst.display()))?;
    for entry in fs::read_dir(src).map_err(|e| format!("read_dir {}: {e}", src.display()))? {
        let entry = entry.map_err(|e| format!("dir entry error: {e}"))?;
        let s = entry.path();
        let d = dst.join(entry.file_name());
        if s.is_dir() {
            copy_dir_recursive(&s, &d)?;
        } else if s.is_file() {
            fs::copy(&s, &d)
                .map_err(|e| format!("copy {} -> {}: {e}", s.display(), d.display()))?;
        }
    }
    Ok(())
}

fn resolve_signtool(explicit: Option<&str>) -> Option<PathBuf> {
    if let Some(p) = explicit
        && !p.trim().is_empty()
    {
        let pb = PathBuf::from(p.trim());
        if pb.is_file() {
            return Some(pb);
        }
    }
    if let Ok(status) = Command::new("where").arg("signtool.exe").output()
        && status.status.success()
    {
        let out = String::from_utf8_lossy(&status.stdout);
        if let Some(first) = out.lines().map(str::trim).find(|l| !l.is_empty()) {
            let pb = PathBuf::from(first);
            if pb.is_file() {
                return Some(pb);
            }
        }
    }
    let kits_root = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    if kits_root.is_dir() {
        let mut found = Vec::new();
        if let Ok(entries) = fs::read_dir(kits_root) {
            for ent in entries.flatten() {
                let candidate = ent.path().join("x64").join("signtool.exe");
                if candidate.is_file() {
                    found.push(candidate);
                }
            }
        }
        found.sort();
        return found.pop();
    }
    None
}

fn maybe_sign(file_path: &Path, description: &str, args: &BuildArgs) -> Result<(), String> {
    let pfx = args
        .sign_cert_pfx
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            env::var("MHS_SIGN_PFX_PATH")
                .ok()
                .filter(|s| !s.trim().is_empty())
        });
    let pass = args
        .sign_cert_password
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            env::var("MHS_SIGN_PFX_PASSWORD")
                .ok()
                .filter(|s| !s.trim().is_empty())
        });
    let thumb = args
        .sign_cert_thumbprint
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            env::var("MHS_SIGN_THUMBPRINT")
                .ok()
                .filter(|s| !s.trim().is_empty())
        });

    if pfx.is_none() && thumb.is_none() {
        return Ok(());
    }
    let signtool = resolve_signtool(args.sign_tool_path.as_deref()).ok_or_else(|| {
        "Authenticode signing was requested, but signtool.exe was not found.".to_string()
    })?;

    let mut cmd = Command::new(&signtool);
    cmd.args([
        "sign",
        "/fd",
        "SHA256",
        "/tr",
        &args.timestamp_url,
        "/td",
        "SHA256",
        "/d",
        description,
        "/du",
        "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-",
    ]);
    if let Some(pfx_path) = pfx {
        cmd.args(["/f", &pfx_path]);
        if let Some(pw) = pass {
            cmd.args(["/p", &pw]);
        }
    } else if let Some(sha1) = thumb {
        cmd.args(["/sha1", &sha1]);
    }
    cmd.arg(file_path);

    let status = cmd
        .status()
        .map_err(|e| format!("failed spawning signtool: {e}"))?;
    if !status.success() {
        return Err(format!(
            "signtool sign failed for {} with status {status}",
            file_path.display()
        ));
    }

    let verify = Command::new(&signtool)
        .args(["verify", "/pa", "/v"])
        .arg(file_path)
        .output()
        .map_err(|e| format!("failed spawning signtool verify: {e}"))?;
    if !verify.status.success() {
        return Err(format!(
            "signtool verify failed for {}",
            file_path.display()
        ));
    }
    println!("SIGNED & VERIFIED: {}", file_path.display());
    Ok(())
}

fn encoded_sec11_rustflags(repo_root: &Path) -> String {
    let user_profile = env::var("USERPROFILE").unwrap_or_else(|_| r"C:\Users\runner".to_string());
    let cargo_home = env::var("CARGO_HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            PathBuf::from(&user_profile)
                .join(".cargo")
                .to_string_lossy()
                .into_owned()
        });
    let root_str = repo_root.to_string_lossy().into_owned();

    let flags = [
        "-C",
        "target-feature=+crt-static",
        "-C",
        "link-arg=/DYNAMICBASE",
        "-C",
        "link-arg=/NXCOMPAT",
        "-C",
        "link-arg=/HIGHENTROPYVA",
        "-C",
        "link-arg=/CETCOMPAT",
        "-C",
        "link-arg=/OPT:REF",
        "-C",
        "link-arg=/OPT:ICF",
        "-C",
        "link-arg=/ignore:4099",
        "--remap-path-prefix",
        r"C:\Users=users",
        "--remap-path-prefix",
        r"c:\users=users",
        "--remap-path-prefix",
        &format!("{user_profile}=user"),
        "--remap-path-prefix",
        &format!("{cargo_home}=cargo"),
        "--remap-path-prefix",
        &format!("{root_str}=mhs"),
    ];
    flags.join("\x1F")
}

fn run_cargo_build(repo_root: &Path, cargo_args: &[&str], rustflags: &str) -> Result<(), String> {
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let status = Command::new(cargo)
        .current_dir(repo_root)
        .env("CARGO_ENCODED_RUSTFLAGS", rustflags)
        .args(cargo_args)
        .status()
        .map_err(|e| format!("failed spawning cargo {:?}: {e}", cargo_args))?;
    if !status.success() {
        return Err(format!(
            "cargo {} failed with status {status}",
            cargo_args.join(" ")
        ));
    }
    Ok(())
}

pub fn run_build(repo_root: &Path, args: &BuildArgs) -> Result<(), String> {
    let version = parse_workspace_version(repo_root)?;
    let bin_dir = args
        .out_dir
        .clone()
        .unwrap_or_else(|| repo_root.join("bin"));
    let obj_dir = repo_root.join("obj");
    let assets_dir = repo_root.join("assets");

    fs::create_dir_all(&bin_dir).map_err(|e| format!("mkdir {}: {e}", bin_dir.display()))?;
    fs::create_dir_all(&obj_dir).map_err(|e| format!("mkdir {}: {e}", obj_dir.display()))?;

    for asset in ["mdm.ico", "mdm.png", "author_shihab.jpg"] {
        if !assets_dir.join(asset).is_file() {
            return Err(format!(
                "Required official icon or author portrait asset missing: {}",
                assets_dir.join(asset).display()
            ));
        }
    }

    let rustflags = encoded_sec11_rustflags(repo_root);
    run_cargo_build(
        repo_root,
        &["build", "--release", "--locked", "--bin", "mdm"],
        &rustflags,
    )?;
    run_cargo_build(
        repo_root,
        &[
            "build",
            "--profile",
            "release-small",
            "--locked",
            "--bin",
            "Uninstall",
            "--bin",
            "Setup",
        ],
        &rustflags,
    )?;

    let built_mdm = repo_root.join("target/release/mdm.exe");
    let built_uninst = repo_root.join("target/release-small/Uninstall.exe");
    let built_setup = repo_root.join("target/release-small/Setup.exe");
    for p in [&built_mdm, &built_uninst, &built_setup] {
        if !p.is_file() {
            return Err(format!("Expected built binary missing: {}", p.display()));
        }
    }

    let out_mdm = bin_dir.join("mdm.exe");
    fs::copy(&built_mdm, &out_mdm).map_err(|e| format!("copy mdm.exe: {e}"))?;
    let mdm_cs = stamp_pe_checksum(&out_mdm)?;
    maybe_sign(&out_mdm, &format!("MHS Download Manager {version}"), args)?;
    let mdm_hash = sha256_file_hex(&out_mdm)?;
    let mdm_size = fs::metadata(&out_mdm).map_err(|e| e.to_string())?.len();
    println!(
        "BUILD SUCCESS [APP]: {} ({mdm_size} bytes, CheckSum=0x{mdm_cs:08X}, SHA256={mdm_hash})",
        out_mdm.display()
    );

    let out_uninst = bin_dir.join("Uninstall.exe");
    let obj_uninst = obj_dir.join("Uninstall.exe");
    fs::copy(&built_uninst, &out_uninst).map_err(|e| format!("copy Uninstall.exe: {e}"))?;
    let uninst_cs = stamp_pe_checksum(&out_uninst)?;
    maybe_sign(
        &out_uninst,
        &format!("MHS Download Manager {version} Uninstaller"),
        args,
    )?;
    fs::copy(&out_uninst, &obj_uninst).map_err(|e| format!("copy obj Uninstall.exe: {e}"))?;
    let uninst_hash = sha256_file_hex(&out_uninst)?;
    let uninst_size = fs::metadata(&out_uninst).map_err(|e| e.to_string())?.len();
    println!(
        "BUILD SUCCESS [UNINSTALLER]: {} ({uninst_size} bytes, CheckSum=0x{uninst_cs:08X}, SHA256={uninst_hash})",
        out_uninst.display()
    );

    // Stage & zip installer payload
    let payload_stage = obj_dir.join("installer_stage");
    let payload_zip = obj_dir.join("shihab_installer_payload.zip");
    if payload_stage.exists() {
        let _ = fs::remove_dir_all(&payload_stage);
    }
    if payload_zip.exists() {
        let _ = fs::remove_file(&payload_zip);
    }
    fs::create_dir_all(&payload_stage).map_err(|e| e.to_string())?;
    fs::copy(&out_mdm, payload_stage.join("mdm.exe")).map_err(|e| e.to_string())?;
    fs::copy(&obj_uninst, payload_stage.join("Uninstall.exe")).map_err(|e| e.to_string())?;
    copy_dir_recursive(
        &repo_root.join("extension"),
        &payload_stage.join("extension"),
    )?;
    for doc in ["README.md", "LICENSE"] {
        let src = repo_root.join(doc);
        if src.is_file() {
            fs::copy(&src, payload_stage.join(doc)).map_err(|e| e.to_string())?;
        }
    }
    create_zip_from_dir(&payload_stage, &payload_zip)?;
    let _ = fs::remove_dir_all(&payload_stage);
    verify_zip_entries(&payload_zip, REQUIRED_PAYLOAD_ENTRIES)?;

    // Clean old portable/setup versioned artifacts in bin_dir
    if let Ok(entries) = fs::read_dir(&bin_dir) {
        for ent in entries.flatten() {
            let name = ent.file_name().to_string_lossy().into_owned();
            if (name.starts_with("MHS-Download-Manager-Portable-") && name.ends_with("-x64.zip"))
                || (name.starts_with("MHS-Download-Manager-Setup-") && name.ends_with("-x64.exe"))
            {
                let _ = fs::remove_file(ent.path());
            }
        }
    }

    // Build Portable ZIP
    let portable_stage = obj_dir.join("portable_stage");
    let portable_zip = bin_dir.join(format!("MHS-Download-Manager-Portable-{version}-x64.zip"));
    if portable_stage.exists() {
        let _ = fs::remove_dir_all(&portable_stage);
    }
    fs::create_dir_all(&portable_stage).map_err(|e| e.to_string())?;
    fs::copy(&out_mdm, portable_stage.join("mdm.exe")).map_err(|e| e.to_string())?;
    copy_dir_recursive(
        &repo_root.join("extension"),
        &portable_stage.join("extension"),
    )?;
    for doc in ["README.md", "LICENSE"] {
        let src = repo_root.join(doc);
        if src.is_file() {
            fs::copy(&src, portable_stage.join(doc)).map_err(|e| e.to_string())?;
        }
    }
    create_zip_from_dir(&portable_stage, &portable_zip)?;
    let _ = fs::remove_dir_all(&portable_stage);
    let portable_hash = sha256_file_hex(&portable_zip)?;
    let portable_size = fs::metadata(&portable_zip)
        .map_err(|e| e.to_string())?
        .len();
    println!(
        "BUILD SUCCESS [PORTABLE ZIP]: {} ({portable_size} bytes, SHA256={portable_hash})",
        portable_zip.display()
    );

    // Build Setup EXE with native RT_RCDATA payload
    let setup_out = bin_dir.join(format!("MHS-Download-Manager-Setup-{version}-x64.exe"));
    fs::copy(&built_setup, &setup_out).map_err(|e| format!("copy Setup.exe: {e}"))?;
    let payload_bytes = fs::read(&payload_zip).map_err(|e| format!("read payload zip: {e}"))?;
    embed_rcdata_resource(&setup_out, "MHS_INSTALL_PAYLOAD", &payload_bytes)?;
    let setup_cs = stamp_pe_checksum(&setup_out)?;
    maybe_sign(
        &setup_out,
        &format!("MHS Download Manager {version} Setup"),
        args,
    )?;
    let setup_hash = sha256_file_hex(&setup_out)?;
    let setup_size = fs::metadata(&setup_out).map_err(|e| e.to_string())?.len();
    println!(
        "BUILD SUCCESS [SETUP]: {} ({setup_size} bytes, CheckSum=0x{setup_cs:08X}, SHA256={setup_hash})",
        setup_out.display()
    );

    let sums_path = bin_dir.join("SHA256SUMS.txt");
    let sums_text = format!(
        "{setup_hash}  MHS-Download-Manager-Setup-{version}-x64.exe\n\
         {portable_hash}  MHS-Download-Manager-Portable-{version}-x64.zip\n\
         {mdm_hash}  mdm.exe\n\
         {uninst_hash}  Uninstall.exe\n"
    );
    fs::write(&sums_path, sums_text.as_bytes()).map_err(|e| format!("write SHA256SUMS: {e}"))?;
    println!("BUILD SUCCESS [SHA256SUMS]: {}", sums_path.display());
    Ok(())
}

pub fn run_package_extension(src_dir: &Path, dst_zip: &Path) -> Result<(), String> {
    if !src_dir.is_dir() {
        return Err(format!(
            "Extension source directory not found: {}",
            src_dir.display()
        ));
    }
    if dst_zip.exists() {
        let _ = fs::remove_file(dst_zip);
    }
    create_zip_from_dir(src_dir, dst_zip)?;
    let hash = sha256_file_hex(dst_zip)?;
    let size = fs::metadata(dst_zip).map_err(|e| e.to_string())?.len();
    println!(
        "PACKAGED EXTENSION ZIP: {} ({size} bytes, SHA256={hash})",
        dst_zip.display()
    );
    Ok(())
}
