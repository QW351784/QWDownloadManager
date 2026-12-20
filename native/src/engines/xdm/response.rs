//! 上游 `network/http/HttpResponse.kt` 的最小读取句柄。
//!
//! XDM 的 `HttpResponse` 同时携带状态、头和未读完的响应体；Rust 这里保持
//! 同样的组合，供 `HttpChunkRetriever` / `TailRacer` 共享。

use std::collections::HashMap;
use std::io::Read;

#[derive(Clone, Debug)]
pub struct HttpResponseMeta {
    pub status_code: i32,
    pub content_length: Option<i64>,
    pub final_url: Option<String>,
    pub content_disposition: Option<String>,
    pub content_type: Option<String>,
    pub last_modified_millis: Option<i64>,
    /// 响应 `Last-Modified` 原值，作为 `If-Range` 校验器。
    pub validator: Option<String>,
    pub headers: HashMap<String, String>,
}

impl HttpResponseMeta {
    pub fn is_partial(&self) -> bool {
        self.status_code == 206
    }

    pub fn is_success(&self) -> bool {
        (200..=299).contains(&self.status_code)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    pub fn is_redirected(&self) -> bool {
        self.final_url.as_deref().is_some_and(|url| !url.is_empty())
    }
}

/// 上游 `HttpResponse`：元信息 + 可取消的响应体。
pub struct HttpResponseReader {
    pub meta: HttpResponseMeta,
    pub source: Box<dyn Read + Send>,
}

impl HttpResponseReader {
    pub fn new(meta: HttpResponseMeta, source: Box<dyn Read + Send>) -> Self {
        Self { meta, source }
    }

    /// 上游 `inputStream.read(buf, offset, length)`。
    pub fn read_some(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.source.read(buffer)
    }
}
