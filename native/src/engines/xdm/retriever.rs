//! 上游 `downloaders/web/http/HttpChunkRetriever.kt` 的逐行移植。
//!
//! Kotlin 版依赖 OkHttp/coroutine；Rust 这里用 `std::thread` + 共享
//! `HttpTaskContext`，把连接、拷贝、重试与暂停判定按同样的分支落下。
//! `ChunkController` 由任务调度层实现，负责进度、完成和抢占回调。

use std::io::Read;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use super::models::{
    ChunkConfirmedData, ChunkStatus, ConnectResult, CopyResult, HeaderMap, HttpTaskContext,
    Refusal, RequestData,
};
use super::response::{HttpResponseMeta, HttpResponseReader};
use super::retry::{
    classify, is_link_expired_status, retry_after_ms, DownloadClock, DownloadError, PartRetry,
    RetryDecision, RetryTimings, Trouble,
};

const FILL_BYTES: usize = 64 * 1024;

/// 网络客户端抽象；真实实现见后续 `client.rs`，测试用假实现。
pub trait XdmHttpClient: Send + Sync {
    /// 上游 `httpClient.close()`：关闭连接池，打断正在进行的请求。
    fn close(&self) {}

    /// `end` 为开区间上界（等价上游 `Range(start, end - 1)`）。
    fn get_response(
        &self,
        url: &str,
        headers: Option<&HeaderMap>,
        cookie: Option<&str>,
        start: i64,
        end: Option<i64>,
    ) -> Result<HttpResponseReader, XdmClientError>;

    /// 上游 `httpClient.getResponse(url, headers, cookie, range: Range?)`：
    /// `None` 表示完全不发 `Range` 头（整段请求从 0 开始）。`range` 的 `(start, end)` 为闭区间，
    /// `end == None` 表示 `bytes=start-`。默认实现退回 `get_response`。
    fn get_response_range(
        &self,
        url: &str,
        headers: Option<&HeaderMap>,
        cookie: Option<&str>,
        range: Option<(i64, Option<i64>)>,
    ) -> Result<HttpResponseReader, XdmClientError> {
        let (start, end_exclusive) = match range {
            Some((start, Some(end))) if end > 0 => (start, Some(end + 1)),
            Some((start, _)) => (start, None),
            None => (0, None),
        };
        self.get_response(url, headers, cookie, start, end_exclusive)
    }
}

#[derive(Debug)]
pub enum XdmClientError {
    Network(String),
    Tls(String),
}

/// 上游 `ChunkController`；`DownloaderTask` 的 start/stop 由任务层另行实现。
pub trait ChunkController: Send + Sync {
    fn on_chunk_connected(&self, id: i64, data: Option<ChunkConfirmedData>);
    fn update_bytes_downloaded(&self, id: i64, downloaded: i64);
    fn on_chunk_failed(&self, id: i64, error: DownloadError);
    fn on_link_refused(&self, _id: i64) -> Refusal {
        Refusal::Expired
    }
    fn clock(&self) -> Arc<DownloadClock>;
    fn on_chunk_wait(&self, _id: i64, _until: i64) {}
    fn on_chunk_finished(&self, _id: i64) {}
    fn take_over_chunk(&self, _chunk_id: i64, _max_byte_range: i64) -> bool {
        false
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RetrieverConfig {
    pub max_retries: u32,
    pub timings: RetryTimings,
}

impl Default for RetrieverConfig {
    fn default() -> Self {
        Self {
            max_retries: 3,
            timings: RetryTimings::default(),
        }
    }
}

pub struct HttpChunkRetriever {
    pub id: i64,
    pub context: Arc<HttpTaskContext>,
    pub controller: Arc<dyn ChunkController>,
    pub client: Arc<dyn XdmHttpClient>,
    pub config: RetrieverConfig,
    pub buf: Vec<u8>,
}

impl HttpChunkRetriever {
    pub fn new(
        id: i64,
        context: Arc<HttpTaskContext>,
        controller: Arc<dyn ChunkController>,
        client: Arc<dyn XdmHttpClient>,
        config: RetrieverConfig,
    ) -> Self {
        Self {
            id,
            context,
            controller,
            client,
            config,
            buf: vec![0u8; 256 * 1024],
        }
    }

    pub fn retrieve_chunk(&mut self) {
        let mut retry_count = 0u32;
        let mut max_byte_range: Option<i64> = None;
        let mut wait_ms = 5_000i64;
        let mut part_retry = PartRetry::new(
            self.controller.clock(),
            self.config.max_retries,
            self.config.timings,
        );

        while !self.is_cancelled() {
            if self.is_already_done() {
                return;
            }
            let Some(data) = self.request_data() else {
                return;
            };
            let (start, end) = self.make_range(&data);
            let should_retry = match self.connect(start, end) {
                ConnectResult::Connected(mut response) => {
                    if self.is_cancelled() {
                        return;
                    }
                    if let Some(final_url) = response.meta.final_url.clone() {
                        *self
                            .context
                            .final_url
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = Some(final_url);
                    }
                    wait_ms = 5_000;
                    if let Some(len) = response.meta.content_length {
                        if len > 0 {
                            max_byte_range = Some(data.offset + len);
                        }
                    }
                    self.mark_downloading();
                    self.controller.on_chunk_connected(
                        self.id,
                        if !self.context.init.load(Ordering::SeqCst) {
                            Some(confirmed_data(&response.meta))
                        } else {
                            None
                        },
                    );
                    if self.is_cancelled() {
                        return;
                    }
                    let retry = self.copy_data_or_retry(&mut response, max_byte_range);
                    if !retry {
                        false
                    } else if self.chunk_downloaded() > data.downloaded {
                        retry_count = 0;
                        part_retry.on_data();
                        true
                    } else {
                        retry_count += 1;
                        self.on_retry(retry_count)
                    }
                }
                ConnectResult::InvalidResponse => {
                    self.chunk_failed(DownloadError::InvalidResponse);
                    false
                }
                ConnectResult::LinkExpired => match self.controller.on_link_refused(self.id) {
                    Refusal::Wait => {
                        wait_ms = part_retry.backoff();
                        true
                    }
                    Refusal::Expired => {
                        self.chunk_failed(DownloadError::LinkExpired);
                        false
                    }
                },
                ConnectResult::ServerTrouble { retry_after_ms } => {
                    match part_retry.next(Trouble::Server, retry_after_ms) {
                        RetryDecision::Wait { ms } => {
                            wait_ms = ms;
                            true
                        }
                        RetryDecision::GiveUp(error) => {
                            self.chunk_failed(error);
                            false
                        }
                    }
                }
                ConnectResult::TlsError => {
                    self.chunk_failed(DownloadError::TlsError);
                    false
                }
                ConnectResult::NoResume => {
                    self.context.no_range_support.store(true, Ordering::SeqCst);
                    self.chunk_failed(DownloadError::ResumeNotSupported);
                    false
                }
                ConnectResult::Retry { delay } => {
                    if self.is_cancelled() {
                        false
                    } else {
                        retry_count += 1;
                        wait_ms = delay * 1000;
                        self.on_retry(retry_count)
                    }
                }
            };

            if self.is_cancelled() || !should_retry {
                return;
            }
            if wait_ms > 0 {
                let until = now_millis() + wait_ms;
                self.controller.on_chunk_wait(self.id, until);
                let retry = &part_retry;
                retry.sleep(wait_ms, || self.is_cancelled());
                self.controller.on_chunk_wait(self.id, 0);
            }
        }
    }

    fn connect(&self, start: i64, end: Option<i64>) -> ConnectResult {
        let request_url = self
            .context
            .final_url()
            .unwrap_or_else(|| self.context.url());
        let headers = self.context.range_headers(start, end.map(|end| end - 1));
        let response = match self.client.get_response(
            &request_url,
            Some(&headers),
            self.context.cookie.as_deref(),
            start,
            end,
        ) {
            Ok(response) => response,
            Err(XdmClientError::Tls(_)) => return ConnectResult::TlsError,
            Err(XdmClientError::Network(_)) => return ConnectResult::Retry { delay: 5 },
        };
        let meta = &response.meta;
        let retry_after = if meta.is_success() {
            None
        } else {
            retry_after_ms(meta.header("retry-after"), now_millis())
        };
        let authenticate = meta.header("www-authenticate");
        if retry_after.is_some() && is_link_expired_status(meta.status_code, authenticate) {
            return ConnectResult::ServerTrouble {
                retry_after_ms: retry_after,
            };
        }
        if is_link_expired_status(meta.status_code, authenticate) {
            if request_url != self.context.url() {
                if self.context.final_url().as_deref() == Some(request_url.as_str()) {
                    *self
                        .context
                        .final_url
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = None;
                }
                return ConnectResult::Retry { delay: 0 };
            }
            if self.context.downloaded.load(Ordering::SeqCst) > 0 {
                return ConnectResult::LinkExpired;
            }
        }
        if !meta.is_success()
            && classify(meta.status_code, authenticate, retry_after.is_some(), false)
                != Some(Trouble::Server)
        {
            return ConnectResult::InvalidResponse;
        }
        if meta.status_code == 200 && end.is_some() {
            return ConnectResult::NoResume;
        }
        if let (Some(content_length), Some(end)) = (meta.content_length, end) {
            if meta.status_code == 206 && content_length != end - start {
                return ConnectResult::NoResume;
            }
        }
        if meta.status_code == 200 || meta.status_code == 206 {
            return ConnectResult::Connected(response);
        }
        ConnectResult::ServerTrouble {
            retry_after_ms: retry_after,
        }
    }

    fn copy_data_or_retry(
        &mut self,
        response: &mut HttpResponseReader,
        max_byte_range: Option<i64>,
    ) -> bool {
        let copy_result = if response.meta.content_length.unwrap_or(-1) > 0 {
            self.copy_data_with_length(response, max_byte_range.unwrap_or(i64::MAX))
        } else {
            self.copy_data_without_length(response)
        };
        match copy_result {
            CopyResult::Done => {
                self.finish_chunk();
                false
            }
            CopyResult::Retry => {
                if response.meta.content_length.is_none() {
                    self.chunk_failed(DownloadError::ResumeNotSupported);
                    false
                } else {
                    true
                }
            }
            CopyResult::Cancel => false,
            CopyResult::DiskError => {
                self.chunk_failed(DownloadError::DiskSpaceError);
                false
            }
            CopyResult::Eof => {
                self.chunk_failed(DownloadError::InvalidResponse);
                false
            }
        }
    }

    fn copy_data_with_length(
        &mut self,
        response: &mut HttpResponseReader,
        max_byte_range: i64,
    ) -> CopyResult {
        if self.is_cancelled() {
            return CopyResult::Cancel;
        }
        loop {
            if self.is_cancelled() {
                return CopyResult::Cancel;
            }
            let (remaining, status) = {
                let chunks = self.context.chunks.lock();
                let Some(chunk) = chunks.get(&self.id) else {
                    return CopyResult::Cancel;
                };
                (chunk.length() - chunk.downloaded(), chunk.status())
            };
            if status == ChunkStatus::Finished {
                return CopyResult::Done;
            }
            let Some(_chunk) = self.context.chunks.lock().get(&self.id).cloned() else {
                return CopyResult::Cancel;
            };
            if remaining <= 0 {
                if !self.controller.take_over_chunk(self.id, max_byte_range) {
                    return CopyResult::Done;
                }
                continue;
            }
            let to_read = (remaining as usize).min(FILL_BYTES);
            let mut read = 0usize;
            let mut read_error = false;
            while read < to_read {
                match response.source.read(&mut self.buf[read..to_read]) {
                    Ok(0) => break,
                    Ok(n) => read += n,
                    Err(_) => {
                        read_error = true;
                        break;
                    }
                }
            }
            if self.is_cancelled() {
                return CopyResult::Cancel;
            }
            if read == 0 {
                return if read_error {
                    CopyResult::Retry
                } else {
                    CopyResult::Eof
                };
            }
            let offset = {
                let chunks = self.context.chunks.lock();
                let Some(chunk) = chunks.get(&self.id) else {
                    return CopyResult::Cancel;
                };
                chunk.offset + chunk.downloaded()
            };
            if self.context.write_at(offset, &self.buf[..read]).is_err() {
                if self.is_cancelled() {
                    return CopyResult::Cancel;
                }
                return CopyResult::DiskError;
            }
            {
                let chunks = self.context.chunks.lock();
                let Some(chunk) = chunks.get(&self.id) else {
                    return CopyResult::Cancel;
                };
                if matches!(
                    chunk.status(),
                    ChunkStatus::Finished | ChunkStatus::Cancelled
                ) {
                    return CopyResult::Cancel;
                }
                chunk.downloaded.fetch_add(read as i64, Ordering::SeqCst);
            }
            self.context
                .downloaded
                .fetch_add(read as i64, Ordering::SeqCst);
            self.controller
                .update_bytes_downloaded(self.id, read as i64);
            if read_error {
                return CopyResult::Retry;
            }
        }
    }

    fn copy_data_without_length(&mut self, response: &mut HttpResponseReader) -> CopyResult {
        if self.is_cancelled() {
            return CopyResult::Cancel;
        }
        loop {
            if self.is_cancelled() {
                return CopyResult::Cancel;
            }
            let read = match response.source.read(&mut self.buf) {
                Ok(0) => return CopyResult::Done,
                Ok(read) => read,
                Err(_) => return CopyResult::Retry,
            };
            if self.is_cancelled() {
                return CopyResult::Cancel;
            }
            let offset = {
                let chunks = self.context.chunks.lock();
                let Some(chunk) = chunks.get(&self.id) else {
                    return CopyResult::Cancel;
                };
                chunk.offset + chunk.downloaded()
            };
            if self.context.write_at(offset, &self.buf[..read]).is_err() {
                if self.is_cancelled() {
                    return CopyResult::Cancel;
                }
                return CopyResult::DiskError;
            }
            {
                let chunks = self.context.chunks.lock();
                let Some(chunk) = chunks.get(&self.id) else {
                    return CopyResult::Cancel;
                };
                chunk.downloaded.fetch_add(read as i64, Ordering::SeqCst);
            }
            self.context
                .downloaded
                .fetch_add(read as i64, Ordering::SeqCst);
            self.controller
                .update_bytes_downloaded(self.id, read as i64);
        }
    }

    fn request_data(&self) -> Option<RequestData> {
        let chunks = self.context.chunks.lock();
        let chunk = chunks.get(&self.id)?;
        Some(RequestData {
            url: self.context.url(),
            offset: chunk.offset,
            downloaded: chunk.downloaded(),
            length: chunk.length(),
            first_request: !self.context.init.load(Ordering::SeqCst),
        })
    }

    fn make_range(&self, data: &RequestData) -> (i64, Option<i64>) {
        if data.length <= 0 {
            (data.offset, None)
        } else {
            (
                data.offset + data.downloaded,
                Some(data.offset + data.length),
            )
        }
    }

    fn chunk_downloaded(&self) -> i64 {
        self.context
            .chunks
            .lock()
            .get(&self.id)
            .map(|chunk| chunk.downloaded())
            .unwrap_or(0)
    }

    fn mark_downloading(&self) {
        let chunks = self.context.chunks.lock();
        if let Some(chunk) = chunks.get(&self.id) {
            let mut status = chunk.status.lock().unwrap_or_else(|e| e.into_inner());
            if *status == ChunkStatus::Ready {
                *status = ChunkStatus::Downloading;
            }
        }
    }

    fn finish_chunk(&self) {
        // 上游在 `context.read {}` / `isAlreadyDone` 里改完状态才回调；回调会取写锁，
        // 所以这里先放开分片表，再通知调度层（Rust 的 Mutex 不可重入）。
        let changed = {
            let chunks = self.context.chunks.lock();
            match chunks.get(&self.id) {
                Some(chunk) => {
                    let mut status = chunk.status.lock().unwrap_or_else(|e| e.into_inner());
                    if *status != ChunkStatus::Finished {
                        *status = ChunkStatus::Finished;
                        true
                    } else {
                        false
                    }
                }
                None => false,
            }
        };
        if changed {
            self.controller.on_chunk_finished(self.id);
        }
    }

    fn chunk_failed(&self, error: DownloadError) {
        {
            let chunks = self.context.chunks.lock();
            if let Some(chunk) = chunks.get(&self.id) {
                chunk.set_status(ChunkStatus::Failed);
            }
        }
        self.controller.on_chunk_failed(self.id, error);
    }

    fn on_retry(&self, retry_count: u32) -> bool {
        if retry_count > self.config.max_retries {
            self.chunk_failed(DownloadError::NetworkError);
            return false;
        }
        true
    }

    /// 上游 `isAlreadyDone`：恢复时把已下满但状态仍是 Downloading 的分片标成 Finished。
    fn is_already_done(&self) -> bool {
        let chunks = self.context.chunks.lock();
        let Some(chunk) = chunks.get(&self.id) else {
            return true;
        };
        if chunk.status() == ChunkStatus::Finished {
            return true;
        }
        let length = chunk.length();
        if self.context.init.load(Ordering::SeqCst)
            && length > 0
            && length - chunk.downloaded() <= 0
        {
            chunk.set_status(ChunkStatus::Finished);
            self.controller.on_chunk_finished(self.id);
            return true;
        }
        false
    }

    fn is_cancelled(&self) -> bool {
        if self.context.stop_flag.load(Ordering::SeqCst) {
            return true;
        }
        let chunks = self.context.chunks.lock();
        let Some(chunk) = chunks.get(&self.id) else {
            return true;
        };
        matches!(
            chunk.status(),
            ChunkStatus::Cancelled | ChunkStatus::Finished
        )
    }
}

fn confirmed_data(meta: &HttpResponseMeta) -> ChunkConfirmedData {
    ChunkConfirmedData {
        resume_support: meta.status_code == 206,
        content_length: meta.content_length,
        final_url: meta.final_url.clone(),
        content_disposition: meta.content_disposition.clone(),
        content_type: meta.content_type.clone(),
        last_modified_millis: meta.last_modified_millis,
        is_redirect: meta.is_redirected(),
        validator: meta.header("last-modified").map(str::to_string),
    }
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::xdm::models::Chunk;
    use crate::engines::xdm::response::HttpResponseMeta;
    use std::collections::HashMap;
    use std::io::Cursor;
    use std::sync::atomic::{AtomicBool, AtomicI64};

    struct FakeController {
        clock: Arc<DownloadClock>,
        connected: AtomicBool,
        finished: AtomicBool,
        failed: std::sync::Mutex<Option<DownloadError>>,
        bytes: AtomicI64,
    }

    impl FakeController {
        fn new() -> Self {
            Self {
                clock: Arc::new(DownloadClock::new()),
                connected: AtomicBool::new(false),
                finished: AtomicBool::new(false),
                failed: std::sync::Mutex::new(None),
                bytes: AtomicI64::new(0),
            }
        }
    }

    impl ChunkController for FakeController {
        fn on_chunk_connected(&self, _id: i64, _data: Option<ChunkConfirmedData>) {
            self.connected.store(true, Ordering::SeqCst);
        }
        fn update_bytes_downloaded(&self, _id: i64, downloaded: i64) {
            self.bytes.fetch_add(downloaded, Ordering::SeqCst);
        }
        fn on_chunk_failed(&self, _id: i64, error: DownloadError) {
            *self.failed.lock().unwrap() = Some(error);
        }
        fn clock(&self) -> Arc<DownloadClock> {
            self.clock.clone()
        }
        fn on_chunk_finished(&self, _id: i64) {
            self.finished.store(true, Ordering::SeqCst);
        }
    }

    struct FakeClient {
        body: Vec<u8>,
        ignore_range: bool,
    }

    impl XdmHttpClient for FakeClient {
        fn get_response(
            &self,
            url: &str,
            _headers: Option<&HeaderMap>,
            _cookie: Option<&str>,
            start: i64,
            end: Option<i64>,
        ) -> Result<HttpResponseReader, XdmClientError> {
            if self.ignore_range {
                let mut meta = HttpResponseMeta {
                    status_code: 200,
                    content_length: Some(self.body.len() as i64),
                    final_url: None,
                    content_disposition: None,
                    content_type: None,
                    last_modified_millis: None,
                    validator: None,
                    headers: HashMap::new(),
                };
                meta.headers
                    .insert("content-length".into(), self.body.len().to_string());
                return Ok(HttpResponseReader::new(
                    meta,
                    Box::new(Cursor::new(self.body.clone())),
                ));
            }
            let total = self.body.len() as i64;
            let end = end.unwrap_or(total).min(total);
            let start = start.max(0).min(total);
            let data = self.body[start as usize..end as usize].to_vec();
            let mut headers = HashMap::new();
            headers.insert(
                "content-range".into(),
                format!("bytes {}-{}/{}", start, end - 1, total),
            );
            let meta = HttpResponseMeta {
                status_code: 206,
                content_length: Some(data.len() as i64),
                final_url: Some(url.to_string()),
                content_disposition: None,
                content_type: None,
                last_modified_millis: None,
                validator: None,
                headers,
            };
            Ok(HttpResponseReader::new(meta, Box::new(Cursor::new(data))))
        }
    }

    fn context(body_len: i64) -> (Arc<HttpTaskContext>, Arc<Chunk>, std::path::PathBuf) {
        use std::sync::atomic::AtomicU64;
        static NEXT_DIR: AtomicU64 = AtomicU64::new(0);
        // 并行测试不能共用毫秒级目录，否则一个用例清理目录会让另一个用例
        // 打开分片文件失败，导致偶发 DiskError。
        let unique = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "qw-xdm-{}-{}-{}",
            std::process::id(),
            now_millis(),
            unique
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = Arc::new(HttpTaskContext::new(
            1,
            "http://example.com/file",
            None,
            None,
            dir.to_str().unwrap(),
            "file.part",
        ));
        ctx.set_total_size(Some(body_len));
        let chunk = Arc::new(Chunk::new(0, 0, body_len));
        ctx.chunks.lock().insert(0, chunk.clone());
        (ctx, chunk, dir)
    }

    #[test]
    fn downloads_a_bounded_chunk_and_marks_finished() {
        let body = (0u8..=255).collect::<Vec<_>>();
        let (ctx, chunk, dir) = context(body.len() as i64);
        let controller = Arc::new(FakeController::new());
        let mut retriever = HttpChunkRetriever::new(
            0,
            ctx.clone(),
            controller.clone(),
            Arc::new(FakeClient {
                body: body.clone(),
                ignore_range: false,
            }),
            RetrieverConfig::default(),
        );
        retriever.retrieve_chunk();
        assert!(controller.connected.load(Ordering::SeqCst));
        assert!(controller.finished.load(Ordering::SeqCst));
        assert_eq!(controller.bytes.load(Ordering::SeqCst), body.len() as i64);
        assert_eq!(chunk.downloaded(), body.len() as i64);
        assert_eq!(ctx.downloaded.load(Ordering::SeqCst), body.len() as i64);
        ctx.flush_output().unwrap();
        assert_eq!(std::fs::read(ctx.part_file()).unwrap(), body);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bounded_request_answered_with_200_sets_no_range_support() {
        let body = vec![1u8; 100];
        let (ctx, _chunk, dir) = context(body.len() as i64);
        let controller = Arc::new(FakeController::new());
        let mut retriever = HttpChunkRetriever::new(
            0,
            ctx.clone(),
            controller.clone(),
            Arc::new(FakeClient {
                body,
                ignore_range: true,
            }),
            RetrieverConfig::default(),
        );
        retriever.retrieve_chunk();
        assert!(ctx.no_range_support.load(Ordering::SeqCst));
        assert_eq!(
            *controller.failed.lock().unwrap(),
            Some(DownloadError::ResumeNotSupported)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stop_flag_cancels_without_finishing() {
        let body = vec![2u8; 4096];
        let (ctx, _chunk, dir) = context(body.len() as i64);
        ctx.stop_flag.store(true, Ordering::SeqCst);
        let controller = Arc::new(FakeController::new());
        let mut retriever = HttpChunkRetriever::new(
            0,
            ctx.clone(),
            controller.clone(),
            Arc::new(FakeClient {
                body,
                ignore_range: false,
            }),
            RetrieverConfig::default(),
        );
        retriever.retrieve_chunk();
        assert!(!controller.finished.load(Ordering::SeqCst));
        let _ = std::fs::remove_dir_all(dir);
    }
}
