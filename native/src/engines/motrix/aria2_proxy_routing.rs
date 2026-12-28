//! 逐行移植自 Motrix `src/core/proxy/aria2-proxy-routing.ts`（MIT License，
//! Copyright (c) 2018-present Dr_rOot）：aria2 代理 URL 规范化、凭据拆出与
//! `no-proxy` 路由决策。

use regex::Regex;
use std::net::IpAddr;
use std::sync::LazyLock;
use url::Url;

static EXPLICIT_PROXY_SCHEME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z\d+.-]*://").unwrap());
static RAW_URL_SCHEME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\r\n\t ]*([A-Za-z][A-Za-z\d+.-]*)://").unwrap());
static RAW_URL_AUTHORITY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\r\n\t ]*[A-Za-z][A-Za-z\d+.-]*://([^/?#]*)").unwrap());

const MAX_ARIA2_UNSIGNED_INTEGER: u64 = 2_147_483_647;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyRouteDecision {
    Direct,
    Proxy,
    Unsupported,
}

impl ProxyRouteDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Proxy => "proxy",
            Self::Unsupported => "unsupported",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Aria2ProxyCredentials {
    pub username: String,
    pub password: String,
}

fn has_c0_or_del(value: &str) -> bool {
    value
        .chars()
        .any(|c| (c as u32) <= 0x1f || (c as u32) == 0x7f)
}

fn has_c0_space_or_del(value: &str) -> bool {
    value
        .chars()
        .any(|c| (c as u32) <= 0x20 || (c as u32) == 0x7f)
}

fn raw_url_scheme(input: &str) -> Option<String> {
    RAW_URL_SCHEME
        .captures(input)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().to_lowercase())
}

fn raw_url_hostname(input: &str) -> Option<String> {
    let authority = RAW_URL_AUTHORITY.captures(input)?.get(1)?.as_str();
    if authority.is_empty() {
        return None;
    }
    let host_and_port = match authority.rfind('@') {
        Some(pos) => &authority[pos + 1..],
        None => authority,
    };
    if let Some(rest) = host_and_port.strip_prefix('[') {
        return rest.find(']').and_then(|closing| {
            if closing > 0 {
                Some(rest[..closing].to_string())
            } else {
                None
            }
        });
    }
    match host_and_port.rfind(':') {
        Some(pos) => Some(host_and_port[..pos].to_string()),
        None => Some(host_and_port.to_string()),
    }
}

fn unbracket_hostname(hostname: &str) -> &str {
    if hostname.starts_with('[') && hostname.ends_with(']') {
        &hostname[1..hostname.len() - 1]
    } else {
        hostname
    }
}

fn equivalent_url_hostname(raw: &str, normalized: &str) -> bool {
    if raw.to_lowercase() == normalized.to_lowercase() {
        return true;
    }
    if raw.parse::<std::net::Ipv6Addr>().is_err()
        || normalized.parse::<std::net::Ipv6Addr>().is_err()
    {
        return false;
    }
    Url::parse(&format!("http://[{raw}]/"))
        .map(|url| {
            unbracket_hostname(url.host_str().unwrap_or("")).to_lowercase()
                == normalized.to_lowercase()
        })
        .unwrap_or(false)
}

fn scheme_allowed(protocol: &str) -> bool {
    matches!(protocol, "http" | "https" | "socks5")
}

/// 为元数据客户端规范化代理 URL；无法严格还原 aria2 权威形式时失败关闭。
pub fn normalize_proxy_url(input: &str) -> Option<Url> {
    if has_c0_space_or_del(input) || input.contains('\\') {
        return None;
    }
    if input.is_empty() || input.contains('?') || input.contains('#') {
        return None;
    }
    let candidate = if EXPLICIT_PROXY_SCHEME.is_match(input) {
        input.to_string()
    } else {
        format!("http://{input}")
    };
    let url = Url::parse(&candidate).ok()?;
    if !scheme_allowed(url.scheme()) {
        return None;
    }
    let scheme = url.scheme().trim_end_matches(':').to_string();
    if raw_url_scheme(&candidate).as_deref() != Some(scheme.as_str()) {
        return None;
    }
    let Some(hostname) = raw_url_hostname(&candidate) else {
        return None;
    };
    let url_hostname = url.host_str()?;
    if hostname.is_empty() || !equivalent_url_hostname(&hostname, unbracket_hostname(url_hostname))
    {
        return None;
    }
    if url.path() != "" && url.path() != "/" {
        return None;
    }
    if url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    if url.port() == Some(0) {
        return None;
    }
    Some(url)
}

/// 每任务 `all-proxy` 语法：aria2 自身不能消费 `socks5://`。
pub fn normalize_aria2_task_proxy_url(input: &str) -> Option<Url> {
    let url = parse_aria2_proxy_url(input)?;
    if url.scheme() == "socks5" {
        return None;
    }
    Some(url)
}

fn parse_aria2_proxy_url(input: &str) -> Option<Url> {
    if has_c0_space_or_del(input) || input.contains('\\') {
        return None;
    }
    if input.is_empty() || input.contains('?') || input.contains('#') {
        return None;
    }
    let candidate = if EXPLICIT_PROXY_SCHEME.is_match(input) {
        input.to_string()
    } else {
        format!("http://{input}")
    };
    let url = Url::parse(&candidate).ok()?;
    if !scheme_allowed(url.scheme()) {
        return None;
    }
    let scheme = url.scheme().trim_end_matches(':').to_string();
    if raw_url_scheme(&candidate).as_deref() != Some(scheme.as_str()) {
        return None;
    }
    if raw_url_hostname(&candidate)
        .map(|h| h.is_empty())
        .unwrap_or(true)
        || url.host_str().map(|h| h.is_empty()).unwrap_or(true)
    {
        return None;
    }
    if (url.path() != "" && url.path() != "/")
        || url.query().is_some()
        || url.fragment().is_some()
        || url.port() == Some(0)
    {
        return None;
    }
    Some(url)
}

/// 移除 URI userinfo，但不规范化 aria2 接受的权威文本。
pub fn strip_aria2_proxy_credentials(input: &str) -> Option<String> {
    parse_aria2_proxy_url(input)?;
    let authority_start = EXPLICIT_PROXY_SCHEME
        .find(input)
        .map(|m| m.end())
        .unwrap_or(0);
    match input.rfind('@') {
        Some(delimiter) if delimiter >= authority_start => Some(format!(
            "{}{}",
            &input[..authority_start],
            &input[delimiter + 1..]
        )),
        _ => Some(input.to_string()),
    }
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(byte) =
                u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16)
            {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 提取 `all-proxy-user` / `all-proxy-passwd` 所需凭据（百分号解码后，
/// 拒绝控制字符）。
pub fn extract_aria2_proxy_credentials(input: &str) -> Option<Aria2ProxyCredentials> {
    let url = parse_aria2_proxy_url(input)?;
    let username = percent_decode(url.username());
    let password = percent_decode(url.password().unwrap_or(""));
    if has_c0_or_del(&username) || has_c0_or_del(&password) {
        return None;
    }
    Some(Aria2ProxyCredentials { username, password })
}

fn aria2_domain_match(hostname: &str, entry: &str) -> bool {
    if entry.starts_with('.') && hostname.parse::<IpAddr>().is_err() {
        hostname.ends_with(entry)
    } else {
        hostname == entry
    }
}

fn parse_aria2_unsigned_integer(value: &str) -> Option<u32> {
    let trimmed = value.trim_matches(['\t', '\n', '\u{0b}', '\u{0c}', '\r', ' ']);
    if trimmed.is_empty() {
        return None;
    }
    let digits = trimmed
        .strip_prefix('+')
        .or_else(|| trimmed.strip_prefix('-'))
        .unwrap_or(trimmed);
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let negative = trimmed.starts_with('-');
    let parsed = trimmed.parse::<i64>().ok()?;
    if negative || parsed < 0 || parsed as u64 > MAX_ARIA2_UNSIGNED_INTEGER {
        return None;
    }
    Some(parsed as u32)
}

fn in_aria2_cidr_block(network: &str, hostname: &str, bits: u32) -> Option<bool> {
    let Ok(network_addr) = network.parse::<IpAddr>() else {
        return Some(false);
    };
    let Ok(host_addr) = hostname.parse::<IpAddr>() else {
        return Some(false);
    };
    match (network_addr, host_addr) {
        (IpAddr::V4(net), IpAddr::V4(host)) => {
            let prefix = bits.min(32);
            let mask = if prefix == 0 {
                0
            } else {
                u32::MAX << (32 - prefix)
            };
            Some(u32::from(net) & mask == u32::from(host) & mask)
        }
        (IpAddr::V6(net), IpAddr::V6(host)) => {
            let prefix = bits.min(128);
            let mask = if prefix == 0 {
                0
            } else {
                u128::MAX << (128 - prefix)
            };
            Some(u128::from(net) & mask == u128::from(host) & mask)
        }
        _ => Some(false),
    }
}

fn parse_http_target(target: &str) -> Option<String> {
    let url = Url::parse(target).ok()?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return None;
    }
    let hostname = raw_url_hostname(target)?;
    if hostname.is_empty() {
        return None;
    }
    let scheme = raw_url_scheme(target)?;
    if scheme != "http" && scheme != "https" {
        return None;
    }
    if !equivalent_url_hostname(&hostname, unbracket_hostname(url.host_str()?)) {
        return None;
    }
    Some(hostname)
}

/// 按 aria2 的 `no-proxy` 语义决定一跳的路由；每次重定向都需重新调用。
pub fn decide_aria2_proxy_route(target: &str, no_proxy: &str) -> ProxyRouteDecision {
    if has_c0_or_del(target) || has_c0_or_del(no_proxy) {
        return ProxyRouteDecision::Unsupported;
    }
    let Some(hostname) = parse_http_target(target) else {
        return ProxyRouteDecision::Unsupported;
    };
    let entries: Vec<&str> = no_proxy
        .split(',')
        .map(|entry| entry.trim_matches(['\r', '\n', '\t', ' ']))
        .filter(|entry| !entry.is_empty())
        .collect();
    for entry in entries {
        let Some(slash) = entry.find('/') else {
            if aria2_domain_match(&hostname, entry) {
                return ProxyRouteDecision::Direct;
            }
            continue;
        };
        let bits_text = &entry[slash + 1..];
        let Some(bits) = parse_aria2_unsigned_integer(bits_text) else {
            continue;
        };
        let network = &entry[..slash];
        match in_aria2_cidr_block(network, &hostname, bits) {
            Some(true) => return ProxyRouteDecision::Direct,
            Some(false) => {}
            None => return ProxyRouteDecision::Unsupported,
        }
    }
    ProxyRouteDecision::Proxy
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_credentials_and_extracts_them() {
        assert_eq!(
            strip_aria2_proxy_credentials("http://user:p%40ss@127.0.0.1:7890"),
            Some("http://127.0.0.1:7890".into())
        );
        assert_eq!(
            extract_aria2_proxy_credentials("http://user:p%40ss@127.0.0.1:7890"),
            Some(Aria2ProxyCredentials {
                username: "user".into(),
                password: "p@ss".into()
            })
        );
        assert_eq!(
            strip_aria2_proxy_credentials("127.0.0.1:7890"),
            Some("127.0.0.1:7890".into())
        );
        assert_eq!(
            extract_aria2_proxy_credentials("socks5://127.0.0.1:1080"),
            Some(Aria2ProxyCredentials::default())
        );
        assert!(extract_aria2_proxy_credentials("http://u:%0d%0a@host:1").is_none());
        assert!(strip_aria2_proxy_credentials("http://host:0").is_none());
        assert!(strip_aria2_proxy_credentials("ftp://host:21").is_none());
    }

    #[test]
    fn normalizes_proxy_urls_strictly() {
        assert!(normalize_proxy_url("127.0.0.1:7890").is_some());
        assert!(normalize_proxy_url("socks5://127.0.0.1:1080").is_some());
        assert!(normalize_proxy_url("ftp://127.0.0.1:21").is_none());
        assert!(normalize_proxy_url("http://[::1]:7890").is_some());
        assert!(normalize_aria2_task_proxy_url("socks5://127.0.0.1:1080").is_none());
        assert!(normalize_aria2_task_proxy_url("http://127.0.0.1:7890").is_some());
    }

    #[test]
    fn decides_no_proxy_routes() {
        assert_eq!(
            decide_aria2_proxy_route("https://example.com/a", ""),
            ProxyRouteDecision::Proxy
        );
        assert_eq!(
            decide_aria2_proxy_route("https://sub.example.com/a", ".example.com"),
            ProxyRouteDecision::Direct
        );
        assert_eq!(
            decide_aria2_proxy_route("https://api.example.com/a", "example.com"),
            ProxyRouteDecision::Proxy
        );
        assert_eq!(
            decide_aria2_proxy_route("http://192.168.1.5/", "192.168.0.0/16"),
            ProxyRouteDecision::Direct
        );
        assert_eq!(
            decide_aria2_proxy_route("http://10.0.0.5/", "192.168.0.0/16"),
            ProxyRouteDecision::Proxy
        );
        assert_eq!(
            decide_aria2_proxy_route("http://[fe80::1]/", "fe80::/10"),
            ProxyRouteDecision::Direct
        );
        assert_eq!(
            decide_aria2_proxy_route("ftp://example.com/", ""),
            ProxyRouteDecision::Unsupported
        );
        assert_eq!(
            decide_aria2_proxy_route("http://example.com/", "bad\nproxy"),
            ProxyRouteDecision::Unsupported
        );
    }
}
