use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use aes::Aes256;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
use hmac::{Hmac, Mac};
use rand::Rng;
use rand::RngCore;
use rand::rngs::OsRng;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

use mhs_core::error::{MhsError, MhsResult};
use mhs_core::models::{AppConfig, DownloadItem};
use mhs_core::secret::{PlainSecret, SealedSecret, SecretString};
use mhs_win32::Win32Error;
use mhs_win32::acl::{
    create_restricted_file, get_local_app_data_dir, get_netbios_computer_name,
    get_windows_user_name,
};
use mhs_win32::dpapi::{dpapi_protect, dpapi_unprotect};
use mhs_win32::fs_ops::{
    has_reparse_point_in_path, move_file_atomic, open_pinned_read_only_no_inherit,
};

use crate::state_store::StateStore;

type HmacSha256 = Hmac<Sha256>;

/// Exact 41-byte DPAPI optional entropy and legacy IV seed (`b"MHS.DownloadManager.ShihabSecretsVault.v2"`).
pub const VAULT_ENTROPY: &[u8] = b"MHS.DownloadManager.ShihabSecretsVault.v2";

const DPAPI2_PREFIX: &str = "dpapi2:";
const AES3_PREFIX: &str = "aes3:";
const AES2_PREFIX: &str = "aes2:";
const LEGACY_DPAPI_PREFIX: &str = "dpapi:";
const VAULT_KEY_LEN: usize = 32;
const MIN_AES_ENVELOPE_LEN: usize = 32 + 16 + 16; // 32B HMAC + 16B IV + >=16B PKCS7 ciphertext

static VAULT_KEY_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn is_win32_not_found(err: &Win32Error) -> bool {
    match err {
        Win32Error::Io { source, .. } => source.kind() == ErrorKind::NotFound,
        // Win32 ERROR_FILE_NOT_FOUND (2) and ERROR_PATH_NOT_FOUND (3)
        Win32Error::Win32 { code, .. } => *code == 2 || *code == 3,
        _ => false,
    }
}

pub(crate) fn map_win32(err: Win32Error) -> MhsError {
    match err {
        Win32Error::Io { source, .. } => MhsError::Io(source),
        Win32Error::Win32 { code, .. } => {
            MhsError::Io(std::io::Error::from_raw_os_error(code as i32))
        }
        Win32Error::ReparsePointDetected(p) => MhsError::PathUnsafe(format!(
            "unsafe NTFS reparse point or junction detected: {p}"
        )),
        Win32Error::PathUnsafe(msg) => MhsError::PathUnsafe(msg),
        Win32Error::Dpapi(msg) => MhsError::VaultError(msg),
        other => MhsError::Io(std::io::Error::other(other.to_string())),
    }
}

fn map_win32_dpapi(err: Win32Error) -> MhsError {
    match err {
        Win32Error::ReparsePointDetected(p) => MhsError::PathUnsafe(p),
        Win32Error::PathUnsafe(msg) => MhsError::PathUnsafe(msg),
        other => MhsError::VaultError(other.to_string()),
    }
}

/// Generates `byte_count` cryptographically random bytes encoded as lowercase hex (default 32 bytes = 64 hex chars).
pub fn generate_secure_random_hex_token(byte_count: usize) -> String {
    let count = if byte_count == 0 { 32 } else { byte_count };
    let mut raw = Zeroizing::new(vec![0u8; count]);
    OsRng.fill_bytes(&mut raw);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(count * 2);
    for &b in raw.iter() {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// Generates an unbiased random 8-digit pairing code (`10000000`..=`99999999`).
pub fn generate_random_eight_digit_code() -> String {
    let code: u32 = OsRng.gen_range(10_000_000..=99_999_999);
    code.to_string()
}

/// `v1.2.4`-compatible secrets vault supporting `dpapi2:`, `aes3:`, legacy `aes2:`, and legacy `dpapi:`.
#[derive(Debug, Clone)]
pub struct SecretsVault {
    user: String,
    netbios_machine: String,
    local_app_data: String,
    vault_key_path: PathBuf,
    dpapi_enabled: bool,
}

impl SecretsVault {
    /// Initializes the production vault bound to the current Windows user, NetBIOS machine name,
    /// and pinned `%LOCALAPPDATA%\ShihabMehediIDM\vault.key` path.
    pub fn new() -> MhsResult<Self> {
        let user = get_windows_user_name().map_err(map_win32)?;
        let netbios_machine = get_netbios_computer_name().map_err(map_win32)?;
        let local_app_data_path = get_local_app_data_dir().map_err(map_win32)?;
        let vault_key_path = local_app_data_path
            .join("ShihabMehediIDM")
            .join("vault.key");
        let local_app_data = local_app_data_path.to_string_lossy().into_owned();
        Ok(Self {
            user,
            netbios_machine,
            local_app_data,
            vault_key_path,
            dpapi_enabled: true,
        })
    }

    /// Explicit test constructor overriding identity strings and `vault.key` path for deterministic vector verification.
    pub fn with_test_identity(
        user: impl Into<String>,
        netbios_machine: impl Into<String>,
        local_app_data: impl Into<PathBuf>,
        vault_key_path: impl Into<PathBuf>,
    ) -> Self {
        let lad: PathBuf = local_app_data.into();
        Self {
            user: user.into(),
            netbios_machine: netbios_machine.into(),
            local_app_data: lad.to_string_lossy().into_owned(),
            vault_key_path: vault_key_path.into(),
            dpapi_enabled: true,
        }
    }

    /// Disables Win32 DPAPI on this vault instance so `protect()` uses `aes3:` directly (testing helper).
    pub fn with_dpapi_disabled(mut self) -> Self {
        self.dpapi_enabled = false;
        self
    }

    /// Returns the pinned `vault.key` path used for `aes3:` protection/unprotection.
    pub fn vault_key_path(&self) -> &Path {
        &self.vault_key_path
    }

    /// Encrypts a non-empty [`PlainSecret`] via Win32 DPAPI (`dpapi2:`), falling back to `aes3:` if DPAPI fails.
    ///
    /// Never short-circuits on plaintext values starting with `"dpapi2:"` or `"aes3:"`.
    pub fn protect(&self, plain: &PlainSecret) -> MhsResult<SealedSecret> {
        if plain.is_empty() {
            return Ok(SealedSecret::new(String::new()));
        }
        if self.dpapi_enabled
            && let Ok(cipher) = dpapi_protect(plain.expose().as_bytes(), VAULT_ENTROPY)
        {
            return Ok(SealedSecret::new(format!(
                "{DPAPI2_PREFIX}{}",
                STANDARD.encode(&cipher)
            )));
        }
        self.protect_aes3(plain)
    }

    /// Encrypts a non-empty [`PlainSecret`] directly with `aes3:` (pinned `vault.key`, random 16B IV, HMAC-SHA256).
    pub fn protect_aes3(&self, plain: &PlainSecret) -> MhsResult<SealedSecret> {
        if plain.is_empty() {
            return Ok(SealedSecret::new(String::new()));
        }

        let master = self.load_or_create_vault_key(true)?;
        let keys = derive_v3_domain_keys(&master)?;

        let mut iv = Zeroizing::new([0u8; 16]);
        OsRng.fill_bytes(&mut *iv);

        let plain_bytes = plain.expose().as_bytes();
        let padded_cap = plain_bytes.len() + 16;
        let mut ct_buf = Zeroizing::new(vec![0u8; padded_cap]);
        ct_buf[..plain_bytes.len()].copy_from_slice(plain_bytes);

        let ct_len = cbc::Encryptor::<Aes256>::new_from_slices(&*keys.enc, &*iv)
            .map_err(|e| MhsError::VaultError(format!("aes3 encrypt init failed: {e}")))?
            .encrypt_padded_mut::<Pkcs7>(&mut ct_buf, plain_bytes.len())
            .map_err(|e| MhsError::VaultError(format!("aes3 padding failed: {e}")))?
            .len();

        let mut payload = Zeroizing::new(Vec::with_capacity(16 + ct_len));
        payload.extend_from_slice(&*iv);
        payload.extend_from_slice(&ct_buf[..ct_len]);

        let mut mac = HmacSha256::new_from_slice(&*keys.mac)
            .map_err(|e| MhsError::VaultError(format!("aes3 hmac init failed: {e}")))?;
        mac.update(&payload);
        let tag = mac.finalize().into_bytes();

        let mut envelope = Vec::with_capacity(32 + payload.len());
        envelope.extend_from_slice(&tag);
        envelope.extend_from_slice(&payload);

        Ok(SealedSecret::new(format!(
            "{AES3_PREFIX}{}",
            STANDARD.encode(&envelope)
        )))
    }

    /// Decrypts `dpapi2:`, `aes3:`, legacy `aes2:`, legacy `dpapi:`, or unprefixed plaintext fallback.
    ///
    /// Enforces `envelope.len() >= 64`, `ct.len() % 16 == 0`, and constant-time HMAC verification
    /// strictly before AES decryption for `aes3:` and `aes2:`.
    pub fn unprotect(&self, raw: &str) -> MhsResult<PlainSecret> {
        if raw.is_empty() {
            return Ok(PlainSecret::new(String::new()));
        }
        if let Some(b64) = raw.strip_prefix(DPAPI2_PREFIX) {
            let cipher = STANDARD
                .decode(b64)
                .map_err(|e| MhsError::VaultError(format!("invalid dpapi2 base64: {e}")))?;
            let plain_bytes = dpapi_unprotect(&cipher, VAULT_ENTROPY).map_err(map_win32_dpapi)?;
            let plain_str = std::str::from_utf8(plain_bytes.as_slice()).map_err(|e| {
                MhsError::VaultError(format!("dpapi2 plaintext invalid UTF-8: {e}"))
            })?;
            return Ok(PlainSecret::new(plain_str));
        }
        if let Some(b64) = raw.strip_prefix(AES3_PREFIX) {
            return self.unprotect_aes3(b64);
        }
        if let Some(b64) = raw.strip_prefix(AES2_PREFIX) {
            return self.unprotect_aes2(b64);
        }
        if let Some(b64) = raw.strip_prefix(LEGACY_DPAPI_PREFIX) {
            return self.unprotect_legacy_dpapi1(b64);
        }
        Ok(PlainSecret::new(raw))
    }

    fn unprotect_aes3(&self, b64: &str) -> MhsResult<PlainSecret> {
        let envelope = decode_aes_envelope(b64, "aes3")?;
        let master = self.load_or_create_vault_key(false)?;
        let keys = derive_v3_domain_keys(&master)?;
        verify_hmac_and_decrypt(&envelope, &keys.mac[..], &keys.enc[..], "aes3")
    }

    fn unprotect_aes2(&self, b64: &str) -> MhsResult<PlainSecret> {
        let envelope = decode_aes_envelope(b64, "aes2")?;
        let seed = Zeroizing::new(format!(
            "{}|{}|{}|MHS_VAULT_V3",
            self.user, self.netbios_machine, self.local_app_data
        ));
        let master = sha256_zeroizing(seed.as_bytes());
        let key: &[u8] = &master[..];
        verify_hmac_and_decrypt(&envelope, key, key, "aes2")
    }

    fn unprotect_legacy_dpapi1(&self, b64: &str) -> MhsResult<PlainSecret> {
        let cipher = STANDARD
            .decode(b64)
            .map_err(|e| MhsError::VaultError(format!("invalid dpapi base64: {e}")))?;
        if cipher.is_empty() || cipher.len() % 16 != 0 {
            return Err(MhsError::VaultError(
                "legacy dpapi ciphertext must be non-empty and 16-byte aligned".into(),
            ));
        }

        let seed = Zeroizing::new(format!(
            "{}|{}|{}|MHS_VAULT_KEY",
            self.user, self.netbios_machine, self.local_app_data
        ));
        let key = sha256_zeroizing(seed.as_bytes());
        let iv_full = sha256_zeroizing(VAULT_ENTROPY);
        let iv = &iv_full[..16];

        decrypt_aes256_cbc_pkcs7(&key[..], iv, &cipher, "dpapi")
    }

    fn load_or_create_vault_key(
        &self,
        create_if_missing: bool,
    ) -> MhsResult<Zeroizing<[u8; VAULT_KEY_LEN]>> {
        let _guard = VAULT_KEY_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if has_reparse_point_in_path(&self.vault_key_path) {
            return Err(MhsError::PathUnsafe(format!(
                "refusing NTFS reparse point in vault.key path: {}",
                self.vault_key_path.display()
            )));
        }

        match open_pinned_read_only_no_inherit(&self.vault_key_path) {
            Ok(file) => {
                let mut raw = Zeroizing::new(Vec::with_capacity(VAULT_KEY_LEN));
                file.take((VAULT_KEY_LEN as u64) + 1)
                    .read_to_end(&mut raw)?;
                if raw.len() != VAULT_KEY_LEN {
                    return Err(MhsError::VaultError(format!(
                        "invalid vault.key length: expected {VAULT_KEY_LEN} bytes, got {}",
                        raw.len()
                    )));
                }
                let mut key = Zeroizing::new([0u8; VAULT_KEY_LEN]);
                key.copy_from_slice(&raw);
                Ok(key)
            }
            Err(err) if is_win32_not_found(&err) => {
                if !create_if_missing {
                    return Err(MhsError::VaultError(format!(
                        "vault.key missing at {}",
                        self.vault_key_path.display()
                    )));
                }

                if let Some(parent) = self.vault_key_path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    if parent.exists() && has_reparse_point_in_path(parent) {
                        return Err(MhsError::PathUnsafe(format!(
                            "refusing NTFS reparse point in vault.key parent: {}",
                            parent.display()
                        )));
                    }
                    std::fs::create_dir_all(parent)?;
                }

                if has_reparse_point_in_path(&self.vault_key_path) {
                    return Err(MhsError::PathUnsafe(format!(
                        "refusing NTFS reparse point in vault.key path: {}",
                        self.vault_key_path.display()
                    )));
                }

                let mut fresh = Zeroizing::new([0u8; VAULT_KEY_LEN]);
                OsRng.fill_bytes(&mut *fresh);

                let tmp_path = temp_sibling_path(&self.vault_key_path);
                let write_res: MhsResult<()> = (|| {
                    let mut tmp_file = create_restricted_file(&tmp_path).map_err(map_win32)?;
                    tmp_file.write_all(&*fresh)?;
                    tmp_file.sync_all()?;
                    drop(tmp_file);
                    move_file_atomic(&tmp_path, &self.vault_key_path).map_err(map_win32)?;
                    Ok(())
                })();
                if let Err(err) = write_res {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(err);
                }

                Ok(fresh)
            }
            Err(err) => Err(map_win32(err)),
        }
    }

    pub(crate) fn seal_secret_in_place(&self, secret: &mut SecretString) -> MhsResult<()> {
        if secret.is_empty() {
            return Ok(());
        }
        if let Some(cached) = secret.sealed_cache() {
            if is_modern_sealed_prefix(cached) {
                return Ok(());
            }
            let plain = if !secret.expose().is_empty() {
                PlainSecret::new(secret.expose())
            } else {
                self.unprotect(cached)?
            };
            let sealed = self.protect(&plain)?;
            let plain_owned = take_plain_secret(plain);
            secret.set_unsealed_plain(plain_owned);
            secret.set_sealed_cache(sealed.into_inner());
            return Ok(());
        }

        let plain = PlainSecret::new(secret.expose());
        let sealed = self.protect(&plain)?;
        secret.set_sealed_cache(sealed.into_inner());
        Ok(())
    }

    pub(crate) fn unseal_secret_in_place(
        &self,
        secret: &mut SecretString,
        strict: bool,
    ) -> MhsResult<()> {
        let Some(raw) = secret.raw_persisted().map(|s| Zeroizing::new(s.to_owned())) else {
            return Ok(());
        };
        if raw.is_empty() {
            secret.clear();
            return Ok(());
        }

        match self.unprotect(&raw) {
            Ok(plain) => {
                let keep_cache = is_modern_sealed_prefix(&raw);
                let plain_owned = take_plain_secret(plain);
                if keep_cache {
                    secret.set_unsealed_plain(plain_owned);
                } else {
                    // Legacy `aes2:`/`dpapi:` or unprefixed plaintext: invalidate `sealed_cache`
                    // so the next save upgrades it to `dpapi2:` / `aes3:`.
                    secret.set_plain(plain_owned);
                }
                Ok(())
            }
            Err(err) => {
                if strict {
                    Err(err)
                } else {
                    secret.clear();
                    Ok(())
                }
            }
        }
    }

    /// Populates `sealed_cache` in place across all 5 `AppConfig` secret fields (skipping already-modern cached values).
    pub fn seal_config_in_place(&self, cfg: &mut AppConfig) -> MhsResult<()> {
        self.seal_secret_in_place(&mut cfg.proxy_password)?;
        self.seal_secret_in_place(&mut cfg.local_bridge_token)?;
        for pwd in &mut cfg.saved_archive_passwords {
            self.seal_secret_in_place(pwd)?;
        }
        for login in &mut cfg.site_logins {
            self.seal_secret_in_place(&mut login.password)?;
        }
        for acct in &mut cfg.debrid_accounts {
            self.seal_secret_in_place(&mut acct.encrypted_api_token)?;
        }
        Ok(())
    }

    /// Returns a cloned [`AppConfig`] with every non-empty secret field sealed for serialization.
    pub fn seal_config_clone(&self, cfg: &AppConfig) -> MhsResult<AppConfig> {
        let mut cloned = cfg.clone();
        self.seal_config_in_place(&mut cloned)?;
        Ok(cloned)
    }

    /// Unseals all 5 `AppConfig` secret fields strictly (failing closed on any vault error).
    pub fn unseal_config(&self, cfg: &mut AppConfig) -> MhsResult<()> {
        self.unseal_config_inner(cfg, true)
    }

    pub(crate) fn unseal_config_lenient(&self, cfg: &mut AppConfig) {
        let _ = self.unseal_config_inner(cfg, false);
    }

    fn unseal_config_inner(&self, cfg: &mut AppConfig, strict: bool) -> MhsResult<()> {
        self.unseal_secret_in_place(&mut cfg.proxy_password, strict)?;
        self.unseal_secret_in_place(&mut cfg.local_bridge_token, strict)?;
        for pwd in &mut cfg.saved_archive_passwords {
            self.unseal_secret_in_place(pwd, strict)?;
        }
        for login in &mut cfg.site_logins {
            self.unseal_secret_in_place(&mut login.password, strict)?;
        }
        for acct in &mut cfg.debrid_accounts {
            self.unseal_secret_in_place(&mut acct.encrypted_api_token, strict)?;
        }
        Ok(())
    }

    /// Populates `sealed_cache` in place across all 4 `DownloadItem` secret fields.
    pub fn seal_download_in_place(&self, item: &mut DownloadItem) -> MhsResult<()> {
        self.seal_secret_in_place(&mut item.cookies)?;
        self.seal_secret_in_place(&mut item.auth_password)?;
        self.seal_secret_in_place(&mut item.archive_password)?;
        self.seal_secret_in_place(&mut item.post_body)?;
        Ok(())
    }

    /// Returns a cloned [`DownloadItem`] with every non-empty secret field sealed for serialization.
    pub fn seal_download_clone(&self, item: &DownloadItem) -> MhsResult<DownloadItem> {
        let mut cloned = item.clone();
        self.seal_download_in_place(&mut cloned)?;
        Ok(cloned)
    }

    /// Unseals all 4 `DownloadItem` secret fields strictly (failing closed on any vault error).
    pub fn unseal_download(&self, item: &mut DownloadItem) -> MhsResult<()> {
        self.unseal_download_inner(item, true)
    }

    pub(crate) fn unseal_download_lenient(&self, item: &mut DownloadItem) {
        let _ = self.unseal_download_inner(item, false);
    }

    fn unseal_download_inner(&self, item: &mut DownloadItem, strict: bool) -> MhsResult<()> {
        self.unseal_secret_in_place(&mut item.cookies, strict)?;
        self.unseal_secret_in_place(&mut item.auth_password, strict)?;
        self.unseal_secret_in_place(&mut item.archive_password, strict)?;
        self.unseal_secret_in_place(&mut item.post_body, strict)?;
        Ok(())
    }

    /// Clears all persisted sign-ins, credentials, paired remote devices, saved archive passwords,
    /// and download item secrets, rotates the 64-hex `bridge.token`, and saves updated state atomically.
    pub fn forget_all_sign_ins(
        store: &StateStore,
        cfg: &mut AppConfig,
        items: &mut [DownloadItem],
    ) -> MhsResult<()> {
        cfg.proxy_user.clear();
        cfg.proxy_password.clear();
        cfg.site_logins.clear();
        for acct in &mut cfg.debrid_accounts {
            acct.enabled = false;
            acct.encrypted_api_token.clear();
            acct.account_status = "Not signed in".to_string();
        }
        cfg.paired_remote_devices.clear();
        cfg.remote_pairing_code.clear();
        cfg.remote_pairing_expires_utc.clear();
        cfg.saved_archive_passwords.clear();
        cfg.local_bridge_token
            .set_plain(generate_secure_random_hex_token(32));

        let mut downloads_changed = false;
        for item in items.iter_mut() {
            if !item.auth_user.is_empty()
                || !item.auth_password.is_empty()
                || !item.cookies.is_empty()
                || !item.archive_password.is_empty()
                || !item.post_body.is_empty()
            {
                item.auth_user.clear();
                item.auth_password.clear();
                item.cookies.clear();
                item.archive_password.clear();
                item.post_body.clear();
                downloads_changed = true;
            }
        }

        store.save_config(cfg)?;
        if downloads_changed || store.downloads_path().exists() {
            store.save_downloads(items, cfg.keep_private_downloads)?;
        }
        Ok(())
    }
}

pub(crate) fn is_modern_sealed_prefix(raw: &str) -> bool {
    raw.starts_with(DPAPI2_PREFIX) || raw.starts_with(AES3_PREFIX)
}

pub(crate) fn temp_sibling_path(dest: &Path) -> PathBuf {
    let mut rnd = [0u8; 8];
    OsRng.fill_bytes(&mut rnd);
    let mut name = dest
        .file_name()
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| std::ffi::OsString::from("mhs_state"));
    name.push(format!(".{:016x}.tmp", u64::from_le_bytes(rnd)));
    dest.with_file_name(name)
}

fn take_plain_secret(plain: PlainSecret) -> String {
    let mut inner = plain.into_inner();
    let out = std::mem::take(&mut *inner);
    inner.zeroize();
    out
}

struct V3DomainKeys {
    enc: Zeroizing<[u8; 32]>,
    mac: Zeroizing<[u8; 32]>,
}

fn derive_v3_domain_keys(master: &[u8; VAULT_KEY_LEN]) -> MhsResult<V3DomainKeys> {
    let mut enc_hmac = HmacSha256::new_from_slice(master)
        .map_err(|e| MhsError::VaultError(format!("aes3 enc kdf failed: {e}")))?;
    enc_hmac.update(b"enc");
    let mut enc_bytes = enc_hmac.finalize().into_bytes();

    let mut mac_hmac = HmacSha256::new_from_slice(master)
        .map_err(|e| MhsError::VaultError(format!("aes3 mac kdf failed: {e}")))?;
    mac_hmac.update(b"mac");
    let mut mac_bytes = mac_hmac.finalize().into_bytes();

    let mut enc = Zeroizing::new([0u8; 32]);
    let mut mac = Zeroizing::new([0u8; 32]);
    enc.copy_from_slice(&enc_bytes);
    mac.copy_from_slice(&mac_bytes);
    enc_bytes.as_mut_slice().zeroize();
    mac_bytes.as_mut_slice().zeroize();
    Ok(V3DomainKeys { enc, mac })
}

fn decode_aes_envelope(b64: &str, label: &str) -> MhsResult<Zeroizing<Vec<u8>>> {
    let raw = STANDARD
        .decode(b64)
        .map_err(|e| MhsError::VaultError(format!("invalid {label} base64: {e}")))?;
    let envelope = Zeroizing::new(raw);
    if envelope.len() < MIN_AES_ENVELOPE_LEN {
        return Err(MhsError::VaultError(format!(
            "{label} envelope shorter than {MIN_AES_ENVELOPE_LEN} bytes (got {})",
            envelope.len()
        )));
    }
    let ct_len = envelope.len() - 48;
    if ct_len % 16 != 0 {
        return Err(MhsError::VaultError(format!(
            "{label} ciphertext length ({ct_len}) is not 16-byte block aligned"
        )));
    }
    Ok(envelope)
}

fn sha256_zeroizing(data: &[u8]) -> Zeroizing<[u8; 32]> {
    let mut digest = Sha256::digest(data);
    let mut out = Zeroizing::new([0u8; 32]);
    out.copy_from_slice(&digest);
    digest.as_mut_slice().zeroize();
    out
}

fn verify_hmac_and_decrypt(
    envelope: &[u8],
    mac_key: &[u8],
    enc_key: &[u8],
    label: &str,
) -> MhsResult<PlainSecret> {
    let expected_mac = &envelope[..32];
    let payload = &envelope[32..];
    let iv = &payload[..16];
    let ct = &payload[16..];

    let mut hmac = HmacSha256::new_from_slice(mac_key)
        .map_err(|e| MhsError::VaultError(format!("{label} hmac init failed: {e}")))?;
    hmac.update(payload);
    let mut tag_ga = hmac.finalize().into_bytes();
    let mut actual_mac = Zeroizing::new([0u8; 32]);
    actual_mac.copy_from_slice(&tag_ga);
    tag_ga.as_mut_slice().zeroize();

    if !bool::from(expected_mac.ct_eq(&actual_mac[..])) {
        return Err(MhsError::VaultError(format!(
            "{label} HMAC verification failed"
        )));
    }

    decrypt_aes256_cbc_pkcs7(enc_key, iv, ct, label)
}

fn decrypt_aes256_cbc_pkcs7(
    key: &[u8],
    iv: &[u8],
    ct: &[u8],
    label: &str,
) -> MhsResult<PlainSecret> {
    let mut buf = Zeroizing::new(ct.to_vec());
    let plain_slice = cbc::Decryptor::<Aes256>::new_from_slices(key, iv)
        .map_err(|e| MhsError::VaultError(format!("{label} decrypt init failed: {e}")))?
        .decrypt_padded_mut::<Pkcs7>(&mut buf)
        .map_err(|e| MhsError::VaultError(format!("{label} PKCS7 unpad failed: {e}")))?;

    let plain_str = std::str::from_utf8(plain_slice)
        .map_err(|e| MhsError::VaultError(format!("{label} plaintext invalid UTF-8: {e}")))?;
    Ok(PlainSecret::new(plain_str))
}
