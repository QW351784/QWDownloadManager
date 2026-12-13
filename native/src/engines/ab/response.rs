//! 上游 `connection/response/HttpResponseInfo.kt` 与
//! `connection/response/headers/RangeHeaderExtractor.kt` 的逐行移植。

use std::collections::HashMap;

/// 上游 `ContentRangeValue(range: LongRange?, fullSize: Long?)`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentRangeValue {
    pub range: Option<(i64, i64)>,
    pub full_size: Option<i64>,
}

/// 上游 `HttpResponseInfo`：状态码、请求/响应头与派生判定。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HttpResponseInfo {
    pub status_code: i32,
    pub message: String,
    pub request_url: String,
    pub request_headers: HashMap<String, String>,
    /// 键统一转小写，等价 OkHttp 的 `Headers` 查找行为。
    pub response_headers: HashMap<String, String>,
}

impl HttpResponseInfo {
    pub fn new(
        status_code: i32,
        message: impl Into<String>,
        request_url: impl Into<String>,
        request_headers: HashMap<String, String>,
        response_headers: HashMap<String, String>,
    ) -> Self {
        Self {
            status_code,
            message: message.into(),
            request_url: request_url.into(),
            request_headers,
            response_headers: response_headers
                .into_iter()
                .map(|(key, value)| (key.to_ascii_lowercase(), value))
                .collect(),
        }
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.response_headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    pub fn is_successful(&self) -> bool {
        (200..=299).contains(&self.status_code)
    }

    pub fn content_length(&self) -> Option<i64> {
        self.header("content-length")
            .and_then(|value| value.parse::<i64>().ok())
            .filter(|value| *value >= 0)
    }

    pub fn content_range(&self) -> Option<ContentRangeValue> {
        get_content_range(self)
    }

    /// 整个文件长度，即使当前响应只是部分内容。
    pub fn total_length(&self) -> Option<i64> {
        let response_length = self.content_length()?;
        if self.is_partial() {
            self.content_range()
                .and_then(|value| value.full_size)
                .or(Some(response_length))
        } else {
            Some(response_length)
        }
    }

    pub fn requires_auth(&self) -> bool {
        self.status_code == 401
    }

    pub fn require_basic_auth(&self) -> bool {
        self.requires_auth()
            && self
                .header("www-authenticate")
                .map(|value| value.to_ascii_lowercase().contains("basic"))
                .unwrap_or(false)
    }

    pub fn is_partial(&self) -> bool {
        self.status_code == 206
    }

    /// 只有 206、有 Content-Length 且 Content-Range 给出总长时才算支持续传。
    pub fn resume_support(&self) -> bool {
        self.is_partial()
            && self.content_length().is_some()
            && self
                .content_range()
                .and_then(|value| value.full_size)
                .is_some()
    }

    pub fn is_web_page(&self) -> bool {
        self.header("content-type")
            .map(|value| value.to_ascii_lowercase().contains("text/html"))
            .unwrap_or(false)
    }

    pub fn last_modified(&self) -> Option<&str> {
        self.header("last-modified")
    }

    pub fn etag(&self) -> Option<&str> {
        self.header("etag")
    }
}

/// 上游 `HttpResponseInfo.getContentRange()`。
///
/// 保留上游的宽松与宽松中的严格：
/// - 只去掉一次大小写敏感的 `"bytes "` 前缀，服务器漏掉也能解析；
/// - `*` 的范围或总长解析为 `None`；
/// - 范围必须是 `start-end`，任一段不是整数就整体判为无效；
/// - 总长不是整数时整体判为无效。
pub fn get_content_range(info: &HttpResponseInfo) -> Option<ContentRangeValue> {
    let value = info.header("content-range")?;
    let actual = value.strip_prefix("bytes ").unwrap_or(value);
    if actual.trim().is_empty() {
        return None;
    }

    let mut pieces = actual.split('/');
    let range_string = pieces.next()?;
    let size_string = pieces.next()?;

    let range = if range_string == "*" {
        None
    } else {
        let mut bounds = range_string.split('-');
        let start = bounds.next()?.parse::<i64>().ok()?;
        let end = bounds.next()?.parse::<i64>().ok()?;
        Some((start, end))
    };

    let full_size = if size_string == "*" {
        None
    } else {
        Some(size_string.parse::<i64>().ok()?)
    };

    Some(ContentRangeValue { range, full_size })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(status: i32, headers: &[(&str, &str)]) -> HttpResponseInfo {
        HttpResponseInfo::new(
            status,
            "",
            "https://example.com/file.bin",
            HashMap::new(),
            headers
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
        )
    }

    #[test]
    fn parses_content_range_with_and_without_bytes_prefix() {
        let with_prefix = info(206, &[("Content-Range", "bytes 0-99/1000")]);
        assert_eq!(
            with_prefix.content_range(),
            Some(ContentRangeValue {
                range: Some((0, 99)),
                full_size: Some(1000)
            })
        );

        let without_prefix = info(206, &[("Content-Range", "0-99/1000")]);
        assert_eq!(
            without_prefix.content_range(),
            Some(ContentRangeValue {
                range: Some((0, 99)),
                full_size: Some(1000)
            })
        );
    }

    #[test]
    fn content_range_star_means_unknown() {
        let value = info(206, &[("Content-Range", "bytes */1000")]);
        assert_eq!(
            value.content_range(),
            Some(ContentRangeValue {
                range: None,
                full_size: Some(1000)
            })
        );
        let unknown_size = info(206, &[("Content-Range", "bytes 0-99/*")]);
        assert_eq!(
            unknown_size.content_range(),
            Some(ContentRangeValue {
                range: Some((0, 99)),
                full_size: None
            })
        );
    }

    #[test]
    fn malformed_content_range_is_none() {
        for raw in ["", "bytes ", "bytes 0-99", "bytes a-b/100", "bytes 0-99/x"] {
            let value = info(206, &[("Content-Range", raw)]);
            assert!(value.content_range().is_none(), "raw={raw}");
        }
    }

    #[test]
    fn total_length_uses_content_range_for_partial() {
        let partial = info(
            206,
            &[
                ("Content-Length", "100"),
                ("Content-Range", "bytes 900-999/1000"),
            ],
        );
        assert_eq!(partial.total_length(), Some(1000));

        let full = info(200, &[("Content-Length", "1000")]);
        assert_eq!(full.total_length(), Some(1000));

        let no_length = info(200, &[]);
        assert_eq!(no_length.total_length(), None);
    }

    #[test]
    fn resume_support_needs_partial_length_and_total() {
        assert!(info(
            206,
            &[
                ("Content-Length", "100"),
                ("Content-Range", "bytes 0-99/1000")
            ]
        )
        .resume_support());
        assert!(!info(200, &[("Content-Length", "1000")]).resume_support());
        assert!(!info(
            206,
            &[("Content-Length", "100"), ("Content-Range", "bytes 0-99/*")]
        )
        .resume_support());
        assert!(!info(206, &[("Content-Range", "bytes 0-99/1000")]).resume_support());
    }

    #[test]
    fn auth_web_page_and_validators() {
        let auth = info(401, &[("WWW-Authenticate", "Basic realm=x")]);
        assert!(auth.requires_auth());
        assert!(auth.require_basic_auth());

        let page = info(200, &[("Content-Type", "text/html; charset=utf-8")]);
        assert!(page.is_web_page());

        let validators = info(
            200,
            &[
                ("Last-Modified", "Wed, 21 Oct 2015 07:28:00 GMT"),
                ("ETag", "\"v1\""),
            ],
        );
        assert_eq!(
            validators.last_modified(),
            Some("Wed, 21 Oct 2015 07:28:00 GMT")
        );
        assert_eq!(validators.etag(), Some("\"v1\""));
    }
}
