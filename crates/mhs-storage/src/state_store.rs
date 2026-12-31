use std::collections::BTreeMap;
use std::fmt;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::Utc;
use serde::Serialize;
use serde::ser::SerializeSeq;
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use mhs_core::error::{MhsError, MhsResult};
use mhs_core::format::normalize_speed_unit;
use mhs_core::models::{
    AppConfig, CategoryRule, DEFAULT_AUTO_CAPTURE_EXTENSIONS, DEFAULT_BROWSERS_CSV,
    DEFAULT_EXCLUDED_SITES, DebridAccount, DownloadDatabase, DownloadItem, QueueConfig,
};
use mhs_core::secret::SecretString;
use mhs_core::serde_compat::strip_utf8_bom;
use mhs_win32::acl::create_restricted_file;
use mhs_win32::fs_ops::{
    has_reparse_point_in_path, move_file_atomic, open_pinned_read_only_no_inherit,
    strip_verbatim_prefix,
};

use crate::vault::{
    SecretsVault, generate_random_eight_digit_code, generate_secure_random_hex_token,
    is_modern_sealed_prefix, is_win32_not_found, map_win32, temp_sibling_path,
};

const BRIDGE_TOKEN_FILE: &str = "bridge.token";
const CONFIG_FILE: &str = "shihab_config.json";
const DOWNLOADS_FILE: &str = "mehedi_downloads.json";

struct DownloadDatabaseRef<'a> {
    items: &'a [DownloadItem],
    keep_private: bool,
    vault: &'a SecretsVault,
}

impl Serialize for DownloadDatabaseRef<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_entry(
            "ShihabItems",
            &DownloadItemsSeq {
                items: self.items,
                keep_private: self.keep_private,
                vault: self.vault,
            },
        )?;
        map.end()
    }
}

struct DownloadItemsSeq<'a> {
    items: &'a [DownloadItem],
    keep_private: bool,
    vault: &'a SecretsVault,
}

impl Serialize for DownloadItemsSeq<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for item in self.items {
            if item.is_private_incognito {
                if !self.keep_private {
                    continue;
                }
                let mut copy = item.clone();
                copy.cookies.clear();
                copy.auth_password.clear();
                copy.auth_user.clear();
                copy.post_body.clear();
                self.vault
                    .seal_download_in_place(&mut copy)
                    .map_err(serde::ser::Error::custom)?;
                seq.serialize_element(&copy)?;
                continue;
            }

            if download_secrets_ready_for_direct_serialize(item) {
                seq.serialize_element(item)?;
            } else {
                let copy = self
                    .vault
                    .seal_download_clone(item)
                    .map_err(serde::ser::Error::custom)?;
                seq.serialize_element(&copy)?;
            }
        }
        seq.end()
    }
}

/// Thread-safe, atomic `v1.2.4`-compatible JSON persistence store for `%LOCALAPPDATA%\ShihabMehediIDM\`.
pub struct StateStore {
    base_dir: PathBuf,
    config_path: PathBuf,
    downloads_path: PathBuf,
    bridge_token_path: PathBuf,
    vault: SecretsVault,
    sync_lock: Mutex<()>,
    last_persisted_bridge_token: Mutex<Option<Zeroizing<String>>>,
}

impl fmt::Debug for StateStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StateStore")
            .field("base_dir", &self.base_dir)
            .field("config_path", &self.config_path)
            .field("downloads_path", &self.downloads_path)
            .field("bridge_token_path", &self.bridge_token_path)
            .field("vault", &self.vault)
            .field("last_persisted_bridge_token", &"[REDACTED]")
            .finish()
    }
}

impl StateStore {
    /// Opens or initializes the persistence store at `custom_dir` (or `%LOCALAPPDATA%\ShihabMehediIDM`).
    ///
    /// `vault.key` remains unconditionally pinned to `%LOCALAPPDATA%\ShihabMehediIDM\vault.key`.
    pub fn new(custom_dir: Option<&Path>) -> MhsResult<Self> {
        let vault = SecretsVault::new()?;
        Self::with_vault(custom_dir, vault)
    }

    /// Opens or initializes the persistence store with an explicit [`SecretsVault`] (for deterministic tests).
    pub fn with_vault(custom_dir: Option<&Path>, vault: SecretsVault) -> MhsResult<Self> {
        let base_dir = resolve_base_dir(custom_dir)?;
        ensure_safe_dir_all(&base_dir)?;

        let config_path = base_dir.join(CONFIG_FILE);
        let downloads_path = base_dir.join(DOWNLOADS_FILE);
        let bridge_token_path = base_dir.join(BRIDGE_TOKEN_FILE);

        Ok(Self {
            base_dir,
            config_path,
            downloads_path,
            bridge_token_path,
            vault,
            sync_lock: Mutex::new(()),
            last_persisted_bridge_token: Mutex::new(None),
        })
    }

    /// Base data directory (`--shihab-config-dir` or `%LOCALAPPDATA%\ShihabMehediIDM`).
    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    /// Full path to `shihab_config.json`.
    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// Full path to `mehedi_downloads.json`.
    pub fn downloads_path(&self) -> &Path {
        &self.downloads_path
    }

    /// Full path to `bridge.token`.
    pub fn bridge_token_path(&self) -> &Path {
        &self.bridge_token_path
    }

    /// Reference to the store's [`SecretsVault`].
    pub fn vault(&self) -> &SecretsVault {
        &self.vault
    }

    /// Loads `shihab_config.json`, stripping UTF-8 BOM, applying `[OnDeserializing]` defaults and
    /// `v1.2.4` backfills, backing up corrupt JSON while preserving any existing `bridge.token`.
    pub fn load_config(&self) -> MhsResult<AppConfig> {
        let _guard = self.sync_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.load_config_locked()
    }

    fn load_config_locked(&self) -> MhsResult<AppConfig> {
        if has_reparse_point_in_path(&self.config_path) {
            return Err(MhsError::PathUnsafe(format!(
                "refusing NTFS reparse point on config file: {}",
                self.config_path.display()
            )));
        }

        if let Some(raw_bytes) = read_pinned_file_optional(&self.config_path)? {
            let trimmed = strip_utf8_bom(&raw_bytes);
            if let Ok(mut cfg) = serde_json::from_slice::<AppConfig>(trimmed) {
                self.normalize_loaded_config(&mut cfg)?;
                return Ok(cfg);
            }
            backup_corrupt_file_restricted(&self.config_path, &raw_bytes)?;
        }

        let mut fresh = self.create_default_config();
        if let Some(existing_tok) = self.try_read_existing_bridge_token() {
            fresh
                .local_bridge_token
                .set_plain(existing_tok.as_str().to_string());
        } else {
            fresh
                .local_bridge_token
                .set_plain(generate_secure_random_hex_token(32));
        }
        let dwnl_dir = self.base_dir.join("DwnlData");
        ensure_safe_dir_all(&dwnl_dir)?;
        self.save_config_locked(&fresh)?;
        Ok(fresh)
    }

    fn create_default_config(&self) -> AppConfig {
        let downloads_root = user_downloads_root(&self.base_dir);
        AppConfig {
            temporary_directory: self
                .base_dir
                .join("DwnlData")
                .to_string_lossy()
                .into_owned(),
            remote_pairing_code: generate_random_eight_digit_code(),
            remote_pairing_expires_utc: (Utc::now() + chrono::Duration::minutes(10)).to_rfc3339(),
            categories: AppConfig::default_categories(&downloads_root),
            queues: AppConfig::default_queues(),
            debrid_accounts: AppConfig::default_debrid_accounts(),
            ..Default::default()
        }
    }

    fn normalize_loaded_config(&self, cfg: &mut AppConfig) -> MhsResult<()> {
        let downloads_root = user_downloads_root(&self.base_dir);

        if cfg.categories.is_empty() {
            cfg.categories = AppConfig::default_categories(&downloads_root);
        } else if !cfg
            .categories
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case("Torrents"))
        {
            cfg.categories.push(CategoryRule {
                name: "Torrents".to_string(),
                extensions_space_separated: "torrent magnet".to_string(),
                default_folder: downloads_root
                    .join("Torrents")
                    .to_string_lossy()
                    .into_owned(),
                remember_last_save_path: true,
                extra: BTreeMap::new(),
            });
        }

        if cfg.queues.is_empty() {
            cfg.queues = AppConfig::default_queues();
        } else {
            let mut has_main = false;
            let mut has_sync = false;
            for qc in &mut cfg.queues {
                if qc.periodic_sync_minutes <= 0 {
                    qc.periodic_sync_minutes = 120;
                }
                if qc.queue_name.eq_ignore_ascii_case("Main Download Queue") {
                    has_main = true;
                    if qc.max_concurrent_files <= 0 {
                        qc.max_concurrent_files = 4;
                    }
                } else if qc.queue_name.eq_ignore_ascii_case("Synchronization Queue") {
                    has_sync = true;
                    if qc.max_concurrent_files <= 0 {
                        qc.max_concurrent_files = 2;
                    }
                }
            }
            if !has_main {
                cfg.queues.insert(
                    0,
                    QueueConfig {
                        queue_name: "Main Download Queue".to_string(),
                        max_concurrent_files: 4,
                        ..Default::default()
                    },
                );
            }
            if !has_sync {
                let insert_pos = 1.min(cfg.queues.len());
                cfg.queues.insert(
                    insert_pos,
                    QueueConfig {
                        queue_name: "Synchronization Queue".to_string(),
                        max_concurrent_files: 2,
                        enable_periodic_sync: true,
                        periodic_sync_minutes: 120,
                        ..Default::default()
                    },
                );
            }
        }

        if cfg.debrid_accounts.is_empty() {
            cfg.debrid_accounts = AppConfig::default_debrid_accounts();
        } else {
            for provider in [
                "Real-Debrid",
                "AllDebrid",
                "Premiumize",
                "TorBox",
                "Mega-Debrid",
            ] {
                if !cfg
                    .debrid_accounts
                    .iter()
                    .any(|a| a.provider.eq_ignore_ascii_case(provider))
                {
                    cfg.debrid_accounts.push(DebridAccount {
                        provider: provider.to_string(),
                        ..Default::default()
                    });
                }
            }
        }

        if cfg.enabled_browsers_csv.trim().is_empty() {
            cfg.enabled_browsers_csv = DEFAULT_BROWSERS_CSV.to_string();
        }
        if cfg.prevent_key_name.trim().is_empty() {
            cfg.prevent_key_name = "Alt".to_string();
        }
        if cfg.force_key_name.trim().is_empty() {
            cfg.force_key_name = "Ins".to_string();
        }
        if cfg.auto_capture_extensions.trim().is_empty() {
            cfg.auto_capture_extensions = DEFAULT_AUTO_CAPTURE_EXTENSIONS.to_string();
        }
        if cfg.excluded_sites_space_separated.trim().is_empty() {
            cfg.excluded_sites_space_separated = DEFAULT_EXCLUDED_SITES.to_string();
        }
        if cfg.local_bridge_port <= 0 {
            cfg.local_bridge_port = 45779;
        }
        if cfg.remote_web_port <= 0 {
            cfg.remote_web_port = 8463;
        }
        if cfg.remote_pairing_code.trim().is_empty() || cfg.remote_pairing_code.trim() == "48291037"
        {
            cfg.remote_pairing_code = generate_random_eight_digit_code();
            cfg.remote_pairing_expires_utc =
                (Utc::now() + chrono::Duration::minutes(10)).to_rfc3339();
        }
        if cfg.theme_name.trim().is_empty() {
            cfg.theme_name = "Obsidian Dark".to_string();
        }
        if !(80..=200).contains(&cfg.ui_scale_percent) {
            cfg.ui_scale_percent = 100;
        }
        if cfg.language_code.trim().is_empty() {
            cfg.language_code = "en".to_string();
        }
        cfg.default_speed_unit = normalize_speed_unit(&cfg.default_speed_unit).to_string();
        if cfg.dns_mode.trim().is_empty() {
            cfg.dns_mode = "System".to_string();
        }
        if cfg.dns_provider.trim().is_empty() {
            cfg.dns_provider = "Cloudflare".to_string();
        }
        if cfg.extract_subfolder_mode.trim().is_empty() {
            cfg.extract_subfolder_mode = "Smart".to_string();
        }
        if cfg.default_max_connections <= 0 {
            cfg.default_max_connections = 8;
        }
        if cfg.temporary_directory.trim().is_empty() {
            let dwnl = self.base_dir.join("DwnlData");
            ensure_safe_dir_all(&dwnl)?;
            cfg.temporary_directory = dwnl.to_string_lossy().into_owned();
        }

        // Unseal persisted secrets using the store's vault, falling back to `bridge.token` if needed.
        self.vault.unseal_config_lenient(cfg);
        if cfg.local_bridge_token.expose().trim().is_empty()
            && let Some(existing_tok) = self.try_read_existing_bridge_token()
        {
            cfg.local_bridge_token
                .set_plain(existing_tok.as_str().to_string());
        }
        Ok(())
    }

    /// Atomically saves `shihab_config.json` with a restricted NTFS DACL, sealing any unsealed secrets
    /// and ensuring `bridge.token` stays synchronized on disk.
    pub fn save_config(&self, cfg: &AppConfig) -> MhsResult<()> {
        let _guard = self.sync_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.save_config_locked(cfg)
    }

    fn save_config_locked(&self, cfg: &AppConfig) -> MhsResult<()> {
        ensure_safe_dir_all(&self.base_dir)?;

        let mut to_save = cfg.clone();
        to_save.default_speed_unit = normalize_speed_unit(&to_save.default_speed_unit).to_string();

        let plain_bridge_token = self.resolve_bridge_token_for_save(&to_save);
        if !ct_eq_str(
            to_save.local_bridge_token.expose().trim(),
            plain_bridge_token.as_str(),
        ) {
            to_save
                .local_bridge_token
                .set_plain(plain_bridge_token.as_str().to_string());
        }

        self.vault.seal_config_in_place(&mut to_save)?;

        let should_persist_token = {
            let last = self
                .last_persisted_bridge_token
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !self.bridge_token_path.exists() {
                true
            } else if last
                .as_deref()
                .is_some_and(|cached| ct_eq_str(cached.as_str(), plain_bridge_token.as_str()))
            {
                false
            } else {
                let disk_tok = self.try_read_existing_bridge_token();
                !disk_tok
                    .as_deref()
                    .is_some_and(|on_disk| ct_eq_str(on_disk.as_str(), plain_bridge_token.as_str()))
            }
        };
        if should_persist_token {
            self.persist_bridge_token_atomically(plain_bridge_token.as_str())?;
        }

        atomic_write_json_restricted(&self.config_path, &to_save)
    }

    fn resolve_bridge_token_for_save(&self, cfg: &AppConfig) -> Zeroizing<String> {
        let exposed = cfg.local_bridge_token.expose().trim();
        if !exposed.is_empty() {
            return Zeroizing::new(exposed.to_string());
        }
        if let Some(raw) = cfg.local_bridge_token.raw_persisted()
            && let Ok(plain) = self.vault.unprotect(raw)
        {
            let trimmed = plain.expose().trim();
            if !trimmed.is_empty() {
                return Zeroizing::new(trimmed.to_string());
            }
        }
        if let Some(existing) = self.try_read_existing_bridge_token() {
            return existing;
        }
        Zeroizing::new(generate_secure_random_hex_token(32))
    }

    /// Loads `mehedi_downloads.json`, stripping BOM, unsealing secrets, and normalizing transient
    /// in-flight statuses (`Connecting(1)`, `Downloading(2)`, `Rebuilding(4)`) to `Paused(3)`.
    ///
    /// Corrupt JSON is backed up to `mehedi_downloads.json.corrupt.<yyyyMMddHHmmss>.bak` and returns
    /// an empty list.
    pub fn load_downloads(&self) -> MhsResult<Vec<DownloadItem>> {
        let _guard = self.sync_lock.lock().unwrap_or_else(|e| e.into_inner());
        if has_reparse_point_in_path(&self.downloads_path) {
            return Err(MhsError::PathUnsafe(format!(
                "refusing NTFS reparse point on downloads database: {}",
                self.downloads_path.display()
            )));
        }

        let Some(raw_bytes) = read_pinned_file_optional(&self.downloads_path)? else {
            return Ok(Vec::new());
        };

        let trimmed = strip_utf8_bom(&raw_bytes);
        if let Ok(mut db) = serde_json::from_slice::<DownloadDatabase>(trimmed) {
            for item in &mut db.items {
                self.vault.unseal_download_lenient(item);
                item.normalize_after_load();
            }
            return Ok(db.items);
        }

        backup_corrupt_file_restricted(&self.downloads_path, &raw_bytes)?;
        Ok(Vec::new())
    }

    /// Atomically saves `mehedi_downloads.json` using streaming `BufWriter` JSON + restricted NTFS DACL.
    ///
    /// Reuses cached `dpapi2:`/`aes3:` [`SecretString`] values without redundant DPAPI syscalls, omits
    /// private/incognito items when `!keep_private`, and strips `cookies`, `auth_password`, `auth_user`,
    /// and `post_body` on private items when `keep_private` is `true`.
    pub fn save_downloads(&self, items: &[DownloadItem], keep_private: bool) -> MhsResult<()> {
        let _guard = self.sync_lock.lock().unwrap_or_else(|e| e.into_inner());
        ensure_safe_dir_all(&self.base_dir)?;

        let db_ref = DownloadDatabaseRef {
            items,
            keep_private,
            vault: &self.vault,
        };
        atomic_write_json_restricted(&self.downloads_path, &db_ref)
    }

    /// Returns the in-memory cached `bridge.token` when already loaded or persisted (zero disk I/O).
    pub fn cached_bridge_token(&self) -> Option<String> {
        self.last_persisted_bridge_token
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|tok| tok.as_str().to_string())
    }

    /// Loads or creates the 64-char lowercase hex `bridge.token` (UTF-8 without BOM, restricted NTFS DACL).
    pub fn load_or_create_bridge_token(&self) -> MhsResult<String> {
        let _guard = self.sync_lock.lock().unwrap_or_else(|e| e.into_inner());

        if has_reparse_point_in_path(&self.bridge_token_path) {
            return Err(MhsError::PathUnsafe(format!(
                "refusing NTFS reparse point on bridge.token: {}",
                self.bridge_token_path.display()
            )));
        }

        if self.bridge_token_path.exists()
            && let Some(existing) = self.try_read_existing_bridge_token()
        {
            let mut last = self
                .last_persisted_bridge_token
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if last.is_none() {
                let _ = mhs_win32::acl::apply_restricted_file_acl(&self.bridge_token_path);
            }
            if last.as_ref().map(|z| z.as_str()) != Some(existing.as_str()) {
                *last = Some(existing.clone());
            }
            return Ok(existing.as_str().to_string());
        }

        ensure_safe_dir_all(&self.base_dir)?;
        let mut cfg = self.load_config_locked()?;
        let token = if !cfg.local_bridge_token.expose().trim().is_empty() {
            let tok = Zeroizing::new(cfg.local_bridge_token.expose().trim().to_string());
            self.persist_bridge_token_atomically(tok.as_str())?;
            tok
        } else {
            let tok = Zeroizing::new(generate_secure_random_hex_token(32));
            cfg.local_bridge_token.set_plain(tok.as_str().to_string());
            self.save_config_locked(&cfg)?;
            tok
        };
        Ok(token.as_str().to_string())
    }

    fn try_read_existing_bridge_token(&self) -> Option<Zeroizing<String>> {
        let mut file = open_pinned_read_only_no_inherit(&self.bridge_token_path).ok()?;
        let mut bytes = Zeroizing::new(Vec::new());
        file.read_to_end(&mut bytes).ok()?;
        let s = std::str::from_utf8(strip_utf8_bom(&bytes)).ok()?;
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(Zeroizing::new(trimmed.to_string()))
        }
    }

    fn persist_bridge_token_atomically(&self, token: &str) -> MhsResult<()> {
        if has_reparse_point_in_path(&self.bridge_token_path) {
            return Err(MhsError::PathUnsafe(format!(
                "refusing NTFS reparse point on bridge.token: {}",
                self.bridge_token_path.display()
            )));
        }
        let tmp_path = temp_sibling_path(&self.bridge_token_path);
        let write_res: MhsResult<()> = (|| {
            let mut file = create_restricted_file(&tmp_path).map_err(map_win32)?;
            file.write_all(token.as_bytes())?;
            file.sync_all()?;
            drop(file);
            move_file_atomic(&tmp_path, &self.bridge_token_path).map_err(map_win32)?;
            Ok(())
        })();
        if let Err(err) = write_res {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
        let mut last = self
            .last_persisted_bridge_token
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *last = Some(Zeroizing::new(token.to_string()));
        Ok(())
    }
}

fn ct_eq_str(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    ab.len() == bb.len() && bool::from(ab.ct_eq(bb))
}

fn read_pinned_file_optional(path: &Path) -> MhsResult<Option<Vec<u8>>> {
    let mut file = match open_pinned_read_only_no_inherit(path) {
        Ok(f) => f,
        Err(err) if is_win32_not_found(&err) => {
            return Ok(None);
        }
        Err(err) => return Err(map_win32(err)),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

fn resolve_base_dir(custom_dir: Option<&Path>) -> MhsResult<PathBuf> {
    if let Some(dir) = custom_dir
        && !dir.as_os_str().is_empty()
        && !dir.to_str().is_some_and(|s| s.trim().is_empty())
    {
        let clean = strip_verbatim_prefix(dir);
        let abs = std::path::absolute(&clean)?;
        return Ok(strip_verbatim_prefix(&abs));
    }
    let local_app_data = mhs_win32::acl::get_local_app_data_dir().map_err(map_win32)?;
    Ok(local_app_data.join("ShihabMehediIDM"))
}

fn user_downloads_root(fallback_base: &Path) -> PathBuf {
    if let Some(profile) = std::env::var_os("USERPROFILE")
        && !profile.is_empty()
    {
        return PathBuf::from(profile).join("Downloads");
    }
    fallback_base.join("Downloads")
}

fn ensure_safe_dir_all(dir: &Path) -> MhsResult<()> {
    if has_reparse_point_in_path(dir) {
        return Err(MhsError::PathUnsafe(format!(
            "refusing NTFS reparse point in directory path: {}",
            dir.display()
        )));
    }
    if !dir.is_dir() {
        std::fs::create_dir_all(dir)?;
    }
    Ok(())
}

fn backup_corrupt_file_restricted(path: &Path, raw_bytes: &[u8]) -> MhsResult<()> {
    if has_reparse_point_in_path(path) {
        return Err(MhsError::PathUnsafe(format!(
            "refusing NTFS reparse point on corrupt source file: {}",
            path.display()
        )));
    }
    let ts = Utc::now().format("%Y%m%d%H%M%S");
    let mut name = path
        .file_name()
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| std::ffi::OsString::from("corrupt"));
    name.push(format!(".corrupt.{ts}.bak"));
    let bak_path = path.with_file_name(name);
    if has_reparse_point_in_path(&bak_path) {
        return Err(MhsError::PathUnsafe(format!(
            "refusing NTFS reparse point on corrupt backup path: {}",
            bak_path.display()
        )));
    }
    let mut file = create_restricted_file(&bak_path).map_err(map_win32)?;
    file.write_all(raw_bytes)?;
    file.sync_all()?;
    Ok(())
}

fn secret_ready_for_direct_serialize(secret: &SecretString) -> bool {
    if secret.is_empty() {
        return true;
    }
    secret.sealed_cache().is_some_and(is_modern_sealed_prefix)
}

fn download_secrets_ready_for_direct_serialize(item: &DownloadItem) -> bool {
    secret_ready_for_direct_serialize(&item.cookies)
        && secret_ready_for_direct_serialize(&item.auth_password)
        && secret_ready_for_direct_serialize(&item.archive_password)
        && secret_ready_for_direct_serialize(&item.post_body)
}

fn atomic_write_json_restricted<T: Serialize + ?Sized>(dest: &Path, value: &T) -> MhsResult<()> {
    if has_reparse_point_in_path(dest) {
        return Err(MhsError::PathUnsafe(format!(
            "refusing NTFS reparse point on destination file: {}",
            dest.display()
        )));
    }
    let tmp_path = temp_sibling_path(dest);
    let write_res: MhsResult<()> = (|| {
        let file = create_restricted_file(&tmp_path).map_err(map_win32)?;
        let mut writer = BufWriter::with_capacity(256 * 1024, file);
        serde_json::to_writer(&mut writer, value)?;
        writer.flush()?;
        let file = writer
            .into_inner()
            .map_err(|e| MhsError::Io(e.into_error()))?;
        file.sync_all()?;
        drop(file);
        move_file_atomic(&tmp_path, dest).map_err(map_win32)?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}
