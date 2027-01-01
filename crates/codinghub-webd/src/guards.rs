use http::HeaderMap;
use std::net::IpAddr;

const SENSITIVE_PREFIXES: &[&str] = &["api", "ws", "_portal", "_panel", "_init", "_internal"];

fn is_sensitive_prefix(lower_path: &str) -> bool {
    let Some(rest) = lower_path.strip_prefix('/') else {
        return false;
    };
    let first = rest.split('/').next().unwrap_or("");
    SENSITIVE_PREFIXES.contains(&first)
}

/// Percent-decode a URI component matching JS `decodeURIComponent` UTF-8 rules.
pub fn decode_uri_component(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Verbatim port of `checkSuspiciousApiPath(rawUrl)` in `initializer/src/server.mjs`.
pub fn check_suspicious_api_path(raw_url: &str) -> Result<(), &'static str> {
    let raw_path = raw_url
        .split('?')
        .next()
        .unwrap_or("/")
        .split('#')
        .next()
        .unwrap_or("/");
    if raw_path.contains("//") {
        return Err("duplicate_slash");
    }
    if raw_path.contains('%') {
        if decode_uri_component(raw_path).is_none() {
            return Err("invalid_percent_encoding");
        }
        let first_seg_raw = raw_path
            .strip_prefix('/')
            .unwrap_or(raw_path)
            .split('/')
            .next()
            .unwrap_or("");
        if first_seg_raw.contains('%') {
            let decoded_first =
                decode_uri_component(first_seg_raw).ok_or("invalid_percent_encoding")?;
            let probe = format!("/{}", decoded_first.to_ascii_lowercase());
            if decoded_first.contains('/') || is_sensitive_prefix(&probe) {
                return Err("encoded_sensitive_prefix");
            }
        }
    }
    let lower_raw = raw_path.to_ascii_lowercase();
    if lower_raw != raw_path && is_sensitive_prefix(&lower_raw) {
        let first_seg = raw_path
            .strip_prefix('/')
            .unwrap_or(raw_path)
            .split('/')
            .next()
            .unwrap_or("");
        if first_seg != first_seg.to_ascii_lowercase() {
            return Err("case_variant_prefix");
        }
    }
    Ok(())
}

/// Verbatim port of `isNativeOvisAppRequest(req)` in `initializer/src/server.mjs`.
pub fn is_native_ovis_app_request(headers: &HeaderMap) -> bool {
    for val in headers.get_all("x-requested-with") {
        if let Ok(s) = val.to_str()
            && s.trim().eq_ignore_ascii_case("sh.ovis.app")
        {
            return true;
        }
    }
    for val in headers.get_all(http::header::COOKIE) {
        if let Ok(raw) = val.to_str() {
            for part in raw.split(';') {
                let part = part.trim();
                if let Some((k, v)) = part.split_once('=')
                    && k.trim() == "ch_native_app"
                    && v.trim() == "1"
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Returns true if `pathname` targets the internal loopback-only route namespace.
pub fn is_internal_path(pathname: &str) -> bool {
    pathname == "/_internal" || pathname.starts_with("/_internal/")
}

/// Normalize IPv4-mapped IPv6 (`::ffff:127.0.0.1`) to plain IPv4 so loopback
/// checks and `x-codinghub-peer` match Node's `LOOPBACK_REMOTE_ADDRESSES`.
pub fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

pub fn is_loopback_ip(ip: IpAddr) -> bool {
    normalize_ip(ip).is_loopback()
}

pub fn format_peer_ip(ip: IpAddr) -> String {
    normalize_ip(ip).to_string()
}
