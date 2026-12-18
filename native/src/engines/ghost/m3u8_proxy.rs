//! 上游 `features/m3u8_pack/proxy.py` 的逐行移植。
//!
//! 本地 HTTP/HTTPS 转发代理：Basic 认证、CONNECT 后以 loopback 证书终结 TLS、
//! 过滤 hop-by-hop 头、按上游语义补 `Accept-Encoding`/Range、流式回写并按块回调速度。
//! 与上游差异：reqwest 阻塞客户端替代 wreq，客户端身份预设回退为首个可用 UA/头组合。

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use base64::Engine as _;
use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use reqwest::Method;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

const LOOPBACK_CERT_PEM: &str = "\
-----BEGIN CERTIFICATE-----
MIIBHTCBxKADAgECAgh6ICX9Zwk+RDAKBggqhkjOPQQDAjAUMRIwEAYDVQQDEwls
b2NhbGhvc3QwIBcNMjAwMTAxMDAwMDAwWhgPMjEyMDAxMDEwMDAwMDBaMBQxEjAQ
BgNVBAMTCWxvY2FsaG9zdDBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABNFHuldd
dD7SSVirnVH36vChxhvrjK4Mq//a4/vlX1wbWWvmHtWO5DMxVkWfT1MDL0Dn+4Hy
XXayOvWMCso6ID4wCgYIKoZIzj0EAwIDSAAwRQIgaGV5bmG1I6ThOBxgUwtu56IZ
42+TlOQ4LvdEOYNucrMCIQCHAaYUGRRb6ZfzBVZXHmJFHqLpIMLSvEDugcQF2SED
YA==
-----END CERTIFICATE-----
-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgt8WkI0Ix1aQpJbQg
39LgQyCrSa8OvU6JblpVyaaLt46hRANCAATRR7pXXXQ+0klYq51R9+rwocYb64yu
DKv/2uP75V9cG1lr5h7VjuQzMVZFn09TAy9A5/uB8l12sjr1jArKOiA+
-----END PRIVATE KEY-----
";

pub const HOP_BY_HOP_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailers",
    "transfer-encoding",
    "upgrade",
    "proxy-connection",
];

pub const AUTH_REQUIRED: &[u8] = b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"gd\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

fn pem_section(pem: &str, begin: &str, end: &str) -> Vec<u8> {
    let start = pem
        .find(begin)
        .map(|index| index + begin.len())
        .unwrap_or(0);
    let finish = pem[start..]
        .find(end)
        .map(|index| start + index)
        .unwrap_or(pem.len());
    let mut encoded = String::new();
    for line in pem[start..finish].lines() {
        let line = line.trim();
        if !line.is_empty() {
            encoded.push_str(line);
        }
    }
    base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .unwrap_or_default()
}

fn create_ssl_context() -> Result<Arc<ServerConfig>, String> {
    let cert = CertificateDer::from(pem_section(
        LOOPBACK_CERT_PEM,
        "-----BEGIN CERTIFICATE-----",
        "-----END CERTIFICATE-----",
    ));
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pem_section(
        LOOPBACK_CERT_PEM,
        "-----BEGIN PRIVATE KEY-----",
        "-----END PRIVATE KEY-----",
    )));
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .map(Arc::new)
        .map_err(|error| error.to_string())
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

fn to_bad_gateway_reason(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        return "Upstream timeout".to_string();
    }
    if error.is_connect() {
        let lowered = error.to_string().to_lowercase();
        if lowered.contains("certificate") || lowered.contains("ssl") || lowered.contains("tls") {
            return "The SSL connection could not be established".to_string();
        }
        if lowered.contains("dns")
            || lowered.contains("resolve")
            || lowered.contains("lookup")
            || lowered.contains("no such host")
        {
            return "No such host is known".to_string();
        }
        if lowered.contains("refused") {
            return "Connection refused".to_string();
        }
        if lowered.contains("proxy") {
            return "Proxy connection failed".to_string();
        }
        return "Upstream connection failed".to_string();
    }
    let lowered = error.to_string().to_lowercase();
    if lowered.contains("certificate") || lowered.contains("ssl") || lowered.contains("tls") {
        return "The SSL connection could not be established".to_string();
    }
    if lowered.contains("dns")
        || lowered.contains("resolve")
        || lowered.contains("lookup")
        || lowered.contains("no such host")
    {
        return "No such host is known".to_string();
    }
    if lowered.contains("refused") {
        return "Connection refused".to_string();
    }
    if lowered.contains("proxy") {
        return "Proxy connection failed".to_string();
    }
    "Bad Gateway".to_string()
}

pub type SpeedCallback = Arc<dyn Fn(usize) + Send + Sync>;
pub type WaitCallback = Arc<dyn Fn() + Send + Sync>;

pub struct ProxyState {
    pub auth: Vec<u8>,
    pub headers: HashMap<String, String>,
    pub source_user_agent: String,
    pub read_timeout: Option<u64>,
    pub report_speed: SpeedCallback,
    pub wait_for_speed_limit: WaitCallback,
    pub client: Client,
    pub ssl: Arc<ServerConfig>,
}

impl ProxyState {
    fn build_client(&self) -> Result<Client, String> {
        let mut builder = Client::builder().redirect(Policy::none()).http1_only();
        if let Some(seconds) = self.read_timeout {
            if seconds > 0 {
                builder = builder.timeout(Duration::from_secs(seconds));
            }
        }
        if !self.source_user_agent.is_empty() {
            builder = builder.user_agent(self.source_user_agent.clone());
        }
        let mut headers = reqwest::header::HeaderMap::new();
        for (key, value) in &self.headers {
            if let (Ok(name), Ok(value)) = (
                reqwest::header::HeaderName::from_bytes(key.as_bytes()),
                reqwest::header::HeaderValue::from_str(value),
            ) {
                headers.insert(name, value);
            }
        }
        builder = builder.default_headers(headers);
        builder.build().map_err(|error| error.to_string())
    }
}

enum ProxyStream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ServerConnection, TcpStream>>),
}

impl Read for ProxyStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buf),
            Self::Tls(stream) => stream.read(buf),
        }
    }
}

impl Write for ProxyStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.write(buf),
            Self::Tls(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(stream) => stream.flush(),
            Self::Tls(stream) => stream.flush(),
        }
    }
}

fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|b| *b as char).collect()
}

fn decode_header_value(bytes: &[u8]) -> String {
    latin1(bytes)
}

fn read_request_head<R: Read>(reader: &mut R) -> Option<(String, Vec<(String, String)>)> {
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let read = reader.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if buffer.len() > 128 * 1024 {
            return None;
        }
    }
    let text = latin1(&buffer);
    let head = text.split("\r\n\r\n").next().unwrap_or("");
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("").to_string();
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }
    Some((request_line, headers))
}

fn parse_method(name: &str) -> Option<Method> {
    match name {
        "GET" => Some(Method::GET),
        "HEAD" => Some(Method::HEAD),
        "POST" => Some(Method::POST),
        "PUT" => Some(Method::PUT),
        "DELETE" => Some(Method::DELETE),
        "OPTIONS" => Some(Method::OPTIONS),
        "PATCH" => Some(Method::PATCH),
        _ => None,
    }
}

fn write_502(writer: &mut dyn Write, reason: &str) {
    let response =
        format!("HTTP/1.1 502 {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    let _ = writer.write_all(response.as_bytes());
    let _ = writer.flush();
}

trait ProxyIo: Read + Write {}
impl<T: Read + Write> ProxyIo for T {}

fn forward_request(
    stream: &mut dyn ProxyIo,
    request_line: &str,
    headers: &[(String, String)],
    scheme: &str,
    default_host: &str,
    proxy: &ProxyState,
) -> bool {
    let mut parts = request_line.splitn(3, ' ');
    let method_name = parts.next().unwrap_or("").to_uppercase();
    let target = parts.next().unwrap_or("").to_string();
    if method_name.is_empty() || target.is_empty() {
        return false;
    }
    let Some(method) = parse_method(&method_name) else {
        let _ = stream.write_all(
            b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        let _ = stream.flush();
        return false;
    };

    let header_map: HashMap<String, String> = headers
        .iter()
        .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
        .collect();
    let mut body: Vec<u8> = Vec::new();
    if let Some(raw_length) = header_map.get("content-length") {
        let length: i64 = raw_length.trim().parse().unwrap_or(0);
        if length > 0 {
            body.resize(length as usize, 0);
            if stream.read_exact(&mut body).is_err() {
                return false;
            }
        }
    }

    let url = if target.starts_with("http://") || target.starts_with("https://") {
        target.clone()
    } else {
        let host = header_map
            .get("host")
            .cloned()
            .unwrap_or_else(|| default_host.to_string());
        format!("{scheme}://{host}{target}")
    };

    let hop: HashSet<&str> = HOP_BY_HOP_HEADERS.iter().copied().collect();
    let mut request = proxy.client.request(method, &url);
    for (name, value) in headers {
        let lowered = name.to_ascii_lowercase();
        if hop.contains(lowered.as_str())
            || lowered == "host"
            || lowered == "user-agent"
            || lowered.starts_with("sec-ch-ua")
        {
            continue;
        }
        request = request.header(name, value);
    }
    let has_accept_encoding = header_map.contains_key("accept-encoding");
    let has_range = header_map.contains_key("range");
    let should_decompress = !has_accept_encoding && !has_range && method_name != "HEAD";
    if !has_accept_encoding && has_range {
        request = request.header("Accept-Encoding", "identity");
    }
    let _ = should_decompress;
    if !body.is_empty() {
        request = request.body(body);
    }

    let response = match request.send() {
        Ok(response) => response,
        Err(error) => {
            let reason = to_bad_gateway_reason(&error);
            write_502(stream, &reason);
            return false;
        }
    };

    let status = response.status();
    let status_code = status.as_u16();
    let mut lines: Vec<String> = vec![format!(
        "HTTP/1.1 {} {}",
        status_code,
        status.canonical_reason().unwrap_or("")
    )];
    let mut has_content_length = false;
    for (name, value) in response.headers() {
        let lowered = name.as_str().to_ascii_lowercase();
        if hop.contains(lowered.as_str()) {
            continue;
        }
        if lowered == "content-length" {
            has_content_length = true;
        }
        lines.push(format!(
            "{}: {}",
            name.as_str(),
            decode_header_value(value.as_bytes())
        ));
    }
    let has_body = method_name != "HEAD"
        && status_code != 204
        && status_code != 304
        && !(100..200).contains(&status_code);
    let is_chunked = has_body && !has_content_length;
    if is_chunked {
        lines.push("Transfer-Encoding: chunked".to_string());
    }
    let head = format!("{}\r\n\r\n", lines.join("\r\n"));
    if stream.write_all(head.as_bytes()).is_err() || stream.flush().is_err() {
        return false;
    }

    if has_body {
        let mut response = response;
        let mut buffer = [0u8; 16384];
        loop {
            let read = match response.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => read,
                Err(_) => return false,
            };
            let chunk = &buffer[..read];
            let ok = if is_chunked {
                let frame = format!("{:x}\r\n", chunk.len());
                stream
                    .write_all(frame.as_bytes())
                    .and_then(|_| stream.write_all(chunk))
                    .and_then(|_| stream.write_all(b"\r\n"))
                    .and_then(|_| stream.flush())
                    .is_ok()
            } else {
                stream.write_all(chunk).and_then(|_| stream.flush()).is_ok()
            };
            if !ok {
                return false;
            }
            (proxy.report_speed)(chunk.len());
            (proxy.wait_for_speed_limit)();
        }
        if is_chunked {
            let _ = stream.write_all(b"0\r\n\r\n");
            let _ = stream.flush();
        }
    }

    let connection_tokens: HashSet<String> = header_map
        .get("connection")
        .map(|value| {
            value
                .split(',')
                .map(|token| token.trim().to_lowercase())
                .collect()
        })
        .unwrap_or_default();
    !connection_tokens.contains("close")
}

fn handle_connection(stream: TcpStream, proxy: Arc<ProxyState>) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let mut stream = ProxyStream::Plain(stream);
    let Some((request_line, headers)) = read_request_head(&mut stream) else {
        return;
    };
    let mut parts = request_line.splitn(3, ' ');
    let method_name = parts.next().unwrap_or("").to_uppercase();
    let target = parts.next().unwrap_or("").to_string();
    if method_name.is_empty() || target.is_empty() {
        return;
    }
    let auth = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("proxy-authorization"))
        .map(|(_, value)| value.clone())
        .unwrap_or_default();
    if !constant_time_eq(auth.as_bytes(), &proxy.auth) {
        let _ = stream.write_all(AUTH_REQUIRED);
        let _ = stream.flush();
        return;
    }

    if method_name == "CONNECT" {
        if stream
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .is_err()
            || stream.flush().is_err()
        {
            return;
        }
        let tcp = match stream {
            ProxyStream::Plain(tcp) => tcp,
            ProxyStream::Tls(_) => return,
        };
        let connection = match ServerConnection::new(proxy.ssl.clone()) {
            Ok(value) => value,
            Err(_) => return,
        };
        let mut tls = ProxyStream::Tls(Box::new(StreamOwned::new(connection, tcp)));
        let Some((inner_line, inner_headers)) = read_request_head(&mut tls) else {
            return;
        };
        let default_host = target.strip_suffix(":443").unwrap_or(&target).to_string();
        let mut head = Some((inner_line, inner_headers));
        while let Some((line, hdrs)) = head.take() {
            if !forward_request(&mut tls, &line, &hdrs, "https", &default_host, &proxy) {
                break;
            }
            head = read_request_head(&mut tls);
        }
        return;
    }

    let mut head = Some((request_line, headers));
    while let Some((line, hdrs)) = head.take() {
        if !forward_request(&mut stream, &line, &hdrs, "http", "", &proxy) {
            return;
        }
        head = read_request_head(&mut stream);
    }
}

/// 对应 `proxy.py::openProxy` 的 RAII 句柄：Drop 时停止监听并清理。
pub struct ProxyHandle {
    pub url: String,
    pub auth: Vec<u8>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl ProxyHandle {
    pub fn start(
        headers: Option<&HashMap<String, String>>,
        read_timeout: Option<u64>,
        report_speed: SpeedCallback,
        wait_for_speed_limit: WaitCallback,
    ) -> Result<Self, String> {
        let mut token_bytes = [0u8; 16];
        getrandom::getrandom(&mut token_bytes).map_err(|error| error.to_string())?;
        let token: String = token_bytes.iter().map(|b| format!("{b:02x}")).collect();
        let clean_headers: HashMap<String, String> = headers
            .map(|map| {
                map.iter()
                    .filter(|(_, value)| !value.trim().is_empty())
                    .map(|(key, value)| (key.clone(), value.trim().to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let source_user_agent = clean_headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("user-agent"))
            .map(|(_, value)| value.clone())
            .unwrap_or_default();
        let auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("gd:{token}"))
        )
        .into_bytes();
        let ssl = create_ssl_context()?;
        let state = Arc::new(ProxyState {
            auth: auth.clone(),
            headers: clean_headers,
            source_user_agent,
            read_timeout,
            report_speed,
            wait_for_speed_limit,
            client: Client::builder()
                .redirect(Policy::none())
                .build()
                .map_err(|error| error.to_string())?,
            ssl,
        });
        // 用真实配置重建带 headers/UA/timeout 的客户端。
        let built = state.build_client()?;
        let state = Arc::new(ProxyState {
            auth: state.auth.clone(),
            headers: state.headers.clone(),
            source_user_agent: state.source_user_agent.clone(),
            read_timeout: state.read_timeout,
            report_speed: state.report_speed.clone(),
            wait_for_speed_limit: state.wait_for_speed_limit.clone(),
            client: built,
            ssl: state.ssl.clone(),
        });
        let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|error| error.to_string())?;
        listener
            .set_nonblocking(true)
            .map_err(|error| error.to_string())?;
        let port = listener
            .local_addr()
            .map_err(|error| error.to_string())?
            .port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let thread_state = state.clone();
        let join = thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let proxy = thread_state.clone();
                        thread::spawn(move || handle_connection(stream, proxy));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        let url = format!("http://gd:{token}@127.0.0.1:{port}");
        Ok(Self {
            url,
            auth,
            stop,
            join: Some(join),
        })
    }
}

impl Drop for ProxyHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::time::Instant;

    fn read_http_response(stream: &mut TcpStream) -> String {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let read = stream.read(&mut chunk).unwrap_or(0);
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
            let text = String::from_utf8_lossy(&buffer);
            if let Some(pos) = text.find("\r\n\r\n") {
                let header = &text[..pos];
                let body = &text[pos + 4..];
                if let Some(length) = header.lines().find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length: ")
                        .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                }) {
                    if body.len() >= length {
                        return text.to_string();
                    }
                } else if text.contains("0\r\n\r\n") {
                    return text.to_string();
                }
            }
        }
        String::from_utf8_lossy(&buffer).to_string()
    }

    fn start_origin() -> (String, Arc<AtomicBool>, JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let join = thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut lines = Vec::new();
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                                break;
                            }
                            lines.push(line);
                        }
                        let has_range = lines
                            .iter()
                            .any(|l| l.to_ascii_lowercase().starts_with("range:"));
                        let has_accept = lines
                            .iter()
                            .any(|l| l.to_ascii_lowercase().starts_with("accept-encoding:"));
                        let body = format!(
                            "range={has_range};accept={has_accept};ua={}",
                            lines
                                .iter()
                                .find(|l| l.to_ascii_lowercase().starts_with("user-agent:"))
                                .map(|l| l.trim().to_string())
                                .unwrap_or_default()
                        );
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: text/plain\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        (format!("http://127.0.0.1:{port}"), stop, join)
    }

    #[test]
    fn proxy_requires_basic_auth_and_forwards_http() {
        let (origin, stop, join) = start_origin();
        let reported = Arc::new(std::sync::Mutex::new(0usize));
        let reported_clone = reported.clone();
        let handle = ProxyHandle::start(
            Some(&HashMap::from([(
                "User-Agent".to_string(),
                "QW-UA".to_string(),
            )])),
            Some(5),
            Arc::new(move |n| *reported_clone.lock().unwrap() += n),
            Arc::new(|| {}),
        )
        .unwrap();
        let port = handle
            .url
            .rsplit(':')
            .next()
            .unwrap()
            .parse::<u16>()
            .unwrap();

        // 无认证 -> 407
        let mut unauthorized = TcpStream::connect(("127.0.0.1", port)).unwrap();
        unauthorized
            .write_all(b"GET http://example.com/ HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n")
            .unwrap();
        let text = read_http_response(&mut unauthorized);
        assert!(text.starts_with("HTTP/1.1 407 Proxy Authentication Required"));
        assert!(text.contains("Proxy-Authenticate: Basic realm=\"gd\""));

        // 带认证 -> 转发并注入 Range 的 identity 编码
        let mut authorized = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let auth = String::from_utf8(handle.auth.clone()).unwrap();
        let request = format!(
            "GET {origin}/file HTTP/1.1\r\nHost: 127.0.0.1\r\nProxy-Authorization: {auth}\r\nRange: bytes=0-3\r\nConnection: close\r\n\r\n"
        );
        authorized.write_all(request.as_bytes()).unwrap();
        let text = read_http_response(&mut authorized);
        assert!(text.starts_with("HTTP/1.1 200 OK"), "{text}");
        assert!(
            text.contains("range=true;accept=true;ua=user-agent: QW-UA"),
            "{text}"
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while *reported.lock().unwrap() == 0 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(*reported.lock().unwrap() > 0);

        // 不支持的方法 -> 405
        let mut invalid = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let request = format!(
            "TRACE {origin}/ HTTP/1.1\r\nHost: 127.0.0.1\r\nProxy-Authorization: {auth}\r\n\r\n"
        );
        invalid.write_all(request.as_bytes()).unwrap();
        let text = read_http_response(&mut invalid);
        assert!(text.starts_with("HTTP/1.1 405 Method Not Allowed"));

        // 无法连接上游 -> 502
        let mut bad = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let request = format!(
            "GET http://127.0.0.1:1/nope HTTP/1.1\r\nHost: 127.0.0.1:1\r\nProxy-Authorization: {auth}\r\nConnection: close\r\n\r\n"
        );
        bad.write_all(request.as_bytes()).unwrap();
        let text = read_http_response(&mut bad);
        assert!(text.starts_with("HTTP/1.1 502 "), "{text}");

        drop(handle);
        stop.store(true, Ordering::SeqCst);
        let _ = join.join();
    }

    #[test]
    fn proxy_token_url_contains_credentials_and_fresh_tokens() {
        let start = Instant::now();
        let one = ProxyHandle::start(None, Some(3), Arc::new(|_| {}), Arc::new(|| {})).unwrap();
        let two = ProxyHandle::start(None, Some(3), Arc::new(|_| {}), Arc::new(|| {})).unwrap();
        assert!(one.url.starts_with("http://gd:"));
        assert!(one.url.contains("@127.0.0.1:"));
        assert_ne!(one.url, two.url);
        assert!(one.auth.starts_with(b"Basic "));
        assert!(start.elapsed().as_secs() < 3);
    }
}
