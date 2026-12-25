use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use bitflags::bitflags;
use chrono::Local;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

use crate::format::wildcard_matches;
use crate::secret::SecretString;
use crate::serde_compat::{
    deserialize_null_default, deserialize_null_default_true, deserialize_vec_skip_null_elements,
};

pub const DEFAULT_AUTO_CAPTURE_EXTENSIONS: &str = "3GP 7Z AAC ACE AIF APK ARJ ASF AVI BIN BZ2 EXE GZ GZIP IMG ISO LZH M4A M4V MKV MOV MP3 MP4 MPA MPE MPEG MPG MSI MSU OGG OGV PDF PLJ PPS PPT PPTX QT R0* R1* RA RAR RM RMVB SEA SIT SITX TAR TIF TIFF TORRENT WAV WEBM WMA WMV XZ Z ZIP";
pub const DEFAULT_EXCLUDED_SITES: &str = "*.update.microsoft.com download.windowsupdate.com *.download.windowsupdate.com siteseal.thawte.com ecom.cimetz.com *.voice2page.com localhost 127.0.0.1 *.local";
pub const DEFAULT_BROWSERS_CSV: &str = "Google Chrome,Chromium,Microsoft Edge,Brave Browser,Vivaldi,Opera,Helium Browser,Thorium Browser,Arc Browser,Mozilla Firefox,Zen Browser,LibreWolf,Floorp,Waterfox";
pub const DEFAULT_CONTEXT_MENU_CSV: &str =
    "Download with MHS,Download video with MHS,Download all links with MHS";
pub const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
pub const DEFAULT_CONNECTION_PROFILE: &str =
    "High speed: Direct connection (Ethernet/Cable) / Wi-Fi / Mobile 4G/5G";

fn default_true() -> bool {
    true
}
fn default_neg_one_i32() -> i32 {
    -1
}
fn default_neg_one_i64() -> i64 {
    -1
}
fn default_3_i32() -> i32 {
    3
}
fn default_4_i32() -> i32 {
    4
}
fn default_8_i32() -> i32 {
    8
}
fn default_10_i32() -> i32 {
    10
}
fn default_24_i32() -> i32 {
    24
}
fn default_30_i32() -> i32 {
    30
}
fn default_99_i32() -> i32 {
    99
}
fn default_100_i32() -> i32 {
    100
}
fn default_120_i32() -> i32 {
    120
}
fn default_300_i32() -> i32 {
    300
}
fn default_512_i32() -> i32 {
    512
}
fn default_1024_i32() -> i32 {
    1024
}
fn default_1080_i32() -> i32 {
    1080
}
fn default_8080_i32() -> i32 {
    8080
}
fn default_8463_i32() -> i32 {
    8463
}
fn default_9666_i32() -> i32 {
    9666
}
fn default_10240_i32() -> i32 {
    10240
}
fn default_45779_i32() -> i32 {
    45779
}

fn default_uuid_simple() -> String {
    Uuid::new_v4().simple().to_string()
}
fn default_local_timestamp() -> String {
    Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}
fn default_download_file_name() -> String {
    "download.bin".to_string()
}
fn default_general_category() -> String {
    "General".to_string()
}
fn default_paused_text() -> String {
    "Paused".to_string()
}
fn default_user_agent() -> String {
    DEFAULT_USER_AGENT.to_string()
}
fn default_browsers_csv() -> String {
    DEFAULT_BROWSERS_CSV.to_string()
}
fn default_prevent_key() -> String {
    "Alt".to_string()
}
fn default_force_key() -> String {
    "Ins".to_string()
}
fn default_context_menu_csv() -> String {
    DEFAULT_CONTEXT_MENU_CSV.to_string()
}
fn default_virus_scanner_args() -> String {
    "\"%1\"".to_string()
}
fn default_connection_profile() -> String {
    DEFAULT_CONNECTION_PROFILE.to_string()
}
fn default_auto_capture_extensions() -> String {
    DEFAULT_AUTO_CAPTURE_EXTENSIONS.to_string()
}
fn default_excluded_sites() -> String {
    DEFAULT_EXCLUDED_SITES.to_string()
}
fn default_proxy_mode() -> String {
    "None".to_string()
}
fn default_dns_mode() -> String {
    "System".to_string()
}
fn default_dns_provider() -> String {
    "Cloudflare".to_string()
}
fn default_custom_doh_url() -> String {
    "https://cloudflare-dns.com/dns-query".to_string()
}
fn default_plain_dns_server() -> String {
    "1.1.1.1".to_string()
}
fn default_extract_subfolder_mode() -> String {
    "Smart".to_string()
}
fn default_theme_name() -> String {
    "Obsidian Dark".to_string()
}
fn default_language_code() -> String {
    "en".to_string()
}
fn default_speed_unit() -> String {
    "MBps".to_string()
}
fn default_dial_up_connection_name() -> String {
    "Default System Connection".to_string()
}
fn default_update_repo_slug() -> String {
    "sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-".to_string()
}
fn default_queue_name() -> String {
    "Main Download Queue".to_string()
}
fn default_start_time() -> String {
    "01:00".to_string()
}
fn default_stop_time() -> String {
    "07:00".to_string()
}
fn default_active_days_csv() -> String {
    "Sun,Mon,Tue,Wed,Thu,Fri,Sat".to_string()
}
fn default_debrid_provider() -> String {
    "Real-Debrid".to_string()
}
fn default_debrid_account_status() -> String {
    "Not signed in".to_string()
}
fn default_rss_title() -> String {
    "RSS Feed".to_string()
}
fn default_rss_filter_pattern() -> String {
    "*".to_string()
}
fn default_remote_device_name() -> String {
    "Mobile Web Remote".to_string()
}

/// Download item lifecycle state matching C# `ShihabDownloadStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(i32)]
pub enum DownloadStatus {
    Queued = 0,
    Connecting = 1,
    Downloading = 2,
    #[default]
    Paused = 3,
    Rebuilding = 4,
    Completed = 5,
    Error = 6,
    WaitingRefresh = 7,
}

impl DownloadStatus {
    /// Converts a persisted integer status code into [`DownloadStatus`] (unknown -> `Paused`).
    pub fn from_code(code: i32) -> Self {
        match code {
            0 => Self::Queued,
            1 => Self::Connecting,
            2 => Self::Downloading,
            3 => Self::Paused,
            4 => Self::Rebuilding,
            5 => Self::Completed,
            6 => Self::Error,
            7 => Self::WaitingRefresh,
            _ => Self::Paused,
        }
    }

    /// Returns the numeric `v1.2.4` status code.
    pub fn code(self) -> i32 {
        self as i32
    }

    /// Normalizes transient in-flight statuses (`Connecting`, `Downloading`, `Rebuilding`)
    /// to `Paused(3)` on database load.
    pub fn normalize_after_load(self) -> Self {
        match self {
            Self::Connecting | Self::Downloading | Self::Rebuilding => Self::Paused,
            other => other,
        }
    }
}

impl Serialize for DownloadStatus {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_i32(self.code())
    }
}

impl<'de> Deserialize<'de> for DownloadStatus {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let code = i32::deserialize(deserializer)?;
        Ok(Self::from_code(code))
    }
}

bitflags! {
    /// Bitfield summary of boolean runtime/job capabilities on a [`DownloadItem`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct DownloadCapabilities: u32 {
        const RESUME_SUPPORTED  = 1 << 0;
        const HLS_STREAM        = 1 << 1;
        const IS_TORRENT        = 1 << 2;
        const YTDLP_JOB         = 1 << 3;
        const LIVE_STREAM       = 1 << 4;
        const GALLERY_JOB       = 1 << 5;
        const PRIVATE_INCOGNITO = 1 << 6;
        const AUTO_EXTRACT      = 1 << 7;
        const USE_ITEM_LIMIT    = 1 << 8;
    }
}

/// Persisted segment chunk matching C# `MehediSegmentChunk`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentChunk {
    #[serde(rename = "ShihabSegmentIndex", default)]
    pub segment_index: i32,
    #[serde(rename = "MehediStartByte", default)]
    pub start_byte: i64,
    #[serde(rename = "ShihabEndByte", default)]
    pub end_byte: i64,
    #[serde(rename = "MehediDownloadedBytes", default)]
    pub downloaded_bytes: i64,
    #[serde(
        rename = "ShihabSegmentState",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub segment_state: String,
    #[serde(
        rename = "MehediPartFilePath",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub part_file_path: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl SegmentChunk {
    /// Total inclusive byte span (`end_byte - start_byte + 1`), or `-1` when open-ended.
    pub fn total_span(&self) -> i64 {
        if self.end_byte < 0 {
            return -1;
        }
        self.end_byte
            .saturating_sub(self.start_byte)
            .saturating_add(1)
            .max(0)
    }

    /// Remaining bytes in this segment, or `-1` when open-ended.
    pub fn remaining_bytes(&self) -> i64 {
        if self.end_byte < 0 {
            return -1;
        }
        (self.total_span() - self.downloaded_bytes).max(0)
    }
}

/// Persisted download item matching all 69 `[DataMember]` fields of `ShihabDownloadItem`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DownloadItem {
    #[serde(
        rename = "ShihabId",
        default = "default_uuid_simple",
        deserialize_with = "deserialize_null_default"
    )]
    pub id: String,
    #[serde(
        rename = "MehediUrl",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub url: String,
    #[serde(
        rename = "ShihabFileName",
        default = "default_download_file_name",
        deserialize_with = "deserialize_null_default"
    )]
    pub file_name: String,
    #[serde(
        rename = "MehediSaveDirectory",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub save_directory: String,
    #[serde(
        rename = "ShihabCategoryName",
        default = "default_general_category",
        deserialize_with = "deserialize_null_default"
    )]
    pub category_name: String,
    #[serde(
        rename = "MehediQueueName",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub queue_name: String,
    #[serde(
        rename = "ShihabDescription",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub description: String,
    #[serde(
        rename = "MehediReferer",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub referer: String,
    #[serde(
        rename = "ShihabCookies",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub cookies: SecretString,
    #[serde(
        rename = "MehediUserAgent",
        default = "default_user_agent",
        deserialize_with = "deserialize_null_default"
    )]
    pub user_agent: String,
    #[serde(
        rename = "ShihabAuthUser",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub auth_user: String,
    #[serde(
        rename = "MehediAuthPassword",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub auth_password: SecretString,
    #[serde(rename = "ShihabTotalBytes", default = "default_neg_one_i64")]
    pub total_bytes: i64,
    #[serde(rename = "MehediDownloadedBytes", default)]
    pub downloaded_bytes: i64,
    #[serde(rename = "ShihabResumeSupported", default)]
    pub resume_supported: bool,
    #[serde(rename = "MehediStatusCode", default = "default_3_i32")]
    pub status_code: i32,
    #[serde(
        rename = "ShihabStatusText",
        default = "default_paused_text",
        deserialize_with = "deserialize_null_default"
    )]
    pub status_text: String,
    #[serde(
        rename = "MehediLastTryDate",
        default = "default_local_timestamp",
        deserialize_with = "deserialize_null_default"
    )]
    pub last_try_date: String,
    #[serde(
        rename = "ShihabDateAdded",
        default = "default_local_timestamp",
        deserialize_with = "deserialize_null_default"
    )]
    pub date_added: String,
    #[serde(rename = "MehediMaxConnections", default = "default_8_i32")]
    pub max_connections: i32,
    #[serde(rename = "ShihabUseItemSpeedLimit", default)]
    pub use_item_speed_limit: bool,
    #[serde(rename = "MehediItemSpeedLimitKb", default = "default_512_i32")]
    pub item_speed_limit_kb: i32,
    #[serde(rename = "ShihabOpenWhenComplete", default)]
    pub open_when_complete: bool,
    #[serde(rename = "MehediExitAppOnComplete", default)]
    pub exit_app_on_complete: bool,
    #[serde(rename = "ShihabShowCompleteDialog", default = "default_true")]
    pub show_complete_dialog: bool,
    #[serde(
        rename = "MehediSha256Hex",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub sha256_hex: String,
    #[serde(
        rename = "ShihabServerLastModified",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub server_last_modified: String,
    #[serde(rename = "MehediIsHlsStream", default)]
    pub is_hls_stream: bool,
    #[serde(rename = "ShihabRetryCount", default)]
    pub retry_count: i32,
    #[serde(
        rename = "MehediOriginHeader",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub origin_header: String,
    #[serde(rename = "MehediOmitCookies", default)]
    pub omit_cookies: bool,
    #[serde(
        rename = "MehediAudioCompanionUrl",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub audio_companion_url: String,
    #[serde(rename = "ShihabAudioCompanionBytes", default = "default_neg_one_i64")]
    pub audio_companion_bytes: i64,
    #[serde(rename = "ShihabSourceTabId", default = "default_neg_one_i32")]
    pub source_tab_id: i32,
    #[serde(
        rename = "ShihabQualityLabel",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub quality_label: String,
    #[serde(
        rename = "ShihabETag",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub etag: String,
    #[serde(
        rename = "ShihabETagHost",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub etag_host: String,
    #[serde(
        rename = "ShihabExpectedChecksum",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub expected_checksum: String,
    #[serde(
        rename = "ShihabComputedChecksum",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub computed_checksum: String,
    #[serde(
        rename = "ShihabChecksumStatus",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub checksum_status: String,
    #[serde(
        rename = "ShihabServerIp",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub server_ip: String,
    #[serde(
        rename = "ShihabServerCountryCode",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub server_country_code: String,
    #[serde(rename = "ShihabAutoExtract", default)]
    pub auto_extract: bool,
    #[serde(
        rename = "ShihabArchivePassword",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub archive_password: SecretString,
    #[serde(
        rename = "ShihabPostBody",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub post_body: SecretString,
    #[serde(rename = "ShihabIsTorrent", default)]
    pub is_torrent: bool,
    #[serde(
        rename = "ShihabTorrentMagnetOrPath",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub torrent_magnet_or_path: String,
    #[serde(rename = "ShihabTorrentSequential", default = "default_true")]
    pub torrent_sequential: bool,
    #[serde(rename = "ShihabTorrentKeepSeeding", default)]
    pub torrent_keep_seeding: bool,
    #[serde(rename = "ShihabTorrentCreateSubfolder", default = "default_true")]
    pub torrent_create_subfolder: bool,
    #[serde(rename = "ShihabTorrentTargetShareRatio", default)]
    pub torrent_target_share_ratio: f64,
    #[serde(rename = "ShihabTorrentMaxSeedMinutes", default)]
    pub torrent_max_seed_minutes: i32,
    #[serde(rename = "ShihabTorrentUploadedBytes", default)]
    pub torrent_uploaded_bytes: i64,
    #[serde(
        rename = "ShihabSelectedTorrentFiles",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub selected_torrent_files: Vec<i32>,
    #[serde(
        rename = "ShihabSubtitleLanguages",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_languages: String,
    #[serde(rename = "ShihabEmbedSubtitles", default)]
    pub embed_subtitles: bool,
    #[serde(rename = "ShihabEmbedChapters", default = "default_true")]
    pub embed_chapters: bool,
    #[serde(
        rename = "ShihabAudioExtractFormat",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub audio_extract_format: String,
    #[serde(rename = "ShihabIsYtDlpJob", default)]
    pub is_ytdlp_job: bool,
    #[serde(
        rename = "ShihabYtDlpFormatSelector",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub ytdlp_format_selector: String,
    #[serde(rename = "ShihabIsLiveStream", default)]
    pub is_live_stream: bool,
    #[serde(
        rename = "ShihabDeferredRenameTarget",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub deferred_rename_target: String,
    #[serde(rename = "ShihabIsGalleryJob", default)]
    pub is_gallery_job: bool,
    #[serde(rename = "ShihabGalleryMaxItems", default)]
    pub gallery_max_items: i32,
    #[serde(rename = "ShihabBypassDebrid", default)]
    pub bypass_debrid: bool,
    #[serde(rename = "ShihabUseDebridForTorrent", default)]
    pub use_debrid_for_torrent: bool,
    #[serde(rename = "ShihabIsPrivateIncognito", default)]
    pub is_private_incognito: bool,
    #[serde(
        rename = "ShihabPartFilePath",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub part_file_path: String,
    #[serde(
        rename = "MehediSegments",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub segments: Vec<SegmentChunk>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for DownloadItem {
    fn default() -> Self {
        let now = default_local_timestamp();
        Self {
            id: default_uuid_simple(),
            url: String::new(),
            file_name: default_download_file_name(),
            save_directory: String::new(),
            category_name: default_general_category(),
            queue_name: String::new(),
            description: String::new(),
            referer: String::new(),
            cookies: SecretString::default(),
            user_agent: default_user_agent(),
            auth_user: String::new(),
            auth_password: SecretString::default(),
            total_bytes: -1,
            downloaded_bytes: 0,
            resume_supported: false,
            status_code: DownloadStatus::Paused.code(),
            status_text: default_paused_text(),
            last_try_date: now.clone(),
            date_added: now,
            max_connections: 8,
            use_item_speed_limit: false,
            item_speed_limit_kb: 512,
            open_when_complete: false,
            exit_app_on_complete: false,
            show_complete_dialog: true,
            sha256_hex: String::new(),
            server_last_modified: String::new(),
            is_hls_stream: false,
            retry_count: 0,
            origin_header: String::new(),
            omit_cookies: false,
            audio_companion_url: String::new(),
            audio_companion_bytes: -1,
            source_tab_id: -1,
            quality_label: String::new(),
            etag: String::new(),
            etag_host: String::new(),
            expected_checksum: String::new(),
            computed_checksum: String::new(),
            checksum_status: String::new(),
            server_ip: String::new(),
            server_country_code: String::new(),
            auto_extract: false,
            archive_password: SecretString::default(),
            post_body: SecretString::default(),
            is_torrent: false,
            torrent_magnet_or_path: String::new(),
            torrent_sequential: true,
            torrent_keep_seeding: false,
            torrent_create_subfolder: true,
            torrent_target_share_ratio: 0.0,
            torrent_max_seed_minutes: 0,
            torrent_uploaded_bytes: 0,
            selected_torrent_files: Vec::new(),
            subtitle_languages: String::new(),
            embed_subtitles: false,
            embed_chapters: true,
            audio_extract_format: String::new(),
            is_ytdlp_job: false,
            ytdlp_format_selector: String::new(),
            is_live_stream: false,
            deferred_rename_target: String::new(),
            is_gallery_job: false,
            gallery_max_items: 0,
            bypass_debrid: false,
            use_debrid_for_torrent: false,
            is_private_incognito: false,
            part_file_path: String::new(),
            segments: Vec::new(),
            extra: BTreeMap::new(),
        }
    }
}

impl DownloadItem {
    /// Returns the typed [`DownloadStatus`] corresponding to `status_code`.
    pub fn status(&self) -> DownloadStatus {
        DownloadStatus::from_code(self.status_code)
    }

    /// Sets `status_code` and optionally updates `status_text` when `label` is non-empty.
    pub fn set_status(&mut self, status: DownloadStatus, label: &str) {
        self.status_code = status.code();
        if !label.is_empty() {
            self.status_text = label.to_string();
        }
    }

    /// Normalizes in-flight statuses (`Connecting`, `Downloading`, `Rebuilding`) to `Paused`
    /// after database deserialization.
    pub fn normalize_after_load(&mut self) {
        let cur = self.status();
        let normalized = cur.normalize_after_load();
        if normalized != cur {
            self.set_status(normalized, "Paused");
        }
    }

    /// Computes completion percentage clamped to `[0.0, 100.0]`, matching `GetMehediPercent`.
    pub fn percent(&self) -> f64 {
        if self.status() == DownloadStatus::Completed {
            return 100.0;
        }
        if self.total_bytes <= 0 {
            return 0.0;
        }
        ((self.downloaded_bytes as f64 * 100.0) / self.total_bytes as f64).clamp(0.0, 100.0)
    }

    /// Returns `true` when this download has a companion audio stream URL requiring post-muxing.
    pub fn has_companion_audio(&self) -> bool {
        !self.audio_companion_url.trim().is_empty()
    }

    /// Summarizes boolean job/protocol flags as a [`DownloadCapabilities`] bitset.
    pub fn capabilities(&self) -> DownloadCapabilities {
        let mut flags = DownloadCapabilities::empty();
        if self.resume_supported {
            flags |= DownloadCapabilities::RESUME_SUPPORTED;
        }
        if self.is_hls_stream {
            flags |= DownloadCapabilities::HLS_STREAM;
        }
        if self.is_torrent {
            flags |= DownloadCapabilities::IS_TORRENT;
        }
        if self.is_ytdlp_job {
            flags |= DownloadCapabilities::YTDLP_JOB;
        }
        if self.is_live_stream {
            flags |= DownloadCapabilities::LIVE_STREAM;
        }
        if self.is_gallery_job {
            flags |= DownloadCapabilities::GALLERY_JOB;
        }
        if self.is_private_incognito {
            flags |= DownloadCapabilities::PRIVATE_INCOGNITO;
        }
        if self.auto_extract {
            flags |= DownloadCapabilities::AUTO_EXTRACT;
        }
        if self.use_item_speed_limit {
            flags |= DownloadCapabilities::USE_ITEM_LIMIT;
        }
        flags
    }
}

/// Persisted root container of `mehedi_downloads.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DownloadDatabase {
    #[serde(
        rename = "ShihabItems",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub items: Vec<DownloadItem>,
}

/// Persisted download category rule matching `ShihabCategoryRule`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryRule {
    #[serde(
        rename = "ShihabName",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub name: String,
    #[serde(
        rename = "MehediExtensionsSpaceSeparated",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub extensions_space_separated: String,
    #[serde(
        rename = "ShihabDefaultFolder",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub default_folder: String,
    #[serde(rename = "MehediRememberLastSavePath", default = "default_true")]
    pub remember_last_save_path: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for CategoryRule {
    fn default() -> Self {
        Self {
            name: String::new(),
            extensions_space_separated: String::new(),
            default_folder: String::new(),
            remember_last_save_path: true,
            extra: BTreeMap::new(),
        }
    }
}

impl CategoryRule {
    /// Checks if `ext_without_dot` matches any token in `extensions_space_separated`.
    pub fn matches_extension(&self, ext_without_dot: &str) -> bool {
        let clean = ext_without_dot.trim().trim_start_matches('.');
        if clean.is_empty() || self.extensions_space_separated.trim().is_empty() {
            return false;
        }
        for raw_tok in self
            .extensions_space_separated
            .split([' ', ',', ';'])
            .filter(|s| !s.is_empty())
        {
            let rule_tok = raw_tok.trim().trim_start_matches('.');
            if rule_tok.is_empty() {
                continue;
            }
            if rule_tok.contains('*') || rule_tok.contains('?') {
                if wildcard_matches(clean, rule_tok) {
                    return true;
                }
            } else if rule_tok.eq_ignore_ascii_case(clean) {
                return true;
            }
        }
        false
    }
}

/// Persisted queue configuration matching `MehediQueueConfig`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueConfig {
    #[serde(
        rename = "ShihabQueueName",
        default = "default_queue_name",
        deserialize_with = "deserialize_null_default"
    )]
    pub queue_name: String,
    #[serde(rename = "MehediMaxConcurrentFiles", default = "default_4_i32")]
    pub max_concurrent_files: i32,
    #[serde(rename = "ShihabRetriesPerFile", default = "default_3_i32")]
    pub retries_per_file: i32,
    #[serde(rename = "MehediEnableScheduledStart", default)]
    pub enable_scheduled_start: bool,
    #[serde(
        rename = "ShihabStartTimeHhMm",
        default = "default_start_time",
        deserialize_with = "deserialize_null_default"
    )]
    pub start_time_hhmm: String,
    #[serde(rename = "MehediEnableScheduledStop", default)]
    pub enable_scheduled_stop: bool,
    #[serde(
        rename = "ShihabStopTimeHhMm",
        default = "default_stop_time",
        deserialize_with = "deserialize_null_default"
    )]
    pub stop_time_hhmm: String,
    #[serde(
        rename = "MehediActiveDaysCsv",
        default = "default_active_days_csv",
        deserialize_with = "deserialize_null_default"
    )]
    pub active_days_csv: String,
    #[serde(rename = "ShihabStartOnStartup", default)]
    pub start_on_startup: bool,
    #[serde(rename = "MehediExitAppWhenDone", default)]
    pub exit_app_when_done: bool,
    #[serde(rename = "ShihabQuotaMegabytes", default)]
    pub quota_megabytes: i32,
    #[serde(
        rename = "ShihabOnceAtDateYyyyMmDd",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub once_at_date_yyyy_mm_dd: String,
    #[serde(
        rename = "ShihabRunCommandWhenDone",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub run_command_when_done: String,
    #[serde(
        rename = "ShihabSystemPowerActionWhenDone",
        default = "default_proxy_mode",
        deserialize_with = "deserialize_null_default"
    )]
    pub system_power_action_when_done: String,
    #[serde(rename = "MehediEnablePeriodicSync", default)]
    pub enable_periodic_sync: bool,
    #[serde(rename = "ShihabPeriodicSyncMinutes", default = "default_120_i32")]
    pub periodic_sync_minutes: i32,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self {
            queue_name: default_queue_name(),
            max_concurrent_files: 4,
            retries_per_file: 3,
            enable_scheduled_start: false,
            start_time_hhmm: default_start_time(),
            enable_scheduled_stop: false,
            stop_time_hhmm: default_stop_time(),
            active_days_csv: default_active_days_csv(),
            start_on_startup: false,
            exit_app_when_done: false,
            quota_megabytes: 0,
            once_at_date_yyyy_mm_dd: String::new(),
            run_command_when_done: String::new(),
            system_power_action_when_done: default_proxy_mode(),
            enable_periodic_sync: false,
            periodic_sync_minutes: 120,
            extra: BTreeMap::new(),
        }
    }
}

/// Persisted site authentication entry matching `ShihabSiteLoginCredential`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteLoginCredential {
    #[serde(
        rename = "ShihabServerPattern",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub server_pattern: String,
    #[serde(
        rename = "MehediUserName",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub user_name: String,
    #[serde(
        rename = "ShihabPassword",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub password: SecretString,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Persisted per-host connection limit matching `ShihabHostConnectionLimit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostConnectionLimit {
    #[serde(
        rename = "ShihabHostPattern",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub host_pattern: String,
    #[serde(rename = "MehediMaxConnections", default = "default_4_i32")]
    pub max_connections: i32,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for HostConnectionLimit {
    fn default() -> Self {
        Self {
            host_pattern: String::new(),
            max_connections: 4,
            extra: BTreeMap::new(),
        }
    }
}

/// Persisted debrid provider account matching `ShihabDebridAccount`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebridAccount {
    #[serde(
        rename = "ShihabProvider",
        default = "default_debrid_provider",
        deserialize_with = "deserialize_null_default"
    )]
    pub provider: String,
    #[serde(rename = "MehediEnabled", default)]
    pub enabled: bool,
    #[serde(
        rename = "ShihabUsername",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub username: String,
    #[serde(
        rename = "MehediEncryptedApiToken",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub encrypted_api_token: SecretString,
    #[serde(
        rename = "ShihabAccountStatus",
        default = "default_debrid_account_status",
        deserialize_with = "deserialize_null_default"
    )]
    pub account_status: String,
    #[serde(
        rename = "MehediExpiresAt",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub expires_at: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for DebridAccount {
    fn default() -> Self {
        Self {
            provider: default_debrid_provider(),
            enabled: false,
            username: String::new(),
            encrypted_api_token: SecretString::default(),
            account_status: default_debrid_account_status(),
            expires_at: String::new(),
            extra: BTreeMap::new(),
        }
    }
}

/// Persisted RSS feed subscription matching `ShihabRssFeedConfig`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RssFeedConfig {
    #[serde(
        rename = "ShihabFeedId",
        default = "default_uuid_simple",
        deserialize_with = "deserialize_null_default"
    )]
    pub feed_id: String,
    #[serde(
        rename = "MehediTitle",
        default = "default_rss_title",
        deserialize_with = "deserialize_null_default"
    )]
    pub title: String,
    #[serde(
        rename = "ShihabFeedUrl",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub feed_url: String,
    #[serde(
        rename = "MehediFilterPattern",
        default = "default_rss_filter_pattern",
        deserialize_with = "deserialize_null_default"
    )]
    pub filter_pattern: String,
    #[serde(
        rename = "ShihabSaveDirectory",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub save_directory: String,
    #[serde(
        rename = "MehediCategoryName",
        default = "default_general_category",
        deserialize_with = "deserialize_null_default"
    )]
    pub category_name: String,
    #[serde(rename = "ShihabAutoDownload", default)]
    pub auto_download: bool,
    #[serde(rename = "MehediCheckIntervalMinutes", default = "default_30_i32")]
    pub check_interval_minutes: i32,
    #[serde(
        rename = "ShihabLastChecked",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub last_checked: String,
    #[serde(
        rename = "MehediSeenItemGuids",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub seen_item_guids: Vec<String>,
    #[serde(
        rename = "ShihabExcludePattern",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub exclude_pattern: String,
    #[serde(rename = "ShihabInitialBacklogSeeded", default)]
    pub initial_backlog_seeded: bool,
    #[serde(
        rename = "ShihabDownloadedEpisodeKeys",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub downloaded_episode_keys: Vec<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for RssFeedConfig {
    fn default() -> Self {
        Self {
            feed_id: default_uuid_simple(),
            title: default_rss_title(),
            feed_url: String::new(),
            filter_pattern: default_rss_filter_pattern(),
            save_directory: String::new(),
            category_name: default_general_category(),
            auto_download: false,
            check_interval_minutes: 30,
            last_checked: String::new(),
            seen_item_guids: Vec::new(),
            exclude_pattern: String::new(),
            initial_backlog_seeded: false,
            downloaded_episode_keys: Vec::new(),
            extra: BTreeMap::new(),
        }
    }
}

/// Persisted LAN remote paired device matching `ShihabPairedRemoteDevice`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedRemoteDevice {
    #[serde(
        rename = "ShihabDeviceId",
        default = "default_uuid_simple",
        deserialize_with = "deserialize_null_default"
    )]
    pub device_id: String,
    #[serde(
        rename = "MehediDeviceName",
        default = "default_remote_device_name",
        deserialize_with = "deserialize_null_default"
    )]
    pub device_name: String,
    #[serde(
        rename = "ShihabTokenHash",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub token_hash: String,
    #[serde(
        rename = "MehediPairedDate",
        default = "default_local_timestamp",
        deserialize_with = "deserialize_null_default"
    )]
    pub paired_date: String,
    #[serde(
        rename = "ShihabLastSeenIp",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub last_seen_ip: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for PairedRemoteDevice {
    fn default() -> Self {
        Self {
            device_id: default_uuid_simple(),
            device_name: default_remote_device_name(),
            token_hash: String::new(),
            paired_date: default_local_timestamp(),
            last_seen_ip: String::new(),
            extra: BTreeMap::new(),
        }
    }
}

impl fmt::Debug for PairedRemoteDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairedRemoteDevice")
            .field("device_id", &self.device_id)
            .field("device_name", &self.device_name)
            .field("token_hash", &"[REDACTED]")
            .field("paired_date", &self.paired_date)
            .field("last_seen_ip", &self.last_seen_ip)
            .field("extra", &self.extra)
            .finish()
    }
}

/// Persisted hourly quota ledger entry matching `ShihabQuotaBucketEntry`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaBucketEntry {
    #[serde(rename = "ShihabHourEpoch", default)]
    pub hour_epoch: i64,
    #[serde(rename = "MehediBytesDownloaded", default)]
    pub bytes_downloaded: i64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Complete `v1.2.4`-compatible `shihab_config.json` model (all 124 `[DataMember]` fields).
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(rename = "ShihabDarkMode", default = "default_true")]
    pub dark_mode: bool,
    #[serde(rename = "MehediShowCategoriesPanel", default = "default_true")]
    pub show_categories_panel: bool,
    #[serde(rename = "ShihabLaunchOnStartup", default)]
    pub launch_on_startup: bool,
    #[serde(rename = "ShihabMonitorClipboard", default)]
    pub monitor_clipboard: bool,
    #[serde(rename = "MehediBrowserIntegrationEnabled", default = "default_true")]
    pub browser_integration_enabled: bool,
    #[serde(
        rename = "MehediEnabledBrowsersCsv",
        default = "default_browsers_csv",
        deserialize_with = "deserialize_null_default"
    )]
    pub enabled_browsers_csv: String,
    #[serde(
        rename = "ShihabCustomBrowserPaths",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub custom_browser_paths: Vec<String>,
    #[serde(
        rename = "MehediPreventKeyName",
        default = "default_prevent_key",
        deserialize_with = "deserialize_null_default"
    )]
    pub prevent_key_name: String,
    #[serde(
        rename = "ShihabForceKeyName",
        default = "default_force_key",
        deserialize_with = "deserialize_null_default"
    )]
    pub force_key_name: String,
    #[serde(
        rename = "MehediContextMenuItemsCsv",
        default = "default_context_menu_csv",
        deserialize_with = "deserialize_null_default"
    )]
    pub context_menu_items_csv: String,
    #[serde(rename = "ShihabShowVideoFloatingPanel", default = "default_true")]
    pub show_video_floating_panel: bool,
    #[serde(rename = "ShihabPanelMiniMode", default)]
    pub panel_mini_mode: bool,
    #[serde(rename = "MehediPanelSkipAutoStart", default)]
    pub panel_skip_auto_start: bool,
    #[serde(rename = "MehediMinVideoSizeKb", default = "default_300_i32")]
    pub min_video_size_kb: i32,
    #[serde(rename = "ShihabShowStartDownloadDialog", default = "default_true")]
    pub show_start_download_dialog: bool,
    #[serde(rename = "MehediShowDownloadProgressDialog", default = "default_true")]
    pub show_download_progress_dialog: bool,
    #[serde(rename = "ShihabShowDownloadCompleteDialog", default = "default_true")]
    pub show_download_complete_dialog: bool,
    #[serde(rename = "MehediShowFloatingDropTarget", default)]
    pub show_floating_drop_target: bool,
    #[serde(rename = "MehediDuplicateFileMode", default)]
    pub duplicate_file_mode: i32,
    #[serde(rename = "ShihabEnableVirusCheck", default)]
    pub enable_virus_check: bool,
    #[serde(
        rename = "MehediVirusScannerExe",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub virus_scanner_exe: String,
    #[serde(
        rename = "ShihabVirusScannerArgs",
        default = "default_virus_scanner_args",
        deserialize_with = "deserialize_null_default"
    )]
    pub virus_scanner_args: String,
    #[serde(
        rename = "MehediConnectionProfile",
        default = "default_connection_profile",
        deserialize_with = "deserialize_null_default"
    )]
    pub connection_profile: String,
    #[serde(rename = "ShihabDefaultMaxConnections", default = "default_8_i32")]
    pub default_max_connections: i32,
    #[serde(rename = "ShihabAllowMoreThan32Connections", default)]
    pub allow_more_than_32_connections: bool,
    #[serde(rename = "ShihabShedSlowConnections", default = "default_true")]
    pub shed_slow_connections: bool,
    #[serde(rename = "ShihabVerifyResumeOverlap", default = "default_true")]
    pub verify_resume_overlap: bool,
    #[serde(rename = "ShihabEnableSparseFiles", default = "default_true")]
    pub enable_sparse_files: bool,
    #[serde(rename = "ShihabWriteZoneIdentifier", default = "default_true")]
    pub write_zone_identifier: bool,
    #[serde(rename = "ShihabPreventSystemSleep", default = "default_true")]
    pub prevent_system_sleep: bool,
    #[serde(rename = "ShihabFtpUsePassiveMode", default = "default_true")]
    pub ftp_use_passive_mode: bool,
    #[serde(rename = "ShihabFtpEnableTls", default)]
    pub ftp_enable_tls: bool,
    #[serde(rename = "ShihabAutoRetryIntervalSec", default = "default_10_i32")]
    pub auto_retry_interval_sec: i32,
    #[serde(rename = "MehediMaxRetryAttempts", default = "default_99_i32")]
    pub max_retry_attempts: i32,
    #[serde(rename = "MehediGlobalSpeedLimiterEnabled", default)]
    pub global_speed_limiter_enabled: bool,
    #[serde(rename = "ShihabGlobalSpeedLimitKb", default = "default_1024_i32")]
    pub global_speed_limit_kb: i32,
    #[serde(
        rename = "MehediAutoCaptureExtensions",
        default = "default_auto_capture_extensions",
        deserialize_with = "deserialize_null_default"
    )]
    pub auto_capture_extensions: String,
    #[serde(
        rename = "ShihabExcludedSitesSpaceSeparated",
        default = "default_excluded_sites",
        deserialize_with = "deserialize_null_default"
    )]
    pub excluded_sites_space_separated: String,
    #[serde(
        rename = "MehediExcludedAddressesSpaceSeparated",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub excluded_addresses_space_separated: String,
    #[serde(
        rename = "MehediTemporaryDirectory",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub temporary_directory: String,
    #[serde(
        rename = "ShihabDefaultUserAgent",
        default = "default_user_agent",
        deserialize_with = "deserialize_null_default"
    )]
    pub default_user_agent: String,
    #[serde(
        rename = "ShihabProxyMode",
        default = "default_proxy_mode",
        deserialize_with = "deserialize_null_default"
    )]
    pub proxy_mode: String,
    #[serde(
        rename = "ShihabPacScriptUrl",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub pac_script_url: String,
    #[serde(rename = "MehediUseHttpProxy", default)]
    pub use_http_proxy: bool,
    #[serde(
        rename = "ShihabProxyAddress",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub proxy_address: String,
    #[serde(rename = "MehediProxyPort", default = "default_8080_i32")]
    pub proxy_port: i32,
    #[serde(
        rename = "ShihabProxyUser",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub proxy_user: String,
    #[serde(
        rename = "MehediProxyPassword",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub proxy_password: SecretString,
    #[serde(rename = "ShihabUseSocksProxy", default)]
    pub use_socks_proxy: bool,
    #[serde(
        rename = "MehediSocksHost",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub socks_host: String,
    #[serde(rename = "ShihabSocksPort", default = "default_1080_i32")]
    pub socks_port: i32,
    #[serde(
        rename = "ShihabDnsMode",
        default = "default_dns_mode",
        deserialize_with = "deserialize_null_default"
    )]
    pub dns_mode: String,
    #[serde(
        rename = "ShihabDnsProvider",
        default = "default_dns_provider",
        deserialize_with = "deserialize_null_default"
    )]
    pub dns_provider: String,
    #[serde(
        rename = "ShihabCustomDohUrl",
        default = "default_custom_doh_url",
        deserialize_with = "deserialize_null_default"
    )]
    pub custom_doh_url: String,
    #[serde(rename = "ShihabDnsFallbackToSystem", default = "default_true")]
    pub dns_fallback_to_system: bool,
    #[serde(
        rename = "ShihabBoundNetworkAdapter",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub bound_network_adapter: String,
    #[serde(rename = "ShihabAutoResumeOnNetworkRestore", default = "default_true")]
    pub auto_resume_on_network_restore: bool,
    #[serde(rename = "ShihabAutoExtractArchives", default)]
    pub auto_extract_archives: bool,
    #[serde(
        rename = "ShihabExtractSubfolderMode",
        default = "default_extract_subfolder_mode",
        deserialize_with = "deserialize_null_default"
    )]
    pub extract_subfolder_mode: String,
    #[serde(rename = "ShihabDeleteArchiveAfterExtract", default)]
    pub delete_archive_after_extract: bool,
    #[serde(rename = "ShihabTorrentSequentialDefault", default = "default_true")]
    pub torrent_sequential_default: bool,
    #[serde(rename = "ShihabTorrentKeepSeedingDefault", default)]
    pub torrent_keep_seeding_default: bool,
    #[serde(
        rename = "ShihabTorrentBlocklistUrl",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub torrent_blocklist_url: String,
    #[serde(rename = "ShihabTorrentListenPort", default)]
    pub torrent_listen_port: i32,
    #[serde(rename = "ShihabTorrentEnableDht", default = "default_true")]
    pub torrent_enable_dht: bool,
    #[serde(rename = "ShihabTorrentEnablePex", default = "default_true")]
    pub torrent_enable_pex: bool,
    #[serde(rename = "ShihabTorrentEnableLsd", default = "default_true")]
    pub torrent_enable_lsd: bool,
    #[serde(rename = "ShihabTorrentDefaultShareRatio", default)]
    pub torrent_default_share_ratio: f64,
    #[serde(rename = "ShihabTorrentDefaultSeedMinutes", default)]
    pub torrent_default_seed_minutes: i32,
    #[serde(rename = "ShihabRemoteWebEnabled", default)]
    pub remote_web_enabled: bool,
    #[serde(rename = "ShihabRemoteWebPort", default = "default_8463_i32")]
    pub remote_web_port: i32,
    #[serde(
        rename = "ShihabRemotePairingCode",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub remote_pairing_code: String,
    #[serde(
        rename = "ShihabPairedRemoteDevices",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub paired_remote_devices: Vec<PairedRemoteDevice>,
    #[serde(rename = "ShihabAutomationApiEnabled", default = "default_true")]
    pub automation_api_enabled: bool,
    #[serde(rename = "ShihabQuotaEnabled", default)]
    pub quota_enabled: bool,
    #[serde(rename = "ShihabQuotaLimitMegabytes", default = "default_10240_i32")]
    pub quota_limit_megabytes: i32,
    #[serde(rename = "ShihabQuotaWindowHours", default = "default_24_i32")]
    pub quota_window_hours: i32,
    #[serde(
        rename = "ShihabQuotaHistory",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub quota_history: Vec<QuotaBucketEntry>,
    #[serde(
        rename = "ShihabThemeName",
        default = "default_theme_name",
        deserialize_with = "deserialize_null_default"
    )]
    pub theme_name: String,
    #[serde(rename = "ShihabUiScalePercent", default = "default_100_i32")]
    pub ui_scale_percent: i32,
    #[serde(
        rename = "ShihabLanguageCode",
        default = "default_language_code",
        deserialize_with = "deserialize_null_default"
    )]
    pub language_code: String,
    #[serde(
        rename = "ShihabDefaultSpeedUnit",
        default = "default_speed_unit",
        deserialize_with = "deserialize_null_default"
    )]
    pub default_speed_unit: String,
    #[serde(rename = "ShihabCaptureOpenedFiles", default)]
    pub capture_opened_files: bool,
    #[serde(rename = "ShihabCaptureMinSizeKb", default)]
    pub capture_min_size_kb: i32,
    #[serde(rename = "ShihabCrashMonitorEnabled", default = "default_true")]
    pub crash_monitor_enabled: bool,
    #[serde(
        rename = "MehediDialUpConnectionName",
        default = "default_dial_up_connection_name",
        deserialize_with = "deserialize_null_default"
    )]
    pub dial_up_connection_name: String,
    #[serde(rename = "ShihabRedialIfDisconnected", default)]
    pub redial_if_disconnected: bool,
    #[serde(rename = "MehediHangUpWhenDone", default)]
    pub hang_up_when_done: bool,
    #[serde(rename = "MehediPlaySoundComplete", default)]
    pub play_sound_complete: bool,
    #[serde(
        rename = "ShihabSoundCompleteWav",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub sound_complete_wav: String,
    #[serde(rename = "MehediPlaySoundError", default)]
    pub play_sound_error: bool,
    #[serde(
        rename = "ShihabSoundErrorWav",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub sound_error_wav: String,
    #[serde(rename = "ShihabSetServerFileTimestamp", default = "default_true")]
    pub set_server_file_timestamp: bool,
    #[serde(rename = "ShihabSetServerCreationDate", default)]
    pub set_server_creation_date: bool,
    #[serde(rename = "MehediLocalBridgePort", default = "default_45779_i32")]
    pub local_bridge_port: i32,
    #[serde(
        rename = "ShihabLocalBridgeToken",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub local_bridge_token: SecretString,
    #[serde(rename = "ShihabAutoCheckUpdates", default = "default_true")]
    pub auto_check_updates: bool,
    #[serde(rename = "ShihabUpdateIncludePrereleases", default)]
    pub update_include_prereleases: bool,
    #[serde(
        rename = "ShihabUpdateRepoSlug",
        default = "default_update_repo_slug",
        deserialize_with = "deserialize_null_default"
    )]
    pub update_repo_slug: String,
    #[serde(
        rename = "ShihabUpdateApiOverrideUrl",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub update_api_override_url: String,
    #[serde(
        rename = "ShihabSkippedUpdateVersion",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub skipped_update_version: String,
    #[serde(
        rename = "ShihabLastUpdateCheckUtc",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub last_update_check_utc: String,
    #[serde(rename = "ShihabCloseToTray", default = "default_true")]
    pub close_to_tray: bool,
    #[serde(rename = "ShihabMinimizeToTray", default)]
    pub minimize_to_tray: bool,
    #[serde(rename = "ShihabDropTargetX", default = "default_neg_one_i32")]
    pub drop_target_x: i32,
    #[serde(rename = "ShihabDropTargetY", default = "default_neg_one_i32")]
    pub drop_target_y: i32,
    #[serde(
        rename = "ShihabPlainDnsServer",
        default = "default_plain_dns_server",
        deserialize_with = "deserialize_null_default"
    )]
    pub plain_dns_server: String,
    #[serde(
        rename = "ShihabNextDnsConfigId",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub nextdns_config_id: String,
    #[serde(
        rename = "ShihabRemotePairingExpiresUtc",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub remote_pairing_expires_utc: String,
    #[serde(rename = "ShihabAutoDetectBrowserUserAgent", default = "default_true")]
    pub auto_detect_browser_user_agent: bool,
    #[serde(
        rename = "ShihabSavedArchivePasswords",
        default,
        deserialize_with = "deserialize_vec_skip_null_elements"
    )]
    pub saved_archive_passwords: Vec<SecretString>,
    #[serde(rename = "ShihabUseHatchZipInPlace", default)]
    pub use_hatch_zip_in_place: bool,
    #[serde(rename = "ShihabUseUserYtDlpConfig", default)]
    pub use_user_ytdlp_config: bool,
    #[serde(rename = "ShihabEnableClickNLoad", default)]
    pub enable_click_n_load: bool,
    #[serde(rename = "ShihabClickNLoadPort", default = "default_9666_i32")]
    pub click_n_load_port: i32,
    #[serde(rename = "ShihabKeepPrivateDownloads", default)]
    pub keep_private_downloads: bool,
    #[serde(
        rename = "ShihabAllowPrivateNetworkDownloads",
        default = "default_true",
        deserialize_with = "deserialize_null_default_true"
    )]
    pub allow_private_network_downloads: bool,
    #[serde(
        rename = "ShihabGlobalHotkeySpec",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub global_hotkey_spec: String,
    #[serde(
        rename = "ShihabCompleteDialogSnoozeUntilUtc",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub complete_dialog_snooze_until_utc: String,
    #[serde(
        rename = "ShihabCategories",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub categories: Vec<CategoryRule>,
    #[serde(
        rename = "MehediQueues",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub queues: Vec<QueueConfig>,
    #[serde(
        rename = "ShihabSiteLogins",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub site_logins: Vec<SiteLoginCredential>,
    #[serde(
        rename = "ShihabHostConnectionLimits",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub host_connection_limits: Vec<HostConnectionLimit>,
    #[serde(
        rename = "ShihabDebridAccounts",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub debrid_accounts: Vec<DebridAccount>,
    #[serde(
        rename = "ShihabRssFeeds",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub rss_feeds: Vec<RssFeedConfig>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            dark_mode: true,
            show_categories_panel: true,
            launch_on_startup: false,
            monitor_clipboard: false,
            browser_integration_enabled: true,
            enabled_browsers_csv: default_browsers_csv(),
            custom_browser_paths: Vec::new(),
            prevent_key_name: default_prevent_key(),
            force_key_name: default_force_key(),
            context_menu_items_csv: default_context_menu_csv(),
            show_video_floating_panel: true,
            panel_mini_mode: false,
            panel_skip_auto_start: false,
            min_video_size_kb: 300,
            show_start_download_dialog: true,
            show_download_progress_dialog: true,
            show_download_complete_dialog: true,
            show_floating_drop_target: false,
            duplicate_file_mode: 0,
            enable_virus_check: false,
            virus_scanner_exe: String::new(),
            virus_scanner_args: default_virus_scanner_args(),
            connection_profile: default_connection_profile(),
            default_max_connections: 8,
            allow_more_than_32_connections: false,
            shed_slow_connections: true,
            verify_resume_overlap: true,
            enable_sparse_files: true,
            write_zone_identifier: true,
            prevent_system_sleep: true,
            ftp_use_passive_mode: true,
            ftp_enable_tls: false,
            auto_retry_interval_sec: 10,
            max_retry_attempts: 99,
            global_speed_limiter_enabled: false,
            global_speed_limit_kb: 1024,
            auto_capture_extensions: default_auto_capture_extensions(),
            excluded_sites_space_separated: default_excluded_sites(),
            excluded_addresses_space_separated: String::new(),
            temporary_directory: String::new(),
            default_user_agent: default_user_agent(),
            proxy_mode: default_proxy_mode(),
            pac_script_url: String::new(),
            use_http_proxy: false,
            proxy_address: String::new(),
            proxy_port: 8080,
            proxy_user: String::new(),
            proxy_password: SecretString::default(),
            use_socks_proxy: false,
            socks_host: String::new(),
            socks_port: 1080,
            dns_mode: default_dns_mode(),
            dns_provider: default_dns_provider(),
            custom_doh_url: default_custom_doh_url(),
            dns_fallback_to_system: true,
            bound_network_adapter: String::new(),
            auto_resume_on_network_restore: true,
            auto_extract_archives: false,
            extract_subfolder_mode: default_extract_subfolder_mode(),
            delete_archive_after_extract: false,
            torrent_sequential_default: true,
            torrent_keep_seeding_default: false,
            torrent_blocklist_url: String::new(),
            torrent_listen_port: 0,
            torrent_enable_dht: true,
            torrent_enable_pex: true,
            torrent_enable_lsd: true,
            torrent_default_share_ratio: 0.0,
            torrent_default_seed_minutes: 0,
            remote_web_enabled: false,
            remote_web_port: 8463,
            remote_pairing_code: String::new(),
            paired_remote_devices: Vec::new(),
            automation_api_enabled: true,
            quota_enabled: false,
            quota_limit_megabytes: 10240,
            quota_window_hours: 24,
            quota_history: Vec::new(),
            theme_name: default_theme_name(),
            ui_scale_percent: 100,
            language_code: default_language_code(),
            default_speed_unit: default_speed_unit(),
            capture_opened_files: false,
            capture_min_size_kb: 0,
            crash_monitor_enabled: true,
            dial_up_connection_name: default_dial_up_connection_name(),
            redial_if_disconnected: false,
            hang_up_when_done: false,
            play_sound_complete: false,
            sound_complete_wav: String::new(),
            play_sound_error: false,
            sound_error_wav: String::new(),
            set_server_file_timestamp: true,
            set_server_creation_date: false,
            local_bridge_port: 45779,
            local_bridge_token: SecretString::default(),
            auto_check_updates: true,
            update_include_prereleases: false,
            update_repo_slug: default_update_repo_slug(),
            update_api_override_url: String::new(),
            skipped_update_version: String::new(),
            last_update_check_utc: String::new(),
            close_to_tray: true,
            minimize_to_tray: false,
            drop_target_x: -1,
            drop_target_y: -1,
            plain_dns_server: default_plain_dns_server(),
            nextdns_config_id: String::new(),
            remote_pairing_expires_utc: String::new(),
            auto_detect_browser_user_agent: true,
            saved_archive_passwords: Vec::new(),
            use_hatch_zip_in_place: false,
            use_user_ytdlp_config: false,
            enable_click_n_load: false,
            click_n_load_port: 9666,
            keep_private_downloads: false,
            allow_private_network_downloads: true,
            global_hotkey_spec: String::new(),
            complete_dialog_snooze_until_utc: String::new(),
            categories: Vec::new(),
            queues: Vec::new(),
            site_logins: Vec::new(),
            host_connection_limits: Vec::new(),
            debrid_accounts: Vec::new(),
            rss_feeds: Vec::new(),
            extra: BTreeMap::new(),
        }
    }
}

impl fmt::Debug for AppConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppConfig")
            .field("dark_mode", &self.dark_mode)
            .field("show_categories_panel", &self.show_categories_panel)
            .field("launch_on_startup", &self.launch_on_startup)
            .field("monitor_clipboard", &self.monitor_clipboard)
            .field(
                "browser_integration_enabled",
                &self.browser_integration_enabled,
            )
            .field("enabled_browsers_csv", &self.enabled_browsers_csv)
            .field("custom_browser_paths", &self.custom_browser_paths)
            .field("prevent_key_name", &self.prevent_key_name)
            .field("force_key_name", &self.force_key_name)
            .field("context_menu_items_csv", &self.context_menu_items_csv)
            .field("show_video_floating_panel", &self.show_video_floating_panel)
            .field("panel_mini_mode", &self.panel_mini_mode)
            .field("panel_skip_auto_start", &self.panel_skip_auto_start)
            .field("min_video_size_kb", &self.min_video_size_kb)
            .field(
                "show_start_download_dialog",
                &self.show_start_download_dialog,
            )
            .field(
                "show_download_progress_dialog",
                &self.show_download_progress_dialog,
            )
            .field(
                "show_download_complete_dialog",
                &self.show_download_complete_dialog,
            )
            .field("show_floating_drop_target", &self.show_floating_drop_target)
            .field("duplicate_file_mode", &self.duplicate_file_mode)
            .field("enable_virus_check", &self.enable_virus_check)
            .field("virus_scanner_exe", &self.virus_scanner_exe)
            .field("virus_scanner_args", &self.virus_scanner_args)
            .field("connection_profile", &self.connection_profile)
            .field("default_max_connections", &self.default_max_connections)
            .field(
                "allow_more_than_32_connections",
                &self.allow_more_than_32_connections,
            )
            .field("shed_slow_connections", &self.shed_slow_connections)
            .field("verify_resume_overlap", &self.verify_resume_overlap)
            .field("enable_sparse_files", &self.enable_sparse_files)
            .field("write_zone_identifier", &self.write_zone_identifier)
            .field("prevent_system_sleep", &self.prevent_system_sleep)
            .field("ftp_use_passive_mode", &self.ftp_use_passive_mode)
            .field("ftp_enable_tls", &self.ftp_enable_tls)
            .field("auto_retry_interval_sec", &self.auto_retry_interval_sec)
            .field("max_retry_attempts", &self.max_retry_attempts)
            .field(
                "global_speed_limiter_enabled",
                &self.global_speed_limiter_enabled,
            )
            .field("global_speed_limit_kb", &self.global_speed_limit_kb)
            .field("auto_capture_extensions", &self.auto_capture_extensions)
            .field(
                "excluded_sites_space_separated",
                &self.excluded_sites_space_separated,
            )
            .field(
                "excluded_addresses_space_separated",
                &self.excluded_addresses_space_separated,
            )
            .field("temporary_directory", &self.temporary_directory)
            .field("default_user_agent", &self.default_user_agent)
            .field("proxy_mode", &self.proxy_mode)
            .field("pac_script_url", &self.pac_script_url)
            .field("use_http_proxy", &self.use_http_proxy)
            .field("proxy_address", &self.proxy_address)
            .field("proxy_port", &self.proxy_port)
            .field("proxy_user", &self.proxy_user)
            .field("proxy_password", &self.proxy_password)
            .field("use_socks_proxy", &self.use_socks_proxy)
            .field("socks_host", &self.socks_host)
            .field("socks_port", &self.socks_port)
            .field("dns_mode", &self.dns_mode)
            .field("dns_provider", &self.dns_provider)
            .field("custom_doh_url", &self.custom_doh_url)
            .field("dns_fallback_to_system", &self.dns_fallback_to_system)
            .field("bound_network_adapter", &self.bound_network_adapter)
            .field(
                "auto_resume_on_network_restore",
                &self.auto_resume_on_network_restore,
            )
            .field("auto_extract_archives", &self.auto_extract_archives)
            .field("extract_subfolder_mode", &self.extract_subfolder_mode)
            .field(
                "delete_archive_after_extract",
                &self.delete_archive_after_extract,
            )
            .field(
                "torrent_sequential_default",
                &self.torrent_sequential_default,
            )
            .field(
                "torrent_keep_seeding_default",
                &self.torrent_keep_seeding_default,
            )
            .field("torrent_blocklist_url", &self.torrent_blocklist_url)
            .field("torrent_listen_port", &self.torrent_listen_port)
            .field("torrent_enable_dht", &self.torrent_enable_dht)
            .field("torrent_enable_pex", &self.torrent_enable_pex)
            .field("torrent_enable_lsd", &self.torrent_enable_lsd)
            .field(
                "torrent_default_share_ratio",
                &self.torrent_default_share_ratio,
            )
            .field(
                "torrent_default_seed_minutes",
                &self.torrent_default_seed_minutes,
            )
            .field("remote_web_enabled", &self.remote_web_enabled)
            .field("remote_web_port", &self.remote_web_port)
            .field("remote_pairing_code", &"[REDACTED]")
            .field("paired_remote_devices", &self.paired_remote_devices)
            .field("automation_api_enabled", &self.automation_api_enabled)
            .field("quota_enabled", &self.quota_enabled)
            .field("quota_limit_megabytes", &self.quota_limit_megabytes)
            .field("quota_window_hours", &self.quota_window_hours)
            .field("quota_history", &self.quota_history)
            .field("theme_name", &self.theme_name)
            .field("ui_scale_percent", &self.ui_scale_percent)
            .field("language_code", &self.language_code)
            .field("default_speed_unit", &self.default_speed_unit)
            .field("capture_opened_files", &self.capture_opened_files)
            .field("capture_min_size_kb", &self.capture_min_size_kb)
            .field("crash_monitor_enabled", &self.crash_monitor_enabled)
            .field("dial_up_connection_name", &self.dial_up_connection_name)
            .field("redial_if_disconnected", &self.redial_if_disconnected)
            .field("hang_up_when_done", &self.hang_up_when_done)
            .field("play_sound_complete", &self.play_sound_complete)
            .field("sound_complete_wav", &self.sound_complete_wav)
            .field("play_sound_error", &self.play_sound_error)
            .field("sound_error_wav", &self.sound_error_wav)
            .field("set_server_file_timestamp", &self.set_server_file_timestamp)
            .field("set_server_creation_date", &self.set_server_creation_date)
            .field("local_bridge_port", &self.local_bridge_port)
            .field("local_bridge_token", &self.local_bridge_token)
            .field("auto_check_updates", &self.auto_check_updates)
            .field(
                "update_include_prereleases",
                &self.update_include_prereleases,
            )
            .field("update_repo_slug", &self.update_repo_slug)
            .field("update_api_override_url", &self.update_api_override_url)
            .field("skipped_update_version", &self.skipped_update_version)
            .field("last_update_check_utc", &self.last_update_check_utc)
            .field("close_to_tray", &self.close_to_tray)
            .field("minimize_to_tray", &self.minimize_to_tray)
            .field("drop_target_x", &self.drop_target_x)
            .field("drop_target_y", &self.drop_target_y)
            .field("plain_dns_server", &self.plain_dns_server)
            .field("nextdns_config_id", &self.nextdns_config_id)
            .field(
                "remote_pairing_expires_utc",
                &self.remote_pairing_expires_utc,
            )
            .field(
                "auto_detect_browser_user_agent",
                &self.auto_detect_browser_user_agent,
            )
            .field("saved_archive_passwords", &self.saved_archive_passwords)
            .field("use_hatch_zip_in_place", &self.use_hatch_zip_in_place)
            .field("use_user_ytdlp_config", &self.use_user_ytdlp_config)
            .field("enable_click_n_load", &self.enable_click_n_load)
            .field("click_n_load_port", &self.click_n_load_port)
            .field("keep_private_downloads", &self.keep_private_downloads)
            .field(
                "allow_private_network_downloads",
                &self.allow_private_network_downloads,
            )
            .field("global_hotkey_spec", &self.global_hotkey_spec)
            .field(
                "complete_dialog_snooze_until_utc",
                &self.complete_dialog_snooze_until_utc,
            )
            .field("categories", &self.categories)
            .field("queues", &self.queues)
            .field("site_logins", &self.site_logins)
            .field("host_connection_limits", &self.host_connection_limits)
            .field("debrid_accounts", &self.debrid_accounts)
            .field("rss_feeds", &self.rss_feeds)
            .field("extra", &self.extra)
            .finish()
    }
}

impl AppConfig {
    /// Returns the global maximum allowed connections per item (`128` or `32`).
    pub fn max_allowed_connections_cap(&self) -> i32 {
        if self.allow_more_than_32_connections {
            128
        } else {
            32
        }
    }

    /// Resolves effective connection concurrency for `host`, honoring per-host limits.
    pub fn effective_max_connections_for_host(&self, host: &str, requested: i32) -> i32 {
        let cap = self.max_allowed_connections_cap();
        let mut effective = requested.clamp(1, cap);
        let clean_host = host.trim().to_ascii_lowercase();
        if !clean_host.is_empty() {
            for rule in &self.host_connection_limits {
                let pat = rule.host_pattern.trim();
                if !pat.is_empty()
                    && rule.max_connections > 0
                    && (wildcard_matches(&clean_host, pat) || clean_host.eq_ignore_ascii_case(pat))
                {
                    effective = effective.min(rule.max_connections);
                }
            }
        }
        effective.max(1)
    }

    /// Checks whether `ext_without_dot` matches `MehediAutoCaptureExtensions`.
    pub fn matches_auto_capture_extension(&self, ext_without_dot: &str) -> bool {
        let clean = ext_without_dot.trim().trim_start_matches('.');
        if clean.is_empty() || self.auto_capture_extensions.trim().is_empty() {
            return false;
        }
        for raw_tok in self
            .auto_capture_extensions
            .split([' ', ',', ';', '\r', '\n', '\t'])
            .filter(|s| !s.is_empty())
        {
            let pat = raw_tok.trim().trim_start_matches('.');
            if pat.is_empty() {
                continue;
            }
            if pat.contains('*') || pat.contains('?') {
                if wildcard_matches(clean, pat) {
                    return true;
                }
            } else if pat.eq_ignore_ascii_case(clean) {
                return true;
            }
        }
        false
    }

    /// Builds the 7 default `v1.2.4` category rules rooted under `downloads_root`.
    pub fn default_categories(downloads_root: &Path) -> Vec<CategoryRule> {
        let cat = |name: &str, exts: &str, sub: Option<&str>| -> CategoryRule {
            let folder: PathBuf = match sub {
                Some(s) => downloads_root.join(s),
                None => downloads_root.to_path_buf(),
            };
            CategoryRule {
                name: name.to_string(),
                extensions_space_separated: exts.to_string(),
                default_folder: folder.to_string_lossy().into_owned(),
                remember_last_save_path: true,
                extra: BTreeMap::new(),
            }
        };
        vec![
            cat("General", "", None),
            cat(
                "Compressed",
                "zip rar 7z gz bz2 xz tar tgz cab arj lzh ace z r0* r1*",
                Some("Compressed"),
            ),
            cat(
                "Documents",
                "pdf doc docx xls xlsx ppt pptx txt rtf csv epub mobi",
                Some("Documents"),
            ),
            cat(
                "Music",
                "mp3 wav flac aac ogg m4a wma aif opus",
                Some("Music"),
            ),
            cat(
                "Programs",
                "exe msi msu apk dmg iso img bin deb rpm bat ps1",
                Some("Programs"),
            ),
            cat(
                "Video",
                "mp4 mkv webm avi mov flv wmv mpg mpeg m4v 3gp ts m3u8 ogv qt rm rmvb asf",
                Some("Video"),
            ),
            cat("Torrents", "torrent magnet", Some("Torrents")),
        ]
    }

    /// Builds the 2 default `v1.2.4` queues (`Main Download Queue` and `Synchronization Queue`).
    pub fn default_queues() -> Vec<QueueConfig> {
        vec![
            QueueConfig {
                queue_name: "Main Download Queue".to_string(),
                max_concurrent_files: 4,
                ..Default::default()
            },
            QueueConfig {
                queue_name: "Synchronization Queue".to_string(),
                max_concurrent_files: 2,
                enable_periodic_sync: true,
                periodic_sync_minutes: 120,
                ..Default::default()
            },
        ]
    }

    /// Builds the 5 default `v1.2.4` Debrid provider entries.
    pub fn default_debrid_accounts() -> Vec<DebridAccount> {
        [
            "Real-Debrid",
            "AllDebrid",
            "Premiumize",
            "TorBox",
            "Mega-Debrid",
        ]
        .into_iter()
        .map(|provider| DebridAccount {
            provider: provider.to_string(),
            ..Default::default()
        })
        .collect()
    }
}

/// Wire contract for `GET /shihab/ping` matching `MehediBridgeStatusReply` (22 exact camelCase keys).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeStatusReply {
    #[serde(rename = "ok", default)]
    pub ok: bool,
    #[serde(rename = "app", default)]
    pub app: Option<String>,
    #[serde(rename = "version", default)]
    pub version: Option<String>,
    #[serde(rename = "integrationEnabled", default)]
    pub integration_enabled: bool,
    #[serde(rename = "showVideoPanel", default)]
    pub show_video_panel: bool,
    #[serde(rename = "panelMiniMode", default)]
    pub panel_mini_mode: bool,
    #[serde(rename = "panelSkipAutoStart", default)]
    pub panel_skip_auto_start: bool,
    #[serde(rename = "minVideoSizeKb", default)]
    pub min_video_size_kb: i32,
    #[serde(rename = "autoCaptureExtensions", default)]
    pub auto_capture_extensions: Option<String>,
    #[serde(rename = "excludedSites", default)]
    pub excluded_sites: Option<String>,
    #[serde(rename = "excludedAddresses", default)]
    pub excluded_addresses: Option<String>,
    #[serde(rename = "preventKey", default)]
    pub prevent_key: Option<String>,
    #[serde(rename = "forceKey", default)]
    pub force_key: Option<String>,
    #[serde(rename = "captureOpenedFiles", default)]
    pub capture_opened_files: bool,
    #[serde(rename = "captureMinSizeKb", default)]
    pub capture_min_size_kb: i32,
    #[serde(rename = "contextMenuItems", default)]
    pub context_menu_items: Option<String>,
    #[serde(rename = "activeDownloads", default)]
    pub active_downloads: i32,
    #[serde(rename = "pendingRelayCount", default)]
    pub pending_relay_count: i32,
    #[serde(rename = "updateAvailable", default)]
    pub update_available: bool,
    #[serde(rename = "latestVersion", default)]
    pub latest_version: Option<String>,
    #[serde(rename = "latestHtmlUrl", default)]
    pub latest_html_url: Option<String>,
    #[serde(rename = "message", default)]
    pub message: Option<String>,
}
