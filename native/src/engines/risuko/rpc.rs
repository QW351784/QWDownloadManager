//! 1:1 移植自 Risuko `crates/risuko-engine/src/engine/rpc.rs`（MIT，Copyright 2018-present Dr_rOot / 2026-present YueMiyuki）。
//!
//! 阻塞版适配：
//! - hyper/http1 + tokio WebSocket → `std::net::TcpListener` 每连接线程 + 现有阻塞版 `ServerWebSocket`；
//! - 保留 JSON-RPC 认证（`token:` + 常量时间 sha2 比较）、batch、`system.multicall`、
//!   `system.listMethods/listNotifications`、`aria2.*` 命名空间归一化、GET 只读保护、JSONP、
//!   Host/Origin/CORS 策略、PBH 兼容监听器（`RpcCompatMode::Aria2Next`）、敏感选项脱敏、
//!   路径白名单（`rpc_paths`）与网络选项校验；
//! - `risuko-bt::webseed` 公网地址校验在本项目尚无该 crate，以等价的内网/回环/链路本地拒绝规则代替。

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use base64::Engine as _;
use serde_json::{json, Map, Value};

use super::events::{EngineEvent, EventBroadcaster};
use super::manager::{media_downloads_supported, uri_kind, TaskManager, UriKind};
use super::options::EngineOptions;
use super::rpc_paths;
use super::ws::{ServerWebSocket, WsMessage};

const ENGINE_VERSION: &str = concat!("risuko-engine/", env!("CARGO_PKG_VERSION"));
const ARIA2NEXT_PRODUCT: &str = "aria2-next";
const ARIA2NEXT_VERSION: &str = "1.37.0";

const RPC_MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
const RPC_BLOCKED_OPTION_STEM: &str = "risukocompletionscript";
const RPC_BLOCKED_OPTION_NAMES: [&str; 6] = [
    "usenetprofiles",
    "uploadsinkid",
    "risukoseedinplace",
    "risukorpcuntrusted",
    "risukoresumed",
    "risukocookiemirrors",
];
const RPC_SECRET_MASK: &str = "********";
const RPC_SECRET_OPTIONS: [&str; 7] = [
    "ftp-passwd",
    "sftp-passwd",
    "sftp-private-key",
    "sftp-private-key-passphrase",
    "pbh-rpc-secret",
    "rpc-secret",
    "cookie",
];
const NO_SECRET_BLOCKED_GLOBAL_OPTIONS: [&str; 15] = [
    "doh-enable",
    "doh-url",
    "doh-bootstrap",
    "doh-fallback",
    "proxy",
    "all-proxy",
    "http-proxy",
    "https-proxy",
    "ftp-proxy",
    "p2p-proxy",
    "p2p-udp-proxy",
    "no-proxy",
    "p2p-no-proxy",
    "p2p-udp-no-proxy",
    "ed2k-server",
];
const PBH_TASK_STATUS_FIELDS: &[&str] = &[
    "gid",
    "status",
    "totalLength",
    "completedLength",
    "uploadLength",
    "downloadSpeed",
    "uploadSpeed",
    "connections",
    "numSeeders",
    "seeder",
    "infoHash",
    "pieceLength",
    "numPieces",
    "bitfield",
    "errorCode",
    "errorMessage",
    "bittorrent",
];

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

const PBH_METHODS: &[&str] = &[
    "risuko.getVersion",
    "risuko.tellActive",
    "risuko.tellWaiting",
    "risuko.tellStopped",
    "risuko.getPeers",
    "risuko.setBtPeerBlocklist",
    "risuko.getGlobalOption",
    "risuko.changeGlobalOption",
    "risuko.getGlobalStat",
    "system.listMethods",
];

const PBH_READABLE_OPTIONS: &[&str] = &[
    "max-download-limit",
    "max-upload-limit",
    "listen-port",
    "max-overall-upload-limit",
    "max-overall-download-limit",
];

const PBH_WRITABLE_OPTIONS: &[&str] = &[
    "max-overall-upload-limit",
    "max-overall-download-limit",
    "listen-port",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RpcCompatMode {
    Standard,
    Aria2Next,
}

#[derive(Clone)]
struct RpcState {
    manager: Arc<TaskManager>,
    events: EventBroadcaster,
    secret: String,
    session_id: String,
    bind_host: String,
    shutdown: Arc<AtomicBool>,
    compat: RpcCompatMode,
}

pub(crate) struct RpcServer {
    host: String,
    port: u16,
    secret: String,
    session_id: String,
    manager: Arc<TaskManager>,
    events: EventBroadcaster,
    compat: RpcCompatMode,
    shutdown: Arc<AtomicBool>,
    addr: Option<SocketAddr>,
    accept_thread: Option<JoinHandle<()>>,
}

pub(crate) fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    trimmed
        .trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.to_canonical().is_loopback())
}

fn generate_session_id() -> String {
    let bytes = super::task::generate_gid().into_bytes();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl RpcServer {
    pub(crate) fn new(
        host: String,
        port: u16,
        secret: String,
        manager: Arc<TaskManager>,
        events: EventBroadcaster,
    ) -> Self {
        Self::new_with_compat(host, port, secret, manager, events, RpcCompatMode::Standard)
    }

    pub(crate) fn new_with_compat(
        host: String,
        port: u16,
        secret: String,
        manager: Arc<TaskManager>,
        events: EventBroadcaster,
        compat: RpcCompatMode,
    ) -> Self {
        Self {
            host,
            port,
            secret,
            session_id: generate_session_id(),
            manager,
            events,
            compat,
            shutdown: Arc::new(AtomicBool::new(false)),
            addr: None,
            accept_thread: None,
        }
    }

    pub(crate) fn local_addr(&self) -> Option<SocketAddr> {
        self.addr
    }

    pub(crate) fn start(&mut self) -> Result<SocketAddr, String> {
        if self.secret.trim().is_empty() && !is_loopback_host(&self.host) {
            return Err(
                "rpc-secret must be non-empty when rpc-host is not a loopback address".to_string(),
            );
        }
        let listener = TcpListener::bind((self.host.as_str(), self.port)).map_err(|e| {
            format!(
                "Failed to resolve or bind RPC address {}:{}: {e}",
                self.host, self.port
            )
        })?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("Failed to inspect bound RPC address: {e}"))?;
        if self.secret.trim().is_empty() && !addr.ip().to_canonical().is_loopback() {
            return Err(
                "rpc-secret must be non-empty when rpc-host is not a loopback address".to_string(),
            );
        }
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("Failed to configure RPC listener: {e}"))?;
        self.shutdown.store(false, Ordering::Release);
        self.addr = Some(addr);
        let state = RpcState {
            manager: self.manager.clone(),
            events: self.events.clone(),
            secret: self.secret.clone(),
            session_id: self.session_id.clone(),
            bind_host: self.host.clone(),
            shutdown: self.shutdown.clone(),
            compat: self.compat,
        };
        let shutdown = self.shutdown.clone();
        let thread = std::thread::Builder::new()
            .name("risuko-rpc".to_string())
            .spawn(move || {
                while !shutdown.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, peer)) => {
                            let state = state.clone();
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_nodelay(true);
                            let loopback = peer.ip().to_canonical().is_loopback()
                                && stream
                                    .local_addr()
                                    .is_ok_and(|a| a.ip().to_canonical().is_loopback());
                            let _ = std::thread::Builder::new()
                                .name("risuko-rpc-conn".to_string())
                                .spawn(move || {
                                    handle_connection(stream, state, loopback);
                                });
                        }
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(15));
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(50)),
                    }
                }
            })
            .map_err(|e| format!("Failed to spawn RPC accept thread: {e}"))?;
        self.accept_thread = Some(thread);
        Ok(addr)
    }

    pub(crate) fn stop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(thread) = self.accept_thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for RpcServer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Clone)]
struct HttpResponse {
    status: u16,
    body: Vec<u8>,
    content_type: Option<String>,
    headers: Vec<(String, String)>,
}

impl HttpResponse {
    fn text(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            body: body.into(),
            content_type: Some("text/plain; charset=utf-8".into()),
            headers: Vec::new(),
        }
    }

    fn empty(status: u16) -> Self {
        Self {
            status,
            body: Vec::new(),
            content_type: None,
            headers: Vec::new(),
        }
    }

    fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        426 => "Upgrade Required",
        500 => "Internal Server Error",
        101 => "Switching Protocols",
        _ => "OK",
    }
}

fn write_response(stream: &mut TcpStream, resp: &HttpResponse) -> io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        resp.status,
        status_reason(resp.status),
        resp.body.len()
    );
    if let Some(ct) = &resp.content_type {
        head.push_str(&format!("Content-Type: {ct}\r\n"));
    }
    for (name, value) in &resp.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(&resp.body)?;
    stream.flush()
}

fn apply_cors_headers(resp: &mut HttpResponse, state: &RpcState, origin: Option<String>) {
    let allow_origin = if state.secret.is_empty() {
        origin
    } else {
        Some("*".into())
    };
    if let Some(origin) = allow_origin {
        resp.headers
            .push(("Access-Control-Allow-Origin".into(), origin));
    }
    if state.secret.is_empty() {
        resp.headers.push(("Vary".into(), "origin".into()));
    }
}

struct HttpRequest {
    method: String,
    path: String,
    query: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
    websocket_upgrade: bool,
}

fn header<'a>(headers: &'a HashMap<String, String>, name: &str) -> Option<&'a str> {
    headers.get(name).map(String::as_str)
}

fn read_http_request(
    reader: &mut BufReader<TcpStream>,
) -> Result<Option<HttpRequest>, HttpResponse> {
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) => return Ok(None),
        Ok(_) => {}
        Err(_) => return Ok(None),
    }
    let request_line = line.trim_end_matches(['\r', '\n']);
    let mut parts = request_line.split_whitespace();
    let method = match parts.next() {
        Some(m) if !m.is_empty() => m.to_string(),
        _ => return Err(HttpResponse::text(400, "Bad Request")),
    };
    let target = parts.next().unwrap_or("/");
    let (path, query) = target
        .split_once('?')
        .map(|(p, q)| (p.to_string(), q.to_string()))
        .unwrap_or_else(|| (target.to_string(), String::new()));

    let mut headers = HashMap::new();
    loop {
        let mut header_line = String::new();
        match reader.read_line(&mut header_line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => return Err(HttpResponse::text(400, "Bad Request")),
        }
        let trimmed = header_line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
        if headers.len() > 200 {
            return Err(HttpResponse::text(400, "Bad Request"));
        }
    }

    let mut body = Vec::new();
    let is_chunked = header(&headers, "transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    if is_chunked {
        loop {
            let mut size_line = String::new();
            reader
                .read_line(&mut size_line)
                .map_err(|_| HttpResponse::text(400, "Bad Request"))?;
            let size_text = size_line.trim().split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(size_text, 16)
                .map_err(|_| HttpResponse::text(400, "Bad Request"))?;
            if size == 0 {
                loop {
                    let mut trailer = String::new();
                    let _ = reader.read_line(&mut trailer);
                    if trailer.trim().is_empty() {
                        break;
                    }
                }
                break;
            }
            if body.len().saturating_add(size) > RPC_MAX_BODY_BYTES {
                return Err(HttpResponse::text(
                    413,
                    "Request body exceeds maximum allowed size",
                ));
            }
            let start = body.len();
            body.resize(start + size, 0);
            reader
                .read_exact(&mut body[start..])
                .map_err(|_| HttpResponse::text(400, "Bad Request"))?;
            let mut crlf = [0u8; 2];
            reader
                .read_exact(&mut crlf)
                .map_err(|_| HttpResponse::text(400, "Bad Request"))?;
        }
    } else if let Some(raw_len) = header(&headers, "content-length") {
        let len: usize = raw_len
            .trim()
            .parse()
            .map_err(|_| HttpResponse::text(400, "Bad Request"))?;
        if len > RPC_MAX_BODY_BYTES {
            return Err(HttpResponse::text(
                413,
                "Request body exceeds maximum allowed size",
            ));
        }
        body.resize(len, 0);
        reader
            .read_exact(&mut body)
            .map_err(|_| HttpResponse::text(400, "Bad Request"))?;
    }

    let websocket_upgrade = header(&headers, "upgrade")
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
        && header(&headers, "connection")
            .is_some_and(|v| v.to_ascii_lowercase().contains("upgrade"));
    Ok(Some(HttpRequest {
        method,
        path,
        query,
        headers,
        body,
        websocket_upgrade,
    }))
}

fn handle_connection(stream: TcpStream, state: RpcState, loopback: bool) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let write_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut reader = BufReader::new(stream);
    let mut writer = write_stream;
    let req = match read_http_request(&mut reader) {
        Ok(Some(req)) => req,
        Ok(None) => return,
        Err(resp) => {
            let _ = write_response(&mut writer, &resp);
            return;
        }
    };

    if let Some(host) = header(&req.headers, "host") {
        if !host_header_allowed(host, &state.bind_host) {
            let _ = write_response(
                &mut writer,
                &HttpResponse::text(403, "Forbidden: invalid Host header"),
            );
            return;
        }
    }
    let origin = header(&req.headers, "origin").map(str::to_string);
    let local_app = loopback && origin.as_deref().is_some_and(local_app_origin);
    let blocked = state.secret.is_empty() && !local_app && browser_request_blocked(&req.headers);
    let allowed_origin = origin.clone().filter(|_| !blocked);

    if req.method == "OPTIONS" {
        let allow_headers = header(&req.headers, "access-control-request-headers")
            .unwrap_or("*")
            .to_string();
        let mut resp = HttpResponse::empty(200)
            .with_header("Access-Control-Allow-Methods", "GET, POST, OPTIONS")
            .with_header("Access-Control-Allow-Headers", &allow_headers)
            .with_header("Access-Control-Max-Age", "1728000");
        apply_cors_headers(&mut resp, &state, allowed_origin);
        let _ = write_response(&mut writer, &resp);
        return;
    }

    if blocked {
        let mut resp =
            HttpResponse::text(403, "Forbidden: cross-origin requests need an rpc-secret");
        apply_cors_headers(&mut resp, &state, allowed_origin);
        let _ = write_response(&mut writer, &resp);
        return;
    }

    if req.method == "GET" && req.path == "/jsonrpc" && req.websocket_upgrade {
        let Some(ws_key) = header(&req.headers, "sec-websocket-key")
            .map(str::trim)
            .filter(|k| !k.is_empty())
        else {
            let _ = write_response(
                &mut writer,
                &HttpResponse::text(400, "Missing Sec-WebSocket-Key"),
            );
            return;
        };
        use sha1::{Digest, Sha1};
        let mut sha = Sha1::new();
        sha.update(ws_key.as_bytes());
        sha.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
        let accept = base64::engine::general_purpose::STANDARD.encode(sha.finalize());
        let response = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        if writer.write_all(response.as_bytes()).is_err() || writer.flush().is_err() {
            return;
        }
        let _ = writer.set_read_timeout(None);
        let _ = writer.set_write_timeout(None);
        // BufReader 可能已预读客户端帧；用内存中剩余字节 + 原流拼接给 WebSocket 读侧。
        let buffered = reader.buffer().to_vec();
        let raw = reader.into_inner();
        let mut rx = state.events.subscribe();
        handle_ws_connection(state, writer, raw, buffered, &mut rx);
        return;
    }

    let mut resp = route_http_request(&state, &req, &reader);
    apply_cors_headers(&mut resp, &state, allowed_origin);
    let _ = write_response(&mut writer, &resp);
}

struct PrefixedStream {
    prefix: Vec<u8>,
    pos: usize,
    inner: TcpStream,
}

impl Read for PrefixedStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos < self.prefix.len() {
            let n = (self.prefix.len() - self.pos).min(buf.len());
            buf[..n].copy_from_slice(&self.prefix[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        self.inner.read(buf)
    }
}

impl Write for PrefixedStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn handle_ws_connection(
    state: RpcState,
    stream: TcpStream,
    raw: TcpStream,
    buffered: Vec<u8>,
    event_rx: &mut Receiver<EngineEvent>,
) {
    let mut aria2_namespace = matches!(state.compat, RpcCompatMode::Aria2Next);
    let mut ws_authenticated = state.secret.is_empty();
    let reader_stream = match raw.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut writer_ws = ServerWebSocket::new(stream);
    let (msg_tx, msg_rx) = mpsc::channel::<Option<io::Result<WsMessage>>>();
    let _ = std::thread::Builder::new()
        .name("risuko-rpc-ws-read".to_string())
        .spawn(move || {
            let mut reader_ws = ServerWebSocket::new(PrefixedStream {
                prefix: buffered,
                pos: 0,
                inner: reader_stream,
            });
            loop {
                let msg = reader_ws.next_message();
                let done =
                    msg.is_none() || matches!(msg, Some(Ok(WsMessage::Close(_))) | Some(Err(_)));
                if msg_tx.send(msg).is_err() || done {
                    break;
                }
            }
        });

    loop {
        if state.shutdown.load(Ordering::Acquire) {
            break;
        }
        let mut progressed = false;
        loop {
            match msg_rx.try_recv() {
                Ok(Some(Ok(WsMessage::Text(text)))) => {
                    progressed = true;
                    let response = match serde_json::from_str::<Value>(&text) {
                        Ok(parsed) => {
                            aria2_namespace = aria2_namespace || uses_aria2_namespace(&parsed);
                            if !ws_authenticated && request_passes_auth(&state.secret, &parsed) {
                                ws_authenticated = true;
                            }
                            handle_rpc_value(&state, parsed)
                        }
                        Err(_) => Some(rpc_error(Value::Null, PARSE_ERROR, "Parse error")),
                    };
                    if let Some(response) = response {
                        let text = serde_json::to_string(&response).unwrap_or_default();
                        if writer_ws.send_text(&text).is_err() {
                            return;
                        }
                    }
                }
                Ok(Some(Ok(WsMessage::Ping(payload)))) => {
                    progressed = true;
                    if writer_ws.send_pong(&payload).is_err() {
                        return;
                    }
                }
                Ok(Some(Ok(WsMessage::Close(_)))) | Ok(None) => return,
                Ok(Some(Err(_))) => return,
                Ok(Some(Ok(_))) => {}
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }
        loop {
            match event_rx.try_recv() {
                Ok(event) => {
                    progressed = true;
                    if ws_authenticated {
                        let notification = event.to_notification(aria2_namespace);
                        let text = serde_json::to_string(&notification).unwrap_or_default();
                        if writer_ws.send_text(&text).is_err() {
                            return;
                        }
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }
        if !progressed {
            match msg_rx.recv_timeout(Duration::from_millis(20)) {
                Ok(Some(Ok(msg))) => {
                    // 把刚取出的消息放回：简化处理为直接处理一次文本/控制帧。
                    match msg {
                        WsMessage::Text(text) => {
                            let response = match serde_json::from_str::<Value>(&text) {
                                Ok(parsed) => {
                                    aria2_namespace =
                                        aria2_namespace || uses_aria2_namespace(&parsed);
                                    if !ws_authenticated
                                        && request_passes_auth(&state.secret, &parsed)
                                    {
                                        ws_authenticated = true;
                                    }
                                    handle_rpc_value(&state, parsed)
                                }
                                Err(_) => Some(rpc_error(Value::Null, PARSE_ERROR, "Parse error")),
                            };
                            if let Some(response) = response {
                                let text = serde_json::to_string(&response).unwrap_or_default();
                                if writer_ws.send_text(&text).is_err() {
                                    return;
                                }
                            }
                        }
                        WsMessage::Ping(payload) => {
                            if writer_ws.send_pong(&payload).is_err() {
                                return;
                            }
                        }
                        WsMessage::Close(_) => return,
                        _ => {}
                    }
                }
                Ok(Some(Ok(_))) => {}
                Ok(Some(Err(_))) | Ok(None) => return,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

fn route_http_request(
    state: &RpcState,
    req: &HttpRequest,
    _reader: &BufReader<TcpStream>,
) -> HttpResponse {
    match (req.path.as_str(), req.method.as_str()) {
        ("/jsonrpc", "POST") => handle_http_post(state, &req.body),
        ("/jsonrpc", "GET") => handle_get_query(state, &req.query),
        ("/", "POST") if matches!(state.compat, RpcCompatMode::Aria2Next) => {
            handle_http_post(state, &req.body)
        }
        ("/jsonrpc", _) => HttpResponse::empty(405),
        ("/", _) if matches!(state.compat, RpcCompatMode::Aria2Next) => HttpResponse::empty(405),
        _ => HttpResponse::empty(404),
    }
}

fn local_app_origin(origin: &str) -> bool {
    let Ok(url) = url::Url::parse(origin) else {
        return false;
    };
    if url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || !matches!(url.path(), "" | "/")
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return false;
    }
    match url.scheme() {
        "http" | "https" => url.host_str() == Some("tauri.localhost"),
        "chrome-extension"
        | "moz-extension"
        | "safari-web-extension"
        | "safari-extension"
        | "extension"
        | "ms-browser-extension"
        | "tauri"
        | "risuko"
        | "app" => true,
        _ => false,
    }
}

fn browser_request_blocked(headers: &HashMap<String, String>) -> bool {
    if let Some(origin) = header(headers, "origin") {
        return !origin_allowed_without_secret(origin);
    }
    header(headers, "sec-fetch-site").is_some_and(|v| v.eq_ignore_ascii_case("cross-site"))
}

fn origin_allowed_without_secret(origin: &str) -> bool {
    let origin = origin.trim();
    if origin.eq_ignore_ascii_case("null") {
        return false;
    }
    let Some((scheme, rest)) = origin.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return scheme.eq_ignore_ascii_case("risuko");
    }
    let authority = rest.split('/').next().unwrap_or("");
    let host = host_hostname(authority);
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn method_is_read_only(method: &str) -> bool {
    matches!(
        normalize_method(method).as_ref(),
        "risuko.tellStatus"
            | "risuko.tellActive"
            | "risuko.tellWaiting"
            | "risuko.tellStopped"
            | "risuko.getGlobalStat"
            | "risuko.getVersion"
            | "risuko.getSessionInfo"
            | "risuko.getUris"
            | "risuko.getFiles"
            | "risuko.getServers"
            | "risuko.getPeers"
            | "risuko.getOption"
            | "risuko.getGlobalOption"
            | "risuko.listRoutingRules"
            | "risuko.resolveRouting"
            | "system.listMethods"
            | "system.listNotifications"
    )
}

fn request_is_read_only(request: &Value) -> bool {
    let Some(method) = request.get("method").and_then(Value::as_str) else {
        return true;
    };
    if method == "system.multicall" {
        let Some(params) = request.get("params").and_then(Value::as_array) else {
            return true;
        };
        return multicall_methods_slice(params).iter().all(|call| {
            call.get("methodName")
                .and_then(Value::as_str)
                .is_some_and(method_is_read_only)
        });
    }
    method_is_read_only(method)
}

fn host_header_allowed(host_header: &str, bind_host: &str) -> bool {
    let hostname = host_hostname(host_header);
    if hostname.is_empty() || hostname.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if hostname.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    let bind_hostname = host_hostname(bind_host);
    !bind_hostname.is_empty() && hostname.eq_ignore_ascii_case(bind_hostname)
}

fn host_hostname(host_header: &str) -> &str {
    let h = host_header.trim();
    if let Some(rest) = h.strip_prefix('[') {
        return rest.split(']').next().unwrap_or("");
    }
    h.rsplit_once(':').map(|(name, _)| name).unwrap_or(h)
}

fn handle_rpc_value(state: &RpcState, parsed: Value) -> Option<Value> {
    match parsed {
        Value::Array(batch) if batch.is_empty() => {
            Some(rpc_error(Value::Null, INVALID_REQUEST, "Invalid Request"))
        }
        Value::Array(batch) => {
            let mut results = Vec::with_capacity(batch.len());
            for item in batch {
                if let Some(r) = process_single_request(state, item) {
                    results.push(r);
                }
            }
            (!results.is_empty()).then_some(Value::Array(results))
        }
        Value::Object(_) => process_single_request(state, parsed),
        _ => Some(rpc_error(Value::Null, INVALID_REQUEST, "Invalid Request")),
    }
}

fn handle_http_post(state: &RpcState, body: &[u8]) -> HttpResponse {
    let parsed = match serde_json::from_slice::<Value>(body) {
        Ok(v) => v,
        Err(_) => {
            let err = rpc_error(Value::Null, PARSE_ERROR, "Parse error");
            return json_rpc_response(err);
        }
    };
    match handle_rpc_value(state, parsed) {
        Some(resp) => json_rpc_response(resp),
        None => HttpResponse::empty(204),
    }
}

fn handle_get_query(state: &RpcState, query_str: &str) -> HttpResponse {
    let params: HashMap<String, String> = url::form_urlencoded::parse(query_str.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let method = params.get("method").map(String::as_str).unwrap_or("");
    let id = params
        .get("id")
        .map(|s| Value::String(s.clone()))
        .unwrap_or(Value::Null);
    let callback = params
        .get("jsoncallback")
        .filter(|_| !state.secret.is_empty())
        .cloned();
    let guard_get = state.secret.is_empty();
    let rpc_params = if let Some(encoded) = params.get("params") {
        decode_get_params(encoded)
    } else {
        Value::Array(Vec::new())
    };

    if method.is_empty() && id == Value::Null {
        if let Value::Array(batch) = rpc_params {
            if batch.is_empty() {
                return json_rpc_response(rpc_error(
                    Value::Null,
                    INVALID_REQUEST,
                    "Invalid Request",
                ));
            }
            let mut results = Vec::with_capacity(batch.len());
            for item in batch {
                if guard_get && !request_is_read_only(&item) {
                    results.push(get_forbidden_error(item.get("id").cloned()));
                    continue;
                }
                if let Some(r) = process_single_request(state, item) {
                    results.push(r);
                }
            }
            return maybe_jsonp(Value::Array(results), callback);
        }
    }

    let request = json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": rpc_params,
        "id": id,
    });
    if guard_get && !request_is_read_only(&request) {
        return json_rpc_response(get_forbidden_error(Some(id)));
    }
    let response = process_single_request(state, request).unwrap_or(Value::Null);
    maybe_jsonp(response, callback)
}

fn get_forbidden_error(id: Option<Value>) -> Value {
    rpc_error(
        id.unwrap_or(Value::Null),
        1,
        "State-changing methods over GET need an rpc-secret",
    )
}

fn decode_get_params(encoded: &str) -> Value {
    use base64::engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD};
    let bytes = STANDARD
        .decode(encoded)
        .or_else(|_| URL_SAFE.decode(encoded))
        .or_else(|_| URL_SAFE_NO_PAD.decode(encoded));
    match bytes {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(s) => serde_json::from_str::<Value>(&s).unwrap_or(Value::Array(Vec::new())),
            Err(_) => Value::Array(Vec::new()),
        },
        Err(_) => Value::Array(Vec::new()),
    }
}

fn json_rpc_response(body: Value) -> HttpResponse {
    let json_str = serde_json::to_string(&body).unwrap_or_default();
    HttpResponse {
        status: 200,
        body: json_str.into_bytes(),
        content_type: Some("application/json-rpc".into()),
        headers: Vec::new(),
    }
}

fn maybe_jsonp(body: Value, callback: Option<String>) -> HttpResponse {
    let safe_cb: String = callback
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_' || *c == '.')
        .collect();
    if safe_cb.is_empty() {
        return json_rpc_response(body);
    }
    let json_str = serde_json::to_string(&body).unwrap_or_default();
    HttpResponse {
        status: 200,
        body: format!("{safe_cb}({json_str});").into_bytes(),
        content_type: Some("text/javascript".into()),
        headers: Vec::new(),
    }
}

fn uses_aria2_namespace(request: &Value) -> bool {
    match request {
        Value::Array(batch) => batch.iter().any(uses_aria2_namespace),
        _ => request
            .get("method")
            .and_then(Value::as_str)
            .is_some_and(|method| method.starts_with("aria2.")),
    }
}

fn request_passes_auth(secret: &str, value: &Value) -> bool {
    if secret.is_empty() {
        return true;
    }
    match value {
        Value::Array(batch) => batch.iter().any(|item| request_passes_auth(secret, item)),
        Value::Object(obj) => {
            let method = obj.get("method").and_then(Value::as_str).unwrap_or("");
            let params = obj
                .get("params")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if method == "system.multicall" {
                multicall_methods_slice(params).iter().any(|call| {
                    call.get("params")
                        .and_then(Value::as_array)
                        .and_then(|arr| arr.first())
                        .and_then(Value::as_str)
                        .and_then(|s| s.strip_prefix("token:"))
                        .is_some_and(|tok| secret_eq(tok, secret))
                })
            } else {
                params
                    .first()
                    .and_then(Value::as_str)
                    .and_then(|s| s.strip_prefix("token:"))
                    .is_some_and(|tok| secret_eq(tok, secret))
            }
        }
        _ => false,
    }
}

fn process_single_request(state: &RpcState, mut request: Value) -> Option<Value> {
    let id = request.get_mut("id").map(Value::take);
    let params = request.get_mut("params").map(Value::take);
    let method = match request.get("method").and_then(|v| v.as_str()) {
        Some(m) if !m.is_empty() => m.to_string(),
        _ => {
            return Some(rpc_error(
                id.unwrap_or(Value::Null),
                INVALID_REQUEST,
                "Invalid Request",
            ));
        }
    };
    let params = params.unwrap_or(Value::Array(Vec::new()));
    let params_vec = match params {
        Value::Array(v) => v,
        Value::Object(_) => {
            return Some(rpc_error(
                id.unwrap_or(Value::Null),
                INVALID_PARAMS,
                "Named params not supported",
            ));
        }
        other => vec![other],
    };
    let (authed_params, auth_ok) = if method == "system.multicall" {
        (params_vec, true)
    } else {
        check_auth(&state.secret, params_vec)
    };
    if !auth_ok {
        return Some(rpc_error(id.unwrap_or(Value::Null), 1, "Unauthorized"));
    }
    let normalized = normalize_method(&method).into_owned();
    let result = dispatch_method(state, &normalized, authed_params);
    let id = match id {
        Some(v) => v,
        None => return None,
    };
    Some(match result {
        Ok(value) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": value,
        }),
        Err(RpcError { code, message }) => rpc_error(id, code, &message),
    })
}

fn check_auth(secret: &str, mut params: Vec<Value>) -> (Vec<Value>, bool) {
    if secret.is_empty() {
        if let Some(first) = params.first() {
            if let Some(s) = first.as_str() {
                if s.starts_with("token:") {
                    params.remove(0);
                }
            }
        }
        return (params, true);
    }
    if let Some(first) = params.first() {
        if let Some(token_str) = first.as_str() {
            if let Some(provided) = token_str.strip_prefix("token:") {
                if secret_eq(provided, secret) {
                    params.remove(0);
                    return (params, true);
                }
            }
        }
    }
    (params, false)
}

fn secret_eq(provided: &str, secret: &str) -> bool {
    use sha2::{Digest, Sha256};
    let a = Sha256::digest(provided.as_bytes());
    let b = Sha256::digest(secret.as_bytes());
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn normalize_method(method: &str) -> std::borrow::Cow<'_, str> {
    if let Some(suffix) = method.strip_prefix("aria2.") {
        std::borrow::Cow::Owned(format!("risuko.{suffix}"))
    } else {
        std::borrow::Cow::Borrowed(method)
    }
}

fn multicall_methods_index(params: &[Value]) -> Option<usize> {
    if params.first().is_some_and(Value::is_array) {
        return Some(0);
    }
    if params
        .first()
        .and_then(Value::as_str)
        .is_some_and(|s| s.starts_with("token:"))
        && params.get(1).is_some_and(Value::is_array)
    {
        return Some(1);
    }
    None
}

fn multicall_methods_slice(params: &[Value]) -> &[Value] {
    multicall_methods_index(params)
        .and_then(|idx| params.get(idx))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn take_multicall_methods(mut params: Vec<Value>) -> Vec<Value> {
    let Some(idx) = multicall_methods_index(&params) else {
        return Vec::new();
    };
    match params.swap_remove(idx) {
        Value::Array(methods) => methods,
        _ => Vec::new(),
    }
}

#[derive(Debug)]
struct RpcError {
    code: i64,
    message: String,
}

impl From<String> for RpcError {
    fn from(message: String) -> Self {
        Self { code: 1, message }
    }
}

fn invalid_params(message: String) -> RpcError {
    RpcError {
        code: INVALID_PARAMS,
        message,
    }
}

fn task_options(params: &[Value], index: usize) -> Map<String, Value> {
    let mut options = params
        .get(index)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    strip_blocked_options(&mut options);
    drop_masked_secrets(&mut options);
    options
}

fn is_blocked_option(key: &str) -> bool {
    if !key.is_ascii() {
        return true;
    }
    let folded: String = key
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    folded.starts_with(RPC_BLOCKED_OPTION_STEM)
        || RPC_BLOCKED_OPTION_NAMES.contains(&folded.as_str())
}

fn strip_blocked_options(options: &mut Map<String, Value>) {
    options.retain(|key, _| !is_blocked_option(key));
}

fn drop_masked_secrets(options: &mut Map<String, Value>) {
    options.retain(|key, value| {
        !(RPC_SECRET_OPTIONS.contains(&key.as_str()) && value.as_str() == Some(RPC_SECRET_MASK))
    });
}

fn redact_url_credentials(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(mut parsed) = url::Url::parse(trimmed) {
        if !parsed.username().is_empty() || parsed.password().is_some() {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            return parsed.to_string();
        }
        return raw.to_string();
    }
    let scheme_end = trimmed.find("://").map(|i| i + 3).unwrap_or(0);
    let rest = &trimmed[scheme_end..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    match authority.rfind('@') {
        Some(at) => format!("{}{}", &trimmed[..scheme_end], &rest[at + 1..]),
        None => raw.to_string(),
    }
}

fn redact_header_line(line: &str) -> String {
    let Some((name, _)) = line.split_once(':') else {
        return line.to_string();
    };
    let lower = name.trim().to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "authorization" | "proxy-authorization" | "cookie"
    ) {
        format!("{}: {}", name.trim(), RPC_SECRET_MASK)
    } else {
        line.to_string()
    }
}

fn redact_header_value(value: &mut Value) {
    match value {
        Value::String(s) => {
            let redacted = s
                .lines()
                .map(redact_header_line)
                .collect::<Vec<_>>()
                .join("\n");
            *s = redacted;
        }
        Value::Array(items) => {
            for item in items {
                if let Value::String(s) = item {
                    *s = redact_header_line(s);
                }
            }
        }
        _ => {}
    }
}

fn redact_proxy_value(value: &mut Value) {
    match value {
        Value::String(s) => {
            if !s.trim().is_empty() {
                *s = redact_url_credentials(s);
            }
        }
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if k.eq_ignore_ascii_case("server")
                    || k.to_ascii_lowercase().contains("proxy")
                    || v.is_object()
                {
                    redact_proxy_value(v);
                }
            }
        }
        _ => {}
    }
}

fn mask_secret_options(mut options: Value) -> Value {
    if let Value::Object(map) = &mut options {
        for key in RPC_SECRET_OPTIONS {
            let Some(value) = map.get_mut(key) else {
                continue;
            };
            let secret = match value {
                Value::String(text) if key == "sftp-private-key" => {
                    super::ftp::is_pasted_private_key(text)
                }
                Value::String(text) => !text.is_empty(),
                _ => true,
            };
            if secret {
                *value = Value::String(RPC_SECRET_MASK.into());
            }
        }
        if let Some(header) = map.get_mut("header") {
            redact_header_value(header);
        }
        for (key, value) in map.iter_mut() {
            let lower = key.to_ascii_lowercase();
            if lower == "proxy" || lower.ends_with("-proxy") {
                redact_proxy_value(value);
            }
        }
    }
    options
}

fn redact_uri_entry(entry: &mut Value) {
    if let Value::String(s) = entry {
        *s = redact_url_credentials(s);
        return;
    }
    for key in ["uri", "currentUri"] {
        if let Some(cleaned) = entry
            .get(key)
            .and_then(Value::as_str)
            .map(redact_url_credentials)
        {
            if let Some(slot) = entry.get_mut(key) {
                *slot = Value::String(cleaned);
            }
        }
    }
}

fn redact_file_path(map: &mut Map<String, Value>) {
    if let Some(raw) = map.get("path").and_then(Value::as_str) {
        if let Ok(mut parsed) = url::Url::parse(raw.trim()) {
            if !parsed.username().is_empty() || parsed.password().is_some() {
                let _ = parsed.set_username("");
                let _ = parsed.set_password(None);
                map.insert("path".to_string(), Value::String(parsed.to_string()));
            }
        }
    }
}

fn redact_task_value(mut value: Value) -> Value {
    match &mut value {
        Value::Array(items) => {
            for item in items.iter_mut() {
                let taken = std::mem::replace(item, Value::Null);
                *item = redact_task_value(taken);
            }
        }
        Value::Object(map) => {
            if let Some(Value::Array(files)) = map.get_mut("files") {
                for file in files.iter_mut() {
                    if let Some(file_map) = file.as_object_mut() {
                        redact_file_path(file_map);
                        if let Some(Value::Array(uris)) = file_map.get_mut("uris") {
                            for u in uris.iter_mut() {
                                redact_uri_entry(u);
                            }
                        }
                    }
                }
            }
            if let Some(Value::Array(uris)) = map.get_mut("uris") {
                for u in uris.iter_mut() {
                    redact_uri_entry(u);
                }
            }
            if let Some(Value::Array(servers)) = map.get_mut("servers") {
                for s in servers.iter_mut() {
                    redact_uri_entry(s);
                }
            }
            redact_file_path(map);
            if map.contains_key("uri") || map.contains_key("currentUri") {
                redact_uri_entry(&mut value);
            }
        }
        _ => {}
    }
    value
}

fn filter_pbh_tasks(value: Value) -> Value {
    let Value::Array(items) = value else {
        return value;
    };
    Value::Array(
        items
            .into_iter()
            .map(|item| match item {
                Value::Object(mut map) => {
                    map.retain(|k, _| PBH_TASK_STATUS_FIELDS.contains(&k.as_str()));
                    if let Some(Value::Object(bt)) = map.get_mut("bittorrent") {
                        bt.retain(|k, _| k == "info");
                        if let Some(Value::Object(info)) = bt.get_mut("info") {
                            info.retain(|k, _| k == "name");
                        }
                    }
                    Value::Object(map)
                }
                other => other,
            })
            .collect(),
    )
}

fn is_public_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_documentation())
        }
        std::net::IpAddr::V6(v6) => {
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || ((v6.segments()[0] & 0xfe00) == 0xfc00)
                || ((v6.segments()[0] & 0xffc0) == 0xfe80))
        }
    }
}

fn is_public_host(host: &str) -> bool {
    let host = host.trim().trim_matches(['[', ']']).to_ascii_lowercase();
    if host.is_empty()
        || host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
    {
        return false;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(ip) => is_public_ip(ip),
        Err(_) => true,
    }
}

fn is_allowed_public_url(parsed: &url::Url) -> bool {
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    parsed.host_str().is_some_and(is_public_host)
}

fn validate_rpc_network_options(
    opts: &Map<String, Value>,
    secret_empty: bool,
    allow_any_dir: bool,
) -> Result<(), RpcError> {
    if secret_empty {
        if let Some(key) = opts
            .keys()
            .find(|key| NO_SECRET_BLOCKED_GLOBAL_OPTIONS.contains(&key.as_str()))
        {
            return Err(invalid_params(format!(
                "Changing {key} over RPC requires rpc-secret to be configured"
            )));
        }
    }
    if allow_any_dir {
        return Ok(());
    }
    if let Some(val) = opts.get("doh-url") {
        let raw = val
            .as_str()
            .ok_or_else(|| invalid_params("doh-url must be a string".into()))?
            .trim();
        if !raw.is_empty() {
            let parsed = url::Url::parse(raw)
                .map_err(|e| invalid_params(format!("Invalid doh-url: {e}")))?;
            if parsed.scheme() != "https" || !is_allowed_public_url(&parsed) {
                return Err(invalid_params(
                    "doh-url must be a public https:// endpoint".into(),
                ));
            }
        }
    }
    if let Some(val) = opts.get("doh-bootstrap") {
        let raw = val
            .as_str()
            .ok_or_else(|| invalid_params("doh-bootstrap must be a string".into()))?
            .trim();
        for entry in raw
            .split([',', ' ', '\t', '\r', '\n'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let ip: std::net::IpAddr = entry
                .parse()
                .map_err(|_| invalid_params(format!("Invalid doh-bootstrap IP entry: {entry}")))?;
            if !is_public_ip(ip) {
                return Err(invalid_params(format!(
                    "doh-bootstrap entry must be a public IP: {entry}"
                )));
            }
        }
    }
    if let Some(val) = opts.get("ed2k-server") {
        let raw = val
            .as_str()
            .ok_or_else(|| invalid_params("ed2k-server must be a string".into()))?
            .trim();
        for entry in raw
            .split([',', '\r', '\n'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let probe = format!("http://{entry}");
            let parsed = url::Url::parse(&probe)
                .map_err(|_| invalid_params(format!("Invalid ed2k-server entry: {entry}")))?;
            if !is_allowed_public_url(&parsed) {
                return Err(invalid_params(format!(
                    "ed2k-server entry must be a public host: {entry}"
                )));
            }
        }
    }
    Ok(())
}

fn current_options(state: &RpcState) -> EngineOptions {
    let global = match state.manager.get_global_option() {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    EngineOptions { global }
}

fn stamp_rpc_untrusted(state: &RpcState, options: &mut Map<String, Value>) {
    let current = current_options(state);
    if !rpc_paths::allows_any_dir(&current) {
        options.insert("risuko-rpc-untrusted".into(), Value::Bool(true));
    }
}

fn refuse_saved_login(options: &Map<String, Value>) -> Result<(), RpcError> {
    if options.contains_key(super::saved_login::OPTION) {
        Err(invalid_params(format!(
            "{} can only be set from the app",
            super::saved_login::OPTION
        )))
    } else {
        Ok(())
    }
}

fn check_save_options(state: &RpcState, options: &Map<String, Value>) -> Result<(), RpcError> {
    refuse_saved_login(options)?;
    let names_a_path = ["dir", "out"]
        .into_iter()
        .chain(rpc_paths::FILE_OPTIONS)
        .any(|key| options.contains_key(key));
    let current = current_options(state);
    let allow_any_dir = rpc_paths::allows_any_dir(&current);
    validate_rpc_network_options(options, state.secret.is_empty(), allow_any_dir)?;
    if !names_a_path || allow_any_dir {
        return Ok(());
    }
    rpc_paths::check_file_options(options).map_err(invalid_params)?;
    rpc_paths::check_task_options(options, &rpc_paths::allowed_roots(&current))
        .map_err(invalid_params)
}

fn check_task_patch(state: &RpcState, patch: &super::task::TaskPatch) -> Result<(), RpcError> {
    let mut fields = Map::new();
    if let Some(dir) = &patch.dir {
        fields.insert("dir".into(), Value::String(dir.clone()));
    }
    if let Some(out) = &patch.out {
        fields.insert("out".into(), Value::String(out.clone()));
    }
    check_save_options(state, &fields)?;
    match &patch.options {
        Some(options) => check_save_options(state, options),
        None => Ok(()),
    }
}

fn check_routing_rule(
    state: &RpcState,
    rule: &super::routing::TaskRoutingRule,
) -> Result<(), RpcError> {
    let current = current_options(state);
    if rpc_paths::allows_any_dir(&current) {
        return Ok(());
    }
    rpc_paths::check_save_dir(&rule.dir, &rpc_paths::download_roots(&current))
        .map_err(invalid_params)
}

fn keeps_stored_dir(state: &RpcState, rule: &super::routing::TaskRoutingRule) -> bool {
    state
        .manager
        .list_routing_rules()
        .into_iter()
        .find(|stored| stored.id == rule.id)
        .is_some_and(|stored| stored.dir == rule.dir)
}

fn decode_base64(data: &str) -> Result<Vec<u8>, RpcError> {
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|e| RpcError::from(format!("Invalid base64: {e}")))
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

fn dispatch_method(state: &RpcState, method: &str, params: Vec<Value>) -> Result<Value, RpcError> {
    if state.compat == RpcCompatMode::Aria2Next && !PBH_METHODS.contains(&method) {
        return Err(RpcError {
            code: METHOD_NOT_FOUND,
            message: format!("Method not available on this listener: {method}"),
        });
    }

    match method {
        "risuko.addUri" => {
            let uris = params
                .first()
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if uris.is_empty() {
                return Err("URI required".to_string().into());
            }
            let mut options = task_options(&params, 1);
            check_save_options(state, &options)?;
            stamp_rpc_untrusted(state, &mut options);
            let manager = &state.manager;
            let gid = if uris.len() == 1 {
                match uri_kind(&uris[0], &options) {
                    UriKind::Http | UriKind::Magnet => manager.add_http_task(uris, options)?,
                    UriKind::M3u8 => manager.add_m3u8_task(&uris[0], options)?,
                    UriKind::Ed2k => manager.add_ed2k_task(&uris[0], options)?,
                    UriKind::Ftp => manager.add_ftp_task(&uris[0], options)?,
                    UriKind::Media => {
                        if !media_downloads_supported() {
                            return Err("task.media-unsupported-android".to_string().into());
                        }
                        if !super::media::is_http_media_url(&uris[0]) {
                            return Err(invalid_params(
                                "Media URL must use http or https".to_string(),
                            ));
                        }
                        manager.add_media_task(&uris[0], options)?
                    }
                    UriKind::LegacyP2p(_) => {
                        return Err("This kind of link cannot be added over RPC"
                            .to_string()
                            .into());
                    }
                }
            } else if uris
                .iter()
                .all(|uri| uri_kind(uri, &options) == UriKind::Http)
            {
                manager.add_http_task(uris, options)?
            } else {
                return Err("Several addresses in one addUri call are mirrors of one file and must all be http or https".to_string().into());
            };
            Ok(Value::String(gid))
        }

        "risuko.addMedia" => {
            let uri = params
                .first()
                .and_then(|v| v.as_str())
                .ok_or_else(|| RpcError::from("Media URL required".to_string()))?
                .trim();
            if uri.is_empty() {
                return Err(RpcError::from("Media URL required".to_string()));
            }
            let mut options = task_options(&params, 1);
            check_save_options(state, &options)?;
            if !super::media::is_http_media_url(uri) {
                return Err(invalid_params(
                    "Media URL must use http or https".to_string(),
                ));
            }
            if !super::media::is_media_uri(uri) && !super::media::is_force_ytdlp(&options) {
                return Err(RpcError::from("Not a supported media URL".to_string()));
            }
            stamp_rpc_untrusted(state, &mut options);
            let gid = state.manager.add_media_task(uri, options)?;
            Ok(Value::String(gid))
        }

        "risuko.addTorrent" => {
            let torrent_b64 = params
                .first()
                .and_then(|v| v.as_str())
                .ok_or_else(|| RpcError::from("Torrent data required".to_string()))?;
            let torrent_data = decode_base64(torrent_b64)?;
            let mut options = task_options(&params, 2);
            check_save_options(state, &options)?;
            stamp_rpc_untrusted(state, &mut options);
            let gid = state.manager.add_torrent_task(torrent_data, options)?;
            Ok(Value::String(gid))
        }

        "risuko.addMetalink" => {
            let metalink_b64 = params
                .first()
                .and_then(|v| v.as_str())
                .ok_or_else(|| RpcError::from("Metalink data required".to_string()))?;
            let metalink_data = decode_base64(metalink_b64)?;
            let mut options = task_options(&params, 1);
            check_save_options(state, &options)?;
            stamp_rpc_untrusted(state, &mut options);
            let gid = state.manager.add_metalink_task(metalink_data, options)?;
            Ok(Value::String(gid))
        }

        "risuko.addNzb" => {
            let nzb_b64 = params
                .first()
                .and_then(|v| v.as_str())
                .ok_or_else(|| RpcError::from("NZB data required".to_string()))?;
            let nzb_data = decode_base64(nzb_b64)?;
            let mut options = task_options(&params, 1);
            check_save_options(state, &options)?;
            stamp_rpc_untrusted(state, &mut options);
            let gid = state.manager.add_nzb_task(nzb_data, options)?;
            Ok(Value::String(gid))
        }

        "risuko.addEd2k" => {
            let uri = params
                .first()
                .and_then(|v| v.as_str())
                .ok_or_else(|| RpcError::from("ed2k URI required".to_string()))?;
            let mut options = task_options(&params, 1);
            check_save_options(state, &options)?;
            stamp_rpc_untrusted(state, &mut options);
            let gid = state.manager.add_ed2k_task(uri, options)?;
            Ok(Value::String(gid))
        }

        "risuko.remove" | "risuko.forceRemove" => {
            let gid = resolve_gid(&params, &state.manager)?;
            state.manager.remove(&gid)?;
            Ok(Value::String(gid))
        }

        "risuko.pause" | "risuko.forcePause" => {
            let gid = resolve_gid(&params, &state.manager)?;
            state.manager.pause(&gid)?;
            Ok(Value::String(gid))
        }

        "risuko.pauseAll" | "risuko.forcePauseAll" => {
            state.manager.pause_all();
            Ok(Value::String("OK".into()))
        }

        "risuko.unpause" => {
            let gid = resolve_gid(&params, &state.manager)?;
            state.manager.unpause(&gid)?;
            Ok(Value::String(gid))
        }

        "risuko.unpauseAll" => {
            state.manager.unpause_all();
            Ok(Value::String("OK".into()))
        }

        "risuko.tellStatus" => {
            let gid = resolve_gid(&params, &state.manager)?;
            let keys = get_keys(&params, 1);
            state
                .manager
                .tell_status(&gid, &keys)
                .map(redact_task_value)
                .map_err(RpcError::from)
        }

        "risuko.tellActive" => {
            let keys = get_keys(&params, 0);
            let out = redact_task_value(state.manager.tell_active(&keys));
            Ok(match state.compat {
                RpcCompatMode::Aria2Next => filter_pbh_tasks(out),
                RpcCompatMode::Standard => out,
            })
        }

        "risuko.tellWaiting" => {
            let offset = params.first().and_then(|v| v.as_i64()).unwrap_or(0);
            let num = params
                .get(1)
                .and_then(|v| v.as_u64())
                .unwrap_or(5000)
                .min(usize::MAX as u64) as usize;
            let keys = get_keys(&params, 2);
            let out = redact_task_value(state.manager.tell_waiting(offset, num, &keys));
            Ok(match state.compat {
                RpcCompatMode::Aria2Next => filter_pbh_tasks(out),
                RpcCompatMode::Standard => out,
            })
        }

        "risuko.tellStopped" => {
            let offset = params.first().and_then(|v| v.as_i64()).unwrap_or(0);
            let num = params
                .get(1)
                .and_then(|v| v.as_u64())
                .unwrap_or(5000)
                .min(usize::MAX as u64) as usize;
            let keys = get_keys(&params, 2);
            let out = redact_task_value(state.manager.tell_stopped(offset, num, &keys));
            Ok(match state.compat {
                RpcCompatMode::Aria2Next => filter_pbh_tasks(out),
                RpcCompatMode::Standard => out,
            })
        }

        "risuko.getGlobalStat" => Ok(state.manager.get_global_stat()),

        "risuko.changeOption" => {
            let gid = resolve_gid(&params, &state.manager)?;
            let mut opts = task_options(&params, 1);
            check_save_options(state, &opts)?;
            stamp_rpc_untrusted(state, &mut opts);
            state.manager.change_option(&gid, opts)?;
            Ok(Value::String("OK".into()))
        }

        "risuko.updateTask" => {
            let gid = resolve_gid(&params, &state.manager)?;
            let patch = params.get(1).cloned().unwrap_or(Value::Object(Map::new()));
            let mut patch: super::task::TaskPatch = serde_json::from_value(patch)
                .map_err(|e| RpcError::from(format!("Invalid task patch: {e}")))?;
            if let Some(options) = patch.options.as_mut() {
                strip_blocked_options(options);
                drop_masked_secrets(options);
            }
            check_task_patch(state, &patch)?;
            let has_changes = patch.uris.is_some()
                || patch.dir.is_some()
                || patch.out.is_some()
                || patch
                    .trackers
                    .as_ref()
                    .is_some_and(|t| t.iter().any(|s| !s.trim().is_empty()))
                || patch.options.as_ref().is_some_and(|o| !o.is_empty());
            if has_changes {
                let mut stamped = patch.options.take().unwrap_or_default();
                stamp_rpc_untrusted(state, &mut stamped);
                if !stamped.is_empty() {
                    patch.options = Some(stamped);
                }
            }
            let outcome = state.manager.update_task(&gid, patch)?;
            serde_json::to_value(outcome).map_err(|e| RpcError::from(e.to_string()))
        }

        "risuko.changeGlobalOption" => {
            let opts = task_options(&params, 0);
            if state.compat == RpcCompatMode::Aria2Next {
                if let Some(key) = opts
                    .keys()
                    .find(|key| !PBH_WRITABLE_OPTIONS.contains(&key.as_str()))
                {
                    return Err(RpcError {
                        code: INVALID_PARAMS,
                        message: format!("Option not allowed on this listener: {key}"),
                    });
                }
            }
            refuse_saved_login(&opts)?;
            let current = current_options(state);
            let allow_any_dir = rpc_paths::allows_any_dir(&current);
            rpc_paths::check_global_options(&opts, allow_any_dir).map_err(invalid_params)?;
            validate_rpc_network_options(&opts, state.secret.is_empty(), allow_any_dir)?;
            state.manager.change_global_option(opts);
            Ok(Value::String("OK".into()))
        }

        "risuko.getOption" => {
            let gid = resolve_gid(&params, &state.manager)?;
            state
                .manager
                .get_option(&gid)
                .map(mask_secret_options)
                .map_err(RpcError::from)
        }

        "risuko.getGlobalOption" => {
            let options = state.manager.get_global_option();
            Ok(match (state.compat, options) {
                (RpcCompatMode::Standard, options) => mask_secret_options(options),
                (RpcCompatMode::Aria2Next, Value::Object(mut map)) => {
                    map.retain(|key, _| PBH_READABLE_OPTIONS.contains(&key.as_str()));
                    Value::Object(map)
                }
                (RpcCompatMode::Aria2Next, _) => Value::Object(Map::new()),
            })
        }

        "risuko.changePosition" => {
            let gid = resolve_gid(&params, &state.manager)?;
            let pos = params.get(1).and_then(|v| v.as_i64()).unwrap_or(0);
            let how = params.get(2).and_then(|v| v.as_str()).unwrap_or("POS_SET");
            state
                .manager
                .change_position(&gid, pos, how)
                .map_err(RpcError::from)
        }

        "risuko.getPeers" => {
            let gid = resolve_gid(&params, &state.manager)?;
            let peers = state.manager.get_peers(&gid);
            Ok(match state.compat {
                RpcCompatMode::Aria2Next => stringify_aria2_peer_speeds(peers),
                RpcCompatMode::Standard => peers,
            })
        }

        "risuko.setBtPeerBlocklist" => {
            let entries = match params.first() {
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect::<Vec<_>>(),
                _ => {
                    return Err(RpcError {
                        code: INVALID_PARAMS,
                        message: "setBtPeerBlocklist requires an array of IP/CIDR strings".into(),
                    });
                }
            };
            let _ = state.manager.set_bt_peer_blocklist(entries)?;
            Ok(json!({
                "revision": 0,
                "ruleCount": 0,
                "disconnectedPeers": 0,
                "removedPeers": 0,
            }))
        }

        "risuko.getUris" => {
            let gid = resolve_gid(&params, &state.manager)?;
            state
                .manager
                .get_uris(&gid)
                .map(redact_task_value)
                .map_err(RpcError::from)
        }

        "risuko.getFiles" => {
            let gid = resolve_gid(&params, &state.manager)?;
            state
                .manager
                .get_files(&gid)
                .map(redact_task_value)
                .map_err(RpcError::from)
        }

        "risuko.getServers" => {
            let gid = resolve_gid(&params, &state.manager)?;
            state
                .manager
                .get_servers(&gid)
                .map(redact_task_value)
                .map_err(RpcError::from)
        }

        "risuko.getSessionInfo" => Ok(json!({ "sessionId": state.session_id })),

        "risuko.shutdown" => {
            if let Err(e) = state.manager.save_session() {
                eprintln!("save_session failed during shutdown: {e}");
            }
            state.manager.shutdown();
            state.shutdown.store(true, Ordering::Release);
            Ok(Value::String("OK".into()))
        }

        "risuko.forceShutdown" => {
            state.shutdown.store(true, Ordering::Release);
            Ok(Value::String("OK".into()))
        }

        "risuko.saveSession" => {
            state.manager.save_session()?;
            Ok(Value::String("OK".into()))
        }

        "risuko.purgeDownloadResult" => {
            state.manager.purge_download_result();
            Ok(Value::String("OK".into()))
        }

        "risuko.removeDownloadResult" => {
            let gid = resolve_gid(&params, &state.manager)?;
            state.manager.remove_download_result(&gid)?;
            Ok(Value::String("OK".into()))
        }

        "risuko.getVersion" => {
            let features = enabled_features();
            Ok(match state.compat {
                RpcCompatMode::Aria2Next => json!({
                    "version": ARIA2NEXT_VERSION,
                    "product": ARIA2NEXT_PRODUCT,
                    "rpcVersion": "1",
                    "enabledFeatures": features,
                }),
                RpcCompatMode::Standard => json!({
                    "version": ENGINE_VERSION,
                    "enabledFeatures": features,
                }),
            })
        }

        "risuko.listRoutingRules" => {
            let rules = state.manager.list_routing_rules();
            Ok(serde_json::to_value(rules).unwrap_or_default())
        }

        "risuko.addRoutingRule" => {
            let rule_value = params
                .into_iter()
                .next()
                .ok_or_else(|| RpcError::from("Invalid routing rule".to_string()))?;
            let rule = serde_json::from_value::<super::routing::TaskRoutingRule>(rule_value)
                .map_err(|e| RpcError::from(format!("Invalid routing rule: {e}")))?;
            check_routing_rule(state, &rule)?;
            let added = state.manager.add_routing_rule(rule)?;
            Ok(serde_json::to_value(added).unwrap_or_default())
        }

        "risuko.updateRoutingRule" => {
            let rule_value = params
                .into_iter()
                .next()
                .ok_or_else(|| RpcError::from("Invalid routing rule".to_string()))?;
            let rule = serde_json::from_value::<super::routing::TaskRoutingRule>(rule_value)
                .map_err(|e| RpcError::from(format!("Invalid routing rule: {e}")))?;
            if !keeps_stored_dir(state, &rule) {
                check_routing_rule(state, &rule)?;
            }
            state.manager.update_routing_rule(rule)?;
            Ok(Value::String("OK".into()))
        }

        "risuko.removeRoutingRule" => {
            let id = params
                .first()
                .and_then(|v| v.as_str())
                .ok_or_else(|| RpcError::from("Rule ID required".to_string()))?;
            state.manager.remove_routing_rule(id)?;
            Ok(Value::String("OK".into()))
        }

        "risuko.resolveRouting" => {
            let filename = params
                .first()
                .and_then(|v| v.as_str())
                .ok_or_else(|| RpcError::from("Filename required".to_string()))?;
            let decision = state.manager.preview_routing(filename);
            Ok(serde_json::to_value(decision).unwrap_or_default())
        }

        "system.multicall" => {
            let methods = take_multicall_methods(params);
            let mut results = Vec::with_capacity(methods.len());
            for mut call in methods {
                let method_name = call
                    .get("methodName")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let call_params = call
                    .as_object_mut()
                    .and_then(|obj| obj.remove("params"))
                    .and_then(|v| match v {
                        Value::Array(arr) => Some(arr),
                        _ => None,
                    })
                    .unwrap_or_default();
                let (clean_params, auth_ok) = check_auth(&state.secret, call_params);
                if !auth_ok {
                    results.push(json!({
                        "code": 1,
                        "message": "Unauthorized",
                    }));
                    continue;
                }
                let normalized = normalize_method(&method_name).into_owned();
                match dispatch_method(state, &normalized, clean_params) {
                    Ok(value) => results.push(Value::Array(vec![value])),
                    Err(e) => results.push(json!({
                        "code": e.code,
                        "message": e.message,
                    })),
                }
            }
            Ok(Value::Array(results))
        }

        "system.listMethods" => Ok(match state.compat {
            RpcCompatMode::Aria2Next => list_pbh_methods(),
            RpcCompatMode::Standard => list_methods(),
        }),

        "system.listNotifications" => Ok(list_notifications()),

        _ => Err(RpcError {
            code: METHOD_NOT_FOUND,
            message: format!("Method not found: {method}"),
        }),
    }
}

pub(crate) fn enabled_features() -> Vec<&'static str> {
    vec![
        "HTTP",
        "HTTPS",
        "FTP",
        "FTPS",
        "SFTP",
        "BitTorrent",
        "JSON-RPC",
    ]
}

fn list_methods() -> Value {
    let risuko_methods = [
        "addUri",
        "addMedia",
        "addTorrent",
        "addMetalink",
        "addNzb",
        "addEd2k",
        "remove",
        "forceRemove",
        "pause",
        "forcePause",
        "pauseAll",
        "forcePauseAll",
        "unpause",
        "unpauseAll",
        "tellStatus",
        "tellActive",
        "tellWaiting",
        "tellStopped",
        "getGlobalStat",
        "changeOption",
        "updateTask",
        "changeGlobalOption",
        "getOption",
        "getGlobalOption",
        "changePosition",
        "getPeers",
        "setBtPeerBlocklist",
        "getUris",
        "getFiles",
        "getServers",
        "getSessionInfo",
        "shutdown",
        "forceShutdown",
        "saveSession",
        "purgeDownloadResult",
        "removeDownloadResult",
        "getVersion",
        "listRoutingRules",
        "addRoutingRule",
        "updateRoutingRule",
        "removeRoutingRule",
        "resolveRouting",
    ];
    let mut all: Vec<Value> = Vec::new();
    for m in &risuko_methods {
        all.push(Value::String(format!("aria2.{m}")));
        all.push(Value::String(format!("risuko.{m}")));
    }
    all.push(Value::String("system.multicall".into()));
    all.push(Value::String("system.listMethods".into()));
    all.push(Value::String("system.listNotifications".into()));
    Value::Array(all)
}

fn list_pbh_methods() -> Value {
    let mut all: Vec<Value> = Vec::new();
    for method in PBH_METHODS {
        match method.strip_prefix("risuko.") {
            Some(suffix) => {
                all.push(Value::String(format!("aria2.{suffix}")));
                all.push(Value::String((*method).into()));
            }
            None => all.push(Value::String((*method).into())),
        }
    }
    Value::Array(all)
}

fn list_notifications() -> Value {
    let names = [
        "onDownloadStart",
        "onDownloadPause",
        "onDownloadStop",
        "onDownloadComplete",
        "onDownloadError",
        "onBtDownloadComplete",
    ];
    let mut all: Vec<Value> = Vec::new();
    for n in &names {
        all.push(Value::String(format!("aria2.{n}")));
        all.push(Value::String(format!("risuko.{n}")));
    }
    Value::Array(all)
}

fn get_gid(params: &[Value]) -> Result<String, RpcError> {
    params
        .first()
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| RpcError::from("GID required".to_string()))
}

fn resolve_gid(params: &[Value], manager: &TaskManager) -> Result<String, RpcError> {
    let prefix = get_gid(params)?;
    manager.resolve_gid(&prefix).map_err(RpcError::from)
}

fn get_keys(params: &[Value], index: usize) -> Vec<String> {
    params
        .get(index)
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

fn stringify_aria2_peer_speeds(peers: Value) -> Value {
    let Value::Array(mut items) = peers else {
        return peers;
    };
    for item in &mut items {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        for key in ["downloadSpeed", "uploadSpeed"] {
            if let Some(n) = obj.get(key).and_then(Value::as_u64) {
                obj.insert(key.to_string(), Value::String(n.to_string()));
            }
        }
    }
    Value::Array(items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    struct TempDir(std::path::PathBuf);
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "qw-risuko-rpc-{}-{}-{}",
                std::process::id(),
                super::super::task::now_ms(),
                TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn test_manager(dir: &std::path::Path) -> Arc<TaskManager> {
        let mut global = Map::new();
        global.insert("dir".into(), json!(dir.to_string_lossy()));
        global.insert("rpc-allow-any-dir".into(), json!("true"));
        Arc::new(
            TaskManager::new(dir, EngineOptions { global }, EventBroadcaster::default()).unwrap(),
        )
    }

    fn start_server(secret: &str) -> (RpcServer, Arc<TaskManager>, TempDir, u16) {
        let tmp = TempDir::new();
        let manager = test_manager(&tmp.0);
        let events = manager.events();
        let mut server = RpcServer::new(
            "127.0.0.1".into(),
            0,
            secret.into(),
            manager.clone(),
            events,
        );
        let addr = server.start().unwrap();
        (server, manager, tmp, addr.port())
    }

    fn post_raw(port: u16, body: &str) -> (String, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let req = format!(
            "POST /jsonrpc HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(req.as_bytes()).unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).unwrap();
        let (head, body) = resp.split_once("\r\n\r\n").unwrap_or((&resp, ""));
        let status = head.lines().next().unwrap_or("").to_string();
        (status, body.to_string())
    }

    fn rpc(port: u16, value: Value) -> Value {
        let (status, body) = post_raw(port, &value.to_string());
        assert!(status.contains("200"), "status={status} body={body}");
        serde_json::from_str(&body).unwrap()
    }

    fn get_raw(port: u16, path: &str) -> (String, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
        stream.write_all(req.as_bytes()).unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).unwrap();
        let (head, body) = resp.split_once("\r\n\r\n").unwrap_or((&resp, ""));
        (
            head.lines().next().unwrap_or("").to_string(),
            body.to_string(),
        )
    }

    #[test]
    fn add_uri_tell_status_and_global_stat_round_trip() {
        let (mut server, _mgr, _tmp, port) = start_server("");
        let response = rpc(
            port,
            json!({
                "jsonrpc": "2.0",
                "id": "1",
                "method": "aria2.addUri",
                "params": [["https://example.com/file.bin"], {"out": "file.bin"}]
            }),
        );
        let gid = response["result"].as_str().unwrap().to_string();
        let status = rpc(
            port,
            json!({
                "jsonrpc": "2.0",
                "id": "2",
                "method": "risuko.tellStatus",
                "params": [gid, ["gid", "status"]]
            }),
        );
        assert_eq!(status["result"]["gid"], json!(gid));
        assert_eq!(status["result"]["status"], json!("waiting"));
        assert!(status["result"].get("totalLength").is_none());
        let stat = rpc(
            port,
            json!({"jsonrpc":"2.0","id":"3","method":"risuko.getGlobalStat","params":[]}),
        );
        assert_eq!(stat["result"]["numWaiting"], json!("1"));
        server.stop();
    }

    #[test]
    fn secret_auth_and_secret_masking() {
        let (mut server, _mgr, _tmp, port) = start_server("s3cr3t");
        let unauthorized = rpc(
            port,
            json!({"jsonrpc":"2.0","id":"1","method":"system.listMethods","params":[]}),
        );
        assert_eq!(unauthorized["error"]["code"], json!(1));

        let add = rpc(
            port,
            json!({
                "jsonrpc": "2.0",
                "id": "2",
                "method": "aria2.addUri",
                "params": ["token:s3cr3t", ["https://example.com/a.bin"], {"out": "a.bin", "cookie": "sid=abc"}]
            }),
        );
        let gid = add["result"].as_str().unwrap().to_string();
        let opt = rpc(
            port,
            json!({
                "jsonrpc": "2.0",
                "id": "3",
                "method": "risuko.getOption",
                "params": ["token:s3cr3t", gid]
            }),
        );
        assert_eq!(opt["result"]["cookie"], json!(RPC_SECRET_MASK));
        server.stop();
    }

    #[test]
    fn get_read_only_guard_and_jsonp() {
        let (mut server, _mgr, _tmp, port) = start_server("");
        let (status, body) = get_raw(port, "/jsonrpc?method=risuko.pause&params=W10=&id=1");
        assert!(status.contains("200"));
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["error"]["code"], json!(1));
        let (_, body) = get_raw(
            port,
            "/jsonrpc?method=risuko.getGlobalStat&params=W10=&id=2&jsoncallback=cb",
        );
        assert!(!body.contains("cb("));
        server.stop();

        let (mut secret_server, _mgr, _tmp, secret_port) = start_server("s");
        // ["token:s"] -> base64
        let encoded = base64::engine::general_purpose::STANDARD.encode(r#"["token:s"]"#);
        let (_, body) = get_raw(
            secret_port,
            &format!("/jsonrpc?method=risuko.getGlobalStat&params={encoded}&id=2&jsoncallback=cb"),
        );
        assert!(body.starts_with("cb("), "body={body}");
        secret_server.stop();
    }

    #[test]
    fn batch_multicall_and_method_lists() {
        let (mut server, _mgr, _tmp, port) = start_server("");
        let batch = rpc(
            port,
            json!([
                {"jsonrpc":"2.0","id":"1","method":"system.listMethods","params":[]},
                {"jsonrpc":"2.0","id":"2","method":"risuko.getVersion","params":[]}
            ]),
        );
        let methods = batch[0]["result"].as_array().unwrap();
        assert!(methods
            .iter()
            .any(|m| m == "risuko.addNzb" && !m.as_str().unwrap().starts_with("aria2.")));
        assert_eq!(batch[1]["result"]["version"], json!(ENGINE_VERSION));

        let multi = rpc(
            port,
            json!({
                "jsonrpc":"2.0","id":"3","method":"system.multicall",
                "params": [[
                    {"methodName":"risuko.getVersion","params":[]},
                    {"methodName":"system.listNotifications","params":[]}
                ]]
            }),
        );
        let results = multi["result"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert!(results[0].is_array());
        let notifications = results[1][0].as_array().unwrap();
        assert!(notifications
            .iter()
            .any(|n| n == "aria2.onDownloadComplete"));
        server.stop();
    }

    #[test]
    fn path_escape_and_blocked_options_are_rejected_or_stripped() {
        let (mut server, mgr, _tmp, port) = start_server("");
        // 关闭 allow-any-dir 后验证路径白名单。
        mgr.change_global_option(
            [("rpc-allow-any-dir".to_string(), json!("false"))]
                .into_iter()
                .collect(),
        );
        let response = rpc(
            port,
            json!({
                "jsonrpc": "2.0",
                "id": "1",
                "method": "risuko.addUri",
                "params": [["https://example.com/x.bin"], {"out": "../escape.bin"}]
            }),
        );
        assert!(response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("out"));
        let refused = rpc(
            port,
            json!({
                "jsonrpc": "2.0",
                "id": "2",
                "method": "risuko.addUri",
                "params": [["https://example.com/x.bin"], {"dir": "/etc"}]
            }),
        );
        assert!(refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not allowed"));
        server.stop();
    }

    #[test]
    fn parse_error_empty_batch_and_websocket_handshake() {
        let (mut server, _mgr, _tmp, port) = start_server("");
        let (_, body) = post_raw(port, "{not-json");
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["error"]["code"], json!(PARSE_ERROR));
        let empty = rpc(port, json!([]));
        assert_eq!(empty["error"]["code"], json!(INVALID_REQUEST));

        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let req = format!(
            "GET /jsonrpc HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).unwrap();
        let mut buf = [0u8; 512];
        let n = stream.read(&mut buf).unwrap();
        let text = String::from_utf8_lossy(&buf[..n]);
        assert!(text.contains("101 Switching Protocols"), "{text}");
        assert!(
            text.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo="),
            "{text}"
        );
        drop(stream);
        server.stop();
    }

    #[test]
    fn pbh_listener_limits_methods_and_options() {
        let tmp = TempDir::new();
        let manager = test_manager(&tmp.0);
        let events = manager.events();
        let mut server = RpcServer::new_with_compat(
            "127.0.0.1".into(),
            0,
            String::new(),
            manager,
            events,
            RpcCompatMode::Aria2Next,
        );
        let port = server.start().unwrap().port();
        let version = rpc(
            port,
            json!({"jsonrpc":"2.0","id":"1","method":"aria2.getVersion","params":[]}),
        );
        assert_eq!(version["result"]["product"], json!(ARIA2NEXT_PRODUCT));
        let refused = rpc(
            port,
            json!({"jsonrpc":"2.0","id":"2","method":"aria2.addUri","params":[["https://example.com/a"],{}]}),
        );
        assert_eq!(refused["error"]["code"], json!(METHOD_NOT_FOUND));
        let wrong_opt = rpc(
            port,
            json!({"jsonrpc":"2.0","id":"3","method":"aria2.changeGlobalOption","params":[{"dir":"/tmp"}]}),
        );
        assert_eq!(wrong_opt["error"]["code"], json!(INVALID_PARAMS));
        let methods = rpc(
            port,
            json!({"jsonrpc":"2.0","id":"4","method":"system.listMethods","params":[]}),
        );
        assert!(!methods["result"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m == "aria2.addUri"));
        server.stop();
    }

    #[test]
    fn host_guard_and_cross_origin_policy() {
        assert!(host_header_allowed("localhost:6800", "127.0.0.1"));
        assert!(host_header_allowed("127.0.0.1:6800", "127.0.0.1"));
        assert!(!host_header_allowed("evil.example:6800", "127.0.0.1"));
        assert!(host_header_allowed("myhost.local:6800", "myhost.local"));
        assert!(origin_allowed_without_secret("http://localhost:3000"));
        assert!(origin_allowed_without_secret("http://127.0.0.1:3000"));
        assert!(!origin_allowed_without_secret("https://evil.example"));
        assert!(!origin_allowed_without_secret("null"));
    }
}
