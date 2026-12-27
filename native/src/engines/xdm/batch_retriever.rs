//! 逐行移植自 XDM `downloaders/web/batch/BatchFileRetriever.kt`：把批量任务的一个条目下载到
//! 批量目录里的分片文件，按磁盘上已有字节发 Range 续传；服务器忽略 Range 返回 200 时从头重下。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::fs::{self, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use super::batch_models::BatchFile;
use super::models::{ChunkStatus, HeaderMap};
use super::response::{HttpResponseMeta, HttpResponseReader};
use super::retriever::{XdmClientError, XdmHttpClient};
use super::retry::{
    classify, retry_after_ms, DownloadClock, DownloadError, PartRetry, RetryDecision, RetryTimings,
    Trouble,
};

const COPY_BUFFER_BYTES: usize = 256 * 1024;

/// 上游 `BatchFileListener`：`BatchFileRetriever` 向所属批量任务汇报的回调。
pub trait BatchFileListener: Send + Sync {
    /// `file` 的首次响应（每次尝试都会回调）：让任务为文件挑选最终文件名。
    fn on_connected(&self, file: &Arc<BatchFile>, response: &HttpResponseMeta);

    fn on_bytes(&self, file: &Arc<BatchFile>, count: i64);

    /// `file` 的分片文件已完整：任务把它改名为最终名。成功返回 None，失败返回使该文件（及整批）
    /// 失败的下载错误。
    fn on_complete(&self, file: &Arc<BatchFile>) -> Option<DownloadError>;

    /// 无论结果如何总是最后调用。
    fn on_done(&self, file: &Arc<BatchFile>);
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// 上游 `BatchFileRetriever`。
pub struct BatchFileRetriever {
    file: Arc<BatchFile>,
    url: String,
    part_file: PathBuf,
    http_client: Arc<dyn XdmHttpClient>,
    headers: Option<HeaderMap>,
    cookie: Option<String>,
    stop_flag: Arc<AtomicBool>,
    max_retries: u32,
    listener: Arc<dyn BatchFileListener>,
    clock: Arc<DownloadClock>,
}

enum AttemptOutcome {
    Retry(RetryDecision),
    /// 已结束（完成、跳过、失败或停止），不再重试。
    Done,
}

impl BatchFileRetriever {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        file: Arc<BatchFile>,
        url: String,
        part_file: PathBuf,
        http_client: Arc<dyn XdmHttpClient>,
        headers: Option<HeaderMap>,
        cookie: Option<String>,
        stop_flag: Arc<AtomicBool>,
        max_retries: u32,
        listener: Arc<dyn BatchFileListener>,
        clock: Arc<DownloadClock>,
    ) -> Self {
        Self {
            file,
            url,
            part_file,
            http_client,
            headers,
            cookie,
            stop_flag,
            max_retries,
            listener,
            clock,
        }
    }

    /// 上游 `Runnable.run`：跳过已完成项；异常（非停止）置 `InternalError`；`finally` 中
    /// 停止时把 Downloading 还原为 Ready 并总是调用 `listener.onDone`。
    pub fn run(&self) {
        if self.file.status() != ChunkStatus::Finished {
            self.file.set_status(ChunkStatus::Downloading);
            self.file.set_error(None);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.download()));
            if result.is_err() && !self.stop_flag.load(Ordering::SeqCst) {
                self.fail(DownloadError::InternalError);
            }
        }
        if self.stop_flag.load(Ordering::SeqCst) && self.file.status() == ChunkStatus::Downloading {
            self.file.set_status(ChunkStatus::Ready);
        }
        self.listener.on_done(&self.file);
    }

    fn fail(&self, error: DownloadError) {
        self.file.set_error(Some(error));
        self.file.set_status(ChunkStatus::Failed);
    }

    fn download(&self) {
        let mut retry = PartRetry::new(
            self.clock.clone(),
            self.max_retries,
            RetryTimings::default(),
        );
        while !self.stop_flag.load(Ordering::SeqCst) {
            // 只有既记录在状态里、又确实在磁盘上的字节才算：状态每几秒才存一次，文件持续写入，
            // 崩溃后两者可能有一方领先。
            let on_disk = fs::metadata(&self.part_file)
                .map(|meta| meta.len() as i64)
                .unwrap_or(0)
                .max(0);
            let recorded = self.file.downloaded.load(Ordering::SeqCst);
            if recorded != on_disk {
                self.file
                    .downloaded
                    .store(recorded.min(on_disk), Ordering::SeqCst);
            }
            let downloaded_before = self.file.downloaded.load(Ordering::SeqCst);
            let decision = self.attempt(&mut retry, downloaded_before);
            match decision {
                AttemptOutcome::Done => return,
                AttemptOutcome::Retry(RetryDecision::GiveUp(error)) => {
                    // 只有在文件已经下过数据时拒接才算链接过期；否则链接从未成功过。
                    let error = if error == DownloadError::LinkExpired
                        && self.file.downloaded.load(Ordering::SeqCst) == 0
                    {
                        DownloadError::InvalidResponse
                    } else {
                        error
                    };
                    self.fail(error);
                    return;
                }
                AttemptOutcome::Retry(RetryDecision::Wait { ms }) => {
                    if !retry.sleep(ms, || self.stop_flag.load(Ordering::SeqCst)) {
                        return;
                    }
                }
            }
        }
    }

    fn attempt(&self, retry: &mut PartRetry, downloaded_before: i64) -> AttemptOutcome {
        let range = if downloaded_before > 0 {
            Some((downloaded_before, None))
        } else {
            None
        };
        let response = match self.http_client.get_response_range(
            &self.url,
            self.headers.as_ref(),
            self.cookie.as_deref(),
            range,
        ) {
            Ok(response) => response,
            Err(XdmClientError::Tls(_)) => {
                if !self.stop_flag.load(Ordering::SeqCst) {
                    self.fail(DownloadError::TlsError);
                }
                return AttemptOutcome::Done;
            }
            Err(XdmClientError::Network(_)) => {
                return self.network_failure(retry, downloaded_before);
            }
        };
        if self.stop_flag.load(Ordering::SeqCst) {
            return AttemptOutcome::Done;
        }
        let code = response.meta.status_code;
        // 无内容（常见于页面扫描抓到的统计信标）：没有要保存的东西。
        if (code == 204 || code == 205) && downloaded_before == 0 {
            let _ = fs::remove_file(&self.part_file);
            self.file.set_status(ChunkStatus::Skipped);
            return AttemptOutcome::Done;
        }
        if code != 200 && code != 206 {
            let retry_after = retry_after_ms(response.meta.header("Retry-After"), now_millis());
            let trouble = classify(
                code,
                response.meta.header("WWW-Authenticate"),
                retry_after.is_some(),
                false,
            );
            let Some(trouble) = trouble else {
                self.fail(DownloadError::InvalidResponse);
                return AttemptOutcome::Done;
            };
            drop(response);
            return AttemptOutcome::Retry(retry.next(trouble, retry_after));
        }
        // 对 Range 请求回 200 意味着服务器忽略了 Range：整份文件重新开始。
        let offset = if code == 206 && range.is_some() {
            downloaded_before
        } else {
            0
        };
        self.file.downloaded.store(offset, Ordering::SeqCst);
        let length = response
            .meta
            .content_length
            .map(|content_length| offset + content_length)
            .unwrap_or(-1);
        self.file.length.store(length, Ordering::SeqCst);
        self.listener.on_connected(&self.file, &response.meta);
        match self.copy(response, offset) {
            Ok(true) => {
                if self.file.status() == ChunkStatus::Downloading {
                    match self.listener.on_complete(&self.file) {
                        Some(error) => self.fail(error),
                        None => self.file.set_status(ChunkStatus::Finished),
                    }
                }
                AttemptOutcome::Done
            }
            Ok(false) => AttemptOutcome::Done,
            Err(_) => self.network_failure(retry, downloaded_before),
        }
    }

    /// 上游 `catch (IOException)` 分支：停止则结束；下载过新字节则清零退避；按 Network 重试。
    fn network_failure(&self, retry: &mut PartRetry, downloaded_before: i64) -> AttemptOutcome {
        if self.stop_flag.load(Ordering::SeqCst) {
            return AttemptOutcome::Done;
        }
        if self.file.downloaded.load(Ordering::SeqCst) > downloaded_before {
            retry.on_data();
        }
        AttemptOutcome::Retry(retry.next(Trouble::Network, None))
    }

    /// 上游 `copy(response, offset)`：从 `offset` 开始把响应体写入分片文件。返回 `Ok(true)` 表示
    /// 响应体完整到达；`Ok(false)` 表示停止或写失败（已置失败）；`Err(io)` 表示响应体短于
    /// Content-Length 或读取失败，交给调用方按网络错误重试。
    fn copy(&self, mut response: HttpResponseReader, offset: i64) -> io::Result<bool> {
        let mut file = match OpenOptions::new()
            .create(true)
            .write(true)
            .read(true)
            .open(&self.part_file)
        {
            Ok(file) => file,
            Err(_) => {
                self.fail(DownloadError::OutputWriteError);
                return Ok(false);
            }
        };
        if file.set_len(offset as u64).is_err()
            || file.seek(SeekFrom::Start(offset as u64)).is_err()
        {
            self.fail(DownloadError::OutputWriteError);
            return Ok(false);
        }
        let mut buffer = vec![0u8; COPY_BUFFER_BYTES];
        while !self.stop_flag.load(Ordering::SeqCst) {
            let n = response.read_some(&mut buffer)?;
            if n == 0 {
                let length = self.file.length.load(Ordering::SeqCst);
                let downloaded = self.file.downloaded.load(Ordering::SeqCst);
                if length >= 0 && downloaded < length {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!("Body ended at {downloaded} of {length}"),
                    ));
                }
                if length < 0 {
                    self.file.length.store(downloaded, Ordering::SeqCst);
                }
                return Ok(true);
            }
            if file.write_all(&buffer[..n]).is_err() {
                self.fail(DownloadError::DiskSpaceError);
                return Ok(false);
            }
            self.file.downloaded.fetch_add(n as i64, Ordering::SeqCst);
            self.clock.on_data();
            self.listener.on_bytes(&self.file, n as i64);
        }
        Ok(false)
    }
}

/// 检查分片路径的父目录是否存在（上游 `StorageFile` 构造时不建目录，写时失败）。
pub fn part_parent_exists(part_file: &Path) -> bool {
    part_file
        .parent()
        .map(|parent| parent.exists())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::xdm::response::HttpResponseMeta;
    use crate::engines::xdm::retriever::XdmClientError;
    use std::collections::{HashMap, VecDeque};
    use std::sync::Mutex;

    struct FakeReply {
        status: i32,
        body: Vec<u8>,
        content_length: Option<i64>,
        headers: Vec<(String, String)>,
    }

    struct FakeClient {
        replies: Mutex<VecDeque<Result<FakeReply, XdmClientError>>>,
        requests: Mutex<Vec<Option<(i64, Option<i64>)>>>,
    }

    impl FakeClient {
        fn new(replies: Vec<Result<FakeReply, XdmClientError>>) -> Self {
            Self {
                replies: Mutex::new(replies.into()),
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl XdmHttpClient for FakeClient {
        fn get_response(
            &self,
            url: &str,
            headers: Option<&HeaderMap>,
            cookie: Option<&str>,
            start: i64,
            end: Option<i64>,
        ) -> Result<HttpResponseReader, XdmClientError> {
            self.get_response_range(url, headers, cookie, Some((start, end)))
        }

        fn get_response_range(
            &self,
            _url: &str,
            _headers: Option<&HeaderMap>,
            _cookie: Option<&str>,
            range: Option<(i64, Option<i64>)>,
        ) -> Result<HttpResponseReader, XdmClientError> {
            self.requests.lock().unwrap().push(range);
            let reply = self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .expect("no more fake replies");
            match reply {
                Ok(reply) => {
                    let mut headers: HashMap<String, String> = reply.headers.into_iter().collect();
                    let status_code = reply.status;
                    let content_length = reply.content_length.or_else(|| {
                        (status_code == 200 || status_code == 206)
                            .then_some(reply.body.len() as i64)
                    });
                    if let Some(length) = content_length {
                        headers
                            .entry("content-length".into())
                            .or_insert_with(|| length.to_string());
                    }
                    Ok(HttpResponseReader::new(
                        HttpResponseMeta {
                            status_code,
                            content_length,
                            final_url: None,
                            content_disposition: None,
                            content_type: None,
                            last_modified_millis: None,
                            validator: None,
                            headers,
                        },
                        Box::new(io::Cursor::new(reply.body)),
                    ))
                }
                Err(error) => Err(error),
            }
        }
    }

    #[derive(Default)]
    struct RecordingListener {
        events: Mutex<Vec<String>>,
        bytes: Mutex<i64>,
        complete_error: Mutex<Option<DownloadError>>,
    }

    impl BatchFileListener for RecordingListener {
        fn on_connected(&self, file: &Arc<BatchFile>, response: &HttpResponseMeta) {
            self.events
                .lock()
                .unwrap()
                .push(format!("connected:{}:{}", file.index, response.status_code));
        }

        fn on_bytes(&self, file: &Arc<BatchFile>, count: i64) {
            *self.bytes.lock().unwrap() += count;
            self.events
                .lock()
                .unwrap()
                .push(format!("bytes:{}:{count}", file.index));
        }

        fn on_complete(&self, file: &Arc<BatchFile>) -> Option<DownloadError> {
            self.events
                .lock()
                .unwrap()
                .push(format!("complete:{}", file.index));
            *self.complete_error.lock().unwrap()
        }

        fn on_done(&self, file: &Arc<BatchFile>) {
            self.events
                .lock()
                .unwrap()
                .push(format!("done:{}", file.index));
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::AtomicU64;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "qwget-xdm-batch-retriever-{}-{}-{}",
            tag,
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fake_reply(status: i32, body: &[u8]) -> Result<FakeReply, XdmClientError> {
        Ok(FakeReply {
            status,
            body: body.to_vec(),
            content_length: None,
            headers: Vec::new(),
        })
    }

    fn run_retriever(
        dir: &Path,
        replies: Vec<Result<FakeReply, XdmClientError>>,
        initial_part: Option<&[u8]>,
        stop: bool,
    ) -> (
        Arc<BatchFile>,
        Arc<FakeClient>,
        Arc<RecordingListener>,
        Arc<AtomicBool>,
    ) {
        let part = dir.join(".0.xdm-part");
        let file = Arc::new(BatchFile::new(0));
        if let Some(data) = initial_part {
            fs::write(&part, data).unwrap();
            // 模拟从状态恢复：已记录下载量与磁盘上的分片一致，才会按此发 Range。
            file.downloaded.store(data.len() as i64, Ordering::SeqCst);
        }
        let client = Arc::new(FakeClient::new(replies));
        let listener = Arc::new(RecordingListener::default());
        let stop_flag = Arc::new(AtomicBool::new(stop));
        let retriever = BatchFileRetriever::new(
            file.clone(),
            "https://cdn.example.com/file.bin".into(),
            part,
            client.clone(),
            None,
            None,
            stop_flag.clone(),
            3,
            listener.clone(),
            Arc::new(DownloadClock::new()),
        );
        retriever.run();
        (file, client, listener, stop_flag)
    }

    #[test]
    fn resumes_from_part_file_with_range_and_finishes() {
        let dir = temp_dir("resume");
        let (file, client, listener, _) =
            run_retriever(&dir, vec![fake_reply(206, b"cdef")], Some(b"ab"), false);
        assert_eq!(fs::read(dir.join(".0.xdm-part")).unwrap(), b"abcdef");
        assert_eq!(file.status(), ChunkStatus::Finished);
        assert_eq!(file.downloaded.load(Ordering::SeqCst), 6);
        assert_eq!(file.length.load(Ordering::SeqCst), 6);
        assert_eq!(*client.requests.lock().unwrap(), vec![Some((2, None))]);
        let events = listener.events.lock().unwrap().clone();
        assert_eq!(events[0], "connected:0:206");
        assert!(events.contains(&"bytes:0:4".to_string()));
        assert_eq!(events[events.len() - 2], "complete:0");
        assert_eq!(events.last().unwrap(), "done:0");
        assert_eq!(*listener.bytes.lock().unwrap(), 4);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn server_ignoring_range_restarts_from_zero() {
        let dir = temp_dir("ignore-range");
        let (file, client, _, _) =
            run_retriever(&dir, vec![fake_reply(200, b"abcdef")], Some(b"ab"), false);
        assert_eq!(*client.requests.lock().unwrap(), vec![Some((2, None))]);
        assert_eq!(fs::read(dir.join(".0.xdm-part")).unwrap(), b"abcdef");
        assert_eq!(file.status(), ChunkStatus::Finished);
        assert_eq!(file.downloaded.load(Ordering::SeqCst), 6);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_content_response_skips_and_removes_part() {
        let dir = temp_dir("skip");
        let (file, _client, listener, _) = run_retriever(
            &dir,
            vec![Ok(FakeReply {
                status: 204,
                body: Vec::new(),
                content_length: Some(0),
                headers: Vec::new(),
            })],
            None,
            false,
        );
        assert_eq!(file.status(), ChunkStatus::Skipped);
        assert!(!dir.join(".0.xdm-part").exists());
        let events = listener.events.lock().unwrap().clone();
        assert_eq!(events, vec!["done:0".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tls_failure_and_stop_semantics() {
        let dir = temp_dir("tls");
        let (file, _, listener, _) = run_retriever(
            &dir,
            vec![Err(XdmClientError::Tls("bad cert".into()))],
            None,
            false,
        );
        assert_eq!(file.status(), ChunkStatus::Failed);
        assert_eq!(file.error(), Some(DownloadError::TlsError));
        assert_eq!(listener.events.lock().unwrap().last().unwrap(), "done:0");
        let _ = fs::remove_dir_all(&dir);

        // 已在下载中但 stopFlag 置位：保持可续传（还原 Ready），不触发失败。
        let dir = temp_dir("stop");
        let (file, _, listener, _) =
            run_retriever(&dir, vec![fake_reply(200, b"abcdef")], None, true);
        assert_eq!(file.status(), ChunkStatus::Ready);
        assert_eq!(file.error(), None);
        let events = listener.events.lock().unwrap().clone();
        assert_eq!(events, vec!["done:0".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unexpected_eof_is_retried_from_bytes_written() {
        let dir = temp_dir("short");
        let first = Ok(FakeReply {
            status: 200,
            body: b"abcd".to_vec(),
            content_length: Some(8),
            headers: Vec::new(),
        });
        let second = fake_reply(206, b"efgh");
        let part = dir.join(".0.xdm-part");
        let file = Arc::new(BatchFile::new(0));
        let client = Arc::new(FakeClient::new(vec![first, second]));
        let listener = Arc::new(RecordingListener::default());
        let stop_flag = Arc::new(AtomicBool::new(false));
        // 让第一次重试的退避立即结束：把 stop_flag 留 false 会等约 1 秒，这里接受 1 秒等待。
        let retriever = BatchFileRetriever::new(
            file.clone(),
            "https://cdn.example.com/file.bin".into(),
            part.clone(),
            client.clone(),
            None,
            None,
            stop_flag.clone(),
            3,
            listener.clone(),
            Arc::new(DownloadClock::new()),
        );
        retriever.run();
        assert_eq!(file.status(), ChunkStatus::Finished);
        assert_eq!(fs::read(&part).unwrap(), b"abcdefgh");
        let requests = client.requests.lock().unwrap().clone();
        assert_eq!(requests[0], None);
        // 第一次写入 4 字节后文件在磁盘上；第二次按已记录下载量发 Range。
        assert_eq!(requests[1], Some((4, None)));
        let _ = fs::remove_dir_all(&dir);
    }
}
