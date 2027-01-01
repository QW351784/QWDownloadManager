//! 逐行移植自 XDM `app/preview/PreviewServer.kt`：`/play/<token>/...` 本地 HTTP 预览服务。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::preview::{PreviewSource, PreviewStatus};
use super::previews::{global_previews, preview_status_for, Previews, Reply};

/// 上游 `PreviewServer.PATH`。
pub const PATH: &str = "/play/";
/// 上游 `PreviewServer.MAX_REPLIES`：所有预览共用 8 个并发回复名额。
pub const MAX_REPLIES: usize = 8;
/// 上游 `POLL_MS`（300ms）的等待轮询切细为 50ms，便于关闭预览时及时切断回复。
const WAIT_SLICE_MS: u64 = 50;
/// 上游 `STALL_MS`：没有任何新字节的最长等待。
pub const STALL_MS: u64 = 60_000;
/// 上游 `FIRST_SEGMENT_WAIT_MS`：等待第一个分段生成播放列表的上限。
pub const FIRST_SEGMENT_WAIT_MS: u64 = 30_000;
/// 上游 `PLAYLIST_TYPE`。
pub const PLAYLIST_TYPE: &str = "application/vnd.apple.mpegurl";

/// 上游 `ByteRange`：一个只带起点的 `Range` 请求头。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ByteRange {
    /// 整个文件：没有请求头，或用了不支持的写法（HTTP 允许忽略）。
    Whole,
    /// 起点在文件末尾或之后。
    Unsatisfiable,
    /// 两端都包含。
    Part { first: i64, last: i64 },
}

impl ByteRange {
    /// 上游 `ByteRange.parse`。
    pub fn parse(header: Option<&str>, size: i64) -> ByteRange {
        let Some(header) = header else {
            return ByteRange::Whole;
        };
        let Some((first_text, last_text)) = parse_range_form(header.trim()) else {
            return ByteRange::Whole;
        };
        let Ok(first) = first_text.parse::<i64>() else {
            return ByteRange::Whole;
        };
        let last = if last_text.is_empty() {
            size - 1
        } else {
            match last_text.parse::<i64>() {
                Ok(last) => last,
                Err(_) => return ByteRange::Whole,
            }
        };
        if first >= size {
            ByteRange::Unsatisfiable
        } else if last < first {
            ByteRange::Whole
        } else {
            ByteRange::Part {
                first,
                last: last.min(size - 1),
            }
        }
    }
}

/// 等价于上游 `Regex("bytes=(\\d+)-(\\d*)", IGNORE_CASE).matchEntire(...)`。
fn parse_range_form(header: &str) -> Option<(&str, &str)> {
    let bytes = header.as_bytes();
    if bytes.len() < 8 || !bytes[..6].eq_ignore_ascii_case(b"bytes=") {
        return None;
    }
    let rest = &header[6..];
    let dash = rest.find('-')?;
    let first = &rest[..dash];
    let last = &rest[dash + 1..];
    if first.is_empty() || !first.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if !last.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((first, last))
}

/// 上游 `PreviewServer.contentType`：先按链接（URL 文件名）再按实际文件路径的扩展名。
pub fn content_type(path: &str, link: &str) -> &'static str {
    let extension = [extension_of(link.split('?').next().unwrap_or(link)), extension_of(path)]
        .into_iter()
        .find(|ext| !ext.is_empty())
        .unwrap_or("")
        .to_ascii_lowercase();
    match extension.as_str() {
        "mp4" | "m4v" | "m4s" => "video/mp4",
        "m4a" => "audio/mp4",
        "ts" | "m2ts" | "mts" => "video/mp2t",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "flv" => "video/x-flv",
        "wmv" => "video/x-ms-wmv",
        "mpg" | "mpeg" => "video/mpeg",
        "mp3" => "audio/mpeg",
        "aac" => "audio/aac",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        _ => "application/octet-stream",
    }
}

fn extension_of(value: &str) -> &str {
    let base = value.rsplit('/').next().unwrap_or(value);
    base.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("")
}

/// 上游 `PreviewServer` 的回复许可信号量（8 个并发）。
struct PermitGuard {
    active: Arc<Mutex<usize>>,
}

impl PermitGuard {
    fn try_acquire(active: Arc<Mutex<usize>>) -> Option<Self> {
        {
            let mut count = match active.lock() {
                Ok(count) => count,
                Err(poisoned) => poisoned.into_inner(),
            };
            if *count >= MAX_REPLIES {
                return None;
            }
            *count += 1;
        }
        Some(Self { active })
    }
}

impl Drop for PermitGuard {
    fn drop(&mut self) {
        let mut count = match self.active.lock() {
            Ok(count) => count,
            Err(poisoned) => poisoned.into_inner(),
        };
        *count = count.saturating_sub(1);
    }
}

/// 等待尚未写入的字节的响应体：按完整长度发送，缺数据时等待而不是提前 EOF。
struct PreviewBody {
    source: Arc<dyn PreviewSource>,
    path: PathBuf,
    file: Option<File>,
    /// 请求区间在原文件中的起始偏移（分片文件从 `segment.offset` 开始）。
    start: i64,
    /// 下一个要读的原文件绝对偏移。
    position: i64,
    /// 请求区间结束的绝对偏移（不含）。
    end: i64,
    /// 单文件预览的总长度；分片预览不使用该值（`ready_abs` 恒为 `end`）。
    file_size: i64,
    is_file: bool,
    closed: Arc<AtomicBool>,
    last_ready: i64,
    last_progress: Instant,
}

impl PreviewBody {
    fn new(
        source: Arc<dyn PreviewSource>,
        path: PathBuf,
        start: i64,
        position: i64,
        end: i64,
        file_size: i64,
        is_file: bool,
        closed: Arc<AtomicBool>,
    ) -> Self {
        Self {
            source,
            path,
            file: None,
            start,
            position,
            end,
            file_size,
            is_file,
            closed,
            last_ready: -1,
            last_progress: Instant::now(),
        }
    }

    fn ready_abs(&self) -> i64 {
        if !self.is_file {
            return self.end;
        }
        let ready = self
            .source
            .as_file()
            .map(|file| file.ready_bytes())
            .unwrap_or(0)
            .clamp(0, self.file_size.max(0));
        self.start + ready
    }
}

impl Read for PreviewBody {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.closed.load(Ordering::SeqCst) {
                return Ok(0);
            }
            if self.position >= self.end {
                return Ok(0);
            }
            let until = self.ready_abs().min(self.end);
            if self.position < until {
                // 延迟到确有字节可读时才打开文件：分片文件在首字节到达前可能还不存在。
                if self.file.is_none() {
                    self.file = Some(File::open(&self.path)?);
                }
                let want = ((until - self.position) as usize).min(buf.len());
                let file = self.file.as_mut().expect("file opened");
                file.seek(SeekFrom::Start(self.position as u64))?;
                let read = file.read(&mut buf[..want])?;
                if read == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "The file is shorter than expected",
                    ));
                }
                self.position += read as i64;
                self.last_progress = Instant::now();
                return Ok(read);
            }
            if self.source.ended() {
                return Ok(0);
            }
            if until != self.last_ready {
                self.last_ready = until;
                self.last_progress = Instant::now();
            }
            if self.last_progress.elapsed() > Duration::from_millis(STALL_MS) {
                return Ok(0);
            }
            thread::sleep(Duration::from_millis(WAIT_SLICE_MS));
        }
    }
}

/// 解析后的最小 HTTP 请求（预览路由只用到方法、路径和请求头）。
struct HttpRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
}

impl HttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

enum ResponseBody {
    Bytes(Vec<u8>),
    Stream(PreviewBody),
}

struct HttpResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: ResponseBody,
    length: usize,
}

impl HttpResponse {
    fn bytes(status: u16, mut headers: Vec<(String, String)>, bytes: Vec<u8>) -> Self {
        headers.retain(|(name, _)| !name.eq_ignore_ascii_case("Content-Length"));
        let length = bytes.len();
        Self {
            status,
            headers,
            body: ResponseBody::Bytes(bytes),
            length,
        }
    }

    fn stream(
        status: u16,
        mut headers: Vec<(String, String)>,
        body: PreviewBody,
        length: usize,
    ) -> Self {
        headers.retain(|(name, _)| !name.eq_ignore_ascii_case("Content-Length"));
        Self {
            status,
            headers,
            body: ResponseBody::Stream(body),
            length,
        }
    }
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        206 => "Partial Content",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        416 => "Range Not Satisfiable",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

fn read_http_request(stream: &mut TcpStream) -> Option<HttpRequest> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(0) => return None,
            Ok(_) => head.push(byte[0]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
        if head.len() > 64 * 1024 {
            return None;
        }
    }
    let text = String::from_utf8_lossy(&head).into_owned();
    let mut lines = text.split("\r\n");
    let mut request_line = lines.next()?.split_whitespace();
    let method = request_line.next()?.to_string();
    let path = request_line.next()?.to_string();
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    Some(HttpRequest {
        method,
        path,
        headers,
    })
}

/// 直接写向 TCP 连接：不缓冲整个回复体，已就绪的字节立即发出，未下载的部分再等待。
fn write_response(stream: &mut TcpStream, head_only: bool, response: HttpResponse) {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\n",
        response.status,
        reason_phrase(response.status)
    );
    for (name, value) in &response.headers {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        response.length
    ));
    if stream.write_all(head.as_bytes()).is_err() {
        finish_response(stream);
        return;
    }
    if head_only {
        finish_response(stream);
        return;
    }
    match response.body {
        ResponseBody::Bytes(bytes) => {
            let _ = stream.write_all(&bytes);
        }
        ResponseBody::Stream(mut body) => {
            let mut buffer = [0u8; 64 * 1024];
            loop {
                match body.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        if stream.write_all(&buffer[..read]).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    }
    finish_response(stream);
}

/// Windows 上仅调用 `shutdown(Write)` 后立即 `closesocket` 仍可能丢弃排队中的
/// 发送数据，让客户端只读到截断的响应体（表现为 `UnexpectedEof`）。这里先发
/// FIN，再等待对端读完并关闭（或短暂超时）后才返回，让调用方安全析构连接。
fn finish_response(stream: &mut TcpStream) {
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Write);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut sink = [0u8; 64];
    while Instant::now() < deadline {
        match stream.read(&mut sink) {
            Ok(0) => break,
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

/// 上游 `PreviewServer`：把正在下载的文件/分片按 `/play/<token>/...` 回复给播放器。
pub struct PreviewServer {
    previews: Arc<Previews>,
    source_of: Arc<dyn Fn(i64) -> PreviewStatus + Send + Sync>,
    active: Arc<Mutex<usize>>,
}

impl PreviewServer {
    pub fn new(
        previews: Arc<Previews>,
        source_of: Arc<dyn Fn(i64) -> PreviewStatus + Send + Sync>,
    ) -> Self {
        Self {
            previews,
            source_of,
            active: Arc::new(Mutex::new(0)),
        }
    }

    /// 处理一条连接上的单个 `/play` 请求。上游集成服务器 `keepAlive=false`，
    /// 本实现同样一回合一连接，并在响应头明确 `Connection: close`。
    fn serve_connection(&self, mut stream: TcpStream) {
        // Windows 上 accept 可能继承监听 socket 的非阻塞模式；不显式切回阻塞，
        // 大响应体会在发送缓冲区满时 write_all 返回 WouldBlock 而提前截断。
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
        let Some(request) = read_http_request(&mut stream) else {
            return;
        };
        let head_only = request.method.eq_ignore_ascii_case("HEAD");
        // 网页不能借回环地址读预览：带 Origin 的浏览器请求一律拒绝（与上游 RequestFilter 一致）。
        if request.header("Origin").is_some() {
            write_response(&mut stream, head_only, refuse(403, "Forbidden", Vec::new()));
            return;
        }
        if !request.method.eq_ignore_ascii_case("GET") && !head_only {
            write_response(&mut stream, false, refuse(405, "Method Not Allowed", Vec::new()));
            return;
        }
        let path_only = request.path.split('?').next().unwrap_or("");
        let Some(rest) = path_only.strip_prefix(PATH) else {
            write_response(&mut stream, head_only, refuse(404, "Not Found", Vec::new()));
            return;
        };
        let (token, name) = rest.split_once('/').unwrap_or((rest, ""));
        let Some(entry) = self.previews.find(token) else {
            write_response(&mut stream, head_only, refuse(404, "Not Found", Vec::new()));
            return;
        };
        let Some(_permit) = PermitGuard::try_acquire(self.active.clone()) else {
            write_response(
                &mut stream,
                head_only,
                refuse(503, "Service Unavailable", Vec::new()),
            );
            return;
        };
        let Some(reply) = entry.open() else {
            write_response(&mut stream, head_only, refuse(404, "Not Found", Vec::new()));
            return;
        };
        let closed = Arc::new(AtomicBool::new(false));
        let flag = closed.clone();
        if !reply.hold(Box::new(move || flag.store(true, Ordering::SeqCst))) {
            write_response(&mut stream, head_only, refuse(404, "Not Found", Vec::new()));
            return;
        }
        // 在回复登记之后才取源：正在收尾的下载到这里要么被拒，要么被 `Previews.close` 切断。
        let source = match (self.source_of)(entry.id) {
            PreviewStatus::Ready(source) => source,
            _ => {
                write_response(&mut stream, head_only, refuse(404, "Not Found", Vec::new()));
                return;
            }
        };
        let response = self.build_response(&request, source, name, closed);
        write_response(&mut stream, head_only, response);
        // 回复（包括流式读取期间）完成后才丢弃登记，供 `Previews.close` 等待。
        drop(reply);
    }

    fn build_response(
        &self,
        request: &HttpRequest,
        source: Arc<dyn PreviewSource>,
        name: &str,
        closed: Arc<AtomicBool>,
    ) -> HttpResponse {
        if let Some(file) = source.as_file() {
            let path = file.path();
            let size = file.size().max(0);
            return send_stream(
                request,
                source,
                PathBuf::from(&path),
                0,
                size,
                true,
                content_type(&path, &request.path),
                closed,
            );
        }
        if source.as_segment().is_some() {
            if let Some(segment_name) = name.strip_prefix("seg/") {
                let Some(segment) = source
                    .as_segment()
                    .and_then(|preview| preview.segment(segment_name))
                else {
                    return refuse(404, "Not Found", Vec::new());
                };
                let length = std::fs::metadata(&segment.path)
                    .map(|meta| meta.len() as i64)
                    .unwrap_or(0);
                let size = (length - segment.offset).max(0);
                return send_stream(
                    request,
                    source,
                    PathBuf::from(segment.path),
                    segment.offset,
                    size,
                    false,
                    content_type(name, name),
                    closed,
                );
            }
            if let Some(key_name) = name.strip_prefix("key/") {
                let key = key_name
                    .parse::<i32>()
                    .ok()
                    .and_then(|index| source.as_segment().and_then(|preview| preview.key(index)));
                return match key {
                    Some(bytes) => send_whole(bytes, "application/octet-stream"),
                    None => refuse(404, "Not Found", Vec::new()),
                };
            }
            let playlist = await_playlist(source.clone(), name, &closed);
            return match playlist {
                Some(text) => send_whole(text.into_bytes(), PLAYLIST_TYPE),
                None => refuse(404, "Not Found", Vec::new()),
            };
        }
        refuse(404, "Not Found", Vec::new())
    }
}

/// 上游 `PreviewServer.awaitPlaylist`：没有分段的播放列表会让播放器放弃，所以等第一个分段出现。
fn await_playlist(
    source: Arc<dyn PreviewSource>,
    name: &str,
    closed: &AtomicBool,
) -> Option<String> {
    if !name.ends_with(".m3u8") {
        return None;
    }
    let deadline = Instant::now() + Duration::from_millis(FIRST_SEGMENT_WAIT_MS);
    loop {
        if let Some(playlist) = source
            .as_segment()
            .and_then(|preview| preview.playlist(name))
        {
            return Some(playlist);
        }
        if closed.load(Ordering::SeqCst) || source.ended() || Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(WAIT_SLICE_MS));
    }
}

/// 上游 `PreviewServer.send`。
#[allow(clippy::too_many_arguments)]
fn send_stream(
    request: &HttpRequest,
    source: Arc<dyn PreviewSource>,
    path: PathBuf,
    start: i64,
    size: i64,
    is_file: bool,
    media_type: &str,
    closed: Arc<AtomicBool>,
) -> HttpResponse {
    let range = ByteRange::parse(request.header("Range"), size);
    if range == ByteRange::Unsatisfiable {
        let extra = vec![("Content-Range".to_string(), format!("bytes */{size}"))];
        return refuse(416, "Range Not Satisfiable", extra);
    }
    let part = match range {
        ByteRange::Part { first, last } => Some((first, last)),
        _ => None,
    };
    let mut headers: Vec<(String, String)> = vec![
        ("Content-Type".to_string(), media_type.to_string()),
        ("Accept-Ranges".to_string(), "bytes".to_string()),
        ("Cache-Control".to_string(), "no-store".to_string()),
    ];
    let status = if let Some((first, last)) = part {
        headers.push((
            "Content-Range".to_string(),
            format!("bytes {first}-{last}/{size}"),
        ));
        206
    } else {
        200
    };
    let position = start + part.map(|(first, _)| first).unwrap_or(0);
    let last = part.map(|(_, last)| last).unwrap_or(size - 1);
    let end = start + last + 1;
    let length = (end - position).max(0);
    let body = PreviewBody::new(
        source, path, start, position, end, size, is_file, closed,
    );
    HttpResponse::stream(status, headers, body, length as usize)
}

/// 上游 `RequestContext.sendWhole`：整块发送播放列表或 AES 密钥。
fn send_whole(bytes: Vec<u8>, media_type: &str) -> HttpResponse {
    HttpResponse::bytes(
        200,
        vec![
            ("Content-Type".to_string(), media_type.to_string()),
            ("Cache-Control".to_string(), "no-store".to_string()),
        ],
        bytes,
    )
}

fn refuse(status: u16, message: &str, extra: Vec<(String, String)>) -> HttpResponse {
    let mut headers = vec![("Content-Type".to_string(), "text/plain".to_string())];
    headers.extend(extra);
    HttpResponse::bytes(status, headers, message.as_bytes().to_vec())
}

/// 单独监听回环端口的预览 HTTP 服务（生产由 [ensure_preview_server] 启动）。
pub struct PreviewHttpServer {
    port: u16,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl PreviewHttpServer {
    /// 在 `127.0.0.1:0` 启动一个预览服务；`source_of` 返回任务当前的预览状态。
    pub fn start_loopback<F>(previews: Arc<Previews>, source_of: F) -> io::Result<Self>
    where
        F: Fn(i64) -> PreviewStatus + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr: SocketAddr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let handler = Arc::new(PreviewServer::new(previews, Arc::new(source_of)));
        let stop = Arc::new(AtomicBool::new(false));
        let loop_stop = stop.clone();
        let join = thread::Builder::new()
            .name("qw-xdm-preview-server".into())
            .spawn(move || {
                while !loop_stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let handler = handler.clone();
                            let _ = thread::Builder::new()
                                .name("qw-xdm-preview-reply".into())
                                .spawn(move || handler.serve_connection(stream));
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(20));
                        }
                        Err(_) => break,
                    }
                }
            })?;
        Ok(Self {
            port: addr.port(),
            stop,
            join: Some(join),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for PreviewHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

static GLOBAL_SERVER: OnceLock<Mutex<Option<PreviewHttpServer>>> = OnceLock::new();

/// 启动（仅一次）进程级回环预览服务并返回端口；任务开始后由 FFI/宿主按需调用。
pub fn ensure_preview_server() -> Option<u16> {
    let lock = GLOBAL_SERVER.get_or_init(|| Mutex::new(None));
    let mut guard = match lock.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if guard.is_none() {
        let previews = global_previews();
        match PreviewHttpServer::start_loopback(previews, preview_status_for) {
            Ok(server) => *guard = Some(server),
            Err(_) => return None,
        }
    }
    guard.as_ref().map(|server| server.port())
}

/// 为任务生成预览链接，并把单条目播放列表写到预览目录；失败返回错误消息。
pub fn open_preview_link(id: i64, file_name: &str) -> Result<(String, PathBuf), String> {
    let Some(port) = ensure_preview_server() else {
        return Err("预览服务启动失败".into());
    };
    let previews = global_previews();
    let link = previews
        .link_with(id, file_name, port, preview_status_for)
        .ok_or_else(|| "当前不可预览（未开始下载或不支持边下边看）".to_string())?;
    let playlist = previews
        .write_playlist(id, file_name, &link.url)
        .map_err(|error| format!("写入播放列表失败: {error}"))?;
    Ok((link.url, playlist))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::xdm::preview::{
        FilePreview, SegmentFile, SegmentPreview,
    };
    use std::io::Write;
    use std::net::TcpStream;
    use std::sync::atomic::AtomicI64;
    use std::time::SystemTime;

    struct TestFile {
        path: String,
        size: i64,
        ready: Arc<AtomicI64>,
        ended: Arc<AtomicBool>,
    }
    impl PreviewSource for TestFile {
        fn ended(&self) -> bool {
            self.ended.load(Ordering::SeqCst)
        }
        fn as_file(&self) -> Option<&dyn FilePreview> {
            Some(self)
        }
    }
    impl FilePreview for TestFile {
        fn path(&self) -> String {
            self.path.clone()
        }
        fn size(&self) -> i64 {
            self.size
        }
        fn ready_bytes(&self) -> i64 {
            self.ready.load(Ordering::SeqCst)
        }
    }

    struct TestSegment {
        ended: Arc<AtomicBool>,
        playlist: Arc<Mutex<Option<String>>>,
        segment_path: String,
        key: Vec<u8>,
    }
    impl PreviewSource for TestSegment {
        fn ended(&self) -> bool {
            self.ended.load(Ordering::SeqCst)
        }
        fn as_segment(&self) -> Option<&dyn SegmentPreview> {
            Some(self)
        }
    }
    impl SegmentPreview for TestSegment {
        fn playlist(&self, name: &str) -> Option<String> {
            if name == "index.m3u8" {
                self.playlist.lock().unwrap().clone()
            } else {
                None
            }
        }
        fn segment(&self, name: &str) -> Option<SegmentFile> {
            if name == "1.ts" {
                Some(SegmentFile {
                    path: self.segment_path.clone(),
                    offset: 100,
                })
            } else {
                None
            }
        }
        fn key(&self, index: i32) -> Option<Vec<u8>> {
            if index == 0 {
                Some(self.key.clone())
            } else {
                None
            }
        }
    }

    struct Reply {
        code: u16,
        headers: Vec<(String, String)>,
        stream: TcpStream,
    }

    impl Reply {
        fn header(&self, name: &str) -> Option<&str> {
            let lower = name.to_ascii_lowercase();
            self.headers
                .iter()
                .find(|(key, _)| *key == lower)
                .map(|(_, value)| value.as_str())
        }

        fn read_body(&mut self, label: &str) -> Vec<u8> {
            let length = self
                .header("Content-Length")
                .and_then(|value| value.parse::<usize>().ok());
            match length {
                Some(length) => {
                    let mut buffer = vec![0u8; length];
                    let mut read = 0usize;
                    while read < length {
                        match self.stream.read(&mut buffer[read..]) {
                            Ok(0) => panic!(
                                "{label}: response body truncated at {read}/{length} bytes"
                            ),
                            Ok(count) => read += count,
                            Err(error)
                                if error.kind() == io::ErrorKind::Interrupted =>
                            {
                                continue;
                            }
                            Err(error) => panic!(
                                "{label}: response body read failed at {read}/{length} bytes: {error}"
                            ),
                        }
                    }
                    buffer
                }
                None => {
                    let mut buffer = Vec::new();
                    self.stream.read_to_end(&mut buffer).unwrap();
                    buffer
                }
            }
        }

        fn body_byte(&mut self) -> i32 {
            let _ = self
                .stream
                .set_read_timeout(Some(Duration::from_millis(800)));
            let mut byte = [0u8; 1];
            match self.stream.read(&mut byte) {
                Ok(0) => -1,
                Ok(_) => byte[0] as i32,
                Err(_) => -1,
            }
        }
    }

    struct Fixture {
        dir: PathBuf,
        id: i64,
        data: Vec<u8>,
        ready: Arc<AtomicI64>,
        ended: Arc<AtomicBool>,
        status: Arc<Mutex<PreviewStatus>>,
        previews: Arc<Previews>,
        server: Option<PreviewHttpServer>,
        port: u16,
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "qw-xdm-preview-server-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn data() -> Vec<u8> {
        let mut state: u64 = 5;
        (0..300_000)
            .map(|_| {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                (state >> 32) as u8
            })
            .collect()
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let dir = temp_dir(name);
            let data = data();
            let file = dir.join("movie.part");
            std::fs::write(&file, &data).unwrap();
            let ready = Arc::new(AtomicI64::new(data.len() as i64));
            let ended = Arc::new(AtomicBool::new(false));
            let status = Arc::new(Mutex::new(PreviewStatus::Ready(Arc::new(TestFile {
                path: file.to_string_lossy().into_owned(),
                size: data.len() as i64,
                ready: ready.clone(),
                ended: ended.clone(),
            }))));
            let previews = Arc::new(Previews::new(dir.join("preview")));
            let status_for_source = status.clone();
            let server = PreviewHttpServer::start_loopback(previews.clone(), move |_| {
                status_for_source.lock().unwrap().clone()
            })
            .expect("start preview server");
            let port = server.port();
            Self {
                dir,
                id: -9_000_000 - (name.len() as i64),
                data,
                ready,
                ended,
                status,
                previews,
                server: Some(server),
                port,
            }
        }

        fn link(&self, name: &str) -> String {
            format!("/play/{}/{name}", self.previews.open(self.id).token)
        }

        fn request(&self, path: &str, headers: &[&str], method: &str) -> Reply {
            let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut raw = format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n",
                self.port
            );
            for header in headers {
                raw.push_str(header);
                raw.push_str("\r\n");
            }
            raw.push_str("\r\n");
            stream.write_all(raw.as_bytes()).unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                let count = stream.read(&mut byte).unwrap();
                assert!(count > 0, "connection closed before response head");
                head.push(byte[0]);
            }
            let text = String::from_utf8_lossy(&head).into_owned();
            let mut lines = text.trim_end_matches("\r\n").split("\r\n");
            let status_line = lines.next().unwrap();
            let code = status_line
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse::<u16>()
                .unwrap();
            let headers = lines
                .filter_map(|line| {
                    line.split_once(':')
                        .map(|(key, value)| (key.to_ascii_lowercase(), value.trim().to_string()))
                })
                .collect();
            Reply {
                code,
                headers,
                stream,
            }
        }

        fn get(&self, path: &str) -> Reply {
            self.request(path, &[], "GET")
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.ended.store(true, Ordering::SeqCst);
            self.previews.close(self.id);
            self.server.take();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn ranges_are_parsed_as_players_send_them() {
        assert_eq!(
            ByteRange::parse(Some("bytes=0-"), 100),
            ByteRange::Part { first: 0, last: 99 }
        );
        assert_eq!(
            ByteRange::parse(Some("Bytes=10-20"), 100),
            ByteRange::Part { first: 10, last: 20 }
        );
        assert_eq!(
            ByteRange::parse(Some("bytes=10-5000"), 100),
            ByteRange::Part { first: 10, last: 99 }
        );
        assert_eq!(
            ByteRange::parse(Some("bytes=100-"), 100),
            ByteRange::Unsatisfiable
        );
        for whole in [
            None,
            Some(""),
            Some("bytes=-5"),
            Some("bytes=0-1,5-6"),
            Some("items=0-1"),
            Some("bytes=20-10"),
            Some("bytes=99999999999999999999-"),
        ] {
            assert_eq!(ByteRange::parse(whole, 100), ByteRange::Whole, "{whole:?}");
        }
    }

    #[test]
    fn whole_file_and_ranges() {
        let fixture = Fixture::new("whole");
        let link = fixture.link("movie.mp4");
        let mut whole = fixture.get(&link);
        assert_eq!(whole.code, 200);
        assert_eq!(whole.header("Content-Type"), Some("video/mp4"));
        assert_eq!(whole.header("Accept-Ranges"), Some("bytes"));
        assert_eq!(whole.read_body("whole"), fixture.data);

        let mut part = fixture.request(&link, &["Range: bytes=1000-1999"], "GET");
        assert_eq!(part.code, 206);
        assert_eq!(
            part.header("Content-Range"),
            Some(format!("bytes 1000-1999/{}", fixture.data.len()).as_str())
        );
        assert_eq!(part.read_body("range part"), fixture.data[1000..2000].to_vec());

        let unsatisfiable = fixture.request(&link, &[&format!("Range: bytes={}-", fixture.data.len())], "GET");
        assert_eq!(unsatisfiable.code, 416);

        let mut head = fixture.request(&link, &[], "HEAD");
        assert_eq!(
            head.header("Content-Length"),
            Some(fixture.data.len().to_string().as_str())
        );
        head.stream.set_nonblocking(true).unwrap();
        let mut byte = [0u8; 1];
        match head.stream.read(&mut byte) {
            Ok(0) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Ok(_) => panic!("HEAD returned a body"),
            Err(error) => panic!("HEAD read failed: {error}"),
        }
    }

    #[test]
    fn a_reply_waits_for_bytes_that_are_still_to_come_and_never_sends_others() {
        let fixture = Fixture::new("wait");
        fixture.ready.store(1000, Ordering::SeqCst);
        let link = fixture.link("movie.mp4");
        let mut reply = fixture.request(&link, &["Range: bytes=500-"], "GET");
        assert_eq!(
            reply.header("Content-Length"),
            Some((fixture.data.len() - 500).to_string().as_str()),
            "the full length is announced"
        );
        let mut first = vec![0u8; 500];
        reply.stream.read_exact(&mut first).unwrap();
        assert_eq!(first, fixture.data[500..1000].to_vec());
        thread::sleep(Duration::from_millis(500));
        reply.stream.set_nonblocking(true).unwrap();
        let mut probe = [0u8; 1];
        match reply.stream.read(&mut probe) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            other => panic!("nothing past what is ready, got {other:?}"),
        }
        reply.stream.set_nonblocking(false).unwrap();
        fixture.ready.store(fixture.data.len() as i64, Ordering::SeqCst);
        let mut rest = vec![0u8; fixture.data.len() - 1000];
        reply.stream.read_exact(&mut rest).unwrap();
        assert_eq!(rest, fixture.data[1000..].to_vec());
    }

    #[test]
    fn a_reply_is_cut_when_the_download_ends() {
        let fixture = Fixture::new("cut");
        fixture.ready.store(1000, Ordering::SeqCst);
        let link = fixture.link("movie.mp4");
        let mut reply = fixture.get(&link);
        let mut first = vec![0u8; 1000];
        reply.stream.read_exact(&mut first).unwrap();
        fixture.ended.store(true, Ordering::SeqCst);
        assert_eq!(reply.body_byte(), -1);
    }

    #[test]
    fn closing_cuts_replies_frees_the_file_and_refuses_the_link() {
        let fixture = Fixture::new("close");
        fixture.ready.store(1000, Ordering::SeqCst);
        let path = fixture.link("movie.mp4");
        let mut reply = fixture.get(&path);
        let mut first = vec![0u8; 1000];
        reply.stream.read_exact(&mut first).unwrap();
        let told = Arc::new(AtomicBool::new(false));
        let told_flag = told.clone();
        fixture
            .previews
            .open(fixture.id)
            .when_closed(move || told_flag.store(true, Ordering::SeqCst));

        let before = Instant::now();
        fixture.previews.close(fixture.id);
        assert!(
            before.elapsed() < Duration::from_millis(1500),
            "the reply was still open after the wait"
        );
        assert!(told.load(Ordering::SeqCst), "the dialog is told");
        assert_eq!(reply.body_byte(), -1);
        assert_eq!(fixture.get(&path).code, 404, "the old link is dead");
        assert_ne!(path, fixture.link("movie.mp4"), "a new preview has another token");
    }

    #[test]
    fn closing_while_requests_keep_coming_leaves_none_reading() {
        let fixture = Fixture::new("close-many");
        fixture.ready.store(1000, Ordering::SeqCst);
        let entry = fixture.previews.open(fixture.id);
        let path = fixture.link("movie.mp4");
        let port = fixture.port;
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let path = path.clone();
                thread::spawn(move || {
                    for _ in 0..20 {
                        let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
                            continue;
                        };
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(800)));
                        let raw = format!(
                            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
                        );
                        if stream.write_all(raw.as_bytes()).is_err() {
                            continue;
                        }
                        // 只读到响应头就挂断：模拟播放器不断来请求，不等待整个响应体。
                        let mut head = Vec::new();
                        let mut byte = [0u8; 1];
                        while !head.ends_with(b"\r\n\r\n") {
                            match stream.read(&mut byte) {
                                Ok(0) | Err(_) => break,
                                Ok(_) => head.push(byte[0]),
                            }
                        }
                    }
                })
            })
            .collect();
        thread::sleep(Duration::from_millis(30));
        fixture.previews.close(fixture.id);
        assert!(entry.open().is_none(), "nothing can start reading after close returned");
        for worker in workers {
            worker.join().unwrap();
        }
        assert!(entry.token.chars().all(|ch| ch.is_ascii_hexdigit()));
    }

    #[test]
    fn a_web_page_cant_use_it() {
        let fixture = Fixture::new("web");
        let path = fixture.link("movie.mp4");
        assert_eq!(
            fixture
                .request(&path, &["Origin: https://evil.example"], "GET")
                .code,
            403
        );
        assert_eq!(
            fixture
                .request(&path, &["Origin: chrome-extension://abc"], "GET")
                .code,
            403
        );
        assert_eq!(
            fixture
                .request(&path, &["Content-Length: 0"], "POST")
                .code,
            405
        );
        assert_eq!(
            fixture
                .get(&format!("/play/{}/movie.mp4", "0".repeat(32)))
                .code,
            404
        );
        assert_eq!(
            fixture.get(&format!("/play/{}/movie.mp4", fixture.id)).code,
            404,
            "the id is no token"
        );
    }

    #[test]
    fn not_more_than_eight_replies_at_once() {
        let fixture = Fixture::new("eight");
        fixture.ready.store(10, Ordering::SeqCst);
        let path = fixture.link("movie.mp4");
        let mut held = Vec::new();
        for _ in 0..8 {
            let mut reply = fixture.get(&path);
            assert_eq!(reply.code, 200);
            let mut first = vec![0u8; 10];
            reply.stream.read_exact(&mut first).unwrap();
            held.push(reply);
        }
        assert_eq!(fixture.get(&path).code, 503);
    }

    #[test]
    fn segments_keys_and_the_playlist() {
        let fixture = Fixture::new("segments");
        let segment = fixture.dir.join("s1");
        std::fs::write(&segment, &fixture.data).unwrap();
        let key: Vec<u8> = (0..16u8).collect();
        let playlist = Arc::new(Mutex::new(None::<String>));
        *fixture.status.lock().unwrap() = PreviewStatus::Ready(Arc::new(TestSegment {
            ended: fixture.ended.clone(),
            playlist: playlist.clone(),
            segment_path: segment.to_string_lossy().into_owned(),
            key: key.clone(),
        }));

        let mut media = fixture.get(&fixture.link("seg/1.ts"));
        assert_eq!(media.header("Content-Type"), Some("video/mp2t"));
        assert_eq!(media.read_body("segment media"), fixture.data[100..].to_vec());
        let mut key_reply = fixture.get(&fixture.link("key/0"));
        assert_eq!(key_reply.read_body("key"), key);
        for missing in ["seg/2.ts", "key/1", "key/x", "other"] {
            assert_eq!(fixture.get(&fixture.link(missing)).code, 404, "{missing}");
        }

        let setter = playlist.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(600));
            *setter.lock().unwrap() = Some("#EXTM3U\n".to_string());
        });
        let mut reply = fixture.get(&fixture.link("index.m3u8"));
        assert_eq!(reply.code, 200, "waits for the first segment");
        assert_eq!(
            reply.header("Content-Type"),
            Some("application/vnd.apple.mpegurl")
        );
        assert_eq!(reply.read_body("playlist"), b"#EXTM3U\n".to_vec());
    }

    #[test]
    fn content_types_follow_the_link_then_the_file() {
        assert_eq!(content_type("movie.part", "/play/t/movie.mp4"), "video/mp4");
        assert_eq!(content_type("movie.part", "/play/t/movie.mp4?x=1"), "video/mp4");
        assert_eq!(content_type("s1.ts", "seg/s1.ts"), "video/mp2t");
        assert_eq!(content_type("a", "b"), "application/octet-stream");
        assert_eq!(content_type("movie.MKV", "link"), "video/x-matroska");
    }

    #[test]
    fn open_preview_link_uses_the_global_registry() {
        // 仅验证未登记任务不会伪造链接；真正启动全局预览服务由 FFI 测试覆盖。
        let previews = Previews::new(temp_dir("open-link"));
        assert!(previews
            .link_with(42, "movie.mp4", 1, |_| PreviewStatus::NotReady)
            .is_none());
    }
}
