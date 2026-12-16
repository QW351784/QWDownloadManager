//! 逐行移植自 Risuko `crates/risuko-http/src/proxy.rs` 与 `connector.rs` 的代理层
//! （v1.6，commit 5e2c66c）。
//!
//! 保留：`NoProxy` 全量解析/归一化/匹配（Any、Host 子域、单 IP、CIDR 网段、端口约束）、
//! `Proxy` 的 scheme 校验与 bypass 绑定、`ProxyConnector` 的 direct/from_proxy/proxy/
//! udp_proxy/has_proxy/supports_udp/no_proxy 接口。
//! 差异：上游自建 hyper connector + rustls 换成 reqwest 客户端构建器（`apply_to`），
//! 证书与解析细节交给 reqwest；Basic 代理认证头按上游逻辑生成。

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use reqwest::Url;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NoProxy {
    entries: Vec<NoProxyEntry>,
    normalized: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum NoProxyEntry {
    Any,
    Host {
        host: String,
        port: Option<u16>,
    },
    Ip {
        addr: IpAddr,
        port: Option<u16>,
    },
    Network {
        addr: IpAddr,
        prefix: u8,
        port: Option<u16>,
    },
}

impl NoProxy {
    pub fn normalize(value: impl AsRef<str>) -> String {
        Self::parse(value).normalized().to_string()
    }

    pub fn parse(value: impl AsRef<str>) -> Self {
        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        for raw in value.as_ref().split([',', '\r', '\n']) {
            let Some(entry) = parse_entry(raw.trim()) else {
                continue;
            };
            if seen.insert(entry.clone()) {
                entries.push(entry);
            }
        }

        let normalized = entries
            .iter()
            .map(format_entry)
            .collect::<Vec<_>>()
            .join(",");
        Self {
            entries,
            normalized,
        }
    }

    pub fn normalized(&self) -> &str {
        &self.normalized
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn matches_url(&self, url: &Url) -> bool {
        let Some(host) = url.host_str() else {
            return false;
        };
        self.matches_host_port(host, url.port_or_known_default())
    }

    pub fn matches_host_port(&self, host: &str, port: Option<u16>) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        let host = normalize_host(host);
        if host.is_empty() {
            return false;
        }

        let ip = host.parse::<IpAddr>().ok();
        self.entries.iter().any(|entry| match entry {
            NoProxyEntry::Any => true,
            NoProxyEntry::Host {
                host: rule,
                port: rule_port,
            } => {
                rule_port_matches(*rule_port, port)
                    && ip.is_none()
                    && (host == *rule || is_subdomain(&host, rule))
            }
            NoProxyEntry::Ip {
                addr,
                port: rule_port,
            } => rule_port_matches(*rule_port, port) && ip == Some(*addr),
            NoProxyEntry::Network {
                addr,
                prefix,
                port: rule_port,
            } => {
                rule_port_matches(*rule_port, port)
                    && ip.is_some_and(|candidate| ip_in_network(candidate, *addr, *prefix))
            }
        })
    }

    pub(crate) fn matches_ip(&self, ip: IpAddr, port: Option<u16>) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        self.entries.iter().any(|entry| match entry {
            NoProxyEntry::Any => true,
            NoProxyEntry::Host { .. } => false,
            NoProxyEntry::Ip {
                addr,
                port: rule_port,
            } => rule_port_matches(*rule_port, port) && ip == *addr,
            NoProxyEntry::Network {
                addr,
                prefix,
                port: rule_port,
            } => rule_port_matches(*rule_port, port) && ip_in_network(ip, *addr, *prefix),
        })
    }
}

impl std::fmt::Display for NoProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.normalized)
    }
}

fn is_subdomain(host: &str, rule: &str) -> bool {
    host.len() > rule.len()
        && host.ends_with(rule)
        && host.as_bytes()[host.len() - rule.len() - 1] == b'.'
}

fn rule_port_matches(rule: Option<u16>, actual: Option<u16>) -> bool {
    rule.is_none() || rule == actual
}

pub(crate) fn normalize_host(host: &str) -> String {
    host.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_matches('.')
        .to_ascii_lowercase()
}

fn parse_entry(raw: &str) -> Option<NoProxyEntry> {
    if raw.is_empty() {
        return None;
    }
    if raw == "*" {
        return Some(NoProxyEntry::Any);
    }

    let (host_part, port) = split_host_port(raw)?;
    if host_part.is_empty() || host_part.contains(['\\', '?', '#', '@']) {
        return None;
    }
    if raw.starts_with('[')
        && host_part
            .split_once('/')
            .map(|(addr, _)| addr)
            .unwrap_or(&host_part)
            .parse::<IpAddr>()
            .is_err()
    {
        return None;
    }

    if let Some((addr_text, prefix_text)) = host_part.split_once('/') {
        if addr_text.is_empty() || prefix_text.is_empty() || prefix_text.contains('/') {
            return None;
        }
        let addr = addr_text.parse::<IpAddr>().ok()?;
        let max_prefix = match addr {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        let prefix = prefix_text.parse::<u8>().ok()?;
        if prefix > max_prefix {
            return None;
        }
        let network = mask_ip(addr, prefix);
        return Some(NoProxyEntry::Network {
            addr: network,
            prefix,
            port,
        });
    }

    let normalized = normalize_host(&host_part);
    if normalized.is_empty() || normalized == "*" {
        return None;
    }

    if let Ok(addr) = host_part.parse::<IpAddr>() {
        return Some(NoProxyEntry::Ip { addr, port });
    }

    if host_part
        .split('.')
        .all(|label| !label.is_empty() && label.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }

    if normalized.contains(':') {
        return None;
    }

    if normalized.len() > 253
        || normalized.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || !label
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                || label.starts_with('-')
                || label.ends_with('-')
        })
    {
        return None;
    }

    Some(NoProxyEntry::Host {
        host: normalized,
        port,
    })
}

fn split_host_port(raw: &str) -> Option<(String, Option<u16>)> {
    if raw.starts_with('[') {
        let close = raw.find(']')?;
        let host = &raw[1..close];
        let rest = &raw[close + 1..];
        if rest.is_empty() {
            return Some((host.to_string(), None));
        }
        if let Some(port_text) = rest.strip_prefix(':') {
            return Some((host.to_string(), Some(parse_port(port_text)?)));
        }
        let cidr = rest.strip_prefix('/')?;
        let (prefix, port) = if let Some((prefix, port_text)) = cidr.rsplit_once(':') {
            (prefix, Some(parse_port(port_text)?))
        } else {
            (cidr, None)
        };
        if prefix.is_empty() {
            return None;
        }
        return Some((format!("{host}/{prefix}"), port));
    }

    if let Some(slash) = raw.find('/') {
        let (network, suffix) = raw.split_at(slash);
        let suffix = &suffix[1..];
        if let Some((prefix, port_text)) = suffix.rsplit_once(':') {
            if !port_text.is_empty() {
                return Some((format!("{network}/{prefix}"), Some(parse_port(port_text)?)));
            }
        }
        return Some((raw.to_string(), None));
    }

    if raw.matches(':').count() == 1 {
        let (host, port_text) = raw.rsplit_once(':')?;
        return Some((host.to_string(), Some(parse_port(port_text)?)));
    }

    Some((raw.to_string(), None))
}

fn parse_port(text: &str) -> Option<u16> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let port = text.parse::<u16>().ok()?;
    (port > 0).then_some(port)
}

fn mask_ip(addr: IpAddr, prefix: u8) -> IpAddr {
    match addr {
        IpAddr::V4(v4) => {
            let bits = u32::from(v4);
            let mask = if prefix == 0 {
                0
            } else {
                u32::MAX << (32 - prefix)
            };
            IpAddr::V4(Ipv4Addr::from(bits & mask))
        }
        IpAddr::V6(v6) => {
            let bits = u128::from(v6);
            let mask = if prefix == 0 {
                0
            } else {
                u128::MAX << (128 - prefix)
            };
            IpAddr::V6(Ipv6Addr::from(bits & mask))
        }
    }
}

fn ip_in_network(candidate: IpAddr, network: IpAddr, prefix: u8) -> bool {
    match (candidate, network) {
        (IpAddr::V4(candidate), IpAddr::V4(network)) => {
            let mask = if prefix == 0 {
                0
            } else {
                u32::MAX << (32 - prefix)
            };
            (u32::from(candidate) & mask) == (u32::from(network) & mask)
        }
        (IpAddr::V6(candidate), IpAddr::V6(network)) => {
            let mask = if prefix == 0 {
                0
            } else {
                u128::MAX << (128 - prefix)
            };
            (u128::from(candidate) & mask) == (u128::from(network) & mask)
        }
        _ => false,
    }
}

fn format_entry(entry: &NoProxyEntry) -> String {
    match entry {
        NoProxyEntry::Any => "*".to_string(),
        NoProxyEntry::Host { host, port } => format_host_port(host, *port),
        NoProxyEntry::Ip { addr, port } => format_ip_port(*addr, *port),
        NoProxyEntry::Network { addr, prefix, port } => {
            let base = match addr {
                IpAddr::V4(v4) => v4.to_string(),
                IpAddr::V6(v6) if port.is_some() => format!("[{v6}]"),
                IpAddr::V6(v6) => v6.to_string(),
            };
            if let Some(port) = port {
                format!("{base}/{prefix}:{port}")
            } else {
                format!("{base}/{prefix}")
            }
        }
    }
}

fn format_host_port(host: &str, port: Option<u16>) -> String {
    match port {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    }
}

fn format_ip_port(addr: IpAddr, port: Option<u16>) -> String {
    let host = match (addr, port) {
        (IpAddr::V4(v4), _) => v4.to_string(),
        (IpAddr::V6(v6), Some(_)) => format!("[{v6}]"),
        (IpAddr::V6(v6), None) => v6.to_string(),
    };
    format_host_port(&host, port)
}

#[derive(Clone)]
pub struct Proxy {
    pub(crate) url: Url,
    pub(crate) scheme: ProxyScheme,
    pub(crate) no_proxy: Option<Arc<NoProxy>>,
}

impl std::fmt::Debug for Proxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Proxy")
            .field("url", &self.redacted_url())
            .field("scheme", &self.scheme)
            .field("no_proxy", &self.no_proxy)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProxyScheme {
    Http,
    Socks5 { resolve_locally: bool },
}

impl Proxy {
    pub(crate) fn redacted_url(&self) -> String {
        let mut url = self.url.clone();
        let _ = url.set_username("");
        let _ = url.set_password(None);
        url.to_string()
    }

    pub fn all<U: AsRef<str>>(url: U) -> Result<Self, String> {
        let url = Url::parse(url.as_ref()).map_err(|e| format!("invalid proxy url: {e}"))?;
        let scheme = match url.scheme() {
            "http" => ProxyScheme::Http,
            "https" => {
                return Err(
                    "https:// proxies are not yet supported; use http:// or socks5://".into(),
                )
            }
            "socks5" => ProxyScheme::Socks5 {
                resolve_locally: true,
            },
            "socks5h" => ProxyScheme::Socks5 {
                resolve_locally: false,
            },
            other => return Err(format!("unsupported proxy scheme: {other}")),
        };
        Ok(Self {
            url,
            scheme,
            no_proxy: None,
        })
    }

    pub fn with_no_proxy(mut self, no_proxy: NoProxy) -> Self {
        self.no_proxy = Some(Arc::new(no_proxy));
        self
    }

    pub fn with_bypass<U: AsRef<str>>(self, bypass: U) -> Self {
        self.with_no_proxy(NoProxy::parse(bypass))
    }

    pub fn all_with_bypass<U: AsRef<str>, B: AsRef<str>>(
        url: U,
        bypass: B,
    ) -> Result<Self, String> {
        Ok(Self::all(url)?.with_bypass(bypass))
    }

    pub(crate) fn url(&self) -> &Url {
        &self.url
    }

    pub(crate) fn scheme(&self) -> &ProxyScheme {
        &self.scheme
    }

    /// 与上游一致：只有 http 代理且带用户名时才生成 Basic 认证头。
    pub(crate) fn http_basic_authorization(&self) -> Option<String> {
        if !matches!(self.scheme, ProxyScheme::Http) || self.url.username().is_empty() {
            return None;
        }
        let user = percent_decode_str(self.url.username());
        let pass = percent_decode_str(self.url.password().unwrap_or_default());
        let credentials = format!("{user}:{pass}");
        Some(format!("Basic {}", base64_encode(credentials.as_bytes())))
    }

    pub(crate) fn bypass(&self) -> Option<&NoProxy> {
        self.no_proxy.as_deref()
    }
}

pub(crate) fn percent_decode_str(value: &str) -> String {
    percent_encoding::percent_decode_str(value)
        .decode_utf8_lossy()
        .into_owned()
}

/// 标准 base64（带 `=` 填充），只给代理 Basic 认证头用。
pub(crate) fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[(triple >> 18) as usize & 0x3f] as char);
        out.push(TABLE[(triple >> 12) as usize & 0x3f] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(triple >> 6) as usize & 0x3f] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[triple as usize & 0x3f] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// 上游 `risuko_http::ProxyConnector` 的等价物：只保存 HTTP/UDP 两套代理与 bypass。
#[derive(Clone, Default)]
pub struct ProxyConnector {
    proxy: Option<Proxy>,
    udp_proxy: Option<Proxy>,
}

impl std::fmt::Debug for ProxyConnector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyConnector")
            .field("proxy", &self.proxy.as_ref().map(Proxy::redacted_url))
            .field(
                "udp_proxy",
                &self.udp_proxy.as_ref().map(Proxy::redacted_url),
            )
            .finish()
    }
}

impl ProxyConnector {
    pub fn new(proxy: Option<Proxy>) -> Self {
        Self {
            proxy,
            udp_proxy: None,
        }
    }

    pub fn direct() -> Self {
        Self::new(None)
    }

    pub fn from_proxy(proxy: Proxy) -> Self {
        Self::new(Some(proxy))
    }

    pub fn with_udp_proxy(mut self, udp: Option<ProxyConnector>) -> Self {
        self.udp_proxy = udp.and_then(|connector| connector.udp_proxy.or(connector.proxy));
        self
    }

    pub fn proxy(&self) -> Option<Proxy> {
        self.proxy.clone()
    }

    /// 与上游一致：没有独立 UDP 代理时回落到 TCP 代理。
    pub fn udp_proxy(&self) -> Option<Proxy> {
        self.udp_proxy.clone().or_else(|| self.proxy.clone())
    }

    pub fn has_proxy(&self) -> bool {
        self.proxy.is_some() || self.udp_proxy.is_some()
    }

    pub fn supports_udp(&self) -> bool {
        self.udp_proxy()
            .map(|proxy| !matches!(proxy.scheme(), ProxyScheme::Http))
            .unwrap_or(true)
    }

    pub fn udp_no_proxy(&self) -> Option<NoProxy> {
        self.udp_proxy
            .as_ref()
            .and_then(|proxy| proxy.no_proxy.as_deref().cloned())
    }

    pub fn no_proxy(&self) -> Option<NoProxy> {
        self.proxy
            .as_ref()
            .and_then(|proxy| proxy.no_proxy.as_deref().cloned())
    }

    /// 把代理设置套到 reqwest 构建器上；bypass 命中交给调用方按 URL 判定。
    pub fn apply_to(&self, mut builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
        if let Some(proxy) = &self.proxy {
            match reqwest::Proxy::all(proxy.url.as_str()) {
                Ok(built) => builder = builder.proxy(built),
                Err(err) => eprintln!("ignoring unusable proxy {}: {err}", proxy.redacted_url()),
            }
        }
        builder
    }

    /// 该 URL 是否命中 bypass 名单。
    pub fn bypasses(&self, url: &Url) -> bool {
        self.proxy
            .as_ref()
            .and_then(|proxy| proxy.no_proxy.as_deref())
            .map(|no_proxy| no_proxy.matches_url(url))
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_hosts_ports_and_duplicates() {
        let parsed = NoProxy::parse("Example.COM, example.com:8080, 10.0.0.0/8, 10.0.0.0/8, *");
        assert_eq!(
            parsed.normalized(),
            "example.com,example.com:8080,10.0.0.0/8,*"
        );
    }

    #[test]
    fn matches_subdomains_and_rejects_partial_labels() {
        let parsed = NoProxy::parse("example.com");
        let url = Url::parse("https://a.example.com/x").unwrap();
        assert!(parsed.matches_url(&url));
        let url = Url::parse("https://badexample.com/x").unwrap();
        assert!(!parsed.matches_url(&url));
    }

    #[test]
    fn matches_network_and_port_rules() {
        let parsed = NoProxy::parse("192.168.0.0/16:8080,127.0.0.1");
        let url = Url::parse("http://192.168.5.5:8080/").unwrap();
        assert!(parsed.matches_url(&url));
        let url = Url::parse("http://192.168.5.5:9090/").unwrap();
        assert!(!parsed.matches_url(&url));
        let url = Url::parse("http://127.0.0.1:1234/").unwrap();
        assert!(parsed.matches_url(&url));
    }

    #[test]
    fn rejects_malformed_entries() {
        let parsed = NoProxy::parse("http://x,user@host,999.999.999.999,ok.example");
        assert_eq!(parsed.normalized(), "ok.example");
    }

    #[test]
    fn proxy_rejects_bad_scheme() {
        assert!(Proxy::all("ftp://1.2.3.4:21").is_err());
        assert!(Proxy::all("https://1.2.3.4:443").is_err());
        assert!(Proxy::all("http://1.2.3.4:8080").is_ok());
        assert!(Proxy::all("socks5://1.2.3.4:1080").is_ok());
    }

    #[test]
    fn connector_reports_proxy_and_udp_support() {
        let direct = ProxyConnector::direct();
        assert!(!direct.has_proxy());
        assert!(direct.supports_udp());

        let http = ProxyConnector::from_proxy(Proxy::all("http://127.0.0.1:8080").unwrap());
        assert!(http.has_proxy());
        assert!(!http.supports_udp());

        let socks = ProxyConnector::from_proxy(Proxy::all("socks5://127.0.0.1:1080").unwrap());
        assert!(socks.supports_udp());
    }

    #[test]
    fn basic_authorization_only_for_http_with_user() {
        let proxy = Proxy::all("http://user:pass@127.0.0.1:8080").unwrap();
        assert_eq!(
            proxy.http_basic_authorization().as_deref(),
            Some("Basic dXNlcjpwYXNz")
        );
        let proxy = Proxy::all("http://127.0.0.1:8080").unwrap();
        assert!(proxy.http_basic_authorization().is_none());
        let proxy = Proxy::all("socks5://user:pass@127.0.0.1:1080").unwrap();
        assert!(proxy.http_basic_authorization().is_none());
    }

    #[test]
    fn bypass_hits_are_reported_per_url() {
        let connector = ProxyConnector::from_proxy(
            Proxy::all_with_bypass("http://127.0.0.1:8080", "localhost").unwrap(),
        );
        assert!(connector.bypasses(&Url::parse("http://localhost:80/").unwrap()));
        assert!(!connector.bypasses(&Url::parse("https://example.org/").unwrap()));
    }
}
