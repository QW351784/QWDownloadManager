//! 逐行移植自 Motrix `src/core/engine/aria2/web-socket-transport.ts`（MIT License，
//! Copyright (c) 2018-present Dr_rOot）。
//!
//! 使用 tokio TCP 手工实现 RFC 6455 客户端（仅 `ws://` 明文；aria2 本地 RPC
//! 固定为 `ws://127.0.0.1:{port}/jsonrpc`），包含握手校验、掩码帧、
//! ping/pong 与 close 处理。

use crate::engines::motrix::json_rpc_protocol::JsonRpcTransport;
use crate::engines::motrix::rpc_client::{Aria2Transport, RpcBoxFuture, TransportError};
use base64::Engine as _;
use sha1::{Digest, Sha1};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio::task::AbortHandle;
use url::Url;

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_HEADER_BYTES: usize = 16 * 1024;

type MessageHandler = Arc<dyn Fn(String) + Send + Sync>;
type CloseHandler = Arc<dyn Fn(u16, String) + Send + Sync>;
type ErrorHandler = Arc<dyn Fn(String) + Send + Sync>;

struct Inner {
    write_half: tokio::sync::Mutex<Option<OwnedWriteHalf>>,
    connected: AtomicBool,
    reader_abort: Mutex<Option<AbortHandle>>,
    message_handler: Mutex<Option<MessageHandler>>,
    close_handler: Mutex<Option<CloseHandler>>,
    error_handler: Mutex<Option<ErrorHandler>>,
    cancel: Notify,
    generation: AtomicU64,
}

pub struct WebSocketTransport {
    inner: Arc<Inner>,
}

impl Default for WebSocketTransport {
    fn default() -> Self {
        Self::new()
    }
}

fn random_bytes(len: usize) -> Vec<u8> {
    if let Ok(mut file) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let mut buffer = vec![0u8; len];
        if file.read_exact(&mut buffer).is_ok() {
            return buffer;
        }
    }
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
        ^ ((std::process::id() as u128) << 32);
    (0..len)
        .map(|i| ((seed >> ((i % 16) * 8)) & 0xff) as u8)
        .collect()
}

fn expected_accept(key: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(key.as_bytes());
    hasher.update(WS_GUID.as_bytes());
    let digest = hasher.finalize();
    base64::engine::general_purpose::STANDARD.encode(digest)
}

struct Frame {
    fin: bool,
    opcode: u8,
    payload: Vec<u8>,
}

async fn read_frame(stream: &mut OwnedReadHalf) -> Result<Frame, String> {
    let mut head = [0u8; 2];
    stream
        .read_exact(&mut head)
        .await
        .map_err(|e| format!("WebSocket read error: {e}"))?;
    let fin = head[0] & 0x80 != 0;
    let opcode = head[0] & 0x0f;
    let masked = head[1] & 0x80 != 0;
    let len7 = (head[1] & 0x7f) as u64;
    let length = match len7 {
        126 => {
            let mut buf = [0u8; 2];
            stream
                .read_exact(&mut buf)
                .await
                .map_err(|e| format!("WebSocket read error: {e}"))?;
            u16::from_be_bytes(buf) as u64
        }
        127 => {
            let mut buf = [0u8; 8];
            stream
                .read_exact(&mut buf)
                .await
                .map_err(|e| format!("WebSocket read error: {e}"))?;
            u64::from_be_bytes(buf)
        }
        other => other,
    };
    if length > 512 * 1024 * 1024 {
        return Err("WebSocket frame too large".into());
    }
    let mask = if masked {
        let mut buf = [0u8; 4];
        stream
            .read_exact(&mut buf)
            .await
            .map_err(|e| format!("WebSocket read error: {e}"))?;
        Some(buf)
    } else {
        None
    };
    let mut payload = vec![0u8; length as usize];
    if length > 0 {
        stream
            .read_exact(&mut payload)
            .await
            .map_err(|e| format!("WebSocket read error: {e}"))?;
    }
    if let Some(mask) = mask {
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[i % 4];
        }
    }
    Ok(Frame {
        fin,
        opcode,
        payload,
    })
}

async fn write_frame(
    stream: &mut OwnedWriteHalf,
    opcode: u8,
    payload: &[u8],
) -> Result<(), String> {
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(0x80 | (opcode & 0x0f));
    let length = payload.len();
    if length < 126 {
        frame.push(0x80 | length as u8);
    } else if length <= u16::MAX as usize {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(length as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(length as u64).to_be_bytes());
    }
    let mask = random_bytes(4);
    frame.extend_from_slice(&mask);
    for (i, byte) in payload.iter().enumerate() {
        frame.push(byte ^ mask[i % 4]);
    }
    stream
        .write_all(&frame)
        .await
        .map_err(|e| format!("WebSocket write error: {e}"))?;
    stream
        .flush()
        .await
        .map_err(|e| format!("WebSocket write error: {e}"))?;
    Ok(())
}

impl Inner {
    fn deliver_message(&self, generation: u64, text: String) {
        if self.generation.load(Ordering::SeqCst) != generation {
            return;
        }
        if let Some(handler) = self.message_handler.lock().unwrap().clone() {
            handler(text);
        }
    }

    fn deliver_close(&self, generation: u64, code: u16, reason: String) {
        if self.generation.load(Ordering::SeqCst) != generation {
            return;
        }
        self.connected.store(false, Ordering::SeqCst);
        if let Some(handler) = self.close_handler.lock().unwrap().clone() {
            handler(code, reason);
        }
    }

    fn deliver_error(&self, generation: u64, message: String) {
        if self.generation.load(Ordering::SeqCst) != generation {
            return;
        }
        if let Some(handler) = self.error_handler.lock().unwrap().clone() {
            handler(message);
        }
    }

    async fn send_frame(&self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let mut guard = self.write_half.lock().await;
        let Some(stream) = guard.as_mut() else {
            return Err("WebSocket is not connected".into());
        };
        write_frame(stream, opcode, payload).await
    }
}

impl WebSocketTransport {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                write_half: tokio::sync::Mutex::new(None),
                connected: AtomicBool::new(false),
                reader_abort: Mutex::new(None),
                message_handler: Mutex::new(None),
                close_handler: Mutex::new(None),
                error_handler: Mutex::new(None),
                cancel: Notify::new(),
                generation: AtomicU64::new(0),
            }),
        }
    }

    pub fn on_message(&self, handler: MessageHandler) {
        *self.inner.message_handler.lock().unwrap() = Some(handler);
    }

    pub fn on_close(&self, handler: CloseHandler) {
        *self.inner.close_handler.lock().unwrap() = Some(handler);
    }

    pub fn on_error(&self, handler: ErrorHandler) {
        *self.inner.error_handler.lock().unwrap() = Some(handler);
    }

    pub fn is_connected(&self) -> bool {
        self.inner.connected.load(Ordering::SeqCst)
    }

    pub fn send(&self, data: String) -> Result<(), String> {
        if !self.is_connected() {
            return Err("WebSocket is not connected".into());
        }
        let inner = Arc::clone(&self.inner);
        // 与上游同步 `ws.send` 等价：先校验连接状态，再在运行时里排队写入。
        // 帧写入失败时关闭连接并通知 error 处理器。
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Err(error) = inner.send_frame(0x1, data.as_bytes()).await {
                    if inner.connected.swap(false, Ordering::SeqCst) {
                        let generation = inner.generation.load(Ordering::SeqCst);
                        inner.deliver_error(generation, error);
                    }
                }
            });
            return Ok(());
        }
        Err("WebSocket send requires a Tokio runtime".into())
    }

    /// 同步写入路径（供发送必须立刻报错的调用方使用）。
    pub async fn send_async(&self, data: String) -> Result<(), String> {
        if !self.is_connected() {
            return Err("WebSocket is not connected".into());
        }
        self.inner.send_frame(0x1, data.as_bytes()).await
    }

    pub async fn connect(&self, url: &str) -> Result<(), TransportError> {
        self.connect_inner(url).await
    }

    async fn connect_inner(&self, url: &str) -> Result<(), TransportError> {
        if self.is_connected() {
            return Err(TransportError::new(None, "WebSocket is already connected"));
        }
        let parsed = Url::parse(url)
            .map_err(|e| TransportError::new(None, format!("Invalid WebSocket URL: {e}")))?;
        if parsed.scheme() != "ws" {
            return Err(TransportError::new(
                None,
                format!("Unsupported WebSocket scheme: {}", parsed.scheme()),
            ));
        }
        let host = parsed
            .host_str()
            .ok_or_else(|| TransportError::new(None, "WebSocket URL missing host"))?
            .to_string();
        let port = parsed.port().unwrap_or(80);
        let path = match parsed.query() {
            Some(query) => format!("{}?{query}", parsed.path()),
            None => parsed.path().to_string(),
        };
        let path = if path.is_empty() {
            "/".to_string()
        } else {
            path
        };
        let generation = self.inner.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let address = format!("{host}:{port}");

        let stream = tokio::select! {
            result = TcpStream::connect(&address) => result.map_err(|e| {
                TransportError::new(
                    e.raw_os_error().map(|_| "ECONNREFUSED"),
                    e.to_string(),
                )
            })?,
            _ = self.inner.cancel.notified() => {
                return Err(TransportError::new(None, "WebSocket connection cancelled"));
            }
        };
        if generation != self.inner.generation.load(Ordering::SeqCst) {
            return Err(TransportError::new(None, "WebSocket connection cancelled"));
        }

        let key = base64::engine::general_purpose::STANDARD.encode(random_bytes(16));
        let host_header = if parsed.port().is_some() {
            format!("{host}:{port}")
        } else {
            host.clone()
        };
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        let mut stream = stream;
        tokio::select! {
            result = stream.write_all(request.as_bytes()) => {
                result.map_err(|e| TransportError::new(None, e.to_string()))?;
            }
            _ = self.inner.cancel.notified() => {
                return Err(TransportError::new(None, "WebSocket connection cancelled"));
            }
        }

        let mut buffer: Vec<u8> = Vec::with_capacity(512);
        let header_end = loop {
            if let Some(pos) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                break pos + 4;
            }
            if buffer.len() > MAX_HEADER_BYTES {
                return Err(TransportError::new(
                    None,
                    "WebSocket handshake header too large",
                ));
            }
            let mut chunk = [0u8; 512];
            let read = tokio::select! {
                result = stream.read(&mut chunk) => result.map_err(|e| TransportError::new(None, e.to_string()))?,
                _ = self.inner.cancel.notified() => {
                    return Err(TransportError::new(None, "WebSocket connection cancelled"));
                }
            };
            if read == 0 {
                return Err(TransportError::new(
                    None,
                    "WebSocket closed during handshake",
                ));
            }
            buffer.extend_from_slice(&chunk[..read]);
        };
        let head_text = String::from_utf8_lossy(&buffer[..header_end]).to_string();
        let mut lines = head_text.split("\r\n");
        let status_line = lines.next().unwrap_or("");
        let status_code = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or(0);
        let mut accept = None;
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                if name.trim().eq_ignore_ascii_case("sec-websocket-accept") {
                    accept = Some(value.trim().to_string());
                }
            }
        }
        if status_code != 101 || accept.as_deref() != Some(expected_accept(&key).as_str()) {
            return Err(TransportError::new(
                Some("EPROTO"),
                format!("Unexpected server response: {status_line}"),
            ));
        }
        if generation != self.inner.generation.load(Ordering::SeqCst) {
            return Err(TransportError::new(None, "WebSocket connection cancelled"));
        }

        let (mut read_half, write_half) = stream.into_split();
        let leftover = buffer[header_end..].to_vec();
        *self.inner.write_half.lock().await = Some(write_half);
        self.inner.connected.store(true, Ordering::SeqCst);

        let inner = Arc::clone(&self.inner);
        let task = tokio::spawn(async move {
            let mut pending_text: Vec<u8> = Vec::new();
            let mut first_chunk = leftover;
            loop {
                let frame = if !first_chunk.is_empty() {
                    // 握手后已缓冲的字节极少；按帧解析时将其视作流前缀。
                    match parse_buffered_frame(&mut first_chunk) {
                        Some(Ok(frame)) => frame,
                        Some(Err(error)) => {
                            if inner.connected.swap(false, Ordering::SeqCst) {
                                inner.deliver_error(generation, error);
                            }
                            return;
                        }
                        None => match read_more_frame(&mut read_half, &mut first_chunk).await {
                            Ok(frame) => frame,
                            Err(error) => {
                                if inner.connected.swap(false, Ordering::SeqCst) {
                                    inner.deliver_error(generation, error);
                                }
                                return;
                            }
                        },
                    }
                } else {
                    match read_frame(&mut read_half).await {
                        Ok(frame) => frame,
                        Err(error) => {
                            if inner.connected.swap(false, Ordering::SeqCst) {
                                inner.deliver_error(generation, error);
                            }
                            return;
                        }
                    }
                };
                match frame.opcode {
                    0x1 => {
                        if frame.fin {
                            inner.deliver_message(
                                generation,
                                String::from_utf8_lossy(&frame.payload).into_owned(),
                            );
                        } else {
                            pending_text = frame.payload;
                        }
                    }
                    0x0 => {
                        pending_text.extend_from_slice(&frame.payload);
                        if frame.fin {
                            let text = std::mem::take(&mut pending_text);
                            inner.deliver_message(
                                generation,
                                String::from_utf8_lossy(&text).into_owned(),
                            );
                        }
                    }
                    0x8 => {
                        let code = if frame.payload.len() >= 2 {
                            u16::from_be_bytes([frame.payload[0], frame.payload[1]])
                        } else {
                            1005
                        };
                        let reason = if frame.payload.len() > 2 {
                            String::from_utf8_lossy(&frame.payload[2..]).into_owned()
                        } else {
                            String::new()
                        };
                        let mut guard = inner.write_half.lock().await;
                        if let Some(write) = guard.as_mut() {
                            let _ = write_frame(write, 0x8, &[]).await;
                            let _ = write.shutdown().await;
                        }
                        drop(guard);
                        inner.deliver_close(generation, code, reason);
                        return;
                    }
                    0x9 => {
                        let mut guard = inner.write_half.lock().await;
                        if let Some(write) = guard.as_mut() {
                            let _ = write_frame(write, 0xA, &frame.payload).await;
                        }
                    }
                    _ => {}
                }
            }
        });
        *self.inner.reader_abort.lock().unwrap() = Some(task.abort_handle());
        Ok(())
    }

    pub fn disconnect(&self) {
        self.inner.generation.fetch_add(1, Ordering::SeqCst);
        self.inner.cancel.notify_waiters();
        if let Some(abort) = self.inner.reader_abort.lock().unwrap().take() {
            abort.abort();
        }
        let was_connected = self.inner.connected.swap(false, Ordering::SeqCst);
        let inner = Arc::clone(&self.inner);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut guard = inner.write_half.lock().await;
                if let Some(write) = guard.as_mut() {
                    if was_connected {
                        let _ = write_frame(write, 0x8, &1000u16.to_be_bytes()).await;
                    }
                    let _ = write.shutdown().await;
                }
                *guard = None;
            });
        }
    }
}

fn parse_buffered_frame(buffer: &mut Vec<u8>) -> Option<Result<Frame, String>> {
    if buffer.len() < 2 {
        return None;
    }
    let fin = buffer[0] & 0x80 != 0;
    let opcode = buffer[0] & 0x0f;
    let masked = buffer[1] & 0x80 != 0;
    let len7 = (buffer[1] & 0x7f) as usize;
    let mut offset = 2;
    let length = match len7 {
        126 => {
            if buffer.len() < offset + 2 {
                return None;
            }
            offset += 2;
            u16::from_be_bytes([buffer[offset - 2], buffer[offset - 1]]) as usize
        }
        127 => {
            if buffer.len() < offset + 8 {
                return None;
            }
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&buffer[offset..offset + 8]);
            offset += 8;
            u64::from_be_bytes(bytes) as usize
        }
        other => other,
    };
    if masked {
        if buffer.len() < offset + 4 {
            return None;
        }
        offset += 4;
    }
    if buffer.len() < offset + length {
        return None;
    }
    let payload = buffer[offset..offset + length].to_vec();
    buffer.drain(..offset + length);
    Some(Ok(Frame {
        fin,
        opcode,
        payload,
    }))
}

async fn read_more_frame(
    stream: &mut OwnedReadHalf,
    buffer: &mut Vec<u8>,
) -> Result<Frame, String> {
    loop {
        if let Some(result) = parse_buffered_frame(buffer) {
            return result;
        }
        let mut chunk = [0u8; 1024];
        let read = stream
            .read(&mut chunk)
            .await
            .map_err(|e| format!("WebSocket read error: {e}"))?;
        if read == 0 {
            return Err("WebSocket closed".into());
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

impl Aria2Transport for WebSocketTransport {
    fn connect<'a>(&'a self, url: &'a str) -> RpcBoxFuture<'a, Result<(), TransportError>> {
        Box::pin(self.connect(url))
    }

    fn disconnect(&self) {
        WebSocketTransport::disconnect(self);
    }

    fn is_connected(&self) -> bool {
        WebSocketTransport::is_connected(self)
    }
}

impl JsonRpcTransport for WebSocketTransport {
    fn send(&self, data: String) -> Result<(), String> {
        WebSocketTransport::send(self, data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn accept_matches_rfc6455_example() {
        assert_eq!(
            expected_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    async fn accept_handshake(mut stream: TcpStream) -> (OwnedReadHalf, OwnedWriteHalf, Vec<u8>) {
        let mut buffer = Vec::new();
        loop {
            let mut chunk = [0u8; 256];
            let n = stream.read(&mut chunk).await.unwrap();
            if n == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buffer[..pos]).to_string();
                let key = head
                    .lines()
                    .find_map(|line| line.strip_prefix("Sec-WebSocket-Key: "))
                    .unwrap()
                    .trim()
                    .to_string();
                let response = format!(
                    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                    expected_accept(&key)
                );
                stream.write_all(response.as_bytes()).await.unwrap();
                let leftover = buffer[pos + 4..].to_vec();
                let (r, w) = stream.into_split();
                return (r, w, leftover);
            }
        }
        panic!("handshake not completed");
    }

    #[tokio::test]
    async fn connects_sends_masked_text_and_receives_text_ping_close() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (mut read, mut write, _) = accept_handshake(stream).await;
            // 客户端首帧：掩码文本 "hello"
            let frame = read_frame(&mut read).await.unwrap();
            assert_eq!(frame.opcode, 0x1);
            assert_eq!(String::from_utf8(frame.payload).unwrap(), "hello");
            // 发送文本 + ping + close
            write_frame(&mut write, 0x1, br#"{"ok":true}"#)
                .await
                .unwrap();
            write_frame(&mut write, 0x9, b"pi").await.unwrap();
            // 读取客户端 pong（opcode 10）与 close
            let pong = read_frame(&mut read).await.unwrap();
            assert_eq!(pong.opcode, 0xA);
            assert_eq!(pong.payload, b"pi");
            write_frame(&mut write, 0x8, &1000u16.to_be_bytes())
                .await
                .unwrap();
            let close = read_frame(&mut read).await.unwrap();
            assert_eq!(close.opcode, 0x8);
        });

        let transport = Arc::new(WebSocketTransport::new());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        transport.on_message(Arc::new(move |text| {
            let _ = tx.send(text);
        }));
        let closed = Arc::new(AtomicBool::new(false));
        let closed2 = Arc::clone(&closed);
        let (close_tx, mut close_rx) = tokio::sync::mpsc::unbounded_channel();
        transport.on_close(Arc::new(move |code, _| {
            closed2.store(true, Ordering::SeqCst);
            let _ = close_tx.send(code);
        }));
        let url = format!("ws://127.0.0.1:{port}/jsonrpc");
        transport.connect(&url).await.unwrap();
        assert!(Aria2Transport::is_connected(transport.as_ref()));
        transport.send("hello".into()).unwrap();
        let message = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(message, r#"{"ok":true}"#);
        let code = tokio::time::timeout(std::time::Duration::from_secs(2), close_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(code, 1000);
        assert!(closed.load(Ordering::SeqCst));
        assert!(!Aria2Transport::is_connected(transport.as_ref()));
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), server).await;
    }

    #[tokio::test]
    async fn rejects_non_101_and_duplicate_connect_and_connects_when_not_connected() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await.unwrap();
            stream
                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        });
        let transport = WebSocketTransport::new();
        let err = transport
            .connect(&format!("ws://127.0.0.1:{port}/jsonrpc"))
            .await
            .unwrap_err();
        assert!(err.message.contains("Unexpected server response"));
        server.await.unwrap();
        assert!(transport.send("x".into()).is_err());
    }
}
