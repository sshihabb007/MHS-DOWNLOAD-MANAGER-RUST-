use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use mhs_core::error::{MhsError, MhsResult};
use mhs_core::format::wildcard_matches;
use mhs_core::path_safety::is_unc_or_device_path;
use mhs_core::ssrf::validate_external_uri;
use regex::Regex;
use url::Url;

use crate::dns::HickorySsrfResolver;
use crate::nic_watcher::NicBindingManager;

/// Maximum allowed PAC script size (`512 KiB`), matching `ShihabLocalNetworkRelay.MaxPacBytes`.
pub const MAX_PAC_BYTES: usize = 512 * 1024;
/// PAC script in-memory cache lifetime (`10 minutes`).
pub const PAC_CACHE_TTL: Duration = Duration::from_secs(600);

fn pac_rule_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| {
        Regex::new(r#"(?i)if\s*\(([^\{;]+)\)\s*\{?\s*return\s+["']([^"']+)["']"#)
            .expect("valid PAC rule regex")
    })
}

fn pac_all_ret_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| {
        Regex::new(r#"(?i)return\s+["']([^"']+)["']"#).expect("valid PAC return regex")
    })
}

fn pac_domain_is_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| {
        Regex::new(r#"(?i)dnsDomainIs\s*\(\s*host\s*,\s*["']([^"']+)["']\s*\)"#)
            .expect("valid PAC dnsDomainIs regex")
    })
}

fn pac_sh_exp_match_rx() -> &'static Regex {
    static RX: OnceLock<Regex> = OnceLock::new();
    RX.get_or_init(|| {
        Regex::new(r#"(?i)shExpMatch\s*\(\s*(host|url)\s*,\s*["']([^"']+)["']\s*\)"#)
            .expect("valid PAC shExpMatch regex")
    })
}

/// Parsed upstream route from a PAC `FindProxyForURL` directive token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PacRoute {
    Direct,
    HttpProxy { host: String, port: u16 },
    Socks5 { host: String, port: u16 },
}

/// Sanitizes a proxy host token (rejecting whitespace, control chars, `/`, `\`, `@`, `;`).
pub fn sanitize_host_token(raw: &str) -> Option<String> {
    let s = raw.trim().trim_start_matches('[').trim_end_matches(']');
    if s.is_empty() {
        return None;
    }
    if s.chars()
        .any(|ch| ch <= ' ' || ch == '\x7f' || matches!(ch, '/' | '\\' | '@' | ';'))
    {
        return None;
    }
    Some(s.to_string())
}

fn select_primary_pac_token(pac_return_val: &str) -> String {
    for part in pac_return_val.split(';') {
        let p = part.trim();
        if !p.is_empty() {
            return p.to_string();
        }
    }
    "DIRECT".to_string()
}

fn evaluate_pac_condition(cond: &str, lower_url: &str, lower_host: &str) -> bool {
    if cond.to_ascii_lowercase().contains("isplainhostname") {
        let plain = !lower_host.contains('.');
        return if cond.trim_start().starts_with('!') {
            !plain
        } else {
            plain
        };
    }

    if let Some(caps) = pac_domain_is_rx().captures(cond) {
        let dom = caps[1].to_ascii_lowercase();
        let trimmed_dom = dom.trim_start_matches('.');
        let suffix = if dom.starts_with('.') {
            dom.clone()
        } else {
            format!(".{dom}")
        };
        return lower_host == trimmed_dom || lower_host.ends_with(&suffix);
    }

    if let Some(caps) = pac_sh_exp_match_rx().captures(cond) {
        let subject = if caps[1].eq_ignore_ascii_case("url") {
            lower_url
        } else {
            lower_host
        };
        let pattern = caps[2].to_ascii_lowercase();
        return wildcard_matches(subject, &pattern);
    }

    false
}

/// Safe regex-only PAC evaluator matching `ShihabLocalNetworkRelay.EvaluatePacFindProxyForUrl` (zero JS eval).
pub fn evaluate_pac_find_proxy_for_url(pac_script: &str, url: &str, host: &str) -> String {
    if pac_script.trim().is_empty() {
        return "DIRECT".to_string();
    }
    let lower_host = host.to_ascii_lowercase();
    let lower_url = url.to_ascii_lowercase();

    for caps in pac_rule_rx().captures_iter(pac_script) {
        let cond = &caps[1];
        let ret_spec = select_primary_pac_token(&caps[2]);
        if evaluate_pac_condition(cond, &lower_url, &lower_host) {
            return ret_spec;
        }
    }

    if let Some(last_ret) = pac_all_ret_rx().captures_iter(pac_script).last() {
        return select_primary_pac_token(&last_ret[1]);
    }

    "DIRECT".to_string()
}

fn split_host_port(hp: &str, default_port: u16) -> Option<(String, u16)> {
    let trimmed = hp.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('[')
        && let Some(end_bracket) = trimmed.find(']')
    {
        let host = sanitize_host_token(&trimmed[1..end_bracket])?;
        let rest = trimmed[end_bracket + 1..].trim();
        let port = if let Some(port_str) = rest.strip_prefix(':') {
            port_str.parse::<u16>().ok().filter(|&p| p > 0)?
        } else {
            default_port
        };
        return Some((host, port));
    }

    if let Some((h, p_str)) = trimmed.rsplit_once(':') {
        let host = sanitize_host_token(h)?;
        let port = p_str.trim().parse::<u16>().ok().filter(|&p| p > 0)?;
        return Some((host, port));
    }

    let host = sanitize_host_token(trimmed)?;
    Some((host, default_port))
}

/// Parses a single PAC return token (`DIRECT`, `PROXY host:port`, `SOCKS5 host:port`, etc.) into [`PacRoute`].
pub fn parse_pac_route(token: &str) -> PacRoute {
    let trimmed = token.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("DIRECT") {
        return PacRoute::Direct;
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let kind = parts.next().unwrap_or("");
    let rest = parts.next().unwrap_or("").trim();

    if kind.eq_ignore_ascii_case("SOCKS")
        || kind.eq_ignore_ascii_case("SOCKS5")
        || kind.eq_ignore_ascii_case("SOCKS4")
    {
        if let Some((host, port)) = split_host_port(rest, 1080) {
            return PacRoute::Socks5 { host, port };
        }
    } else if (kind.eq_ignore_ascii_case("PROXY") || kind.eq_ignore_ascii_case("HTTPS"))
        && let Some((host, port)) = split_host_port(rest, 8080)
    {
        return PacRoute::HttpProxy { host, port };
    }

    PacRoute::Direct
}

#[derive(Debug, Clone)]
struct CachedPac {
    source_key: String,
    script: String,
    fetched_at: Instant,
}

/// Cached safe PAC loader and evaluator (512 KiB cap, 10-minute TTL, UNC/reparse rejection).
#[derive(Debug, Default)]
pub struct PacEvaluator {
    cache: Mutex<Option<CachedPac>>,
}

impl PacEvaluator {
    /// Creates an empty [`PacEvaluator`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears the cached PAC script (e.g., on NIC change).
    pub fn clear_cache(&self) {
        *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Returns the cached script if still valid within [`PAC_CACHE_TTL`] for `source`.
    pub fn cached_script(&self, source: &str) -> Option<String> {
        let guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.as_ref()?;
        if entry.source_key.eq_ignore_ascii_case(source.trim())
            && entry.fetched_at.elapsed() < PAC_CACHE_TTL
        {
            Some(entry.script.clone())
        } else {
            None
        }
    }

    /// Evaluates the currently cached PAC script synchronously (returns `"DIRECT"` if not cached).
    pub fn evaluate_cached(&self, source: &str, url: &str, host: &str) -> String {
        match self.cached_script(source) {
            Some(script) => evaluate_pac_find_proxy_for_url(&script, url, host),
            None => "DIRECT".to_string(),
        }
    }

    /// Loads and caches a PAC script from an HTTP(S) URL or safe local `.pac`/`.dat` file.
    pub async fn load_pac_script(
        &self,
        source: &str,
        http_client: &reqwest::Client,
        nic_manager: &NicBindingManager,
        resolver: &HickorySsrfResolver,
    ) -> MhsResult<String> {
        let trimmed = source.trim();
        if trimmed.is_empty() {
            return Err(MhsError::InvalidUrl("empty PAC script source".into()));
        }
        if let Some(cached) = self.cached_script(trimmed) {
            return Ok(cached);
        }

        let lower = trimmed.to_ascii_lowercase();
        let script = if lower.starts_with("http://") || lower.starts_with("https://") {
            let parsed = validate_external_uri(trimmed, false)?;
            let host = parsed.host_str().unwrap_or("");
            resolver.validate_target_host_strict(host)?;

            if let Some(binding) = nic_manager.resolve_active_binding()?
                && let Ok(ip) = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>()
                && !binding.supports_family(crate::nic_watcher::IpFamily::from_addr(ip))
            {
                return Err(MhsError::VpnKillSwitch(format!(
                    "bound NIC '{}' cannot reach PAC host IP family",
                    binding.adapter_name
                )));
            }

            let mut resp = http_client
                .get(parsed.as_str())
                .timeout(Duration::from_secs(6))
                .send()
                .await
                .map_err(|e| MhsError::Io(std::io::Error::other(e.to_string())))?;

            if !resp.status().is_success() {
                return Err(MhsError::HttpStatus {
                    status: resp.status().as_u16(),
                    message: "failed to fetch PAC script".into(),
                });
            }

            if let Some(len) = resp.content_length()
                && len > MAX_PAC_BYTES as u64
            {
                return Err(MhsError::PathUnsafe(format!(
                    "PAC script exceeds {MAX_PAC_BYTES} byte limit"
                )));
            }

            let mut acc = Vec::new();
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| MhsError::Io(std::io::Error::other(e.to_string())))?
            {
                if acc.len() + chunk.len() > MAX_PAC_BYTES {
                    return Err(MhsError::PathUnsafe(format!(
                        "PAC script exceeds {MAX_PAC_BYTES} byte limit"
                    )));
                }
                acc.extend_from_slice(&chunk);
            }
            String::from_utf8(acc)
                .map_err(|_| MhsError::PathUnsafe("PAC script is not valid UTF-8".into()))?
        } else {
            load_local_pac_file(trimmed)?
        };

        *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(CachedPac {
            source_key: trimmed.to_string(),
            script: script.clone(),
            fetched_at: Instant::now(),
        });
        Ok(script)
    }
}

fn load_local_pac_file(raw: &str) -> MhsResult<String> {
    if is_unc_or_device_path(raw) {
        return Err(MhsError::PathUnsafe(format!(
            "UNC or device PAC path rejected: {raw:?}"
        )));
    }

    let path: PathBuf = if let Ok(parsed) = Url::parse(raw)
        && parsed.scheme().eq_ignore_ascii_case("file")
    {
        parsed
            .to_file_path()
            .map_err(|()| MhsError::PathUnsafe(format!("invalid file:// PAC URI: {raw:?}")))?
    } else {
        PathBuf::from(raw)
    };

    if is_unc_or_device_path(&path.to_string_lossy()) {
        return Err(MhsError::PathUnsafe(format!(
            "UNC PAC path rejected: {}",
            path.display()
        )));
    }

    if mhs_win32::has_reparse_point_in_path(&path) {
        return Err(MhsError::PathUnsafe(format!(
            "reparse point or junction rejected in PAC path: {}",
            path.display()
        )));
    }

    let ext = Path::new(&path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if !ext.eq_ignore_ascii_case("pac") && !ext.eq_ignore_ascii_case("dat") {
        return Err(MhsError::PathUnsafe(format!(
            "PAC file must have .pac or .dat extension: {}",
            path.display()
        )));
    }

    let file = std::fs::File::open(&path)?;
    let meta = file.metadata()?;
    if meta.len() > MAX_PAC_BYTES as u64 {
        return Err(MhsError::PathUnsafe(format!(
            "local PAC file exceeds {MAX_PAC_BYTES} bytes"
        )));
    }

    let mut bytes = Vec::new();
    file.take(MAX_PAC_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_PAC_BYTES {
        return Err(MhsError::PathUnsafe(format!(
            "local PAC file exceeds {MAX_PAC_BYTES} bytes"
        )));
    }

    String::from_utf8(bytes)
        .map_err(|_| MhsError::PathUnsafe("local PAC file is not valid UTF-8".into()))
}
