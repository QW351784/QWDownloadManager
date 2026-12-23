//! 逐行移植自 JDownloader 2 `src/jd/plugins/download/raf/HTTPChunk.java`：
//! `openConnection` 请求头（Accept-Encoding: identity、按 `ChunkRange` 重建 Range）、
//! 响应 Range/状态校验、`downloadConnection` 的 LimitedInputStream 长度限制、
//! 已标记区间重叠写入检测、EOF 空读 `No bytes read!`、磁盘满/写入失败错误分类与取消。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::Path;
use std::sync::Mutex;

use super::bytes_map::FileBytesMap;
use super::chunk::{
    check_opened_chunk_response, check_reused_connection_range, ChunkError, ChunkRange,
    ChunkValidationOutcome,
};
use super::connection_validation::{chunk_validation_outcome, validate_connection};
use super::download_executor::{
    DownloadRequest, DownloadResponse, DownloadResponseHead, DownloadTransport,
};
use super::probe_executor::ProbeTransportError;

const CHUNK_BUFFER_SIZE: usize = 64 * 1024;

/// 允许在线程池中共享的下载传输层；任何 `DownloadTransport + Sync` 自动实现。
pub trait ParallelDownloadTransport: Sync {
    fn open_chunk(
        &self,
        request: &DownloadRequest,
    ) -> Result<DownloadResponse, ProbeTransportError>;
}

impl<T: DownloadTransport + Sync> ParallelDownloadTransport for T {
    fn open_chunk(
        &self,
        request: &DownloadRequest,
    ) -> Result<DownloadResponse, ProbeTransportError> {
        self.open(request)
    }
}

pub trait ChunkObserver: Sync {
    fn on_chunk_progress(&self, _current: i64, _total: i64) {}

    /// 聚合进度：已完成标记字节数（`FileBytesMap.markedBytesLive`）与总大小。
    fn on_total_progress(&self, _marked: i64, _total: i64) {}

    fn is_cancelled(&self) -> bool {
        false
    }
}

pub struct NoopChunkObserver;

impl ChunkObserver for NoopChunkObserver {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkRunOutcome {
    pub error: ChunkError,
    pub error_message: Option<String>,
    pub accepted: bool,
    pub warning: Option<String>,
    pub bytes_written: i64,
    /// 响应头确认的总大小（206 Content-Range total 优先，其次 200 Content-Length）。
    pub response_total_size: Option<i64>,
    /// 本分片本次是否成功读到 EOF（上游 `validLoaded = true`）。
    pub valid_loaded: bool,
}

impl ChunkRunOutcome {
    fn rejected(error: ChunkError, message: Option<String>) -> Self {
        Self {
            error,
            error_message: message,
            accepted: false,
            warning: None,
            bytes_written: 0,
            response_total_size: None,
            valid_loaded: false,
        }
    }
}

fn header_has(headers: &HashMap<String, String>, name: &str) -> bool {
    headers.keys().any(|key| key.eq_ignore_ascii_case(name))
}

fn set_header(headers: &mut HashMap<String, String>, name: &str, value: impl Into<String>) {
    if let Some(existing) = headers
        .keys()
        .find(|key| key.eq_ignore_ascii_case(name))
        .cloned()
    {
        headers.remove(&existing);
    }
    headers.insert(name.to_string(), value.into());
}

pub fn chunk_request_with_range(
    base: &DownloadRequest,
    chunk_range: &ChunkRange,
) -> DownloadRequest {
    let mut headers = base.headers.clone();
    set_header(&mut headers, "Accept-Encoding", "identity");
    if let Some(existing) = headers
        .keys()
        .find(|key| key.eq_ignore_ascii_case("Range"))
        .cloned()
    {
        headers.remove(&existing);
    }
    if chunk_range.is_range_requested() {
        if let Some(value) = chunk_range.range_header_content(false) {
            set_header(&mut headers, "Range", value);
        }
    }
    DownloadRequest {
        method: base.method,
        url: base.url.clone(),
        headers,
        post_data: base.post_data.clone(),
    }
}

fn response_total(
    head: &DownloadResponseHead,
    status: Option<u16>,
    range: Option<[i64; 3]>,
) -> Option<i64> {
    match (status, range) {
        (Some(206), Some(range)) if range[2] >= 0 => Some(range[2]),
        _ => {
            let length = head.content_length();
            if length >= 0 {
                Some(length)
            } else {
                None
            }
        }
    }
}

fn is_disk_full(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(28) | Some(112))
}

#[cfg(unix)]
fn write_all_at(file: &File, mut offset: u64, mut data: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !data.is_empty() {
        let written = file.write_at(data, offset)?;
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write whole buffer",
            ));
        }
        offset += written as u64;
        data = &data[written..];
    }
    Ok(())
}

#[cfg(windows)]
fn write_all_at(file: &File, mut offset: u64, mut data: &[u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !data.is_empty() {
        let written = file.seek_write(data, offset)?;
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write whole buffer",
            ));
        }
        offset += written as u64;
        data = &data[written..];
    }
    Ok(())
}

/// 对应 `HTTPChunk.run0/openConnection/downloadConnection` 的阻塞单分片执行。
/// `map` 用于与 `HTTPDownloader.write` 一致的已标记区间重叠检测并实时标记成功写入的字节。
#[allow(clippy::too_many_arguments)]
pub fn run_http_chunk<T: ParallelDownloadTransport + ?Sized, O: ChunkObserver + ?Sized>(
    transport: &T,
    base_request: &DownloadRequest,
    chunk_range: &mut ChunkRange,
    verified_file_size: i64,
    map: Option<&Mutex<FileBytesMap>>,
    part_path: &Path,
    observer: &O,
) -> ChunkRunOutcome {
    run_http_chunk_with_connection(
        transport,
        base_request,
        chunk_range,
        verified_file_size,
        map,
        part_path,
        observer,
        None,
        None,
    )
}

/// 带初始连接（`HTTPDownloader.connect` 打开的首连接）与初始响应头校验的 `HTTPChunk` 执行。
/// `preopened` 对应 `HTTPChunk.reuseConnection` 分支：直接复用已打开的响应流并做 Range 校验；
/// 新开连接时用 `initial_head` 执行 `HTTPDownloader.validateConnection` 内容一致性校验。
#[allow(clippy::too_many_arguments)]
pub fn run_http_chunk_with_connection<
    T: ParallelDownloadTransport + ?Sized,
    O: ChunkObserver + ?Sized,
>(
    transport: &T,
    base_request: &DownloadRequest,
    chunk_range: &mut ChunkRange,
    verified_file_size: i64,
    map: Option<&Mutex<FileBytesMap>>,
    part_path: &Path,
    observer: &O,
    preopened: Option<DownloadResponse>,
    initial_head: Option<&DownloadResponseHead>,
) -> ChunkRunOutcome {
    if observer.is_cancelled() {
        return ChunkRunOutcome::rejected(ChunkError::Abort, None);
    }
    let request = chunk_request_with_range(base_request, chunk_range);
    let (head, mut body, response_warning) = if let Some(response) = preopened {
        let DownloadResponse { head, body } = response;
        let check =
            check_reused_connection_range(chunk_range, verified_file_size, head.content_range());
        if !check.accepted || check.error != ChunkError::None {
            return ChunkRunOutcome::rejected(check.error, None);
        }
        (head, body, check.warning)
    } else {
        let response = match transport.open_chunk(&request) {
            Ok(response) => response,
            Err(error) => {
                return ChunkRunOutcome::rejected(ChunkError::Connecting, error.message);
            }
        };
        let DownloadResponse { head, body } = response;
        let status = head.status;
        let range = head.content_range();
        let complete_content_length = response_total(&head, status, range).unwrap_or(-1);
        let validation = if !matches!(status, Some(200 | 206)) {
            ChunkValidationOutcome::Failed
        } else {
            match initial_head {
                Some(initial) => {
                    let result = validate_connection(Some(initial), &head, verified_file_size);
                    chunk_validation_outcome(&result)
                }
                None => ChunkValidationOutcome::Ok,
            }
        };
        let is_content_decoded = head
            .header_first("content-encoding")
            .is_some_and(|value| !value.eq_ignore_ascii_case("identity"));
        let check = check_opened_chunk_response(
            chunk_range,
            verified_file_size,
            chunk_range.is_range_requested(),
            range,
            status,
            complete_content_length,
            is_content_decoded,
            validation,
        );
        if !check.accepted || check.error != ChunkError::None {
            return ChunkRunOutcome::rejected(check.error, None);
        }
        (head, body, check.warning)
    };
    let status = head.status;
    let range = head.content_range();
    let complete_content_length = response_total(&head, status, range).unwrap_or(-1);
    let file = match OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(part_path)
    {
        Ok(file) => file,
        Err(error) => {
            let chunk_error = if is_disk_full(&error) {
                ChunkError::NotEnoughSpaceOnDisk
            } else {
                ChunkError::Flushing
            };
            return ChunkRunOutcome::rejected(chunk_error, Some(error.to_string()));
        }
    };
    let mut buffer = vec![0u8; CHUNK_BUFFER_SIZE];
    let mut bytes_written = 0i64;
    let mut error = ChunkError::None;
    let mut error_message = None;
    let mut eof = false;
    loop {
        if observer.is_cancelled() {
            error = ChunkError::Abort;
            break;
        }
        let remaining = chunk_range.length();
        if remaining >= 0 && chunk_range.loaded() >= remaining {
            // LimitedInputStream 到达上限后的行为等价于 EOF。
            eof = true;
            break;
        }
        let read_limit = if remaining >= 0 {
            ((remaining - chunk_range.loaded()) as usize).min(buffer.len())
        } else {
            buffer.len()
        };
        let read = match body.read(&mut buffer[..read_limit]) {
            Ok(read) => read,
            Err(read_error) => {
                error = ChunkError::Downloading;
                error_message = Some(read_error.to_string());
                break;
            }
        };
        if read > 0 {
            let position = chunk_range.position();
            let mut marked_live: Option<i64> = None;
            if let Some(map) = map {
                let mut map = match map.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                let overlap = map.skippable(position, read as i64);
                if overlap > 0 {
                    // 上游 dl.write 返回 overlap；不等长时停止该分片，已读字节仍计入 loaded。
                    chunk_range.inc_loaded(read as i64);
                    break;
                }
                if let Err(mark_error) = map.mark(position, read as i64) {
                    error = ChunkError::Flushing;
                    error_message = Some(mark_error.to_string());
                    break;
                }
                marked_live = Some(map.marked_bytes_live());
            }
            if let Err(write_error) = write_all_at(&file, position as u64, &buffer[..read]) {
                error = if is_disk_full(&write_error) {
                    ChunkError::NotEnoughSpaceOnDisk
                } else {
                    ChunkError::Flushing
                };
                error_message = Some(write_error.to_string());
                break;
            }
            bytes_written += read as i64;
            chunk_range.inc_loaded(read as i64);
            let current = chunk_range.position();
            let total = if complete_content_length > 0 {
                complete_content_length
            } else {
                verified_file_size.max(0)
            };
            if let Some(marked) = marked_live {
                observer.on_total_progress(marked, total);
            } else {
                observer.on_chunk_progress(current, total);
            }
        } else {
            eof = true;
            break;
        }
    }
    if error == ChunkError::None && eof {
        if let Err(eof_error) = chunk_range.finish_on_eof() {
            error = eof_error;
            error_message = Some("No bytes read!".to_string());
        }
    }
    let _ = header_has(&request.headers, "Range");
    ChunkRunOutcome {
        error,
        error_message,
        accepted: true,
        warning: response_warning,
        bytes_written,
        response_total_size: response_total(&head, status, range),
        valid_loaded: chunk_range.is_valid_loaded(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::connection::RequestMethod;
    use super::super::download_executor::{DownloadResponseHead, DownloadTransport};
    use super::*;
    use std::io::Cursor;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct MockParallelTransport {
        responses: Mutex<Vec<Result<(DownloadResponseHead, Vec<u8>), ProbeTransportError>>>,
        requests: Mutex<Vec<DownloadRequest>>,
    }

    impl MockParallelTransport {
        fn new(
            responses: Vec<Result<(DownloadResponseHead, Vec<u8>), ProbeTransportError>>,
        ) -> Self {
            Self {
                responses: Mutex::new(responses.into_iter().rev().collect()),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<DownloadRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl DownloadTransport for MockParallelTransport {
        fn open(&self, request: &DownloadRequest) -> Result<DownloadResponse, ProbeTransportError> {
            self.requests.lock().unwrap().push(request.clone());
            match self.responses.lock().unwrap().pop() {
                Some(Ok((head, body))) => Ok(DownloadResponse {
                    head,
                    body: Box::new(Cursor::new(body)),
                }),
                Some(Err(error)) => Err(error),
                None => Err(ProbeTransportError::other("no response")),
            }
        }
    }

    fn base_request() -> DownloadRequest {
        let mut headers = HashMap::new();
        headers.insert("Range".to_string(), "bytes=999-".to_string());
        headers.insert("X-Test".to_string(), "1".to_string());
        DownloadRequest {
            method: RequestMethod::Get,
            url: "https://dl.example.com/chunk.bin".to_string(),
            headers,
            post_data: None,
        }
    }

    fn head(status: u16, headers: &[(&str, &str)]) -> DownloadResponseHead {
        DownloadResponseHead {
            status: Some(status),
            final_url: "https://dl.example.com/chunk.bin".to_string(),
            headers: headers
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
        }
    }

    fn temp_path(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "qw-jd-chunk-{name}-{}-{}.part",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn chunk_request_replaces_range_and_forces_identity_encoding() {
        let mut range = ChunkRange::new_range(5, Some(9)).unwrap();
        let request = chunk_request_with_range(&base_request(), &range);
        assert_eq!(
            request.headers.get("Range").map(String::as_str),
            Some("bytes=5-9")
        );
        assert_eq!(
            request.headers.get("Accept-Encoding").map(String::as_str),
            Some("identity")
        );
        assert_eq!(request.headers.get("X-Test").map(String::as_str), Some("1"));

        range = ChunkRange::from_start(12).unwrap();
        let request = chunk_request_with_range(&base_request(), &range);
        assert_eq!(
            request.headers.get("Range").map(String::as_str),
            Some("bytes=12-")
        );
    }

    #[test]
    fn downloads_range_to_offset_and_marks_map() {
        let transport = MockParallelTransport::new(vec![Ok((
            head(
                206,
                &[("Content-Range", "bytes 5-9/20"), ("Content-Length", "5")],
            ),
            b"hello".to_vec(),
        ))]);
        let map = Mutex::new(FileBytesMap::new());
        let path = temp_path("ok");
        let mut range = ChunkRange::new_range(5, Some(9)).unwrap();
        let outcome = run_http_chunk(
            &transport,
            &base_request(),
            &mut range,
            20,
            Some(&map),
            &path,
            &NoopChunkObserver,
        );
        assert_eq!(outcome.error, ChunkError::None);
        assert!(outcome.accepted);
        assert_eq!(outcome.bytes_written, 5);
        assert_eq!(outcome.response_total_size, Some(20));
        assert!(outcome.valid_loaded);
        assert_eq!(range.loaded(), 5);
        assert_eq!(range.position(), 10);
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.len(), 10);
        assert_eq!(&bytes[5..], b"hello");
        assert_eq!(&bytes[..5], &[0u8; 5]);
        assert_eq!(map.lock().unwrap().mark(5, 5).unwrap(), -5);
        let request = &transport.requests()[0];
        assert_eq!(
            request.headers.get("Range").map(String::as_str),
            Some("bytes=5-9")
        );
        assert_eq!(
            request.headers.get("Accept-Encoding").map(String::as_str),
            Some("identity")
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn range_mismatch_is_rejected_without_writing() {
        let transport = MockParallelTransport::new(vec![Ok((
            head(206, &[("Content-Range", "bytes 0-4/10")]),
            b"hello".to_vec(),
        ))]);
        let path = temp_path("mismatch");
        let mut range = ChunkRange::new_range(5, Some(9)).unwrap();
        let outcome = run_http_chunk(
            &transport,
            &base_request(),
            &mut range,
            10,
            None,
            &path,
            &NoopChunkObserver,
        );
        assert_eq!(outcome.error, ChunkError::Range);
        assert!(!outcome.accepted);
        assert_eq!(outcome.bytes_written, 0);
        assert!(!path.exists());
    }

    #[test]
    fn empty_response_reports_no_bytes_read() {
        let transport = MockParallelTransport::new(vec![Ok((
            head(206, &[("Content-Range", "bytes 0-4/5")]),
            Vec::new(),
        ))]);
        let path = temp_path("empty");
        let mut range = ChunkRange::new_range(0, Some(4)).unwrap();
        let outcome = run_http_chunk(
            &transport,
            &base_request(),
            &mut range,
            5,
            None,
            &path,
            &NoopChunkObserver,
        );
        assert_eq!(outcome.error, ChunkError::Downloading);
        assert_eq!(outcome.error_message.as_deref(), Some("No bytes read!"));
        assert!(!outcome.valid_loaded);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn partial_body_marks_valid_loaded_like_limited_stream_eof() {
        let transport = MockParallelTransport::new(vec![Ok((
            head(206, &[("Content-Range", "bytes 0-9/10")]),
            b"abc".to_vec(),
        ))]);
        let path = temp_path("short");
        let mut range = ChunkRange::new_range(0, Some(9)).unwrap();
        let outcome = run_http_chunk(
            &transport,
            &base_request(),
            &mut range,
            10,
            None,
            &path,
            &NoopChunkObserver,
        );
        assert_eq!(outcome.error, ChunkError::None);
        assert_eq!(outcome.bytes_written, 3);
        assert!(outcome.valid_loaded);
        assert_eq!(std::fs::read(&path).unwrap(), b"abc");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn connect_error_and_http_error_are_classified() {
        let transport = MockParallelTransport::new(vec![
            Err(ProbeTransportError::other("boom")),
            Ok((head(500, &[("Content-Length", "0")]), Vec::new())),
        ]);
        let path = temp_path("errors");
        let mut range = ChunkRange::from_start(0).unwrap();
        let first = run_http_chunk(
            &transport,
            &base_request(),
            &mut range,
            -1,
            None,
            &path,
            &NoopChunkObserver,
        );
        assert_eq!(first.error, ChunkError::Connecting);
        let second = run_http_chunk(
            &transport,
            &base_request(),
            &mut range,
            -1,
            None,
            &path,
            &NoopChunkObserver,
        );
        assert_eq!(second.error, ChunkError::InvalidResponse);
        assert!(!second.accepted);
    }

    #[test]
    fn cancelled_observer_aborts_before_connecting() {
        struct Cancelled(AtomicBool, AtomicUsize);
        impl ChunkObserver for Cancelled {
            fn on_chunk_progress(&self, _current: i64, _total: i64) {
                self.1.fetch_add(1, Ordering::SeqCst);
            }
            fn is_cancelled(&self) -> bool {
                self.0.load(Ordering::SeqCst)
            }
        }
        let observer = Cancelled(AtomicBool::new(true), AtomicUsize::new(0));
        let transport = MockParallelTransport::new(Vec::new());
        let path = temp_path("cancel");
        let mut range = ChunkRange::from_start(0).unwrap();
        let outcome = run_http_chunk(
            &transport,
            &base_request(),
            &mut range,
            -1,
            None,
            &path,
            &observer,
        );
        assert_eq!(outcome.error, ChunkError::Abort);
        assert!(transport.requests().is_empty());
        assert_eq!(observer.1.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn marked_overlap_stops_chunk_without_rewriting() {
        let transport = MockParallelTransport::new(vec![Ok((
            head(206, &[("Content-Range", "bytes 0-4/5")]),
            b"hello".to_vec(),
        ))]);
        let map = Mutex::new(FileBytesMap::new());
        map.lock().unwrap().mark(0, 5).unwrap();
        let path = temp_path("overlap");
        let mut range = ChunkRange::new_range(0, Some(4)).unwrap();
        let outcome = run_http_chunk(
            &transport,
            &base_request(),
            &mut range,
            5,
            Some(&map),
            &path,
            &NoopChunkObserver,
        );
        assert_eq!(outcome.error, ChunkError::None);
        assert_eq!(outcome.bytes_written, 0);
        assert_eq!(range.loaded(), 5, "上游重叠时仍 incLoaded 后 break");
        assert!(!outcome.valid_loaded);
        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn chunk_validation_rejects_mismatched_content_against_initial_head() {
        let initial = head(
            200,
            &[
                ("Content-Disposition", "attachment; filename=\"a.bin\""),
                ("Content-Type", "application/octet-stream"),
                ("Content-Length", "5"),
            ],
        );
        let transport = MockParallelTransport::new(vec![Ok((
            head(
                206,
                &[
                    ("Content-Disposition", "attachment; filename=\"b.bin\""),
                    ("Content-Type", "text/html"),
                    ("Content-Length", "5"),
                    ("Content-Range", "bytes 0-4/5"),
                ],
            ),
            b"hello".to_vec(),
        ))]);
        let path = temp_path("validation-mismatch");
        let mut range = ChunkRange::from_start(0).unwrap();
        let outcome = run_http_chunk_with_connection(
            &transport,
            &base_request(),
            &mut range,
            5,
            None,
            &path,
            &NoopChunkObserver,
            None,
            Some(&initial),
        );
        assert!(!outcome.accepted);
        assert_eq!(outcome.error, ChunkError::InvalidContent);
        assert_eq!(outcome.bytes_written, 0);
        assert!(!path.exists());
    }

    #[test]
    fn chunk_validation_skips_content_checks_for_iis_server() {
        let initial = head(
            200,
            &[("Content-Type", "application/pdf"), ("Content-Length", "5")],
        );
        let transport = MockParallelTransport::new(vec![Ok((
            head(
                206,
                &[
                    ("Server", "Microsoft-IIS/8.5"),
                    ("Content-Type", "text/html"),
                    ("Content-Length", "5"),
                    ("Content-Range", "bytes 0-4/5"),
                ],
            ),
            b"hello".to_vec(),
        ))]);
        let path = temp_path("validation-iis");
        let mut range = ChunkRange::from_start(0).unwrap();
        let outcome = run_http_chunk_with_connection(
            &transport,
            &base_request(),
            &mut range,
            5,
            None,
            &path,
            &NoopChunkObserver,
            None,
            Some(&initial),
        );
        assert!(outcome.accepted, "outcome={outcome:?}");
        assert_eq!(outcome.error, ChunkError::None);
        assert_eq!(std::fs::read(&path).unwrap(), b"hello");
        let _ = std::fs::remove_file(path);
    }
}
