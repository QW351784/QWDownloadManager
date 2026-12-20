//! 逐行移植自 XDM `util/ManifestUtils.kt` 与 `StreamingDownloaderTask.fetchWithRetry`：
//! 播放列表/密钥等单发请求（无 Range）的大小上限、流式读取与重试等待。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use super::models::HeaderMap;
use super::response::HttpResponseMeta;
use super::retriever::{XdmClientError, XdmHttpClient};
use super::retry::{
    classify, retry_after_ms, DownloadClock, DownloadError, PartRetry, RetryDecision, RetryTimings,
    Trouble,
};

/// 上游 `MAX_MANIFEST_BYTES`。
pub const MAX_MANIFEST_BYTES: usize = 32 * 1024 * 1024;

/// 上游 `ManifestUtils.downloadManifestAsFile` 的结果：调用方据此走重试/回调分支。
#[derive(Clone, Debug)]
pub enum ManifestFetchResult {
    Bytes(Vec<u8>),
    HttpError(HttpResponseMeta),
    Network(String),
    Tls(String),
    TooLarge(usize),
    Stopped,
}

/// 上游 `ManifestUtils.downloadManifestAsFile` + `downloadManifestBytes`：
/// 不带 Range 取播放列表/密钥正文，超过 `max_bytes`（含 Content-Length 预判与读入累计）
/// 报 `TooLarge`，停止时丢弃已读部分返回 `Stopped`。
pub fn download_manifest_bytes(
    client: &dyn XdmHttpClient,
    url: &str,
    headers: Option<&HeaderMap>,
    cookie: Option<&str>,
    stop_flag: &AtomicBool,
    max_bytes: usize,
) -> ManifestFetchResult {
    let response = match client.get_response_range(url, headers, cookie, None) {
        Ok(response) => response,
        Err(XdmClientError::Tls(message)) => return ManifestFetchResult::Tls(message),
        Err(XdmClientError::Network(message)) => return ManifestFetchResult::Network(message),
    };
    if stop_flag.load(Ordering::SeqCst) {
        return ManifestFetchResult::Stopped;
    }
    let meta = response.meta.clone();
    if meta.status_code != 200 && meta.status_code != 206 {
        return ManifestFetchResult::HttpError(meta);
    }
    if let Some(length) = meta.content_length {
        if length > max_bytes as i64 {
            return ManifestFetchResult::TooLarge(max_bytes);
        }
    }
    let mut reader = response.source;
    let mut buffer = [0u8; 8192];
    let mut bytes = Vec::new();
    loop {
        if stop_flag.load(Ordering::SeqCst) {
            return ManifestFetchResult::Stopped;
        }
        match reader.read(&mut buffer) {
            Ok(0) => return ManifestFetchResult::Bytes(bytes),
            Ok(count) => {
                if bytes.len().saturating_add(count) > max_bytes {
                    return ManifestFetchResult::TooLarge(max_bytes);
                }
                bytes.extend_from_slice(&buffer[..count]);
            }
            Err(error) => return ManifestFetchResult::Network(error.to_string()),
        }
    }
}

/// 上游 `StreamingDownloaderTask.tlsFailure` / `busyFailure`：跨 manifest 与密钥抓取共享。
#[derive(Debug, Default)]
pub struct FetchFailureFlags {
    pub tls_failure: AtomicBool,
    pub busy_failure: AtomicBool,
}

impl FetchFailureFlags {
    pub fn new() -> Self {
        Self::default()
    }
}

/// 上游 `fetchWithRetry` 的返回结果（`None` 时由 flags 区分 TLS/忙服务器）。
#[derive(Clone, Debug)]
pub enum FetchRetryOutcome {
    Success(Vec<u8>),
    Stopped,
    Failed,
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// 上游 `StreamingDownloaderTask.fetchWithRetry`：单发播放列表/密钥请求。
/// 持续停顿判定下，5xx/408/413/425/429 与网络错误按 `PartRetry` 等待重试；
/// TLS、超限与明确拒绝立即失败。忙服务器放弃时置 `busy_failure`。
#[allow(clippy::too_many_arguments)]
pub fn fetch_with_retry(
    client: &dyn XdmHttpClient,
    url: &str,
    headers: Option<&HeaderMap>,
    cookie: Option<&str>,
    stop_flag: &AtomicBool,
    max_bytes: usize,
    max_retries: u32,
    timings: RetryTimings,
    clock: Arc<DownloadClock>,
    flags: &FetchFailureFlags,
) -> FetchRetryOutcome {
    let mut retry = PartRetry::new(clock, max_retries, timings);
    while !stop_flag.load(Ordering::SeqCst) {
        let result = download_manifest_bytes(client, url, headers, cookie, stop_flag, max_bytes);
        let (trouble, retry_after) = match result {
            ManifestFetchResult::Bytes(bytes) => return FetchRetryOutcome::Success(bytes),
            ManifestFetchResult::Stopped => return FetchRetryOutcome::Stopped,
            ManifestFetchResult::HttpError(meta) => {
                let code = meta.status_code;
                let retry_after = retry_after_ms(meta.header("Retry-After"), now_millis());
                let authenticate = meta.header("WWW-Authenticate");
                let trouble = classify(code, authenticate, retry_after.is_some(), false);
                if !matches!(trouble, Some(Trouble::Server) | Some(Trouble::Network)) {
                    return FetchRetryOutcome::Failed;
                }
                (trouble, retry_after)
            }
            ManifestFetchResult::Tls(_) => {
                flags.tls_failure.store(true, Ordering::SeqCst);
                return FetchRetryOutcome::Failed;
            }
            ManifestFetchResult::TooLarge(_) => return FetchRetryOutcome::Failed,
            ManifestFetchResult::Network(_) => (Some(Trouble::Network), None),
        };
        let Some(trouble) = trouble else {
            return FetchRetryOutcome::Failed;
        };
        match retry.next(trouble, retry_after) {
            RetryDecision::GiveUp(error) => {
                if error == DownloadError::ServerBusy {
                    flags.busy_failure.store(true, Ordering::SeqCst);
                }
                return FetchRetryOutcome::Failed;
            }
            RetryDecision::Wait { ms } => {
                if !retry.sleep(ms, || stop_flag.load(Ordering::SeqCst)) {
                    return FetchRetryOutcome::Stopped;
                }
            }
        }
    }
    FetchRetryOutcome::Stopped
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::xdm::response::{HttpResponseMeta, HttpResponseReader};
    use std::collections::HashMap;
    use std::io::Cursor;
    use std::sync::Mutex;

    struct FakeClient {
        responses: Mutex<Vec<Result<(i32, Vec<u8>, HashMap<String, String>), XdmClientError>>>,
        requests: Mutex<Vec<Option<(i64, Option<i64>)>>>,
    }

    impl FakeClient {
        fn new(
            responses: Vec<Result<(i32, Vec<u8>, HashMap<String, String>), XdmClientError>>,
        ) -> Self {
            Self {
                responses: Mutex::new(responses),
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl XdmHttpClient for FakeClient {
        fn get_response(
            &self,
            _url: &str,
            _headers: Option<&HeaderMap>,
            _cookie: Option<&str>,
            start: i64,
            end: Option<i64>,
        ) -> Result<HttpResponseReader, XdmClientError> {
            self.requests.lock().unwrap().push(Some((start, end)));
            self.get_response_range(_url, _headers, _cookie, None)
        }

        fn get_response_range(
            &self,
            _url: &str,
            _headers: Option<&HeaderMap>,
            _cookie: Option<&str>,
            range: Option<(i64, Option<i64>)>,
        ) -> Result<HttpResponseReader, XdmClientError> {
            self.requests.lock().unwrap().push(range);
            let response = self.responses.lock().unwrap().remove(0);
            match response {
                Ok((status, body, headers)) => {
                    let content_length = headers
                        .get("content-length")
                        .and_then(|value| value.parse::<i64>().ok())
                        .or(Some(body.len() as i64));
                    let meta = HttpResponseMeta {
                        status_code: status,
                        content_length,
                        final_url: None,
                        content_disposition: None,
                        content_type: None,
                        last_modified_millis: None,
                        validator: None,
                        headers,
                    };
                    Ok(HttpResponseReader {
                        meta,
                        source: Box::new(Cursor::new(body)),
                    })
                }
                Err(error) => Err(error),
            }
        }
    }

    fn fast_timings() -> RetryTimings {
        RetryTimings {
            stall_ms: 15_000,
            budget_ms: 5_000,
            max_wait_ms: 5_000,
            first_backoff_ms: 1,
            max_backoff_ms: 2,
            step_ms: 1,
        }
    }

    #[test]
    fn fetches_without_range_and_returns_bytes() {
        let client = FakeClient::new(vec![Ok((200, b"#EXTM3U\n".to_vec(), HashMap::new()))]);
        let stop = AtomicBool::new(false);
        let result = download_manifest_bytes(&client, "https://x/a.m3u8", None, None, &stop, 100);
        match result {
            ManifestFetchResult::Bytes(bytes) => assert_eq!(bytes, b"#EXTM3U\n"),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(*client.requests.lock().unwrap(), vec![None]);
    }

    #[test]
    fn refuses_manifest_over_the_limit_by_header_or_body() {
        let stop = AtomicBool::new(false);
        let mut headers = HashMap::new();
        headers.insert("content-length".into(), "99999".into());
        let client = FakeClient::new(vec![Ok((200, vec![b'a'; 10], headers))]);
        assert!(matches!(
            download_manifest_bytes(&client, "https://x/a", None, None, &stop, 100),
            ManifestFetchResult::TooLarge(100)
        ));
        let client = FakeClient::new(vec![Ok((200, vec![b'a'; 101], HashMap::new()))]);
        assert!(matches!(
            download_manifest_bytes(&client, "https://x/a", None, None, &stop, 100),
            ManifestFetchResult::TooLarge(100)
        ));
    }

    #[test]
    fn non_200_returns_the_response_metadata_for_retry_policy() {
        let stop = AtomicBool::new(false);
        let mut headers = HashMap::new();
        headers.insert("retry-after".into(), "3".into());
        let client = FakeClient::new(vec![Ok((404, Vec::new(), headers))]);
        match download_manifest_bytes(&client, "https://x/a", None, None, &stop, 100) {
            ManifestFetchResult::HttpError(meta) => {
                assert_eq!(meta.status_code, 404);
                assert_eq!(meta.header("Retry-After"), Some("3"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn retries_busy_server_then_succeeds() {
        let mut busy_headers = HashMap::new();
        busy_headers.insert("retry-after".into(), "0".into());
        let client = FakeClient::new(vec![
            Ok((503, Vec::new(), busy_headers)),
            Ok((200, b"ok".to_vec(), HashMap::new())),
        ]);
        let stop = AtomicBool::new(false);
        let flags = FetchFailureFlags::new();
        let clock = Arc::new(DownloadClock::new());
        let outcome = fetch_with_retry(
            &client,
            "https://x/a",
            None,
            None,
            &stop,
            100,
            3,
            fast_timings(),
            clock,
            &flags,
        );
        match outcome {
            FetchRetryOutcome::Success(bytes) => assert_eq!(bytes, b"ok"),
            other => panic!("unexpected {other:?}"),
        }
        assert!(!flags.busy_failure.load(Ordering::SeqCst));
        assert_eq!(client.requests.lock().unwrap().len(), 2);
    }

    #[test]
    fn tls_and_too_large_fail_without_retry() {
        let client = FakeClient::new(vec![Err(XdmClientError::Tls("cert".into()))]);
        let stop = AtomicBool::new(false);
        let flags = FetchFailureFlags::new();
        let clock = Arc::new(DownloadClock::new());
        let outcome = fetch_with_retry(
            &client,
            "https://x/a",
            None,
            None,
            &stop,
            100,
            3,
            fast_timings(),
            clock,
            &flags,
        );
        assert!(matches!(outcome, FetchRetryOutcome::Failed));
        assert!(flags.tls_failure.load(Ordering::SeqCst));
        assert_eq!(client.requests.lock().unwrap().len(), 1);

        let client = FakeClient::new(vec![Ok((200, vec![0; 101], HashMap::new()))]);
        let flags = FetchFailureFlags::new();
        let outcome = fetch_with_retry(
            &client,
            "https://x/a",
            None,
            None,
            &stop,
            100,
            3,
            fast_timings(),
            Arc::new(DownloadClock::new()),
            &flags,
        );
        assert!(matches!(outcome, FetchRetryOutcome::Failed));
        assert_eq!(client.requests.lock().unwrap().len(), 1);
    }
}
