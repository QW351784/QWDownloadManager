//! 逐行移植自 Motrix `src/core/tracker/tracker-syncer.ts`（v2.7.3）
//! 与 `tracker-http-client.ts` 的 HTTP 抓取语义。
//!
//! 上游：<https://github.com/agalwood/Motrix>，MIT License，
//! Copyright (c) 2018-present Dr_rOot。保留上游版权与模块对应关系。

use crate::engines::motrix::tracker_selector::{
    normalize_tracker_url, ProxyConfig, SourceFetchStatus, SyncResult, TrackerSource,
    TrackerSourceSnapshot, TRACKER_MAX_SOURCE_BYTES, TRACKER_MAX_SOURCE_URLS,
};
use futures_util::stream::{self, StreamExt};
use reqwest::Client;
use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, Instant, SystemTime};

#[derive(Clone, Debug)]
pub struct TrackerSourceError {
    pub code: String,
    pub retry_after_ms: Option<f64>,
}

impl TrackerSourceError {
    fn new(code: &str) -> Self {
        Self {
            code: code.to_string(),
            retry_after_ms: None,
        }
    }

}

/// 对应上游 `parseTrackerSource`：去 BOM、跳过 `#` 行、拒绝 `<`/`>`，
/// 逐行规范化去重，空文件允许，只有非法行则报 invalid，超上限报 limit。
pub fn parse_tracker_source(text: &str) -> Result<Vec<String>, TrackerSourceError> {
    let stripped = text.strip_prefix('\u{feff}').unwrap_or(text);
    let lines: Vec<&str> = stripped
        .lines()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    if lines.iter().any(|line| line.contains('<') || line.contains('>')) {
        return Err(TrackerSourceError::new("invalid"));
    }
    let mut seen = HashSet::new();
    let mut urls = Vec::new();
    for line in &lines {
        if let Some(url) = normalize_tracker_url(line) {
            if seen.insert(url.clone()) {
                urls.push(url);
            }
        }
    }
    if !lines.is_empty() && urls.is_empty() {
        return Err(TrackerSourceError::new("invalid"));
    }
    if urls.len() > TRACKER_MAX_SOURCE_URLS {
        return Err(TrackerSourceError::new("limit"));
    }
    Ok(urls)
}

/// 对应上游 `createTrackerHttpClient(proxy)` 的客户端构造。
pub fn build_tracker_http_client(proxy: Option<&ProxyConfig>) -> Result<Client, String> {
    let mut builder = Client::builder().timeout(Duration::from_secs(30));
    if let Some(proxy) = proxy {
        let mut configured =
            reqwest::Proxy::all(&proxy.server).map_err(|error| error.to_string())?;
        if let Some(username) = &proxy.username {
            let password = proxy.password.clone().unwrap_or_default();
            configured = configured.basic_auth(username, &password);
        }
        builder = builder.proxy(configured);
    }
    builder.build().map_err(|error| error.to_string())
}

fn parse_retry_after(value: &str) -> Option<f64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let delay_ms = if trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        trimmed.parse::<f64>().ok().map(|seconds| seconds * 1000.0)
    } else {
        httpdate::parse_http_date(trimmed)
            .ok()
            .and_then(|date| date.duration_since(SystemTime::now()).ok())
            .map(|duration| duration.as_millis() as f64)
    }?;
    if !delay_ms.is_finite() {
        return None;
    }
    Some(delay_ms.clamp(0.0, 12.0 * 3_600_000.0))
}

/// 读取响应体并限制在 2 MiB 内；对应上游 `readLimited`。
async fn read_limited(mut response: reqwest::Response) -> Result<String, TrackerSourceError> {
    if let Some(length) = response
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
    {
        if length > TRACKER_MAX_SOURCE_BYTES as u64 {
            return Err(TrackerSourceError::new("limit"));
        }
    }
    let mut bytes: Vec<u8> = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if bytes.len() + chunk.len() > TRACKER_MAX_SOURCE_BYTES {
                    return Err(TrackerSourceError::new("limit"));
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(_) => return Err(TrackerSourceError::new("network")),
        }
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn header_string(response: &reqwest::Response, name: reqwest::header::HeaderName) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

pub struct TrackerSyncer;

impl TrackerSyncer {
    /// 对应上游 `TrackerSyncer.fetch`：最多 4 并发，ETag/Last-Modified 条件请求，
    /// 304 缺缓存报 missing-cache，2 MiB/5000 URL 上限，Retry-After 限流。
    pub async fn fetch(
        sources: &[TrackerSource],
        proxy: Option<&ProxyConfig>,
        cache: &BTreeMap<String, TrackerSourceSnapshot>,
    ) -> SyncResult {
        let enabled: Vec<TrackerSource> = sources
            .iter()
            .filter(|source| source.enabled)
            .cloned()
            .collect();
        if enabled.is_empty() {
            return SyncResult::default();
        }
        let client = match build_tracker_http_client(proxy) {
            Ok(client) => client,
            Err(_) => {
                let mut statuses = BTreeMap::new();
                for source in &enabled {
                    statuses.insert(
                        source.id.clone(),
                        SourceFetchStatus {
                            ok: false,
                            count: 0,
                            elapsed_ms: 0.0,
                            error: Some("network".into()),
                            failure: Some("network".into()),
                            ..Default::default()
                        },
                    );
                }
                return SyncResult {
                    trackers: Vec::new(),
                    source_status: statuses,
                };
            }
        };
        let fetched: Vec<(String, SourceFetchStatus)> = stream::iter(enabled.into_iter())
            .map(|source| {
                let client = client.clone();
                let cache = cache.clone();
                async move {
                    let start = Instant::now();
                    let old = cache
                        .get(&source.id)
                        .filter(|snapshot| snapshot.url == source.url)
                        .cloned();
                    let status = fetch_one(&client, &source, old).await;
                    let mut status = status;
                    status.elapsed_ms = start.elapsed().as_millis() as f64;
                    (source.id, status)
                }
            })
            .buffer_unordered(4)
            .collect()
            .await;
        let mut source_status = BTreeMap::new();
        for (id, status) in fetched {
            source_status.insert(id, status);
        }
        let mut seen = HashSet::new();
        let mut trackers = Vec::new();
        for status in source_status.values() {
            for url in status.urls.iter().flatten() {
                if seen.insert(url.clone()) {
                    trackers.push(url.clone());
                }
            }
        }
        SyncResult {
            trackers,
            source_status,
        }
    }
}

async fn fetch_one(
    client: &Client,
    source: &TrackerSource,
    old: Option<TrackerSourceSnapshot>,
) -> SourceFetchStatus {
    let mut request = client.get(source.url.as_str());
    if let Some(old) = &old {
        if let Some(etag) = &old.etag {
            request = request.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        if let Some(last_modified) = &old.last_modified {
            request = request.header(reqwest::header::IF_MODIFIED_SINCE, last_modified);
        }
    }
    let response = match request.send().await {
        Ok(response) => response,
        Err(_) => return failure_status("network", None),
    };
    let status_code = response.status().as_u16();
    if status_code == 304 && old.as_ref().and_then(|snapshot| snapshot.last_success_at).is_none() {
        return failure_status("missing-cache", None);
    }
    if status_code != 304 && !(200..300).contains(&status_code) {
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_retry_after);
        drop(response);
        return failure_status("http", retry_after);
    }
    let etag = header_string(&response, reqwest::header::ETAG)
        .or_else(|| if status_code == 304 { old.as_ref().and_then(|s| s.etag.clone()) } else { None });
    let last_modified = header_string(&response, reqwest::header::LAST_MODIFIED).or_else(|| {
        if status_code == 304 {
            old.as_ref().and_then(|s| s.last_modified.clone())
        } else {
            None
        }
    });
    let urls = if status_code == 304 {
        old.as_ref().map(|snapshot| snapshot.urls.clone()).unwrap_or_default()
    } else {
        match read_limited(response).await {
            Ok(text) => match parse_tracker_source(&text) {
                Ok(urls) => urls,
                Err(error) => return failure_status(&error.code, error.retry_after_ms),
            },
            Err(error) => return failure_status(&error.code, error.retry_after_ms),
        }
    };
    SourceFetchStatus {
        ok: true,
        count: urls.len() as u32,
        elapsed_ms: 0.0,
        error: None,
        urls: Some(urls),
        not_modified: Some(status_code == 304),
        etag,
        last_modified,
        retry_after_ms: None,
        failure: None,
    }
}

fn failure_status(failure: &str, retry_after_ms: Option<f64>) -> SourceFetchStatus {
    SourceFetchStatus {
        ok: false,
        count: 0,
        elapsed_ms: 0.0,
        error: Some(failure.to_string()),
        urls: None,
        not_modified: None,
        etag: None,
        last_modified: None,
        retry_after_ms,
        failure: Some(failure.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    fn source(id: &str, url: &str) -> TrackerSource {
        TrackerSource {
            id: id.into(),
            label: id.into(),
            url: url.into(),
            builtin: false,
            enabled: true,
            cdn: false,
        }
    }

    #[test]
    fn parse_tracker_source_handles_bom_comments_and_dedup() {
        let text = "\u{feff}# comment\r\nudp://tracker.example:6969/announce\r\n https://A.example/announce#frag \nudp://tracker.example:6969/announce\n";
        let urls = parse_tracker_source(text).unwrap();
        assert_eq!(
            urls,
            vec![
                "udp://tracker.example:6969/announce".to_string(),
                "https://a.example/announce".to_string()
            ]
        );
    }

    #[test]
    fn parse_tracker_source_rejects_bad_lines_and_limits() {
        assert_eq!(parse_tracker_source("<html>").unwrap_err().code, "invalid");
        assert_eq!(parse_tracker_source("ftp://example.com/x").unwrap_err().code, "invalid");
        assert!(parse_tracker_source("").unwrap().is_empty());
        assert!(parse_tracker_source("# only comment\n").unwrap().is_empty());
        let many = (0..=TRACKER_MAX_SOURCE_URLS)
            .map(|i| format!("udp://t{i}.example:6969/announce"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(parse_tracker_source(&many).unwrap_err().code, "limit");
    }

    #[test]
    fn retry_after_parses_seconds_and_clamps() {
        assert_eq!(parse_retry_after("120"), Some(120_000.0));
        assert_eq!(parse_retry_after("999999"), Some(12.0 * 3_600_000.0));
        assert_eq!(parse_retry_after("0"), Some(0.0));
        assert_eq!(parse_retry_after("nonsense"), None);
        let future = SystemTime::now() + Duration::from_secs(60);
        let header = httpdate::fmt_http_date(future);
        let parsed = parse_retry_after(&header).unwrap();
        assert!(parsed > 0.0 && parsed <= 120_000.0);
    }

    #[tokio::test]
    async fn fetch_supports_conditional_304_and_failures() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = requests.clone();
        let handle = std::thread::spawn(move || {
            for index in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = [0u8; 4096];
                let size = stream.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..size]).to_string();
                seen.lock().unwrap().push(request);
                let response = if index == 0 {
                    let body = "udp://a.example:6969/announce\nudp://b.example:6969/announce\n";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                } else {
                    "HTTP/1.1 304 Not Modified\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n".to_string()
                };
                let _ = stream.write_all(response.as_bytes());
            }
        });
        let url = format!("http://{address}/trackers.txt");
        let src = source("s", &url);
        let first = TrackerSyncer::fetch(&[src.clone()], None, &BTreeMap::new()).await;
        let status = &first.source_status["s"];
        assert!(status.ok);
        assert_eq!(status.count, 2);
        assert_eq!(status.etag.as_deref(), Some("\"v1\""));
        assert_eq!(first.trackers.len(), 2);
        let snapshot = TrackerSourceSnapshot {
            id: "s".into(),
            url: url.clone(),
            kind: "tracker".into(),
            urls: first.trackers.clone(),
            last_success_at: Some(1000.0),
            etag: Some("\"v1\"".into()),
            ..Default::default()
        };
        let cache = BTreeMap::from([("s".to_string(), snapshot)]);
        let second = TrackerSyncer::fetch(&[src], None, &cache).await;
        let status = &second.source_status["s"];
        assert!(status.ok);
        assert_eq!(status.not_modified, Some(true));
        assert_eq!(status.count, 2);
        handle.join().unwrap();
        let requests = requests.lock().unwrap();
        assert!(requests[1].contains("if-none-match: \"v1\""));
    }

    #[tokio::test]
    async fn fetch_reports_http_and_missing_cache() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for index in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = [0u8; 2048];
                let _ = stream.read(&mut buffer);
                let response = if index == 0 {
                    "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 30\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n"
                };
                let _ = stream.write_all(response.as_bytes());
            }
        });
        let url = format!("http://{address}/trackers.txt");
        let src = source("s", &url);
        let result = TrackerSyncer::fetch(&[src.clone()], None, &BTreeMap::new()).await;
        let status = &result.source_status["s"];
        assert!(!status.ok);
        assert_eq!(status.failure.as_deref(), Some("http"));
        assert_eq!(status.retry_after_ms, Some(30_000.0));
        let result = TrackerSyncer::fetch(&[src], None, &BTreeMap::new()).await;
        assert_eq!(result.source_status["s"].failure.as_deref(), Some("missing-cache"));
        handle.join().unwrap();
    }

}
