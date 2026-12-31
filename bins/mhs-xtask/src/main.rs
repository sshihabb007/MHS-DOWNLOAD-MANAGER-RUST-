mod build_cmd;
mod pe_audit;
mod pe_tools;

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use build_cmd::{BuildArgs, parse_workspace_version, run_build, run_package_extension};
use pe_audit::run_audit;

fn resolve_repo_root() -> Result<PathBuf, String> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .map(PathBuf::from)
        .ok_or_else(|| "unable to resolve workspace root from CARGO_MANIFEST_DIR".to_string())
}

fn next_arg(args: &[String], idx: &mut usize, flag: &str) -> Result<String, String> {
    *idx += 1;
    args.get(*idx)
        .cloned()
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn run() -> Result<(), String> {
    let repo_root = resolve_repo_root()?;
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        return Err("usage: mhs-xtask <build | audit | package-extension> [options]".to_string());
    };

    match cmd {
        "build" => {
            let mut opts = BuildArgs {
                timestamp_url: "http://timestamp.digicert.com".to_string(),
                ..Default::default()
            };
            let mut i = 1usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--out-dir" => {
                        let v = next_arg(&args, &mut i, "--out-dir")?;
                        if !v.trim().is_empty() {
                            opts.out_dir = Some(PathBuf::from(v));
                        }
                    }
                    "--sign-cert-pfx" => {
                        opts.sign_cert_pfx = Some(next_arg(&args, &mut i, "--sign-cert-pfx")?);
                    }
                    "--sign-cert-password" => {
                        opts.sign_cert_password =
                            Some(next_arg(&args, &mut i, "--sign-cert-password")?);
                    }
                    "--sign-cert-thumbprint" => {
                        opts.sign_cert_thumbprint =
                            Some(next_arg(&args, &mut i, "--sign-cert-thumbprint")?);
                    }
                    "--timestamp-url" => {
                        let v = next_arg(&args, &mut i, "--timestamp-url")?;
                        if !v.trim().is_empty() {
                            opts.timestamp_url = v;
                        }
                    }
                    "--sign-tool" => {
                        opts.sign_tool_path = Some(next_arg(&args, &mut i, "--sign-tool")?);
                    }
                    other => return Err(format!("unknown build flag: {other}")),
                }
                i += 1;
            }
            run_build(&repo_root, &opts)
        }
        "audit" => {
            let mut bin_dir = repo_root.join("bin");
            let mut version = parse_workspace_version(&repo_root)?;
            let mut i = 1usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--bin-dir" => {
                        let v = next_arg(&args, &mut i, "--bin-dir")?;
                        if !v.trim().is_empty() {
                            bin_dir = PathBuf::from(v);
                        }
                    }
                    "--version" => {
                        let v = next_arg(&args, &mut i, "--version")?;
                        if !v.trim().is_empty() {
                            version = v;
                        }
                    }
                    other => return Err(format!("unknown audit flag: {other}")),
                }
                i += 1;
            }
            run_audit(&bin_dir, &version)
        }
        "package-extension" => {
            let mut src_dir = repo_root.join("extension");
            let mut out_zip: Option<PathBuf> = None;
            let mut i = 1usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--src" => src_dir = PathBuf::from(next_arg(&args, &mut i, "--src")?),
                    "--out" => out_zip = Some(PathBuf::from(next_arg(&args, &mut i, "--out")?)),
                    other => return Err(format!("unknown package-extension flag: {other}")),
                }
                i += 1;
            }
            let dst = out_zip.ok_or_else(|| "missing required --out <zip_path>".to_string())?;
            run_package_extension(&src_dir, &dst)
        }
        other => Err(format!(
            "unknown subcommand '{other}'; expected build, audit, or package-extension"
        )),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("mhs-xtask error: {err}");
            ExitCode::FAILURE
        }
    }
}
