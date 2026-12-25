use std::ffi::OsString;
use std::path::PathBuf;

/// All 34 CLI subcommands supported by `mdm.exe --cli` and direct `args[0]` dispatch,
/// matching `ShihabCliParsedArguments` and `ShihabMcpAndCliHost.RunCliCommand`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CliSubcommand {
    Status,
    List,
    Get,
    Add,
    Pause,
    Start,
    Resume,
    StartQueue,
    StopQueue,
    Remove,
    Delete,
    Pair,
    Api,
    CheckUpdate,
    CheckUpdates,
    Update,
    Versions,
    SwitchVersion,
    CleanUpdates,
    VideoInfo,
    PlaylistInfo,
    VideoGet,
    PlaylistGet,
    GalleryGet,
    TorrentInfo,
    TorrentGet,
    TorrentCreate,
    InstallYtdlp,
    InstallFfmpeg,
    InstallDeno,
    InstallGalleryDl,
    Help,
}

impl CliSubcommand {
    /// Parses any of the 34 exact CLI subcommand tokens (including `--help` and `-h`).
    pub fn from_token(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "status" => Some(Self::Status),
            "list" => Some(Self::List),
            "get" => Some(Self::Get),
            "add" => Some(Self::Add),
            "pause" => Some(Self::Pause),
            "start" => Some(Self::Start),
            "resume" => Some(Self::Resume),
            "start-queue" => Some(Self::StartQueue),
            "stop-queue" => Some(Self::StopQueue),
            "remove" => Some(Self::Remove),
            "delete" => Some(Self::Delete),
            "pair" => Some(Self::Pair),
            "api" => Some(Self::Api),
            "check-update" => Some(Self::CheckUpdate),
            "check-updates" => Some(Self::CheckUpdates),
            "update" => Some(Self::Update),
            "versions" => Some(Self::Versions),
            "switch-version" => Some(Self::SwitchVersion),
            "clean-updates" => Some(Self::CleanUpdates),
            "video-info" => Some(Self::VideoInfo),
            "playlist-info" => Some(Self::PlaylistInfo),
            "video-get" => Some(Self::VideoGet),
            "playlist-get" => Some(Self::PlaylistGet),
            "gallery-get" => Some(Self::GalleryGet),
            "torrent-info" => Some(Self::TorrentInfo),
            "torrent-get" => Some(Self::TorrentGet),
            "torrent-create" => Some(Self::TorrentCreate),
            "install-ytdlp" => Some(Self::InstallYtdlp),
            "install-ffmpeg" => Some(Self::InstallFfmpeg),
            "install-deno" => Some(Self::InstallDeno),
            "install-gallery-dl" => Some(Self::InstallGalleryDl),
            "help" | "--help" | "-h" => Some(Self::Help),
            _ => None,
        }
    }
}

/// Parsed CLI subcommand invocation with `--json`, `--cli`, and `--shihab-config-dir` stripped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliCommand {
    pub subcommand: CliSubcommand,
    pub raw_name: String,
    pub output_json: bool,
    pub args: Vec<String>,
}

impl CliCommand {
    /// Parses `CliCommand` from raw argument tokens (excluding executable path),
    /// matching `ShihabMcpAndCliHost.RunCliCommand`.
    pub fn from_raw_args(raw_args: &[String]) -> Self {
        let mut output_json = false;
        let mut cleaned = Vec::with_capacity(raw_args.len());
        let mut i = 0usize;
        while i < raw_args.len() {
            let tok = &raw_args[i];
            if tok.eq_ignore_ascii_case("--json") {
                output_json = true;
                i += 1;
                continue;
            }
            if tok.eq_ignore_ascii_case("--shihab-config-dir") {
                i += 2;
                continue;
            }
            if tok.eq_ignore_ascii_case("--cli") || tok.eq_ignore_ascii_case("--headless") {
                i += 1;
                continue;
            }
            cleaned.push(tok.clone());
            i += 1;
        }

        if cleaned.is_empty() {
            return Self {
                subcommand: CliSubcommand::Help,
                raw_name: String::new(),
                output_json,
                args: Vec::new(),
            };
        }

        let raw_name = cleaned[0].clone();
        let subcommand = CliSubcommand::from_token(&raw_name).unwrap_or(CliSubcommand::Help);
        let args = cleaned.into_iter().skip(1).collect();

        Self {
            subcommand,
            raw_name,
            output_json,
            args,
        }
    }
}

/// Startup execution mode matching `MehediProgramEntry.Main` priority order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchMode {
    CrashMonitor { parent_pid: u32, data_dir: PathBuf },
    NativeMessagingHost,
    McpStdio,
    ForgetSignIns,
    CliSubcommand(CliCommand),
    HeadlessDaemon,
    DesktopGui,
}

/// Unified legacy IDM and modern MHS command-line parser matching `ShihabCliParsedArguments`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCliArgs {
    pub launch_mode: LaunchMode,
    pub direct_url: String,
    pub local_save_path: String,
    pub local_file_name: String,
    pub silent_no_prompt: bool,
    pub exit_on_done: bool,
    pub add_to_queue_only: bool,
    pub start_main_queue: bool,
    pub custom_config_dir: Option<PathBuf>,
    pub run_as_native_host: bool,
    pub run_as_mcp_server: bool,
    pub run_as_headless_cli: bool,
    pub run_headless_daemon: bool,
    pub run_crash_watchdog: bool,
    pub crash_watchdog_pid: u32,
    pub crash_watchdog_dir: PathBuf,
    pub updated_from_version: Option<String>,
    pub forget_sign_ins: bool,
    pub raw_args: Vec<String>,
    pub start_minimized: bool,
    pub from_host_stealth: bool,
    pub auto_close_ms: u32,
    pub bench_first_paint: bool,
    pub has_actionable_command: bool,
}

impl Default for ParsedCliArgs {
    fn default() -> Self {
        Self {
            launch_mode: LaunchMode::DesktopGui,
            direct_url: String::new(),
            local_save_path: String::new(),
            local_file_name: String::new(),
            silent_no_prompt: false,
            exit_on_done: false,
            add_to_queue_only: false,
            start_main_queue: false,
            custom_config_dir: None,
            run_as_native_host: false,
            run_as_mcp_server: false,
            run_as_headless_cli: false,
            run_headless_daemon: false,
            run_crash_watchdog: false,
            crash_watchdog_pid: 0,
            crash_watchdog_dir: PathBuf::new(),
            updated_from_version: None,
            forget_sign_ins: false,
            raw_args: Vec::new(),
            start_minimized: false,
            from_host_stealth: false,
            auto_close_ms: 0,
            bench_first_paint: false,
            has_actionable_command: false,
        }
    }
}

impl ParsedCliArgs {
    /// Parses process arguments from `std::env::args_os().skip(1)` (excluding executable path).
    pub fn parse_from_env() -> Self {
        let args: Vec<String> = std::env::args_os()
            .skip(1)
            .map(os_string_to_string)
            .collect();
        Self::parse(args)
    }

    /// Parses an argument slice excluding the executable path (`args[0]` is first CLI token).
    pub fn parse<I, S>(args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let raw_args: Vec<String> = args.into_iter().map(Into::into).collect();
        let mut parsed = Self {
            raw_args: raw_args.clone(),
            ..Default::default()
        };

        if raw_args.is_empty() {
            return parsed;
        }

        if let Some(first) = raw_args.first()
            && CliSubcommand::from_token(first).is_some()
        {
            parsed.run_as_headless_cli = true;
        }

        let mut i = 0usize;
        while i < raw_args.len() {
            let tok = &raw_args[i];
            let trimmed = tok.trim();
            let lower = trimmed.to_ascii_lowercase();

            match lower.as_str() {
                "--mcp" | "mcp" => {
                    parsed.run_as_mcp_server = true;
                }
                "--headless" => {
                    parsed.run_headless_daemon = true;
                }
                "--crash-monitor" => {
                    parsed.run_crash_watchdog = true;
                    if i + 1 < raw_args.len() {
                        i += 1;
                        if let Ok(pid_val) = raw_args[i].trim().parse::<u32>() {
                            parsed.crash_watchdog_pid = pid_val;
                        }
                    }
                    if i + 1 < raw_args.len() {
                        i += 1;
                        parsed.crash_watchdog_dir = PathBuf::from(&raw_args[i]);
                    }
                }
                "--shihab-updated-from" => {
                    if i + 1 < raw_args.len() {
                        i += 1;
                        let val = raw_args[i].trim();
                        parsed.updated_from_version = if val.is_empty() {
                            None
                        } else {
                            Some(val.to_string())
                        };
                    }
                }
                "--forget-sign-ins" => {
                    parsed.forget_sign_ins = true;
                }
                "--cli" => {
                    parsed.run_as_headless_cli = true;
                }
                "/d" | "-d" => {
                    if i + 1 < raw_args.len() {
                        i += 1;
                        parsed.direct_url = raw_args[i].clone();
                        parsed.has_actionable_command = true;
                    }
                }
                "/p" | "-p" => {
                    if i + 1 < raw_args.len() {
                        i += 1;
                        parsed.local_save_path = raw_args[i].clone();
                    }
                }
                "/f" | "-f" => {
                    if i + 1 < raw_args.len() {
                        i += 1;
                        parsed.local_file_name = raw_args[i].clone();
                    }
                }
                "/n" | "-n" => {
                    parsed.silent_no_prompt = true;
                }
                "/q" | "-q" => {
                    parsed.exit_on_done = true;
                }
                "/a" | "-a" => {
                    parsed.add_to_queue_only = true;
                }
                "/s" | "-s" => {
                    parsed.start_main_queue = true;
                    parsed.has_actionable_command = true;
                }
                "--shihab-config-dir" => {
                    if i + 1 < raw_args.len() {
                        i += 1;
                        let dir_trimmed = raw_args[i].trim();
                        parsed.custom_config_dir = if dir_trimmed.is_empty() {
                            None
                        } else {
                            Some(PathBuf::from(&raw_args[i]))
                        };
                    }
                }
                "--shihab-native-messaging-host" | "idm@shihab.mehedi" => {
                    parsed.run_as_native_host = true;
                }
                "--shihab-minimized" => {
                    parsed.start_minimized = true;
                }
                "/fromhost" | "--from-host" => {
                    parsed.from_host_stealth = true;
                    parsed.start_minimized = true;
                }
                "--shihab-auto-close-ms" => {
                    if i + 1 < raw_args.len() {
                        i += 1;
                        if let Ok(ms) = raw_args[i].trim().parse::<i32>()
                            && ms > 0
                        {
                            parsed.auto_close_ms = ms as u32;
                        }
                    }
                }
                "--bench-first-paint" => {
                    parsed.bench_first_paint = true;
                }
                _ => {
                    if lower.starts_with("chrome-extension://") {
                        if i == 0 {
                            parsed.run_as_native_host = true;
                        }
                    } else if is_positional_download_target(trimmed) {
                        parsed.direct_url = trimmed.to_string();
                        parsed.has_actionable_command = true;
                    }
                }
            }

            i += 1;
        }

        parsed.launch_mode = if parsed.run_crash_watchdog {
            LaunchMode::CrashMonitor {
                parent_pid: parsed.crash_watchdog_pid,
                data_dir: parsed.crash_watchdog_dir.clone(),
            }
        } else if parsed.run_as_native_host {
            LaunchMode::NativeMessagingHost
        } else if parsed.run_as_mcp_server {
            LaunchMode::McpStdio
        } else if parsed.forget_sign_ins {
            LaunchMode::ForgetSignIns
        } else if parsed.run_as_headless_cli {
            LaunchMode::CliSubcommand(CliCommand::from_raw_args(&parsed.raw_args))
        } else if parsed.run_headless_daemon {
            LaunchMode::HeadlessDaemon
        } else {
            LaunchMode::DesktopGui
        };

        parsed
    }
}

fn is_positional_download_target(tok: &str) -> bool {
    let lower = tok.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("ftp://")
        || lower.starts_with("ftps://")
        || lower.starts_with("magnet:?")
        || lower.ends_with(".torrent")
}

fn os_string_to_string(s: OsString) -> String {
    s.to_string_lossy().into_owned()
}
