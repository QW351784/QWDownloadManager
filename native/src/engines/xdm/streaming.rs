//! 逐行移植自 XDM `downloaders/web/streaming/downloader/Models.kt` 与
//! `StreamingChunkRetriever.kt`：单个 HLS/DASH 媒体分段的下载、断点续传、
//! Range/单段 416 回退与重试等待。流式任务的播放列表/密钥/合并层见后续批次。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use super::models::{ChunkStatus, HeaderMap};
use super::retriever::{XdmClientError, XdmHttpClient};
use super::retry::{
    classify, retry_after_ms, DownloadClock, DownloadError, PartRetry, RetryDecision, RetryTimings,
    Trouble,
};

/// 字幕分段标签：与视频一起保存，不参与合并。
pub const SUBS_TAG: &str = "SUBS";

const BUFFER_SIZE: usize = 256 * 1024;

/// 上游 `StreamingChunk`（`HlsTaskContext` / `DashTaskContext` 共用的分段模型）。
#[derive(Debug)]
pub struct StreamingChunk {
    pub id: i64,
    pub sequence: i64,
    pub downloaded: AtomicI64,
    pub length: AtomicI64,
    pub status: Mutex<ChunkStatus>,
    pub error: Mutex<Option<DownloadError>>,
    pub content_type: Mutex<Option<String>>,
    pub url: String,
    /// `(offset, length)`，与 HLS/DASH 解析器的字节范围一致。
    pub byte_range: Option<(i64, i64)>,
    pub key_url: Option<String>,
    pub iv: Option<String>,
    pub tag: String,
    /// 当前持有分段文件的随机写句柄；`stop()` 时可从另一线程取出并关闭。
    pub file_handle: Mutex<Option<File>>,
    pub encrypted: AtomicBool,
    /// 播放列表给的时长（秒）；DASH/旧状态未知时为 0。
    pub duration: f64,
    /// 该分段之前的不连续段计数（时间线区段编号）。
    pub discontinuity: i32,
    /// 初始化分段（如 `EXT-X-MAP`）。
    pub init: bool,
}

impl StreamingChunk {
    pub fn new(id: i64, sequence: i64, url: impl Into<String>, tag: impl Into<String>) -> Self {
        Self {
            id,
            sequence,
            downloaded: AtomicI64::new(0),
            length: AtomicI64::new(0),
            status: Mutex::new(ChunkStatus::Ready),
            error: Mutex::new(None),
            content_type: Mutex::new(None),
            url: url.into(),
            byte_range: None,
            key_url: None,
            iv: None,
            tag: tag.into(),
            file_handle: Mutex::new(None),
            encrypted: AtomicBool::new(false),
            duration: 0.0,
            discontinuity: 0,
            init: false,
        }
    }

    pub fn with_byte_range(mut self, byte_range: Option<(i64, i64)>) -> Self {
        self.byte_range = byte_range;
        self
    }

    pub fn with_encrypted(self, encrypted: bool) -> Self {
        self.set_encrypted(encrypted);
        self
    }

    pub fn is_encrypted(&self) -> bool {
        self.encrypted.load(Ordering::SeqCst)
    }

    pub fn set_encrypted(&self, encrypted: bool) {
        self.encrypted.store(encrypted, Ordering::SeqCst);
    }

    pub fn with_key(mut self, key_url: Option<String>, iv: Option<String>) -> Self {
        self.key_url = key_url;
        self.iv = iv;
        self
    }

    pub fn with_duration(mut self, duration: f64) -> Self {
        self.duration = duration;
        self
    }

    pub fn with_discontinuity(mut self, discontinuity: i32) -> Self {
        self.discontinuity = discontinuity;
        self
    }

    pub fn with_init(mut self, init: bool) -> Self {
        self.init = init;
        self
    }

    pub fn status(&self) -> ChunkStatus {
        *self.status.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_status(&self, status: ChunkStatus) {
        *self.status.lock().unwrap_or_else(|e| e.into_inner()) = status;
    }

    /// 上游 `status.updateAndGet { ... }`。
    pub fn update_status(&self, update: impl FnOnce(ChunkStatus) -> ChunkStatus) -> ChunkStatus {
        let mut guard = self.status.lock().unwrap_or_else(|e| e.into_inner());
        *guard = update(*guard);
        *guard
    }

    pub fn compare_and_set_status(&self, current: ChunkStatus, new: ChunkStatus) -> bool {
        let mut guard = self.status.lock().unwrap_or_else(|e| e.into_inner());
        if *guard == current {
            *guard = new;
            true
        } else {
            false
        }
    }

    pub fn error(&self) -> Option<DownloadError> {
        *self.error.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_error(&self, error: Option<DownloadError>) {
        *self.error.lock().unwrap_or_else(|e| e.into_inner()) = error;
    }

    pub fn content_type(&self) -> Option<String> {
        self.content_type
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// 上游 `HlsTaskContext`（去掉客户端/宿主引用，由调用方另行持有）。
#[derive(Debug)]
pub struct HlsTaskContext {
    pub id: i64,
    pub temp_folder: String,
    pub temp_file_name: String,
    pub chunks: Vec<Arc<StreamingChunk>>,
    pub init: AtomicBool,
    pub total_size: Mutex<Option<i64>>,
    pub downloaded: AtomicI64,
    pub content_type: Mutex<Option<String>>,
    pub headers: Option<HeaderMap>,
    pub cookie: Option<String>,
    pub stop_flag: Arc<AtomicBool>,
    pub completed: AtomicBool,
    pub disk_error: AtomicBool,
    pub has_separate_streams: AtomicBool,
    pub piece_completed_count: AtomicI32,
    pub assembling: AtomicBool,
    pub mux_output_path: Mutex<Option<String>>,
    pub muxed_container: Mutex<Option<String>>,
    pub url: String,
    pub audio_url: Option<String>,
    pub audio_only: bool,
    pub independent: AtomicBool,
    pub encrypted: AtomicBool,
    pub discontinuous: AtomicBool,
}

impl HlsTaskContext {
    pub fn new(
        id: i64,
        chunks: Vec<Arc<StreamingChunk>>,
        temp_folder: impl Into<String>,
        temp_file_name: impl Into<String>,
        url: impl Into<String>,
    ) -> Self {
        Self {
            id,
            temp_folder: temp_folder.into(),
            temp_file_name: temp_file_name.into(),
            chunks,
            init: AtomicBool::new(false),
            total_size: Mutex::new(None),
            downloaded: AtomicI64::new(0),
            content_type: Mutex::new(None),
            headers: None,
            cookie: None,
            stop_flag: Arc::new(AtomicBool::new(false)),
            completed: AtomicBool::new(false),
            disk_error: AtomicBool::new(false),
            has_separate_streams: AtomicBool::new(false),
            piece_completed_count: AtomicI32::new(0),
            assembling: AtomicBool::new(false),
            mux_output_path: Mutex::new(None),
            muxed_container: Mutex::new(None),
            url: url.into(),
            audio_url: None,
            audio_only: false,
            independent: AtomicBool::new(false),
            encrypted: AtomicBool::new(false),
            discontinuous: AtomicBool::new(false),
        }
    }

    pub fn total_size(&self) -> Option<i64> {
        *self.total_size.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_total_size(&self, size: Option<i64>) {
        *self.total_size.lock().unwrap_or_else(|e| e.into_inner()) = size;
    }

    pub fn mux_output_path(&self) -> Option<String> {
        self.mux_output_path
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_mux_output_path(&self, path: Option<String>) {
        *self
            .mux_output_path
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = path;
    }

    pub fn muxed_container(&self) -> Option<String> {
        self.muxed_container
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_muxed_container(&self, container: Option<String>) {
        *self
            .muxed_container
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = container;
    }
}

/// 上游 `DashTaskContext`（去掉客户端/宿主引用，由调用方另行持有）。
#[derive(Debug)]
pub struct DashTaskContext {
    pub id: i64,
    pub temp_folder: String,
    pub temp_file_name: String,
    pub chunks: Vec<Arc<StreamingChunk>>,
    pub init: AtomicBool,
    pub total_size: Mutex<Option<i64>>,
    pub downloaded: AtomicI64,
    pub content_type: Mutex<Option<String>>,
    pub headers: Option<HeaderMap>,
    pub cookie: Option<String>,
    pub stop_flag: Arc<AtomicBool>,
    pub completed: AtomicBool,
    pub disk_error: AtomicBool,
    pub has_separate_streams: AtomicBool,
    pub piece_completed_count: AtomicI32,
    pub assembling: AtomicBool,
    pub mux_output_path: Mutex<Option<String>>,
    pub muxed_container: Mutex<Option<String>>,
    pub url: String,
    pub audio_mime: String,
    pub video_mime: String,
}

impl DashTaskContext {
    pub fn new(
        id: i64,
        chunks: Vec<Arc<StreamingChunk>>,
        temp_folder: impl Into<String>,
        temp_file_name: impl Into<String>,
        url: impl Into<String>,
        audio_mime: impl Into<String>,
        video_mime: impl Into<String>,
    ) -> Self {
        Self {
            id,
            temp_folder: temp_folder.into(),
            temp_file_name: temp_file_name.into(),
            chunks,
            init: AtomicBool::new(false),
            total_size: Mutex::new(None),
            downloaded: AtomicI64::new(0),
            content_type: Mutex::new(None),
            headers: None,
            cookie: None,
            stop_flag: Arc::new(AtomicBool::new(false)),
            completed: AtomicBool::new(false),
            disk_error: AtomicBool::new(false),
            has_separate_streams: AtomicBool::new(false),
            piece_completed_count: AtomicI32::new(0),
            assembling: AtomicBool::new(false),
            mux_output_path: Mutex::new(None),
            muxed_container: Mutex::new(None),
            url: url.into(),
            audio_mime: audio_mime.into(),
            video_mime: video_mime.into(),
        }
    }

    pub fn total_size(&self) -> Option<i64> {
        *self.total_size.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_total_size(&self, size: Option<i64>) {
        *self.total_size.lock().unwrap_or_else(|e| e.into_inner()) = size;
    }

    pub fn mux_output_path(&self) -> Option<String> {
        self.mux_output_path
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_mux_output_path(&self, path: Option<String>) {
        *self
            .mux_output_path
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = path;
    }

    pub fn muxed_container(&self) -> Option<String> {
        self.muxed_container
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_muxed_container(&self, container: Option<String>) {
        *self
            .muxed_container
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = container;
    }
}

type ProgressCallback = dyn Fn(&StreamingChunk, i64) + Send + Sync;
type FileNameCallback = dyn Fn(&StreamingChunk) -> String + Send + Sync;
type WaitCallback = dyn Fn(&StreamingChunk, i64) + Send + Sync;
type CompletionCallback = dyn Fn(&StreamingChunk) + Send + Sync;

/// 上游 `StreamingChunkRetriever`：下载单个媒体分段，失败请求按 `RetryPolicy` 规则重试。
pub struct StreamingChunkRetriever {
    piece: Arc<StreamingChunk>,
    http_client: Arc<dyn XdmHttpClient>,
    stop_flag: Arc<AtomicBool>,
    headers: Option<HeaderMap>,
    cookie: Option<String>,
    progress_callback: Box<ProgressCallback>,
    file_name_callback: Box<FileNameCallback>,
    max_retries: u32,
    timings: RetryTimings,
    clock: Arc<DownloadClock>,
    wait_callback: Box<WaitCallback>,
    completion_callback: Box<CompletionCallback>,
}

enum Attempt {
    Finished,
    Failed,
    Retry(RetryDecision),
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

impl StreamingChunkRetriever {
    pub fn new(
        piece: Arc<StreamingChunk>,
        http_client: Arc<dyn XdmHttpClient>,
        stop_flag: Arc<AtomicBool>,
        headers: Option<HeaderMap>,
        cookie: Option<String>,
        temp_dir: impl Into<String>,
    ) -> Self {
        let temp_dir = temp_dir.into();
        let file_name_callback =
            Box::new(move |chunk: &StreamingChunk| format!("{}/temp-{}.tmp", temp_dir, chunk.id));
        Self {
            piece,
            http_client,
            stop_flag,
            headers,
            cookie,
            progress_callback: Box::new(|_, _| {}),
            file_name_callback,
            max_retries: u32::MAX,
            timings: RetryTimings::default(),
            clock: Arc::new(DownloadClock::new()),
            wait_callback: Box::new(|_, _| {}),
            completion_callback: Box::new(|_| {}),
        }
    }

    pub fn max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = max_retries;
        self
    }

    pub fn timings(mut self, timings: RetryTimings) -> Self {
        self.timings = timings;
        self
    }

    pub fn clock(mut self, clock: Arc<DownloadClock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn progress_callback(
        mut self,
        callback: impl Fn(&StreamingChunk, i64) + Send + Sync + 'static,
    ) -> Self {
        self.progress_callback = Box::new(callback);
        self
    }

    pub fn file_name_callback(
        mut self,
        callback: impl Fn(&StreamingChunk) -> String + Send + Sync + 'static,
    ) -> Self {
        self.file_name_callback = Box::new(callback);
        self
    }

    pub fn wait_callback(
        mut self,
        callback: impl Fn(&StreamingChunk, i64) + Send + Sync + 'static,
    ) -> Self {
        self.wait_callback = Box::new(callback);
        self
    }

    pub fn completion_callback(
        mut self,
        callback: impl Fn(&StreamingChunk) + Send + Sync + 'static,
    ) -> Self {
        self.completion_callback = Box::new(callback);
        self
    }

    fn fail(&self, error: DownloadError, _why: &str) {
        self.piece.set_status(ChunkStatus::Failed);
        self.piece.set_error(Some(error));
    }

    fn attempt(&self, retry: &mut PartRetry, from_start: &mut bool) -> Attempt {
        if self.piece.update_status(|status| {
            if status == ChunkStatus::Finished {
                status
            } else {
                ChunkStatus::Downloading
            }
        }) == ChunkStatus::Finished
        {
            return Attempt::Finished;
        }
        let downloaded_before = self.piece.downloaded.load(Ordering::SeqCst);
        let (offset, abs_end) = match self.piece.byte_range {
            Some((offset, length)) => (offset, Some(offset + length - 1)),
            None => (0, None),
        };
        let start = offset + if *from_start { 0 } else { downloaded_before };
        // 整段从 0 开始时不发 Range 头，某些 CDN 会对媒体分段的任何 Range 回 416。
        let real_range = if self.piece.byte_range.is_none() && start == 0 {
            None
        } else {
            Some((start, abs_end))
        };
        let mut response = match self.http_client.get_response_range(
            &self.piece.url,
            self.headers.as_ref(),
            self.cookie.as_deref(),
            real_range,
        ) {
            Ok(response) => response,
            Err(XdmClientError::Tls(_)) => {
                if self.stop_flag.load(Ordering::SeqCst) {
                    return Attempt::Finished;
                }
                self.fail(DownloadError::TlsError, "TLS verification failed");
                return Attempt::Failed;
            }
            Err(XdmClientError::Network(_)) => {
                if self.stop_flag.load(Ordering::SeqCst) {
                    return Attempt::Finished;
                }
                if self.piece.downloaded.load(Ordering::SeqCst) > downloaded_before {
                    retry.on_data();
                }
                return Attempt::Retry(retry.next(Trouble::Network, None));
            }
        };
        if self.stop_flag.load(Ordering::SeqCst) {
            return Attempt::Finished;
        }
        let code = response.meta.status_code;
        if code != 200 && code != 206 {
            if code == 416
                && self.piece.byte_range.is_none()
                && downloaded_before > 0
                && !*from_start
            {
                // 续传请求的剩余部分不存在：整段从头再来。
                *from_start = true;
                return Attempt::Retry(RetryDecision::Wait { ms: 0 });
            }
            let retry_after = retry_after_ms(response.meta.header("retry-after"), now_millis());
            let Some(trouble) = classify(
                code,
                response.meta.header("www-authenticate"),
                retry_after.is_some(),
                true,
            ) else {
                self.fail(DownloadError::InvalidResponse, "answered");
                return Attempt::Failed;
            };
            return Attempt::Retry(retry.next(trouble, retry_after));
        }
        if self.piece.byte_range.is_some() && code != 206 {
            self.fail(
                DownloadError::ResumeNotSupported,
                "server ignored byte range",
            );
            return Attempt::Failed;
        }
        let write_from = if *from_start || (code == 200 && downloaded_before > 0) {
            0
        } else {
            downloaded_before
        };
        if let Some(content_length) = response.meta.content_length {
            self.piece
                .length
                .store(write_from + content_length, Ordering::SeqCst);
        }
        if let Some(content_type) = response.meta.content_type.clone() {
            *self
                .piece
                .content_type
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(content_type);
        }
        let temp_file = (self.file_name_callback)(&self.piece);
        let mut file = match OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&temp_file)
        {
            Ok(file) => file,
            Err(_) => {
                self.fail(DownloadError::DiskSpaceError, "open failed");
                return Attempt::Failed;
            }
        };
        if let Err(_) = file.seek(SeekFrom::Start(write_from as u64)) {
            self.fail(DownloadError::DiskSpaceError, "seek failed");
            return Attempt::Failed;
        }
        if write_from == 0 {
            let _ = file.set_len(0);
        }
        *self
            .piece
            .file_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(file);
        let mut pos = write_from;
        let mut buffer = vec![0u8; BUFFER_SIZE];
        loop {
            if self.stop_flag.load(Ordering::SeqCst) {
                return Attempt::Finished;
            }
            let read = match response.read_some(&mut buffer) {
                Ok(0) => {
                    self.piece.set_status(ChunkStatus::Finished);
                    self.piece.set_error(None);
                    return Attempt::Finished;
                }
                Ok(read) => read,
                Err(_) => {
                    if self.stop_flag.load(Ordering::SeqCst) {
                        return Attempt::Finished;
                    }
                    if self.piece.downloaded.load(Ordering::SeqCst) > downloaded_before {
                        retry.on_data();
                    }
                    return Attempt::Retry(retry.next(Trouble::Network, None));
                }
            };
            let write_result = {
                let mut guard = self
                    .piece
                    .file_handle
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                match guard.as_mut() {
                    Some(handle) => handle.write_all(&buffer[..read]),
                    None => return Attempt::Finished,
                }
            };
            if write_result.is_err() {
                self.fail(DownloadError::DiskSpaceError, "write failed");
                return Attempt::Failed;
            }
            pos += read as i64;
            retry.on_data();
            self.clock.on_data();
            let counted = self.piece.downloaded.load(Ordering::SeqCst);
            if pos > counted {
                self.piece.downloaded.store(pos, Ordering::SeqCst);
                (self.progress_callback)(&self.piece, pos - counted);
            }
        }
    }

    /// 上游 `run()`：阻塞当前线程直到分段完成、失败或被停止。
    pub fn run(&self) {
        let mut retry = PartRetry::new(self.clock.clone(), self.max_retries, self.timings);
        let mut from_start = false;
        while !self.stop_flag.load(Ordering::SeqCst) {
            if self.piece.status() == ChunkStatus::Finished {
                break;
            }
            let decision = match self.attempt(&mut retry, &mut from_start) {
                Attempt::Finished | Attempt::Failed => break,
                Attempt::Retry(decision) => decision,
            };
            match decision {
                RetryDecision::GiveUp(error) => {
                    self.fail(error, "gave up");
                    break;
                }
                RetryDecision::Wait { ms } => {
                    if ms > 0 {
                        (self.wait_callback)(&self.piece, now_millis() + ms);
                        let slept = retry.sleep(ms, || self.stop_flag.load(Ordering::SeqCst));
                        (self.wait_callback)(&self.piece, 0);
                        if !slept {
                            break;
                        }
                    }
                }
            }
        }
        *self
            .piece
            .file_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.piece
            .compare_and_set_status(ChunkStatus::Downloading, ChunkStatus::Ready);
        (self.completion_callback)(&self.piece);
    }

    /// 上游 `stop()`：关闭正在写的分段文件，让阻塞中的写入尽快返回。
    pub fn stop(&self) {
        *self
            .piece
            .file_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, VecDeque};
    use std::io::Cursor;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;

    use super::super::response::{HttpResponseMeta, HttpResponseReader};

    enum FakeReply {
        Ok {
            status: i32,
            body: Vec<u8>,
            content_type: Option<String>,
        },
        Network,
        Tls,
    }

    #[derive(Clone)]
    struct RecordedCall {
        url: String,
        range: Option<(i64, Option<i64>)>,
    }

    struct FakeClient {
        calls: Mutex<Vec<RecordedCall>>,
        replies: Mutex<VecDeque<FakeReply>>,
    }

    impl FakeClient {
        fn new(replies: Vec<FakeReply>) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                replies: Mutex::new(replies.into()),
            })
        }
    }

    impl XdmHttpClient for FakeClient {
        fn get_response(
            &self,
            _url: &str,
            _headers: Option<&HeaderMap>,
            _cookie: Option<&str>,
            _start: i64,
            _end: Option<i64>,
        ) -> Result<HttpResponseReader, XdmClientError> {
            Err(XdmClientError::Network("unused".into()))
        }

        fn get_response_range(
            &self,
            url: &str,
            _headers: Option<&HeaderMap>,
            _cookie: Option<&str>,
            range: Option<(i64, Option<i64>)>,
        ) -> Result<HttpResponseReader, XdmClientError> {
            self.calls.lock().unwrap().push(RecordedCall {
                url: url.to_string(),
                range,
            });
            let reply = self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(FakeReply::Network);
            match reply {
                FakeReply::Ok {
                    status,
                    body,
                    content_type,
                } => {
                    let length = body.len() as i64;
                    let mut headers = HashMap::new();
                    headers.insert("content-length".to_string(), length.to_string());
                    if let Some(ct) = &content_type {
                        headers.insert("content-type".to_string(), ct.clone());
                    }
                    Ok(HttpResponseReader::new(
                        HttpResponseMeta {
                            status_code: status,
                            content_length: Some(length),
                            final_url: None,
                            content_disposition: None,
                            content_type,
                            last_modified_millis: None,
                            validator: None,
                            headers,
                        },
                        Box::new(Cursor::new(body)),
                    ))
                }
                FakeReply::Network => Err(XdmClientError::Network("boom".into())),
                FakeReply::Tls => Err(XdmClientError::Tls("cert".into())),
            }
        }
    }

    fn temp_dir(case: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "xdm-streaming-{case}-{}-{}",
            std::process::id(),
            now_millis()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fast_timings() -> RetryTimings {
        RetryTimings {
            first_backoff_ms: 1,
            max_backoff_ms: 2,
            step_ms: 1,
            ..RetryTimings::default()
        }
    }

    #[test]
    fn full_segment_downloads_without_range_and_reports_progress() {
        let dir = temp_dir("full");
        let path = dir.join("seg.bin");
        let path_for_cb = path.clone();
        let piece = Arc::new(StreamingChunk::new(1, 0, "https://cdn/x/seg.ts", "VIDEO"));
        let client = FakeClient::new(vec![FakeReply::Ok {
            status: 200,
            body: b"abcdef".to_vec(),
            content_type: Some("video/mp2t".to_string()),
        }]);
        let progress = Arc::new(Mutex::new(Vec::new()));
        let progress_for_cb = progress.clone();
        let completed = Arc::new(AtomicUsize::new(0));
        let completed_for_cb = completed.clone();
        let retriever = StreamingChunkRetriever::new(
            piece.clone(),
            client.clone(),
            Arc::new(AtomicBool::new(false)),
            None,
            None,
            dir.to_string_lossy(),
        )
        .file_name_callback(move |_| path_for_cb.to_string_lossy().to_string())
        .progress_callback(move |_chunk, bytes| {
            progress_for_cb.lock().unwrap().push(bytes);
        })
        .completion_callback(move |_| {
            completed_for_cb.fetch_add(1, Ordering::SeqCst);
        });
        retriever.run();
        assert_eq!(std::fs::read(&path).unwrap(), b"abcdef");
        assert_eq!(piece.status(), ChunkStatus::Finished);
        assert_eq!(piece.downloaded.load(Ordering::SeqCst), 6);
        assert_eq!(piece.length.load(Ordering::SeqCst), 6);
        assert_eq!(piece.content_type().as_deref(), Some("video/mp2t"));
        assert_eq!(*progress.lock().unwrap(), vec![6]);
        assert_eq!(completed.load(Ordering::SeqCst), 1);
        assert!(piece.file_handle.lock().unwrap().is_none());
        let calls = client.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].range, None,
            "whole segment from byte 0 sends no Range"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn byte_range_requires_206_and_requests_inclusive_end() {
        let dir = temp_dir("range");
        let path = dir.join("seg.m4s");
        let path_for_cb = path.clone();
        let piece = Arc::new(
            StreamingChunk::new(2, 1, "https://cdn/v.mp4", "VIDEO")
                .with_byte_range(Some((100, 20))),
        );
        let client = FakeClient::new(vec![FakeReply::Ok {
            status: 206,
            body: vec![7u8; 20],
            content_type: None,
        }]);
        let retriever = StreamingChunkRetriever::new(
            piece.clone(),
            client.clone(),
            Arc::new(AtomicBool::new(false)),
            None,
            None,
            dir.to_string_lossy(),
        )
        .file_name_callback(move |_| path_for_cb.to_string_lossy().to_string());
        retriever.run();
        assert_eq!(piece.status(), ChunkStatus::Finished);
        assert_eq!(std::fs::read(&path).unwrap(), vec![7u8; 20]);
        assert_eq!(
            client.calls.lock().unwrap()[0].range,
            Some((100, Some(119)))
        );

        let ignored = Arc::new(
            StreamingChunk::new(3, 2, "https://cdn/v.mp4", "VIDEO").with_byte_range(Some((0, 10))),
        );
        let path2 = dir.join("ignored.m4s");
        let path2_for_cb = path2.clone();
        let client2 = FakeClient::new(vec![FakeReply::Ok {
            status: 200,
            body: vec![1u8; 100],
            content_type: None,
        }]);
        StreamingChunkRetriever::new(
            ignored.clone(),
            client2,
            Arc::new(AtomicBool::new(false)),
            None,
            None,
            dir.to_string_lossy(),
        )
        .file_name_callback(move |_| path2_for_cb.to_string_lossy().to_string())
        .run();
        assert_eq!(ignored.status(), ChunkStatus::Failed);
        assert_eq!(ignored.error(), Some(DownloadError::ResumeNotSupported));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resumed_whole_segment_416_restarts_from_zero() {
        let dir = temp_dir("416");
        let path = dir.join("seg.ts");
        std::fs::write(&path, b"hello world").unwrap();
        let path_for_cb = path.clone();
        let piece = Arc::new(StreamingChunk::new(4, 0, "https://cdn/seg.ts", "VIDEO"));
        piece.downloaded.store(5, Ordering::SeqCst);
        let client = FakeClient::new(vec![
            FakeReply::Ok {
                status: 416,
                body: Vec::new(),
                content_type: None,
            },
            FakeReply::Ok {
                status: 200,
                body: b"hello world".to_vec(),
                content_type: None,
            },
        ]);
        StreamingChunkRetriever::new(
            piece.clone(),
            client.clone(),
            Arc::new(AtomicBool::new(false)),
            None,
            None,
            dir.to_string_lossy(),
        )
        .file_name_callback(move |_| path_for_cb.to_string_lossy().to_string())
        .run();
        assert_eq!(piece.status(), ChunkStatus::Finished);
        assert_eq!(std::fs::read(&path).unwrap(), b"hello world");
        assert_eq!(piece.downloaded.load(Ordering::SeqCst), 11);
        let calls = client.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].range, Some((5, None)));
        assert_eq!(calls[1].range, None, "retry from byte 0 drops Range");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retries_network_and_server_errors_then_succeeds() {
        let dir = temp_dir("retry");
        let path = dir.join("seg.ts");
        let path_for_cb = path.clone();
        let piece = Arc::new(StreamingChunk::new(5, 0, "https://cdn/seg.ts", "VIDEO"));
        let client = FakeClient::new(vec![
            FakeReply::Network,
            FakeReply::Ok {
                status: 503,
                body: Vec::new(),
                content_type: None,
            },
            FakeReply::Ok {
                status: 200,
                body: b"ok".to_vec(),
                content_type: None,
            },
        ]);
        let waits = Arc::new(Mutex::new(Vec::new()));
        let waits_for_cb = waits.clone();
        let completions = Arc::new(AtomicUsize::new(0));
        let completions_for_cb = completions.clone();
        StreamingChunkRetriever::new(
            piece.clone(),
            client.clone(),
            Arc::new(AtomicBool::new(false)),
            None,
            None,
            dir.to_string_lossy(),
        )
        .timings(fast_timings())
        .file_name_callback(move |_| path_for_cb.to_string_lossy().to_string())
        .wait_callback(move |_chunk, until| waits_for_cb.lock().unwrap().push(until))
        .completion_callback(move |_| {
            completions_for_cb.fetch_add(1, Ordering::SeqCst);
        })
        .run();
        assert_eq!(piece.status(), ChunkStatus::Finished);
        assert_eq!(std::fs::read(&path).unwrap(), b"ok");
        assert_eq!(client.calls.lock().unwrap().len(), 3);
        let waits = waits.lock().unwrap();
        assert_eq!(waits.len(), 4, "two waits each report until then 0");
        assert!(waits[0] > 0 && waits[1] == 0 && waits[2] > 0 && waits[3] == 0);
        assert_eq!(completions.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tls_failure_fails_without_retry() {
        let dir = temp_dir("tls");
        let piece = Arc::new(StreamingChunk::new(6, 0, "https://cdn/seg.ts", "VIDEO"));
        let client = FakeClient::new(vec![FakeReply::Tls, FakeReply::Tls]);
        let completions = Arc::new(AtomicUsize::new(0));
        let completions_for_cb = completions.clone();
        StreamingChunkRetriever::new(
            piece.clone(),
            client.clone(),
            Arc::new(AtomicBool::new(false)),
            None,
            None,
            dir.to_string_lossy(),
        )
        .file_name_callback({
            let path = dir.join("seg.ts");
            move |_| path.to_string_lossy().to_string()
        })
        .completion_callback(move |_| {
            completions_for_cb.fetch_add(1, Ordering::SeqCst);
        })
        .run();
        assert_eq!(piece.status(), ChunkStatus::Failed);
        assert_eq!(piece.error(), Some(DownloadError::TlsError));
        assert_eq!(client.calls.lock().unwrap().len(), 1);
        assert_eq!(completions.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
