use anyhow::{anyhow, bail, Result};
use std::collections::BTreeSet;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::process::Command;

pub const DEFAULT_ALLOWED_CIDRS: &[&str] = &["127.0.0.0/8", "::1/128", "192.168.0.0/16"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CidrRule {
    V4 { network: u32, prefix: u8 },
    V6 { network: u128, prefix: u8 },
}

impl CidrRule {
    /// Parse an IPv4/IPv6 CIDR string or bare IP address (auto-expanded to `/32` or `/128`).
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("empty CIDR rule");
        }

        if let Some((ip_part, prefix_part)) = trimmed.split_once('/') {
            if prefix_part.contains('/') {
                bail!("invalid CIDR syntax: {trimmed}");
            }
            let ip: IpAddr = ip_part
                .trim()
                .parse()
                .map_err(|_| anyhow!("invalid IP address in CIDR: {trimmed}"))?;
            let prefix: u8 = prefix_part
                .trim()
                .parse()
                .map_err(|_| anyhow!("invalid prefix length in CIDR: {trimmed}"))?;
            Self::from_ip_and_prefix(ip, prefix, trimmed)
        } else {
            let ip: IpAddr = trimmed
                .parse()
                .map_err(|_| anyhow!("invalid IP address or CIDR: {trimmed}"))?;
            let prefix = match ip {
                IpAddr::V4(_) => 32,
                IpAddr::V6(_) => 128,
            };
            Self::from_ip_and_prefix(ip, prefix, trimmed)
        }
    }

    fn from_ip_and_prefix(ip: IpAddr, prefix: u8, raw: &str) -> Result<Self> {
        match ip {
            IpAddr::V4(v4) => {
                if prefix > 32 {
                    bail!("IPv4 CIDR prefix out of range (0..=32): {raw}");
                }
                let mask = v4_mask(prefix);
                let network = u32::from(v4) & mask;
                Ok(Self::V4 { network, prefix })
            }
            IpAddr::V6(v6) => {
                if prefix > 128 {
                    bail!("IPv6 CIDR prefix out of range (0..=128): {raw}");
                }
                let mask = v6_mask(prefix);
                let network = u128::from(v6) & mask;
                Ok(Self::V6 { network, prefix })
            }
        }
    }

    pub fn matches(&self, ip: IpAddr) -> bool {
        match (self, ip) {
            (Self::V4 { network, prefix }, IpAddr::V4(v4)) => {
                let mask = v4_mask(*prefix);
                (u32::from(v4) & mask) == *network
            }
            (Self::V6 { network, prefix }, IpAddr::V6(v6)) => {
                let mask = v6_mask(*prefix);
                (u128::from(v6) & mask) == *network
            }
            _ => false,
        }
    }
}

impl fmt::Display for CidrRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::V4 { network, prefix } => {
                write!(f, "{}/{}", Ipv4Addr::from(*network), prefix)
            }
            Self::V6 { network, prefix } => {
                write!(f, "{}/{}", Ipv6Addr::from(*network), prefix)
            }
        }
    }
}

fn v4_mask(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    }
}

fn v6_mask(prefix: u8) -> u128 {
    if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - prefix)
    }
}

#[derive(Debug, Clone)]
pub struct IpAllowlist {
    rules: Vec<CidrRule>,
}

impl IpAllowlist {
    pub fn parse(cidrs: &[String]) -> Result<Self> {
        let mut rules = Vec::with_capacity(cidrs.len());
        for raw in cidrs {
            rules.push(CidrRule::parse(raw)?);
        }
        Ok(Self { rules })
    }

    pub fn is_allowed(&self, ip: IpAddr) -> bool {
        let normalized = match ip {
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => IpAddr::V4(v4),
                None => IpAddr::V6(v6),
            },
            v4 => v4,
        };
        self.rules.iter().any(|rule| rule.matches(normalized))
    }

    pub fn cidr_strings(&self) -> Vec<String> {
        self.rules.iter().map(ToString::to_string).collect()
    }
}

impl Default for IpAllowlist {
    fn default() -> Self {
        let defaults: Vec<String> = DEFAULT_ALLOWED_CIDRS
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        Self::parse(&defaults).expect("default allowed CIDRs must be valid")
    }
}

/// Detect non-loopback local IPv4 addresses on Linux (deduplicated and sorted).
/// Silently returns an empty Vec on failure.
pub fn detect_lan_ipv4_addrs() -> Vec<Ipv4Addr> {
    let from_ip = run_ip_brief()
        .as_deref()
        .map(parse_ip_brief_output)
        .unwrap_or_default();
    if !from_ip.is_empty() {
        return from_ip;
    }

    run_hostname_i()
        .as_deref()
        .map(parse_hostname_i_output)
        .unwrap_or_default()
}

fn run_ip_brief() -> Option<String> {
    for bin in ["ip", "/usr/sbin/ip", "/sbin/ip"] {
        if let Ok(out) = Command::new(bin)
            .args(["-4", "-brief", "addr", "show"])
            .output()
        {
            if out.status.success() {
                return Some(String::from_utf8_lossy(&out.stdout).into_owned());
            }
        }
    }
    None
}

fn run_hostname_i() -> Option<String> {
    let out = Command::new("hostname").arg("-I").output().ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        None
    }
}

fn parse_ip_brief_output(output: &str) -> Vec<Ipv4Addr> {
    let mut addrs = BTreeSet::new();
    for line in output.lines() {
        for token in line.split_whitespace().skip(2) {
            let ip_str = token.split('/').next().unwrap_or(token);
            if let Ok(ip) = ip_str.parse::<Ipv4Addr>() {
                if !ip.is_loopback() && !ip.is_unspecified() {
                    addrs.insert(ip);
                }
            }
        }
    }
    addrs.into_iter().collect()
}

fn parse_hostname_i_output(output: &str) -> Vec<Ipv4Addr> {
    let mut addrs = BTreeSet::new();
    for token in output.split_whitespace() {
        if let Ok(ip) = token.parse::<Ipv4Addr>() {
            if !ip.is_loopback() && !ip.is_unspecified() {
                addrs.insert(ip);
            }
        }
    }
    addrs.into_iter().collect()
}

pub fn build_access_urls(host: &str, port: u16) -> Vec<String> {
    let trimmed = host.trim();
    if trimmed == "0.0.0.0" || trimmed == "::" {
        let mut urls = vec![format!("http://127.0.0.1:{port}")];
        for ip in detect_lan_ipv4_addrs() {
            let url = format!("http://{ip}:{port}");
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
        urls
    } else {
        vec![format!("http://{trimmed}:{port}")]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_allowlist_permits_loopback_and_lan_and_blocks_others() {
        let allowlist = IpAllowlist::default();

        // Allowed
        assert!(allowlist.is_allowed("127.0.0.1".parse().unwrap()));
        assert!(allowlist.is_allowed("::1".parse().unwrap()));
        assert!(allowlist.is_allowed("192.168.10.11".parse().unwrap()));
        assert!(allowlist.is_allowed("192.168.50.54".parse().unwrap()));
        assert!(allowlist.is_allowed("::ffff:192.168.10.99".parse().unwrap()));

        // Denied
        assert!(!allowlist.is_allowed("10.0.0.1".parse().unwrap()));
        assert!(!allowlist.is_allowed("8.8.8.8".parse().unwrap()));
        assert!(!allowlist.is_allowed("172.16.0.5".parse().unwrap()));
        assert!(!allowlist.is_allowed("::ffff:8.8.8.8".parse().unwrap()));
    }

    #[test]
    fn cidr_rule_supports_single_ip_and_ipv6_ranges() {
        let allowlist = IpAllowlist::parse(&[
            "192.168.10.11".to_string(),
            "fe80::/10".to_string(),
            "10.10.0.0/16".to_string(),
        ])
        .unwrap();

        assert!(allowlist.is_allowed("192.168.10.11".parse().unwrap()));
        assert!(!allowlist.is_allowed("192.168.10.12".parse().unwrap()));
        assert!(allowlist.is_allowed("fe80::1".parse().unwrap()));
        assert!(!allowlist.is_allowed("2001:db8::1".parse().unwrap()));
        assert!(allowlist.is_allowed("10.10.5.9".parse().unwrap()));
        assert_eq!(
            allowlist.cidr_strings(),
            vec![
                "192.168.10.11/32".to_string(),
                "fe80::/10".to_string(),
                "10.10.0.0/16".to_string(),
            ]
        );
    }

    #[test]
    fn invalid_cidr_returns_error() {
        for bad in [
            "",
            "not-an-ip",
            "192.168.1.0/33",
            "::1/129",
            "192.168.1.0/abc",
            "192.168.1.0/24/1",
        ] {
            assert!(
                IpAllowlist::parse(&[bad.to_string()]).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn parse_ip_brief_and_hostname_deduplicate_and_filter_loopback() {
        let brief = "\
lo               UNKNOWN        127.0.0.1/8
enp3s0           UP             192.168.10.11/24
wlp4s0           UP             192.168.50.54/24 192.168.10.11/24
";
        assert_eq!(
            parse_ip_brief_output(brief),
            vec![
                Ipv4Addr::new(192, 168, 10, 11),
                Ipv4Addr::new(192, 168, 50, 54),
            ]
        );

        let host_i = "192.168.50.54 127.0.0.1 192.168.10.11 fe80::1 192.168.10.11";
        assert_eq!(
            parse_hostname_i_output(host_i),
            vec![
                Ipv4Addr::new(192, 168, 10, 11),
                Ipv4Addr::new(192, 168, 50, 54),
            ]
        );
    }

    #[test]
    fn build_access_urls_handles_wildcard_and_specific_host() {
        assert_eq!(
            build_access_urls("127.0.0.1", 7890),
            vec!["http://127.0.0.1:7890".to_string()]
        );
        let wildcard_urls = build_access_urls("0.0.0.0", 7890);
        assert_eq!(wildcard_urls.first().map(String::as_str), Some("http://127.0.0.1:7890"));
    }
}
