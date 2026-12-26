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

// ---------------------------------------------------------------------------
// 上游 `risuko-http::connector` 的 TCP 隧道部分（`connect_tcp` / `BoxedIo`）：
// 供 NNTP/Usenet 等非 HTTP 客户端复用代理拨号与统一异步流。
// ---------------------------------------------------------------------------

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;

/// 上游 `risuko_http::BoxedIo`：任意异步读写流的类型擦除包装。
pub struct BoxedIo {
    inner: Box<dyn AsyncReadWrite + Send + Unpin>,
}

trait AsyncReadWrite: AsyncRead + AsyncWrite {}
impl<T: AsyncRead + AsyncWrite> AsyncReadWrite for T {}

impl BoxedIo {
    pub fn new<T: AsyncRead + AsyncWrite + Send + Unpin + 'static>(t: T) -> Self {
        Self { inner: Box::new(t) }
    }
}

impl AsyncRead for BoxedIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for BoxedIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut *self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.inner).poll_shutdown(cx)
    }
}

struct PrefixedIo<T> {
    prefix: io::Cursor<Vec<u8>>,
    inner: T,
}

impl<T> PrefixedIo<T> {
    fn new(prefix: Vec<u8>, inner: T) -> Self {
        Self {
            prefix: io::Cursor::new(prefix),
            inner,
        }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for PrefixedIo<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.prefix.position() < self.prefix.get_ref().len() as u64 {
            let position = self.prefix.position();
            let remaining = &self.prefix.get_ref()[position as usize..];
            let n = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..n]);
            self.prefix.set_position(position + n as u64);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for PrefixedIo<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// 上游 `risuko_http::Error` 中拨号会命中的两类结果。
#[derive(Debug)]
pub(crate) enum ProxyConnectError {
    ProxyAuthentication(String),
    Other(String),
}

impl std::fmt::Display for ProxyConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ProxyAuthentication(m) | Self::Other(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for ProxyConnectError {}

fn connect_error(message: impl Into<String>) -> ProxyConnectError {
    ProxyConnectError::Other(message.into())
}

fn normalize_target_host(host: &str) -> &str {
    host.trim().trim_start_matches('[').trim_end_matches(']')
}

fn format_socket_endpoint(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

async fn direct_tcp(host: &str, port: u16) -> Result<TcpStream, ProxyConnectError> {
    let stream = TcpStream::connect((host, port))
        .await
        .map_err(|e| connect_error(format!("connect {host}:{port}: {e}")))?;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

async fn http_connect(
    mut stream: TcpStream,
    host: &str,
    port: u16,
    proxy: &Proxy,
) -> Result<BoxedIo, ProxyConnectError> {
    let authority = format_socket_endpoint(host, port);
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(auth) = proxy.http_basic_authorization() {
        req.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    req.push_str("\r\n");
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| connect_error(format!("CONNECT write: {e}")))?;

    let mut buf = Vec::with_capacity(1024);
    loop {
        let mut chunk = [0u8; 1024];
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|e| connect_error(format!("CONNECT read: {e}")))?;
        if n == 0 {
            return Err(connect_error("proxy closed during CONNECT"));
        }
        buf.extend_from_slice(&chunk[..n]);
        if find_header_end(&buf).is_some() {
            break;
        }
        if buf.len() > 16 * 1024 {
            return Err(connect_error("CONNECT response too large"));
        }
    }
    let header_end = find_header_end(&buf)
        .ok_or_else(|| connect_error("CONNECT response missing header terminator"))?;
    let leftover = buf.split_off(header_end);
    let head = String::from_utf8_lossy(&buf).to_string();
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    if status == 407 {
        return Err(ProxyConnectError::ProxyAuthentication(
            "proxy CONNECT requires authentication".into(),
        ));
    }
    if status != 200 {
        return Err(connect_error(format!(
            "proxy CONNECT rejected with status {status}"
        )));
    }
    if leftover.is_empty() {
        Ok(BoxedIo::new(stream))
    } else {
        Ok(BoxedIo::new(PrefixedIo::new(leftover, stream)))
    }
}

async fn socks5_connect(
    mut stream: TcpStream,
    host: &str,
    port: u16,
    proxy: &Proxy,
    resolve_locally: bool,
) -> Result<BoxedIo, ProxyConnectError> {
    let user = percent_decode_str(proxy.url().username());
    let pass = percent_decode_str(proxy.url().password().unwrap_or(""));
    let auth = (!user.is_empty()).then_some((user.as_str(), pass.as_str()));

    let mut greeting = vec![0x05u8];
    if let Some(_) = auth {
        greeting.extend_from_slice(&[0x02, 0x00, 0x02]);
    } else {
        greeting.extend_from_slice(&[0x01, 0x00]);
    }
    stream
        .write_all(&greeting)
        .await
        .map_err(|e| connect_error(format!("SOCKS5 greeting write: {e}")))?;
    let mut reply = [0u8; 2];
    stream
        .read_exact(&mut reply)
        .await
        .map_err(|e| connect_error(format!("SOCKS5 greeting read: {e}")))?;
    if reply[0] != 0x05 {
        return Err(connect_error("SOCKS5 invalid version"));
    }
    match reply[1] {
        0x00 => {}
        0x02 => {
            let (u, p) = auth.ok_or_else(|| {
                ProxyConnectError::ProxyAuthentication(
                    "SOCKS5 server requires authentication".into(),
                )
            })?;
            if u.len() > 255 || p.len() > 255 {
                return Err(connect_error("SOCKS5 credentials too long"));
            }
            let mut auth_req = vec![0x01u8, u.len() as u8];
            auth_req.extend_from_slice(u.as_bytes());
            auth_req.push(p.len() as u8);
            auth_req.extend_from_slice(p.as_bytes());
            stream
                .write_all(&auth_req)
                .await
                .map_err(|e| connect_error(format!("SOCKS5 auth write: {e}")))?;
            let mut auth_reply = [0u8; 2];
            stream
                .read_exact(&mut auth_reply)
                .await
                .map_err(|e| connect_error(format!("SOCKS5 auth read: {e}")))?;
            if auth_reply[1] != 0x00 {
                return Err(ProxyConnectError::ProxyAuthentication(
                    "SOCKS5 authentication failed".into(),
                ));
            }
        }
        0xff => {
            return Err(ProxyConnectError::ProxyAuthentication(
                "SOCKS5 no acceptable authentication method".into(),
            ))
        }
        other => return Err(connect_error(format!("SOCKS5 unsupported method {other}"))),
    }

    let mut req = vec![0x05u8, 0x01, 0x00];
    let target_ip = if resolve_locally {
        match host.parse::<IpAddr>() {
            Ok(ip) => Some(ip),
            Err(_) => tokio::net::lookup_host((host, port))
                .await
                .ok()
                .and_then(|mut it| it.next())
                .map(|addr| addr.ip()),
        }
    } else {
        None
    };
    if let Some(ip) = target_ip {
        match ip {
            IpAddr::V4(v4) => {
                req.push(0x01);
                req.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                req.push(0x04);
                req.extend_from_slice(&v6.octets());
            }
        }
    } else if let Ok(ip) = host.parse::<IpAddr>() {
        match ip {
            IpAddr::V4(v4) => {
                req.push(0x01);
                req.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                req.push(0x04);
                req.extend_from_slice(&v6.octets());
            }
        }
    } else {
        let bytes = host.as_bytes();
        if bytes.len() > 255 {
            return Err(connect_error("SOCKS5 target host too long"));
        }
        req.push(0x03);
        req.push(bytes.len() as u8);
        req.extend_from_slice(bytes);
    }
    req.extend_from_slice(&port.to_be_bytes());
    stream
        .write_all(&req)
        .await
        .map_err(|e| connect_error(format!("SOCKS5 connect write: {e}")))?;
    let mut head = [0u8; 4];
    stream
        .read_exact(&mut head)
        .await
        .map_err(|e| connect_error(format!("SOCKS5 connect read: {e}")))?;
    if head[0] != 0x05 {
        return Err(connect_error("SOCKS5 invalid reply version"));
    }
    if head[1] != 0x00 {
        return Err(connect_error(format!(
            "SOCKS5 connect failed with code {}",
            head[1]
        )));
    }
    let addr_len = match head[3] {
        0x01 => 4,
        0x04 => 16,
        0x03 => {
            let mut len = [0u8; 1];
            stream
                .read_exact(&mut len)
                .await
                .map_err(|e| connect_error(format!("SOCKS5 reply read: {e}")))?;
            len[0] as usize
        }
        other => {
            return Err(connect_error(format!(
                "SOCKS5 invalid address type {other}"
            )))
        }
    };
    let mut rest = vec![0u8; addr_len + 2];
    stream
        .read_exact(&mut rest)
        .await
        .map_err(|e| connect_error(format!("SOCKS5 reply read: {e}")))?;
    Ok(BoxedIo::new(stream))
}

impl ProxyConnector {
    /// 上游 `ProxyConnector::connect_tcp`：按 bypass 规则直连或经 HTTP CONNECT / SOCKS5 隧道拨号。
    pub async fn connect_tcp(&self, host: &str, port: u16) -> Result<BoxedIo, ProxyConnectError> {
        let host = normalize_target_host(host);
        let bypass = self
            .proxy
            .as_ref()
            .and_then(|proxy| proxy.no_proxy.as_deref())
            .is_some_and(|matcher| matcher.matches_host_port(host, Some(port)));
        let Some(proxy) = self.proxy.as_ref().filter(|_| !bypass) else {
            return Ok(BoxedIo::new(direct_tcp(host, port).await?));
        };
        let phost = normalize_target_host(
            proxy
                .url()
                .host_str()
                .ok_or_else(|| connect_error("proxy missing host"))?,
        );
        match proxy.scheme() {
            ProxyScheme::Http => {
                let pport = proxy.url().port().unwrap_or(80);
                let stream = direct_tcp(phost, pport).await?;
                http_connect(stream, host, port, proxy).await
            }
            ProxyScheme::Socks5 { resolve_locally } => {
                let pport = proxy.url().port().unwrap_or(1080);
                let stream = direct_tcp(phost, pport).await?;
                socks5_connect(stream, host, port, proxy, *resolve_locally).await
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 阻塞版 `ProxyConnector::connect_tcp` 等价实现：供 FTP/FTPS/SFTP/Usenet 等阻塞客户端在
// 本地桥接线程或直接隧道中使用。HTTP CONNECT 与 SOCKS5（含 user/pass、socks5h 远端解析、
// socks5 本地解析）逻辑与上方 async 版逐段对应。
// ---------------------------------------------------------------------------

use std::io::{self as std_io, Read as StdRead, Write as StdWrite};
use std::net::{SocketAddr, TcpStream as StdTcpStream, ToSocketAddrs};

/// 阻塞版隧道流：直连时为裸 `StdTcpStream`，经 HTTP CONNECT 时保留响应头之后被预读的负载。
pub(crate) struct BlockingTunnelStream {
    prefix: Vec<u8>,
    pos: usize,
    inner: StdTcpStream,
}

impl BlockingTunnelStream {
    pub(crate) fn direct(inner: StdTcpStream) -> Self {
        Self {
            prefix: Vec::new(),
            pos: 0,
            inner,
        }
    }

    pub(crate) fn try_clone(&self) -> std_io::Result<Self> {
        Ok(Self {
            prefix: self.prefix.clone(),
            pos: self.pos,
            inner: self.inner.try_clone()?,
        })
    }

    pub(crate) fn shutdown(&self, how: std::net::Shutdown) -> std_io::Result<()> {
        self.inner.shutdown(how)
    }

    pub(crate) fn set_read_timeout(
        &self,
        timeout: Option<std::time::Duration>,
    ) -> std_io::Result<()> {
        self.inner.set_read_timeout(timeout)
    }

    pub(crate) fn set_write_timeout(
        &self,
        timeout: Option<std::time::Duration>,
    ) -> std_io::Result<()> {
        self.inner.set_write_timeout(timeout)
    }
}

impl StdRead for BlockingTunnelStream {
    fn read(&mut self, buf: &mut [u8]) -> std_io::Result<usize> {
        if self.pos < self.prefix.len() {
            let n = (self.prefix.len() - self.pos).min(buf.len());
            buf[..n].copy_from_slice(&self.prefix[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        self.inner.read(buf)
    }
}

impl StdWrite for BlockingTunnelStream {
    fn write(&mut self, buf: &[u8]) -> std_io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std_io::Result<()> {
        self.inner.flush()
    }
}

fn blocking_connect_error(message: impl Into<String>) -> std_io::Error {
    std_io::Error::new(std_io::ErrorKind::Other, message.into())
}

fn blocking_direct_tcp(
    host: &str,
    port: u16,
    connect_timeout: std::time::Duration,
    io_timeout: std::time::Duration,
) -> std_io::Result<StdTcpStream> {
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| blocking_connect_error(format!("resolve {host}:{port}: {e}")))?
        .collect();
    let mut last_err = None;
    for sock in addrs {
        match StdTcpStream::connect_timeout(&sock, connect_timeout) {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                if !io_timeout.is_zero() {
                    let _ = stream.set_read_timeout(Some(io_timeout));
                    let _ = stream.set_write_timeout(Some(io_timeout));
                }
                return Ok(stream);
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std_io::Error::new(
            std_io::ErrorKind::AddrNotAvailable,
            format!("{host}:{port} did not resolve to a usable address"),
        )
    }))
}

fn blocking_http_connect(
    mut stream: StdTcpStream,
    host: &str,
    port: u16,
    proxy: &Proxy,
) -> std_io::Result<BlockingTunnelStream> {
    let authority = format_socket_endpoint(host, port);
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(auth) = proxy.http_basic_authorization() {
        req.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    req.push_str("\r\n");
    stream
        .write_all(req.as_bytes())
        .map_err(|e| blocking_connect_error(format!("CONNECT write: {e}")))?;
    stream
        .flush()
        .map_err(|e| blocking_connect_error(format!("CONNECT flush: {e}")))?;

    let mut buf = Vec::with_capacity(1024);
    loop {
        let mut chunk = [0u8; 1024];
        let n = stream
            .read(&mut chunk)
            .map_err(|e| blocking_connect_error(format!("CONNECT read: {e}")))?;
        if n == 0 {
            return Err(blocking_connect_error("proxy closed during CONNECT"));
        }
        buf.extend_from_slice(&chunk[..n]);
        if find_header_end(&buf).is_some() {
            break;
        }
        if buf.len() > 16 * 1024 {
            return Err(blocking_connect_error("CONNECT response too large"));
        }
    }
    let header_end = find_header_end(&buf)
        .ok_or_else(|| blocking_connect_error("CONNECT response missing header terminator"))?;
    let leftover = buf.split_off(header_end);
    let head = String::from_utf8_lossy(&buf).to_string();
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    if status == 407 {
        return Err(std_io::Error::new(
            std_io::ErrorKind::PermissionDenied,
            "proxy CONNECT requires authentication",
        ));
    }
    if status != 200 {
        return Err(blocking_connect_error(format!(
            "proxy CONNECT rejected with status {status}"
        )));
    }
    Ok(BlockingTunnelStream {
        prefix: leftover,
        pos: 0,
        inner: stream,
    })
}

fn blocking_socks5_connect(
    mut stream: StdTcpStream,
    host: &str,
    port: u16,
    proxy: &Proxy,
    resolve_locally: bool,
) -> std_io::Result<BlockingTunnelStream> {
    let user = percent_decode_str(proxy.url().username());
    let pass = percent_decode_str(proxy.url().password().unwrap_or(""));
    let auth = (!user.is_empty()).then_some((user.as_str(), pass.as_str()));

    let mut greeting = vec![0x05u8];
    if auth.is_some() {
        greeting.extend_from_slice(&[0x02, 0x00, 0x02]);
    } else {
        greeting.extend_from_slice(&[0x01, 0x00]);
    }
    stream
        .write_all(&greeting)
        .map_err(|e| blocking_connect_error(format!("SOCKS5 greeting write: {e}")))?;
    let mut reply = [0u8; 2];
    stream
        .read_exact(&mut reply)
        .map_err(|e| blocking_connect_error(format!("SOCKS5 greeting read: {e}")))?;
    if reply[0] != 0x05 {
        return Err(blocking_connect_error("SOCKS5 invalid version"));
    }
    match reply[1] {
        0x00 => {}
        0x02 => {
            let (u, p) = auth.ok_or_else(|| {
                std_io::Error::new(
                    std_io::ErrorKind::PermissionDenied,
                    "SOCKS5 server requires authentication",
                )
            })?;
            if u.len() > 255 || p.len() > 255 {
                return Err(blocking_connect_error("SOCKS5 credentials too long"));
            }
            let mut auth_req = vec![0x01u8, u.len() as u8];
            auth_req.extend_from_slice(u.as_bytes());
            auth_req.push(p.len() as u8);
            auth_req.extend_from_slice(p.as_bytes());
            stream
                .write_all(&auth_req)
                .map_err(|e| blocking_connect_error(format!("SOCKS5 auth write: {e}")))?;
            let mut auth_reply = [0u8; 2];
            stream
                .read_exact(&mut auth_reply)
                .map_err(|e| blocking_connect_error(format!("SOCKS5 auth read: {e}")))?;
            if auth_reply[1] != 0x00 {
                return Err(std_io::Error::new(
                    std_io::ErrorKind::PermissionDenied,
                    "SOCKS5 authentication failed",
                ));
            }
        }
        0xff => {
            return Err(std_io::Error::new(
                std_io::ErrorKind::PermissionDenied,
                "SOCKS5 no acceptable authentication method",
            ))
        }
        other => {
            return Err(blocking_connect_error(format!(
                "SOCKS5 unsupported method {other}"
            )))
        }
    }

    let mut req = vec![0x05u8, 0x01, 0x00];
    let target_ip = if resolve_locally {
        match host.parse::<IpAddr>() {
            Ok(ip) => Some(ip),
            Err(_) => (host, port)
                .to_socket_addrs()
                .ok()
                .and_then(|mut it| it.next())
                .map(|addr| addr.ip()),
        }
    } else {
        None
    };
    if let Some(ip) = target_ip {
        match ip {
            IpAddr::V4(v4) => {
                req.push(0x01);
                req.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                req.push(0x04);
                req.extend_from_slice(&v6.octets());
            }
        }
    } else if let Ok(ip) = host.parse::<IpAddr>() {
        match ip {
            IpAddr::V4(v4) => {
                req.push(0x01);
                req.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                req.push(0x04);
                req.extend_from_slice(&v6.octets());
            }
        }
    } else {
        let bytes = host.as_bytes();
        if bytes.len() > 255 {
            return Err(blocking_connect_error("SOCKS5 target host too long"));
        }
        req.push(0x03);
        req.push(bytes.len() as u8);
        req.extend_from_slice(bytes);
    }
    req.extend_from_slice(&port.to_be_bytes());
    stream
        .write_all(&req)
        .map_err(|e| blocking_connect_error(format!("SOCKS5 connect write: {e}")))?;

    let mut head = [0u8; 4];
    stream
        .read_exact(&mut head)
        .map_err(|e| blocking_connect_error(format!("SOCKS5 reply read: {e}")))?;
    if head[0] != 0x05 {
        return Err(blocking_connect_error("SOCKS5 invalid reply version"));
    }
    if head[1] != 0x00 {
        return Err(blocking_connect_error(format!(
            "SOCKS5 connect failed with code {}",
            head[1]
        )));
    }
    let addr_len = match head[3] {
        0x01 => 4,
        0x04 => 16,
        0x03 => {
            let mut len = [0u8; 1];
            stream
                .read_exact(&mut len)
                .map_err(|e| blocking_connect_error(format!("SOCKS5 reply read: {e}")))?;
            len[0] as usize
        }
        other => {
            return Err(blocking_connect_error(format!(
                "SOCKS5 invalid address type {other}"
            )))
        }
    };
    let mut rest = vec![0u8; addr_len + 2];
    stream
        .read_exact(&mut rest)
        .map_err(|e| blocking_connect_error(format!("SOCKS5 reply read: {e}")))?;
    Ok(BlockingTunnelStream::direct(stream))
}

impl ProxyConnector {
    /// 阻塞版 `connect_tcp`：按 bypass 规则直连或经 HTTP CONNECT / SOCKS5 隧道拨号。
    pub(crate) fn connect_tcp_blocking(
        &self,
        host: &str,
        port: u16,
    ) -> std_io::Result<BlockingTunnelStream> {
        self.connect_tcp_blocking_with_timeouts(
            host,
            port,
            std::time::Duration::from_secs(30),
            std::time::Duration::from_secs(180),
        )
    }

    pub(crate) fn connect_tcp_blocking_with_timeouts(
        &self,
        host: &str,
        port: u16,
        connect_timeout: std::time::Duration,
        io_timeout: std::time::Duration,
    ) -> std_io::Result<BlockingTunnelStream> {
        let host = normalize_target_host(host);
        let bypass = self
            .proxy
            .as_ref()
            .and_then(|proxy| proxy.no_proxy.as_deref())
            .is_some_and(|matcher| matcher.matches_host_port(host, Some(port)));
        let Some(proxy) = self.proxy.as_ref().filter(|_| !bypass) else {
            return Ok(BlockingTunnelStream::direct(blocking_direct_tcp(
                host,
                port,
                connect_timeout,
                io_timeout,
            )?));
        };
        let phost = normalize_target_host(
            proxy
                .url()
                .host_str()
                .ok_or_else(|| blocking_connect_error("proxy missing host"))?,
        );
        match proxy.scheme() {
            ProxyScheme::Http => {
                let pport = proxy.url().port().unwrap_or(80);
                let stream = blocking_direct_tcp(phost, pport, connect_timeout, io_timeout)?;
                blocking_http_connect(stream, host, port, proxy)
            }
            ProxyScheme::Socks5 { resolve_locally } => {
                let pport = proxy.url().port().unwrap_or(1080);
                let stream = blocking_direct_tcp(phost, pport, connect_timeout, io_timeout)?;
                blocking_socks5_connect(stream, host, port, proxy, *resolve_locally)
            }
        }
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
    #[test]
    fn blocking_http_connect_tunnel_preserves_leftover_bytes() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let text = String::from_utf8_lossy(&head);
            assert!(text.contains("CONNECT example.com:443 HTTP/1.1"), "{text}");
            assert!(
                text.contains("Proxy-Authorization: Basic dXNlcjpwYXNz"),
                "{text}"
            );
            stream
                .write_all(b"HTTP/1.1 200 Connection established\r\n\r\nhello")
                .unwrap();
            let mut ping = [0u8; 4];
            stream.read_exact(&mut ping).unwrap();
            assert_eq!(&ping, b"ping");
            stream.write_all(b"pong").unwrap();
        });
        let connector = ProxyConnector::from_proxy(
            Proxy::all(format!("http://user:pass@{proxy_addr}")).unwrap(),
        );
        let mut tunnel = connector.connect_tcp_blocking("example.com", 443).unwrap();
        let mut hello = [0u8; 5];
        tunnel.read_exact(&mut hello).unwrap();
        assert_eq!(&hello, b"hello");
        tunnel.write_all(b"ping").unwrap();
        let mut pong = [0u8; 4];
        tunnel.read_exact(&mut pong).unwrap();
        assert_eq!(&pong, b"pong");
        server.join().unwrap();
    }

    #[test]
    fn blocking_socks5_tunnel_remote_dns_round_trip() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut greeting = [0u8; 3];
            stream.read_exact(&mut greeting).unwrap();
            assert_eq!(greeting, [5, 1, 0]);
            stream.write_all(&[5, 0]).unwrap();
            let mut head = [0u8; 4];
            stream.read_exact(&mut head).unwrap();
            assert_eq!(&head[..3], &[5, 1, 0]);
            assert_eq!(head[3], 3);
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).unwrap();
            let mut host = vec![0u8; len[0] as usize];
            stream.read_exact(&mut host).unwrap();
            assert_eq!(host, b"example.org");
            let mut port = [0u8; 2];
            stream.read_exact(&mut port).unwrap();
            assert_eq!(u16::from_be_bytes(port), 80);
            stream
                .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 80])
                .unwrap();
            stream.write_all(b"tunnel").unwrap();
            let mut ping = [0u8; 4];
            stream.read_exact(&mut ping).unwrap();
            stream.write_all(b"pong").unwrap();
        });
        let connector =
            ProxyConnector::from_proxy(Proxy::all(format!("socks5h://{proxy_addr}")).unwrap());
        let mut tunnel = connector.connect_tcp_blocking("example.org", 80).unwrap();
        let mut hello = [0u8; 6];
        tunnel.read_exact(&mut hello).unwrap();
        assert_eq!(&hello, b"tunnel");
        tunnel.write_all(b"ping").unwrap();
        let mut pong = [0u8; 4];
        tunnel.read_exact(&mut pong).unwrap();
        assert_eq!(&pong, b"pong");
        server.join().unwrap();
    }

    #[test]
    fn blocking_http_connect_reports_407_as_permission_denied() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            stream
                .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n")
                .unwrap();
        });
        let connector =
            ProxyConnector::from_proxy(Proxy::all(format!("http://{proxy_addr}")).unwrap());
        let err = connector
            .connect_tcp_blocking("example.com", 443)
            .err()
            .unwrap();
        assert_eq!(err.kind(), std_io::ErrorKind::PermissionDenied);
        server.join().unwrap();
    }
}
