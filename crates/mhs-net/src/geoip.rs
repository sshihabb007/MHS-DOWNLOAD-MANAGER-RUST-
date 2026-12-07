use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

fn lookup_ipv4_geoip(ip: Ipv4Addr) -> &'static str {
    let [b0, b1, _, _] = ip.octets();
    if b0 == 10
        || (b0 == 172 && (16..=31).contains(&b1))
        || (b0 == 192 && b1 == 168)
        || (b0 == 100 && (64..=127).contains(&b1))
        || b0 == 127
    {
        return "LO";
    }
    if b0 == 103 {
        if (100..=125).contains(&b1) {
            return "BD";
        }
        if b1 < 50 {
            return "SG";
        }
        return "IN";
    }
    match b0 {
        114 | 116 | 118 | 120 | 220 => "CN",
        126 | 133 | 153 | 210 => "JP",
        112 | 175 | 211 => "KR",
        49 | 106 | 117 | 122 => "IN",
        1 | 14 | 27 | 58 | 61 => "AU",
        2 | 51 | 80 | 82 | 90 => "FR",
        5 | 31 | 37 | 46 | 78 | 85 | 88 | 95 => "DE",
        77 | 79 | 81 | 86 | 87 => "GB",
        91 | 92 | 93 | 94 | 109 | 145 | 185 | 193 | 194 | 195 | 212 | 213 | 217 => {
            if b1 < 64 {
                "NL"
            } else if b1 < 128 {
                "DE"
            } else if b1 < 192 {
                "GB"
            } else {
                "SE"
            }
        }
        176 | 178 | 188 => "NL",
        177 | 179 | 186 | 187 | 189 | 191 | 200 | 201 => "BR",
        196 | 197 | 41 | 102 | 105 => "ZA",
        24 | 70 | 99 | 142 => "CA",
        _ => "US",
    }
}

fn lookup_ipv6_geoip(ip: Ipv6Addr) -> &'static str {
    if ip.is_loopback() || (ip.octets()[0] & 0xfe) == 0xfc {
        return "LO";
    }
    if let Some(mapped_v4) = ip.to_ipv4_mapped() {
        return lookup_ipv4_geoip(mapped_v4);
    }
    match ip.octets()[0] {
        0x24 => "SG",
        0x2a => "DE",
        0x28 => "BR",
        0x2c => "ZA",
        _ => "US",
    }
}

/// Offline zero-network coarse country-code lookup matching `ShihabGeoIpLookup.LookupCountryCodeForIp`.
pub fn lookup_geoip_code(ip: IpAddr) -> &'static str {
    match ip {
        IpAddr::V4(v4) => lookup_ipv4_geoip(v4),
        IpAddr::V6(v6) => lookup_ipv6_geoip(v6),
    }
}

/// Formats a country badge (`"[CC]"` or `"[CC] <ip>"`) matching `ShihabGeoIpLookup.FormatCountryBadgeText`.
pub fn format_country_badge_text(country_code: &str, ip: Option<&str>) -> String {
    let cc_trimmed = country_code.trim();
    let ip_trimmed = ip.map(str::trim).unwrap_or("");
    if cc_trimmed.is_empty() && ip_trimmed.is_empty() {
        return String::new();
    }
    let cc = if cc_trimmed.is_empty() {
        "UN".to_string()
    } else {
        cc_trimmed.to_ascii_uppercase()
    };
    if ip_trimmed.is_empty() {
        format!("[{cc}]")
    } else {
        format!("[{cc}] {ip_trimmed}")
    }
}
