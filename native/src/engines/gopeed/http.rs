//! Gopeed HTTP 协议层：配置、选项模型与 If-Range 校验。
//!
//! 对应上游 `internal/protocol/http/config.go`、`pkg/protocol/http/model.go`
//! 以及 `internal/protocol/http/helper.go` 的校验器部分。字段名、默认值、
//! 错误文案与上游保持一致，后续 Fetcher 直接复用这些类型。

use crate::engines::gopeed::base::Request;
use reqwest::header::{REFERER, HeaderMap, HeaderName, HeaderValue, HOST, USER_AGENT};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// 与上游 `DefaultUserAgent` 完全一致。
pub const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/116.0.0.0 Safari/537.36";

/// 上游 `config` 结构，JSON 字段名保持驼峰。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Config {
    #[serde(rename = "userAgent", default = "default_user_agent")]
    pub user_agent: String,
    #[serde(default)]
    pub connections: i32,
    #[serde(rename = "useServerCtime", default)]
    pub use_server_ctime: bool,
    /// 每个连接在整体下载没有健康连接时允许的重试次数；-1 表示无限。
    #[serde(rename = "maxRetries", default = "default_max_retries")]
    pub max_retries: i32,
}

fn default_user_agent() -> String {
    DEFAULT_USER_AGENT.to_string()
}

fn default_max_retries() -> i32 {
    5
}

impl Default for Config {
    fn default() -> Self {
        Self {
            user_agent: default_user_agent(),
            connections: 0,
            use_server_ctime: false,
            max_retries: default_max_retries(),
        }
    }
}

/// 上游 `ReqExtra`：请求方法、附加头和请求体。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ReqExtra {
    #[serde(default)]
    pub method: String,
    #[serde(default)]
    pub header: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub body: String,
}

/// 上游 `ChecksumOption`：仅 HTTP 下载支持的完成校验。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ChecksumOption {
    #[serde(default)]
    pub algorithm: String,
    #[serde(default)]
    pub expected: String,
}

impl ChecksumOption {
    /// 空算法或空哈希都视为未启用；两端空白按上游 `TrimSpace` 处理。
    pub fn is_empty(&self) -> bool {
        self.algorithm.trim().is_empty() && self.expected.trim().is_empty()
    }

    /// 返回规范算法名；无法识别返回 `None`。
    pub fn normalized_algorithm(&self) -> Option<&'static str> {
        match self.algorithm.trim().to_ascii_lowercase().as_str() {
            "md5" => Some("md5"),
            "sha1" | "sha-1" => Some("sha1"),
            "sha256" | "sha-256" => Some("sha256"),
            _ => None,
        }
    }

    /// 与上游 `Validate` 相同的错误语义与文案。
    pub fn validate(&self) -> Result<(), String> {
        if self.is_empty() {
            return Ok(());
        }
        let algo = self
            .normalized_algorithm()
            .ok_or_else(|| format!("unsupported checksum algorithm: {}", self.algorithm.trim()))?;
        let expected = self.expected.trim();
        if expected.is_empty() {
            return Err("checksum expected hash is required when algorithm is set".to_string());
        }
        let expected_len = match algo {
            "md5" => 32,
            "sha1" => 40,
            _ => 64,
        };
        if expected.len() != expected_len {
            return Err(format!(
                "invalid checksum hash length for {}: expected {} characters, got {}",
                algo,
                expected_len,
                expected.len()
            ));
        }
        if !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!(
                "invalid checksum hash for {}: expected valid hexadecimal string",
                algo
            ));
        }
        Ok(())
    }
}

/// 上游 `OptsExtra`：HTTP 任务的连接数与完成后处理选项。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct OptsExtra {
    #[serde(default)]
    pub connections: i32,
    #[serde(rename = "autoTorrent", default)]
    pub auto_torrent: Option<bool>,
    #[serde(rename = "deleteTorrentAfterDownload", default)]
    pub delete_torrent_after_download: Option<bool>,
    #[serde(rename = "autoExtract", default)]
    pub auto_extract: Option<bool>,
    #[serde(rename = "archivePassword", default)]
    pub archive_password: String,
    #[serde(rename = "deleteAfterExtract", default)]
    pub delete_after_extract: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checksum: Option<ChecksumOption>,
}

/// 单个连接的统计快照。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StatsConnection {
    #[serde(default)]
    pub downloaded: i64,
    #[serde(default)]
    pub total: i64,
    #[serde(default)]
    pub completed: bool,
    #[serde(default)]
    pub failed: bool,
    #[serde(rename = "retryTimes", default)]
    pub retry_times: i32,
}

/// 上游 `Stats`。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Stats {
    #[serde(default)]
    pub connections: Vec<StatsConnection>,
}

/// 上游 `RequestError`：只带 HTTP 状态码。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RequestError {
    pub code: u16,
}

impl RequestError {
    pub fn new(code: u16) -> Self {
        Self { code }
    }
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "http request fail, code:{}", self.code)
    }
}

impl std::error::Error for RequestError {}

/// 上游 `extractIfRangeValidator`：ETag 优先，弱/畸形 ETag 直接阻断日期回退。
pub fn extract_if_range_validator(header: &HeaderMap) -> String {
    let etag = header
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim();
    if !etag.is_empty() {
        if is_strong_etag(etag) {
            return etag.to_string();
        }
        return String::new();
    }

    let last_modified = header
        .get("last-modified")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim();
    let date = header
        .get("date")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim();
    if last_modified.is_empty() || date.is_empty() {
        return String::new();
    }
    let (Ok(modified_at), Ok(response_at)) = (
        httpdate::parse_http_date(last_modified),
        httpdate::parse_http_date(date),
    ) else {
        return String::new();
    };
    // Go 的 time.Sub 返回有符号时长；负数同样小于 1s，直接回退。
    let delta = response_at
        .duration_since(modified_at)
        .unwrap_or(Duration::ZERO);
    if response_at < modified_at || delta < Duration::from_secs(1) {
        return String::new();
    }
    last_modified.to_string()
}

/// 一次请求的构造结果；真正发请求时再交给 reqwest。
#[derive(Clone, Debug)]
pub struct RequestParts {
    pub method: String,
    pub url: String,
    pub headers: HeaderMap,
    pub body: Option<String>,
    /// 上游会把 `Host` 头单独写进 `http.Request.Host`，这里同样单独返回。
    pub host: Option<String>,
}

/// 上游 `buildRequestWithURL`：重定向 URL 优先，方法/头/体来自 `ReqExtra`，
/// 未显式提供 `User-Agent` 时补配置里的默认值。
pub fn build_request_parts(
    req: &Request,
    redirect_url: Option<&str>,
    user_agent: &str,
) -> Result<RequestParts, String> {
    build_request_parts_full(req, redirect_url, user_agent, false)
}

/// 上游 `buildRequestWithURL` 完整语义：使用缓存重定向 URL 且该重定向链抑制了
/// Referer 时，删除请求里的 `Referer` 头（`redirectNoReferer`）。
pub fn build_request_parts_full(
    req: &Request,
    redirect_url: Option<&str>,
    user_agent: &str,
    redirect_no_referer: bool,
) -> Result<RequestParts, String> {
    let url = redirect_url
        .filter(|url| !url.is_empty())
        .unwrap_or(&req.url)
        .to_string();
    let extra = req.extra.as_ref();
    let method = extra
        .map(|extra| {
            if extra.method.is_empty() {
                "GET".to_string()
            } else {
                extra.method.clone()
            }
        })
        .unwrap_or_else(|| "GET".to_string());

    let mut headers = HeaderMap::new();
    if let Some(extra) = extra {
        for (key, value) in &extra.header {
            let name = HeaderName::from_bytes(key.as_bytes())
                .map_err(|error| format!("invalid header name {key}: {error}"))?;
            let value = HeaderValue::from_str(value.trim())
                .map_err(|error| format!("invalid header value for {key}: {error}"))?;
            headers.insert(name, value);
        }
    }
    if redirect_no_referer {
        headers.remove(REFERER);
    }
    if !headers.contains_key(USER_AGENT) {
        let value = HeaderValue::from_str(user_agent.trim())
            .map_err(|error| format!("invalid user agent: {error}"))?;
        headers.insert(USER_AGENT, value);
    }
    let body = extra
        .map(|extra| extra.body.clone())
        .filter(|body| !body.is_empty());
    let host = headers
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .map(ToString::to_string);

    Ok(RequestParts {
        method,
        url,
        headers,
        body,
        host,
    })
}

/// 上游 `formatRangeHeader`：闭区间用 `bytes=start-end`，开放式用 `bytes=start-`。
pub fn format_range_header(start: i64, end: Option<i64>) -> String {
    match end {
        None => format!("bytes={start}-"),
        Some(end) => format!("bytes={start}-{end}"),
    }
}

/// 上游 `isStrongETag`：必须以 `"` 开头结尾，内部只允许可见 ASCII 与高位字节。
pub fn is_strong_etag(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'"' || bytes[bytes.len() - 1] != b'"' {
        return false;
    }
    for &b in &bytes[1..bytes.len() - 1] {
        if b == 0x21 || (0x23..=0x7e).contains(&b) || b >= 0x80 {
            continue;
        }
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_md5() -> String {
        "0123456789abcdef0123456789abcdef".to_string()
    }

    fn valid_sha1() -> String {
        "0123456789abcdef0123456789abcdef01234567".to_string()
    }

    fn valid_sha256() -> String {
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string()
    }

    #[test]
    fn checksum_validation_matches_upstream() {
        let cases: Vec<(&str, Option<ChecksumOption>, bool, &str)> = vec![
            ("nil option", None, false, ""),
            ("empty option", Some(ChecksumOption::default()), false, ""),
            (
                "whitespace option",
                Some(ChecksumOption {
                    algorithm: "   ".into(),
                    expected: "   ".into(),
                }),
                false,
                "",
            ),
            (
                "valid md5 uppercase hash",
                Some(ChecksumOption {
                    algorithm: "MD5".into(),
                    expected: valid_md5().to_uppercase(),
                }),
                false,
                "",
            ),
            (
                "valid sha-1 alias",
                Some(ChecksumOption {
                    algorithm: "SHA-1".into(),
                    expected: valid_sha1().to_uppercase(),
                }),
                false,
                "",
            ),
            (
                "valid sha-256 with whitespace",
                Some(ChecksumOption {
                    algorithm: "  sha-256  ".into(),
                    expected: format!("  {}  ", valid_sha256()),
                }),
                false,
                "",
            ),
            (
                "unknown algorithm",
                Some(ChecksumOption {
                    algorithm: "crc32".into(),
                    expected: "12345678".into(),
                }),
                true,
                "unsupported checksum algorithm",
            ),
            (
                "blank hash",
                Some(ChecksumOption {
                    algorithm: "sha256".into(),
                    expected: "   ".into(),
                }),
                true,
                "checksum expected hash is required",
            ),
            (
                "short sha256",
                Some(ChecksumOption {
                    algorithm: "sha256".into(),
                    expected: "abc".into(),
                }),
                true,
                "expected 64 characters, got 3",
            ),
            (
                "non hex sha256",
                Some(ChecksumOption {
                    algorithm: "sha256".into(),
                    expected: "g".repeat(64),
                }),
                true,
                "expected valid hexadecimal string",
            ),
            (
                "md5 with sha256 length",
                Some(ChecksumOption {
                    algorithm: "md5".into(),
                    expected: valid_sha256(),
                }),
                true,
                "expected 32 characters, got 64",
            ),
        ];
        for (name, option, want_err, substr) in cases {
            let result = option.map(|o| o.validate()).unwrap_or(Ok(()));
            assert_eq!(result.is_err(), want_err, "{name}");
            if want_err {
                let message = result.unwrap_err();
                assert!(message.contains(substr), "{name}: {message}");
            }
        }
    }

    #[test]
    fn if_range_prefers_strong_etag_and_blocks_weak_etag() {
        let mut headers = HeaderMap::new();
        headers.insert("etag", "\"v1\"".parse().unwrap());
        assert_eq!(extract_if_range_validator(&headers), "\"v1\"");

        let mut weak = HeaderMap::new();
        weak.insert("etag", "W/\"v1\"".parse().unwrap());
        weak.insert(
            "last-modified",
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
        );
        weak.insert("date", "Wed, 21 Oct 2015 07:28:02 GMT".parse().unwrap());
        assert_eq!(extract_if_range_validator(&weak), "");

        let mut malformed = HeaderMap::new();
        malformed.insert("etag", "\"bad value\"".parse().unwrap());
        assert_eq!(extract_if_range_validator(&malformed), "");
    }

    #[test]
    fn if_range_falls_back_to_last_modified_only_when_older_than_one_second() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "last-modified",
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
        );
        headers.insert("date", "Wed, 21 Oct 2015 07:28:02 GMT".parse().unwrap());
        assert_eq!(
            extract_if_range_validator(&headers),
            "Wed, 21 Oct 2015 07:28:00 GMT"
        );

        let mut same_second = HeaderMap::new();
        same_second.insert(
            "last-modified",
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
        );
        same_second.insert("date", "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap());
        assert_eq!(extract_if_range_validator(&same_second), "");

        let mut no_date = HeaderMap::new();
        no_date.insert(
            "last-modified",
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(extract_if_range_validator(&no_date), "");
    }

    #[test]
    fn range_header_matches_upstream() {
        assert_eq!(format_range_header(0, Some(99)), "bytes=0-99");
        assert_eq!(format_range_header(100, None), "bytes=100-");
    }

    #[test]
    fn request_builder_uses_redirect_extra_and_default_ua() {
        let mut req = Request::default();
        req.url = "https://origin.example/a.bin".into();
        req.extra = Some(ReqExtra {
            method: "POST".into(),
            header: [("X-Test".to_string(), "  v  ".to_string())].into(),
            body: "payload".into(),
        });
        let parts =
            build_request_parts(&req, Some("https://cdn.example/a.bin"), " UA/1.0 ").unwrap();
        assert_eq!(parts.method, "POST");
        assert_eq!(parts.url, "https://cdn.example/a.bin");
        assert_eq!(parts.headers.get("x-test").unwrap(), "v");
        assert_eq!(parts.headers.get("user-agent").unwrap(), "UA/1.0");
        assert_eq!(parts.body.as_deref(), Some("payload"));

        let plain = build_request_parts(&req, None, "UA/1.0").unwrap();
        assert_eq!(plain.url, "https://origin.example/a.bin");
    }

    #[test]
    fn request_builder_keeps_explicit_empty_ua_and_host() {
        let mut req = Request::default();
        req.url = "https://example.com/a".into();
        req.extra = Some(ReqExtra {
            header: [
                ("User-Agent".to_string(), String::new()),
                ("Host".to_string(), "vhost.example".to_string()),
            ]
            .into(),
            ..Default::default()
        });
        let parts = build_request_parts(&req, None, "default").unwrap();
        assert_eq!(parts.headers.get("user-agent").unwrap(), "");
        assert_eq!(parts.host.as_deref(), Some("vhost.example"));
    }

    #[test]
    fn strong_etag_matches_upstream_byte_rules() {
        assert!(is_strong_etag("\"v1\""));
        assert!(is_strong_etag("\"a!b#c~d\""));
        assert!(!is_strong_etag("W/\"v1\""));
        assert!(!is_strong_etag("\"bad value\""));
        assert!(is_strong_etag("\"\""));
        assert!(!is_strong_etag("\"a\tb\""));
    }
}
