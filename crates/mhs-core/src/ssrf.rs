use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use url::Url;

use crate::error::{MhsError, MhsResult};

fn is_always_blocked_ssrf_ipv4(v4: Ipv4Addr) -> bool {
    let [a, b, c, d] = v4.octets();
    a == 0 // 0.0.0.0/8
        || a == 127 // 127.0.0.0/8 loopback
        || (a == 169 && b == 254) // 169.254.0.0/16 link-local & AWS/GCP/Azure IMDS
        || (a == 100 && b == 100 && c == 100 && d == 200) // Alibaba Cloud IMDS
        || (a == 192 && b == 0 && (c == 0 || c == 2)) // 192.0.0.0/24 & TEST-NET-1
        || (a == 198 && (b == 18 || b == 19)) // 198.18.0.0/15 benchmarking
        || (a == 198 && b == 51 && c == 100) // 198.51.100.0/24 TEST-NET-2
        || (a == 203 && b == 0 && c == 113) // 203.0.113.0/24 TEST-NET-3
        || a >= 224 // 224.0.0.0/3 multicast / reserved / broadcast
}

fn is_disallowed_ipv4(v4: Ipv4Addr) -> bool {
    if is_always_blocked_ssrf_ipv4(v4) {
        return true;
    }
    let [a, b, _c, _d] = v4.octets();
    a == 10 // 10.0.0.0/8
        || (a == 172 && (16..=31).contains(&b)) // 172.16.0.0/12
        || (a == 192 && b == 168) // 192.168.0.0/16
        || (a == 100 && (64..=127).contains(&b)) // 100.64.0.0/10 CGNAT
}

fn ipv4_translated(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    if matches!(v6.segments(), [0, 0, 0, 0, 0xFFFF, 0, _, _]) {
        let bytes = v6.octets();
        Some(Ipv4Addr::new(bytes[12], bytes[13], bytes[14], bytes[15]))
    } else {
        None
    }
}

/// Returns `true` for targets that must never be allowed even when private LAN/ISP
/// downloads are enabled (loopback, unspecified, link-local, cloud metadata/IMDS,
/// site-local, multicast/reserved, documentation/benchmarking, and Teredo ranges).
pub fn is_always_blocked_ssrf_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_always_blocked_ssrf_ipv4(v4),
        IpAddr::V6(v6) => {
            if v6.is_unspecified() || v6.is_loopback() || v6.is_multicast() {
                return true;
            }
            if let Some(mapped_v4) = v6.to_ipv4_mapped() {
                return is_always_blocked_ssrf_ipv4(mapped_v4);
            }
            if let Some(translated_v4) = ipv4_translated(v6) {
                return is_always_blocked_ssrf_ipv4(translated_v4);
            }

            let segs = v6.segments();
            let bytes = v6.octets();

            // IPv4-compatible ::w.x.y.z
            if bytes[..12] == [0u8; 12] {
                let compat = Ipv4Addr::new(bytes[12], bytes[13], bytes[14], bytes[15]);
                return is_always_blocked_ssrf_ipv4(compat);
            }

            // Link-local fe80::/10 & Site-local fec0::/10
            if (segs[0] & 0xFFC0) == 0xFE80 || (segs[0] & 0xFFC0) == 0xFEC0 {
                return true;
            }
            // AWS IPv6 IMDS fd00:ec2::/32
            if segs[0] == 0xFD00 && segs[1] == 0x0EC2 {
                return true;
            }
            // Teredo 2001:0000::/32
            if segs[0] == 0x2001 && segs[1] == 0x0000 {
                return true;
            }

            false
        }
    }
}

/// Returns `true` if `ip` belongs to loopback, private, link-local, CGNAT, ULA,
/// Teredo, multicast, documentation, or cloud-metadata ranges.
pub fn is_disallowed_internal_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_disallowed_ipv4(v4),
        IpAddr::V6(v6) => {
            if v6.is_unspecified() || v6.is_loopback() || v6.is_multicast() {
                return true;
            }
            if let Some(mapped_v4) = v6.to_ipv4_mapped() {
                return is_disallowed_ipv4(mapped_v4);
            }
            if let Some(translated_v4) = ipv4_translated(v6) {
                return is_disallowed_ipv4(translated_v4);
            }

            let segs = v6.segments();
            let bytes = v6.octets();

            // IPv4-compatible ::w.x.y.z
            if bytes[..12] == [0u8; 12] {
                let compat = Ipv4Addr::new(bytes[12], bytes[13], bytes[14], bytes[15]);
                return is_disallowed_ipv4(compat);
            }

            // Link-local fe80::/10 & Site-local fec0::/10
            if (segs[0] & 0xFFC0) == 0xFE80 || (segs[0] & 0xFFC0) == 0xFEC0 {
                return true;
            }
            // Unique Local Addresses fc00::/7 (includes AWS metadata fd00:ec2::/32)
            if (bytes[0] & 0xFE) == 0xFC {
                return true;
            }
            // Teredo 2001:0000::/32
            if segs[0] == 0x2001 && segs[1] == 0x0000 {
                return true;
            }

            false
        }
    }
}

/// Returns `true` only for routable private LAN / ISP / CGNAT / ULA targets
/// that are not in the always-blocked SSRF set.
pub fn is_routable_private_lan_ip(ip: IpAddr) -> bool {
    !is_always_blocked_ssrf_ip(ip) && is_disallowed_internal_ip(ip)
}

fn clean_hostname(host: &str) -> Option<&str> {
    if host.trim().is_empty() {
        return None;
    }
    let clean = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    if clean.is_empty() { None } else { Some(clean) }
}

/// Returns `true` if `host` is empty, scoped (`%`), a reserved loopback/cloud-metadata
/// hostname (`localhost`, `*.localhost`, `*.internal`, `metadata.google.internal`,
/// `metadata.goog`), or a literal always-blocked SSRF IP address.
pub fn is_always_blocked_ssrf_hostname(host: &str) -> bool {
    let Some(clean) = clean_hostname(host) else {
        return true;
    };

    // Scoped IPv6 link-local addresses (e.g. fe80::1%eth0) are always blocked.
    if clean.contains('%') {
        return true;
    }

    let lower = clean.to_ascii_lowercase();
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".internal")
        || lower == "metadata.google.internal"
        || lower == "metadata.goog"
    {
        return true;
    }

    if let Ok(ip) = clean.parse::<IpAddr>() {
        return is_always_blocked_ssrf_ip(ip);
    }
    false
}

/// Returns `true` when `host` is not always-blocked and is either an mDNS `*.local`
/// hostname or a literal routable private LAN / ISP / CGNAT / ULA IP address.
pub fn is_routable_private_lan_hostname(host: &str) -> bool {
    if is_always_blocked_ssrf_hostname(host) {
        return false;
    }
    let Some(clean) = clean_hostname(host) else {
        return false;
    };
    let lower = clean.to_ascii_lowercase();
    if lower.ends_with(".local") {
        return true;
    }
    if let Ok(ip) = clean.parse::<IpAddr>() {
        return is_routable_private_lan_ip(ip);
    }
    false
}

/// Returns `true` if `host` is empty, a reserved internal hostname (`localhost`,
/// `*.localhost`, `*.local`, `*.internal`, `metadata.google.internal`, `metadata.goog`),
/// or a literal disallowed IP address.
pub fn is_disallowed_hostname(host: &str) -> bool {
    is_always_blocked_ssrf_hostname(host) || is_routable_private_lan_hostname(host)
}

/// Returns `true` for browser-local Service Worker streaming download endpoints that
/// cannot be fetched externally (e.g. WeTransfer `local-bartender`, StreamSaver.js,
/// and Proton Drive `/sw/` virtual download URLs).
pub fn is_browser_service_worker_virtual_url(raw_url: &str) -> bool {
    let Ok(parsed) = Url::parse(raw_url.trim()) else {
        return false;
    };
    let scheme = parsed.scheme();
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host_lower = host.trim_end_matches('.').to_ascii_lowercase();
    let path_lower = parsed.path().to_ascii_lowercase();

    let is_wetransfer_sw_host = host_lower == "wetransfer.com"
        || host_lower.ends_with(".wetransfer.com")
        || (host_lower.starts_with("local-bartender") && host_lower.ends_with(".wetransfer.net"));
    if is_wetransfer_sw_host
        && (path_lower == "/download/local-bartender"
            || path_lower.starts_with("/download/local-bartender/"))
    {
        return true;
    }

    if path_lower.contains("/streamsaver/") {
        return true;
    }
    if path_lower.ends_with("/mitm.html")
        && parsed.query_pairs().any(|(k, v)| {
            let k_lower = k.to_ascii_lowercase();
            let v_lower = v.to_ascii_lowercase();
            matches!(
                k_lower.as_str(),
                "stream" | "streamsaver" | "version" | "filename" | "download" | "id"
            ) || k_lower.contains("stream")
                || v_lower.contains("stream")
        })
    {
        return true;
    }

    if (host_lower == "drive.proton.me" || host_lower == "drive.protonmail.com")
        && path_lower.starts_with("/sw/")
    {
        return true;
    }

    false
}

fn has_prefix_ci(haystack: &str, prefix: &str) -> bool {
    haystack
        .get(..prefix.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
}

fn parse_trusted_github_https(raw: &str) -> Option<Url> {
    let parsed = Url::parse(raw.trim()).ok()?;
    if !parsed.scheme().eq_ignore_ascii_case("https") {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.port().is_some() {
        return None;
    }
    Some(parsed)
}

fn is_github_release_cdn_host(host_lower: &str) -> bool {
    matches!(
        host_lower,
        "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
            | "github-releases.githubusercontent.com"
    )
}

fn is_official_mhs_github_path(path: &str) -> bool {
    has_prefix_ci(path, "/sshihabb007/mhs-download-manager-rust-/")
        || path.eq_ignore_ascii_case("/sshihabb007/mhs-download-manager-rust-")
        || has_prefix_ci(path, "/sshihabb007/mhs-download-manager/")
        || path.eq_ignore_ascii_case("/sshihabb007/mhs-download-manager")
}

fn is_official_mhs_api_path(path: &str) -> bool {
    has_prefix_ci(path, "/repos/sshihabb007/mhs-download-manager-rust-/")
        || has_prefix_ci(path, "/repos/sshihabb007/mhs-download-manager/")
}

/// Validates that `url` points strictly to HTTPS official MHS or managed helper GitHub endpoints.
pub fn is_official_github_https_url(url: &str) -> bool {
    let Some(parsed) = parse_trusted_github_https(url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host_lower = host.to_ascii_lowercase();
    let path = parsed.path();

    if host_lower == "github.com" {
        return is_official_mhs_github_path(path)
            || has_prefix_ci(path, "/yt-dlp/")
            || has_prefix_ci(path, "/btbn/")
            || has_prefix_ci(path, "/gyand/")
            || has_prefix_ci(path, "/denoland/")
            || has_prefix_ci(path, "/mikf/");
    }
    if host_lower == "api.github.com" {
        return is_official_mhs_api_path(path)
            || has_prefix_ci(path, "/repos/yt-dlp/")
            || has_prefix_ci(path, "/repos/btbn/")
            || has_prefix_ci(path, "/repos/denoland/")
            || has_prefix_ci(path, "/repos/mikf/");
    }
    is_github_release_cdn_host(&host_lower)
}

/// Validates that `url` points strictly to HTTPS official MHS release endpoints.
pub fn is_official_mhs_release_https_url(url: &str) -> bool {
    let Some(parsed) = parse_trusted_github_https(url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host_lower = host.to_ascii_lowercase();
    let path = parsed.path();

    if host_lower == "github.com" {
        return is_official_mhs_github_path(path);
    }
    if host_lower == "api.github.com" {
        return is_official_mhs_api_path(path);
    }
    is_github_release_cdn_host(&host_lower)
}

/// Validates an external URL against control characters and the v1.2.4 scheme allowlist
/// (`http`, `https`, `mailto`, plus `ftp`, `ftps`, `magnet` when `allow_ftp_magnet` is `true`).
pub fn validate_external_uri(raw: &str, allow_ftp_magnet: bool) -> MhsResult<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MhsError::InvalidUrl("empty URL".into()));
    }
    if trimmed
        .chars()
        .any(|ch| (ch as u32) < 0x20 || ch as u32 == 0x7F)
    {
        return Err(MhsError::InvalidUrl(
            "URL contains control characters".into(),
        ));
    }

    let parsed = Url::parse(trimmed)?;
    let scheme = parsed.scheme();

    let allowed = if scheme.eq_ignore_ascii_case("http")
        || scheme.eq_ignore_ascii_case("https")
        || scheme.eq_ignore_ascii_case("mailto")
    {
        true
    } else {
        allow_ftp_magnet
            && (scheme.eq_ignore_ascii_case("ftp")
                || scheme.eq_ignore_ascii_case("ftps")
                || scheme.eq_ignore_ascii_case("magnet"))
    };

    if !allowed {
        return Err(MhsError::InvalidUrl(format!(
            "disallowed URL scheme: {scheme}"
        )));
    }

    if (scheme.eq_ignore_ascii_case("http")
        || scheme.eq_ignore_ascii_case("https")
        || scheme.eq_ignore_ascii_case("ftp")
        || scheme.eq_ignore_ascii_case("ftps"))
        && parsed.host_str().is_none_or(str::is_empty)
    {
        return Err(MhsError::InvalidUrl("URL missing host".into()));
    }

    Ok(parsed)
}
