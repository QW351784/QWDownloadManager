//! 逐行移植自 JDownloader 2 `src/jd/plugins/download/raf/HTTPDownloader.java` 的
//! `download()` 分片调度主循环：`FileBytesMap` 初始化/已有 `.part` 续传标记、
//! `MaxJumpStrategy.getNextChunks` 派生分片、活跃分片数上限、`HTTPChunk` 线程并发执行、
//! 完成/错误分片回灌策略、已标记字节完成判定与 `.part` 长度落盘。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use std::fs::{self, OpenOptions};
use std::path::Path;
use std::sync::Mutex;

use super::bytes_map::FileBytesMap;
use super::chunk::{ChunkError, ChunkRange};
use super::chunk_strategy::{FinishedChunk, MaxJumpContext, MaxJumpStrategy};
use super::chunk_worker::{
    run_http_chunk_with_connection, ChunkObserver, ChunkRunOutcome, ParallelDownloadTransport,
};
use super::connection_validation::{
    is_download_complete, is_file_complete, validate_file_bytes_map_view,
};
use super::download_executor::{DownloadRequest, DownloadResponse};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MultiChunkConfig {
    pub chunk_num: i32,
    pub max_jump_length: i64,
    pub min_chunk_split_size: i64,
    pub max_rounds: u32,
    /// 对应 `HTTPDownloader.tryRangeRequest()`/`setRangeRequestSupported(false)`：
    /// 初始连接返回 200 且 `Accept-Ranges` 不是 `bytes` 时关闭后续分片 Range 请求。
    pub range_request_supported: bool,
}

impl Default for MultiChunkConfig {
    fn default() -> Self {
        // 上游 HTTPDownloader 初始化：MaxJumpStrategy(this, 500MB, 512KB)。
        Self {
            chunk_num: 1,
            max_jump_length: 500 * 1024 * 1024,
            min_chunk_split_size: 512 * 1024,
            max_rounds: 4096,
            range_request_supported: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MultiChunkOutcome {
    pub completed: bool,
    pub cancelled: bool,
    pub bytes_marked: i64,
    pub chunks_started: u32,
    pub rounds: u32,
    pub final_errors: Vec<ChunkError>,
    pub last_error_message: Option<String>,
}

/// 对应 `HTTPDownloader.download()`：按 `MaxJumpStrategy` 启动最多 `chunk_num` 个并发
/// `HTTPChunk`，每轮 join 后把完成/失败分片交回策略继续拆分未标记区间，直到 map 全部标记、
/// 策略不再给出分片或取消。
pub fn run_multi_chunk<T: ParallelDownloadTransport + ?Sized, O: ChunkObserver + ?Sized>(
    transport: &T,
    base_request: &DownloadRequest,
    part_path: &Path,
    final_size: i64,
    config: &MultiChunkConfig,
    observer: &O,
) -> MultiChunkOutcome {
    run_multi_chunk_with_connection(
        transport,
        base_request,
        part_path,
        final_size,
        config,
        observer,
        None,
    )
}

/// 带初始连接（`HTTPDownloader.connect()` 打开的 `connection`）的多分片调度：
/// 初始连接响应头作为 `validateConnection` 基准，并在 `MaxJumpStrategy` 判定可复用时
/// 由首个匹配分片直接消费其响应流（`HTTPChunk.reuseConnection`），不重复建连。
pub fn run_multi_chunk_with_connection<
    T: ParallelDownloadTransport + ?Sized,
    O: ChunkObserver + ?Sized,
>(
    transport: &T,
    base_request: &DownloadRequest,
    part_path: &Path,
    final_size: i64,
    config: &MultiChunkConfig,
    observer: &O,
    initial_connection: Option<DownloadResponse>,
) -> MultiChunkOutcome {
    let mut outcome = MultiChunkOutcome {
        completed: false,
        cancelled: observer.is_cancelled(),
        bytes_marked: 0,
        chunks_started: 0,
        rounds: 0,
        final_errors: Vec::new(),
        last_error_message: None,
    };
    if observer.is_cancelled() {
        return outcome;
    }
    let initial_head = initial_connection
        .as_ref()
        .map(|response| response.head.clone());
    let initial_connection_range = initial_head.as_ref().and_then(|head| head.content_range());
    let mut initial_connection = initial_connection;
    if let Some(parent) = part_path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            let _ = fs::create_dir_all(parent);
        }
    }
    let existing_len = fs::metadata(part_path)
        .map(|meta| meta.len() as i64)
        .unwrap_or(0);
    let resume_len = if final_size > 0 {
        existing_len.min(final_size)
    } else {
        existing_len
    };
    let mut initial_map = FileBytesMap::new();
    if final_size >= 0 {
        initial_map.set_final_size(final_size);
    }
    if resume_len > 0 {
        if initial_map.mark(0, resume_len).is_err() {
            return outcome;
        }
    }
    if resume_len > 0 && !validate_file_bytes_map_view(Some(&initial_map), final_size) {
        initial_map = FileBytesMap::new();
        if final_size >= 0 {
            initial_map.set_final_size(final_size);
        }
    }
    observer.on_total_progress(initial_map.marked_bytes_live(), final_size.max(0));
    if is_file_complete(Some(&initial_map), final_size) {
        outcome.completed = true;
        outcome.bytes_marked = initial_map.marked_bytes_live();
        return outcome;
    }
    if OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(part_path)
        .is_err()
    {
        return outcome;
    }
    let map = Mutex::new(initial_map);
    let mut strategy = MaxJumpStrategy::new(config.max_jump_length, config.min_chunk_split_size);
    let chunk_num = config.chunk_num.max(1);
    let mut previous_finished: Vec<FinishedChunk> = Vec::new();
    let mut last_outcomes: Vec<ChunkRunOutcome> = Vec::new();

    std::thread::scope(|scope| loop {
        if observer.is_cancelled() {
            outcome.cancelled = true;
            break;
        }
        if outcome.rounds >= config.max_rounds {
            break;
        }
        outcome.rounds += 1;
        let mut handles: Vec<(
            ChunkRange,
            std::thread::ScopedJoinHandle<'_, (ChunkRange, ChunkRunOutcome)>,
        )> = Vec::new();
        let mut handled_finished = previous_finished.clone();
        loop {
            let active_ranges: Vec<ChunkRange> =
                handles.iter().map(|(range, _)| range.clone()).collect();
            let mut map_guard = match map.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            let mut context = MaxJumpContext {
                map: &mut *map_guard,
                verified_file_size: final_size,
                chunk_num,
                active_chunks: &active_ranges,
                initial_connection_range,
                range_request_supported: config.range_request_supported,
                state_running: !observer.is_cancelled(),
            };
            let next = strategy.get_next_chunks(&mut context, &handled_finished);
            drop(map_guard);
            handled_finished.clear();
            let next = match next {
                Ok(next) => next,
                Err(_) => {
                    outcome.final_errors.push(ChunkError::Range);
                    break;
                }
            };
            if next.is_empty() {
                break;
            }
            let mut spawned_any = false;
            for next_chunk in next {
                if handles.len() as i32 >= chunk_num {
                    break;
                }
                let range = next_chunk.range;
                let mut worker_range = range.clone();
                let request = base_request.clone();
                let map_ref = &map;
                let preopened = if next_chunk.reuse_initial_connection {
                    initial_connection.take()
                } else {
                    None
                };
                let chunk_initial_head = initial_head.clone();
                outcome.chunks_started += 1;
                spawned_any = true;
                let handle = scope.spawn(move || {
                    let result = run_http_chunk_with_connection(
                        transport,
                        &request,
                        &mut worker_range,
                        final_size,
                        Some(map_ref),
                        part_path,
                        observer,
                        preopened,
                        chunk_initial_head.as_ref(),
                    );
                    (worker_range, result)
                });
                handles.push((range, handle));
            }
            if !spawned_any {
                break;
            }
            let marked = {
                let guard = match map.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                guard.marked_bytes_live()
            };
            if final_size > 0 && marked >= final_size {
                break;
            }
        }
        if handles.is_empty() {
            break;
        }
        let mut finished = Vec::new();
        last_outcomes.clear();
        for (range_fallback, handle) in handles {
            match handle.join() {
                Ok((range, chunk_outcome)) => {
                    if chunk_outcome.error == ChunkError::Abort {
                        outcome.cancelled = true;
                    }
                    if chunk_outcome.error_message.is_some() {
                        outcome.last_error_message = chunk_outcome.error_message.clone();
                    }
                    finished.push(FinishedChunk::new(range, chunk_outcome.error));
                    last_outcomes.push(chunk_outcome);
                }
                Err(_) => {
                    finished.push(FinishedChunk::new(range_fallback, ChunkError::Downloading));
                }
            }
        }
        previous_finished = finished;
        let marked = {
            let guard = match map.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.marked_bytes_live()
        };
        outcome.bytes_marked = marked;
        observer.on_total_progress(marked, final_size.max(0));
        if final_size > 0 && marked >= final_size {
            outcome.completed = true;
            break;
        }
        if observer.is_cancelled() {
            outcome.cancelled = true;
            break;
        }
    });
    outcome.final_errors = last_outcomes
        .iter()
        .map(|chunk| chunk.error)
        .filter(|error| *error != ChunkError::None)
        .collect();
    let (marked, file_complete) = {
        let guard = match map.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        (
            guard.marked_bytes_live(),
            is_file_complete(Some(&guard), final_size),
        )
    };
    outcome.bytes_marked = marked;
    if file_complete && final_size > 0 {
        if let Ok(file) = OpenOptions::new().write(true).open(part_path) {
            let _ = file.set_len(final_size as u64);
        }
    }
    outcome.completed = is_download_complete(
        file_complete,
        outcome.cancelled,
        !outcome.final_errors.is_empty(),
    );
    outcome
}

#[cfg(test)]
mod tests {
    use super::super::connection::RequestMethod;
    use super::super::download_executor::{
        DownloadResponse, DownloadResponseHead, DownloadTransport,
    };
    use super::super::probe_executor::ProbeTransportError;
    use super::*;
    use std::collections::HashMap;
    use std::io::{Cursor, Read};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct RangeMockTransport {
        data: Vec<u8>,
        requests: AtomicUsize,
        status_override: Option<u16>,
    }

    impl RangeMockTransport {
        fn new(size: usize) -> Self {
            Self {
                data: (0..size).map(|index| (index % 251) as u8).collect(),
                requests: AtomicUsize::new(0),
                status_override: None,
            }
        }

        fn failing(status: u16) -> Self {
            Self {
                data: Vec::new(),
                requests: AtomicUsize::new(0),
                status_override: Some(status),
            }
        }
    }

    impl DownloadTransport for RangeMockTransport {
        fn open(&self, request: &DownloadRequest) -> Result<DownloadResponse, ProbeTransportError> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            if let Some(status) = self.status_override {
                return Ok(DownloadResponse {
                    head: DownloadResponseHead {
                        status: Some(status),
                        final_url: request.url.clone(),
                        headers: vec![("Content-Length".to_string(), "0".to_string())],
                    },
                    body: Box::new(Cursor::new(Vec::new())),
                });
            }
            let range_header = request
                .headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("Range"))
                .map(|(_, value)| value.clone());
            let total = self.data.len() as i64;
            if let Some(range_header) = range_header {
                let spec = range_header.trim_start_matches("bytes=");
                let mut parts = spec.split('-');
                let from = parts.next().unwrap_or("0").parse::<usize>().unwrap_or(0);
                let to = parts
                    .next()
                    .filter(|value| !value.is_empty())
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or(self.data.len().saturating_sub(1))
                    .min(self.data.len().saturating_sub(1));
                let body = if from <= to && from < self.data.len() {
                    self.data[from..=to].to_vec()
                } else {
                    Vec::new()
                };
                Ok(DownloadResponse {
                    head: DownloadResponseHead {
                        status: Some(206),
                        final_url: request.url.clone(),
                        headers: vec![
                            (
                                "Content-Range".to_string(),
                                format!("bytes {from}-{to}/{total}"),
                            ),
                            ("Content-Length".to_string(), body.len().to_string()),
                        ],
                    },
                    body: Box::new(Cursor::new(body)),
                })
            } else {
                Ok(DownloadResponse {
                    head: DownloadResponseHead {
                        status: Some(200),
                        final_url: request.url.clone(),
                        headers: vec![("Content-Length".to_string(), total.to_string())],
                    },
                    body: Box::new(Cursor::new(self.data.clone())),
                })
            }
        }
    }

    fn base_request() -> DownloadRequest {
        let mut headers = HashMap::new();
        headers.insert("Accept-Encoding".to_string(), "identity".to_string());
        DownloadRequest {
            method: RequestMethod::Get,
            url: "https://dl.example.com/multi.bin".to_string(),
            headers,
            post_data: None,
        }
    }

    fn temp_path(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "qw-jd-multi-{name}-{}-{}.part",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&path);
        path
    }

    fn read_limited(mut reader: impl Read) -> Vec<u8> {
        let mut out = Vec::new();
        reader.read_to_end(&mut out).unwrap();
        out
    }

    #[test]
    fn parallel_chunks_complete_file_across_two_connections() {
        let size = 4 * 1024 * 1024;
        let transport = RangeMockTransport::new(size);
        let path = temp_path("parallel");
        let config = MultiChunkConfig {
            chunk_num: 2,
            ..MultiChunkConfig::default()
        };
        let outcome = run_multi_chunk(
            &transport,
            &base_request(),
            &path,
            size as i64,
            &config,
            &super::super::chunk_worker::NoopChunkObserver,
        );
        assert!(outcome.completed, "outcome={outcome:?}");
        assert!(
            outcome.chunks_started >= 2,
            "chunks={}",
            outcome.chunks_started
        );
        assert_eq!(outcome.bytes_marked, size as i64);
        assert_eq!(outcome.final_errors, Vec::<ChunkError>::new());
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.len(), size);
        assert_eq!(bytes, read_limited(Cursor::new(transport.data.clone())));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn existing_part_maps_resume_bytes_and_requests_remainder() {
        let size = 2 * 1024 * 1024;
        let transport = RangeMockTransport::new(size);
        let path = temp_path("resume");
        let prefix_len = 1024 * 1024;
        std::fs::write(&path, &transport.data[..prefix_len]).unwrap();
        let config = MultiChunkConfig {
            chunk_num: 1,
            ..MultiChunkConfig::default()
        };
        let outcome = run_multi_chunk(
            &transport,
            &base_request(),
            &path,
            size as i64,
            &config,
            &super::super::chunk_worker::NoopChunkObserver,
        );
        assert!(outcome.completed, "outcome={outcome:?}");
        assert_eq!(outcome.chunks_started, 1);
        assert_eq!(outcome.bytes_marked, size as i64);
        assert_eq!(std::fs::read(&path).unwrap(), transport.data);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn already_complete_part_skips_spawning_chunks() {
        let size = 1024;
        let transport = RangeMockTransport::new(size);
        let path = temp_path("complete");
        std::fs::write(&path, &transport.data).unwrap();
        let outcome = run_multi_chunk(
            &transport,
            &base_request(),
            &path,
            size as i64,
            &MultiChunkConfig::default(),
            &super::super::chunk_worker::NoopChunkObserver,
        );
        assert!(outcome.completed);
        assert_eq!(outcome.chunks_started, 0);
        assert_eq!(transport.requests.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn cancelled_or_error_download_reports_incomplete() {
        struct Cancelled(AtomicBool);
        impl ChunkObserver for Cancelled {
            fn is_cancelled(&self) -> bool {
                self.0.load(Ordering::SeqCst)
            }
        }
        let transport = RangeMockTransport::new(1024);
        let path = temp_path("cancel");
        let cancelled = Cancelled(AtomicBool::new(true));
        let outcome = run_multi_chunk(
            &transport,
            &base_request(),
            &path,
            1024,
            &MultiChunkConfig::default(),
            &cancelled,
        );
        assert!(!outcome.completed);
        assert!(outcome.cancelled);
        assert_eq!(outcome.chunks_started, 0);

        let failing = RangeMockTransport::failing(500);
        let path2 = temp_path("error");
        let outcome2 = run_multi_chunk(
            &failing,
            &base_request(),
            &path2,
            1024,
            &MultiChunkConfig {
                chunk_num: 2,
                ..MultiChunkConfig::default()
            },
            &super::super::chunk_worker::NoopChunkObserver,
        );
        assert!(!outcome2.completed);
        assert_eq!(outcome2.final_errors, vec![ChunkError::InvalidResponse]);
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(path2);
    }
    #[test]
    fn initial_connection_is_reused_without_extra_request() {
        let size = 4 * 1024 * 1024usize;
        let transport = RangeMockTransport::new(size);
        let path = temp_path("initial-reuse");
        let initial = DownloadResponse {
            head: DownloadResponseHead {
                status: Some(206),
                final_url: "https://dl.example.com/multi.bin".to_string(),
                headers: vec![
                    (
                        "Content-Type".to_string(),
                        "application/octet-stream".to_string(),
                    ),
                    (
                        "Content-Range".to_string(),
                        format!("bytes 0-{}/{}", size - 1, size),
                    ),
                    ("Content-Length".to_string(), size.to_string()),
                ],
            },
            body: Box::new(Cursor::new(transport.data.clone())),
        };
        let config = MultiChunkConfig {
            chunk_num: 2,
            ..MultiChunkConfig::default()
        };
        let outcome = run_multi_chunk_with_connection(
            &transport,
            &base_request(),
            &path,
            size as i64,
            &config,
            &super::super::chunk_worker::NoopChunkObserver,
            Some(initial),
        );
        assert!(outcome.completed, "outcome={outcome:?}");
        assert!(outcome.chunks_started >= 2);
        assert_eq!(
            transport.requests.load(Ordering::SeqCst) as u32,
            outcome.chunks_started - 1
        );
        assert_eq!(outcome.bytes_marked, size as i64);
        assert_eq!(std::fs::read(&path).unwrap(), transport.data);
        let _ = std::fs::remove_file(path);
    }
}
