//! 上游 `connection/HttpDownloaderClient.kt` + `OkHttp` 实现的 Rust 版本。
//!
//! 只负责建立一次 Range 请求并把响应包装成 `Connection`；重试、限速、分片
//! 校验仍在 `HttpPartDownloader`。请求头顺序与上游一致：显式 headers 优先，
//! 再补 `Range` / `Referer` / Basic Auth / User-Agent。

use std::collections::HashMap;
use std::time::Duration;

use super::connection::{AbError, Connection, HttpCredentials, HttpDownloaderClient};
use super::response::HttpResponseInfo;

#[derive(Clone, Debug)]
pub struct ReqwestAbClient {
    client: reqwest::blocking::Client,
}

impl Default for ReqwestAbClient {
    fn default() -> Self {
        Self::new()
    }
}

impl ReqwestAbClient {
    pub fn new() -> Self {
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(300))
            .build()
            .unwrap_or_else(|_| reqwest::blocking::Client::new());
        Self { client }
    }
}

impl ReqwestAbClient {
    fn head_info(
        &self,
        credentials: &dyn HttpCredentials,
        range: Option<(i64, Option<i64>)>,
    ) -> Result<HttpResponseInfo, AbError> {
        let mut request = self.client.head(credentials.link());
        if let Some(headers) = credentials.headers() {
            for (key, value) in headers {
                request = request.header(key, value);
            }
        }
        if let Some((from, to)) = range {
            let value = match to {
                Some(to) => format!("bytes={from}-{to}"),
                None => format!("bytes={from}-"),
            };
            request = request.header(reqwest::header::RANGE, value);
        }
        if let Some(page) = credentials.download_page() {
            request = request.header(reqwest::header::REFERER, page);
        }
        if let Some(username) = credentials.username() {
            request = request.basic_auth(username, credentials.password());
        }
        if let Some(user_agent) = credentials.user_agent() {
            request = request.header(reqwest::header::USER_AGENT, user_agent);
        }
        let response = request
            .send()
            .map_err(|error| AbError::Network(format!("head failed: {error}")))?;
        Ok(HttpResponseInfo::new(
            response.status().as_u16() as i32,
            response.status().canonical_reason().unwrap_or(""),
            credentials.link(),
            HashMap::new(),
            response
                .headers()
                .iter()
                .filter_map(|(key, value)| {
                    value
                        .to_str()
                        .ok()
                        .map(|value| (key.as_str().to_string(), value.to_string()))
                })
                .collect(),
        ))
    }
}

impl HttpDownloaderClient for ReqwestAbClient {
    fn probe(&self, credentials: &dyn HttpCredentials) -> Result<HttpResponseInfo, AbError> {
        const RANGE_LENGTH: i64 = 256;
        if let Ok(response) = self.head_info(credentials, Some((0, Some(RANGE_LENGTH - 1)))) {
            if response.is_successful() && response.total_length() != Some(RANGE_LENGTH) {
                return Ok(response);
            }
        }
        self.head_info(credentials, None)
    }

    fn connect(
        &self,
        credentials: &dyn HttpCredentials,
        from: i64,
        to: Option<i64>,
    ) -> Result<Connection, AbError> {
        let mut request = self.client.get(credentials.link());
        if let Some(headers) = credentials.headers() {
            for (key, value) in headers {
                request = request.header(key, value);
            }
        }
        let range = match to {
            Some(to) => format!("bytes={from}-{to}"),
            None => format!("bytes={from}-"),
        };
        request = request.header(reqwest::header::RANGE, range);
        if let Some(page) = credentials.download_page() {
            request = request.header(reqwest::header::REFERER, page);
        }
        if let Some(username) = credentials.username() {
            request = request.basic_auth(username, credentials.password());
        }
        if let Some(user_agent) = credentials.user_agent() {
            request = request.header(reqwest::header::USER_AGENT, user_agent);
        }

        let response = request
            .send()
            .map_err(|error| AbError::Network(format!("connect failed: {error}")))?;
        let status = response.status().as_u16() as i32;
        let message = response
            .status()
            .canonical_reason()
            .unwrap_or("")
            .to_string();
        let response_headers: HashMap<String, String> = response
            .headers()
            .iter()
            .filter_map(|(key, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (key.as_str().to_string(), value.to_string()))
            })
            .collect();
        let mut info = HttpResponseInfo::new(
            status,
            message,
            credentials.link(),
            HashMap::new(),
            response_headers,
        );
        let mut content_length = response
            .content_length()
            .map(|value| value as i64)
            .unwrap_or(-1);
        if content_length < 0 {
            // 部分服务器用 chunked 响应但给出 Content-Range；按区间长度补出
            // 本分片的 Content-Length，等价于 OkHttp 已解码的 body 长度。
            if let Some((start, end)) = info.content_range().and_then(|value| value.range) {
                content_length = end - start + 1;
                info.response_headers
                    .insert("content-length".into(), content_length.to_string());
            }
        }
        let source: Box<dyn std::io::Read + Send> = Box::new(response);
        Ok(Connection {
            source,
            content_length,
            response_info: info,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::thread;
    use tiny_http::{Header, Response, Server};

    struct Credentials(String);
    impl HttpCredentials for Credentials {
        fn link(&self) -> &str {
            &self.0
        }
        fn headers(&self) -> Option<&HashMap<String, String>> {
            None
        }
        fn username(&self) -> Option<&str> {
            None
        }
        fn password(&self) -> Option<&str> {
            None
        }
        fn download_page(&self) -> Option<&str> {
            None
        }
        fn user_agent(&self) -> Option<&str> {
            Some("qw-test")
        }
    }

    #[test]
    fn sends_range_and_returns_partial_body() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let address = server.server_addr().to_ip().unwrap();
        let handle = thread::spawn(move || {
            let request = server.recv().unwrap();
            let range = request
                .headers()
                .iter()
                .find(|header| header.field.equiv("Range"))
                .map(|header| header.value.as_str().to_string())
                .unwrap_or_default();
            let body: Vec<u8> = (0u8..16).collect();
            let response = if range == "bytes=4-7" {
                Response::from_data(body[4..8].to_vec())
                    .with_status_code(206)
                    .with_header(Header::from_bytes("Content-Range", "bytes 4-7/16").unwrap())
            } else {
                Response::from_data(body).with_status_code(200)
            };
            request.respond(response).unwrap();
        });

        let client = ReqwestAbClient::new();
        let credentials = Credentials(format!("http://{address}/file"));
        let mut connection = client.connect(&credentials, 4, Some(7)).unwrap();
        assert_eq!(connection.response_info.status_code, 206);
        assert_eq!(connection.content_length, 4);
        let mut body = Vec::new();
        connection.source.read_to_end(&mut body).unwrap();
        assert_eq!(body, vec![4, 5, 6, 7]);
        connection.close();
        handle.join().unwrap();
        let _ = address;
    }

    #[test]
    fn probe_falls_back_to_full_head() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let address = server.server_addr().to_ip().unwrap();
        let handle = thread::spawn(move || {
            let request = server.recv().unwrap();
            let response = Response::from_string("")
                .with_status_code(200)
                .with_header(Header::from_bytes("Content-Length", "16").unwrap());
            request.respond(response).unwrap();
        });
        let client = ReqwestAbClient::new();
        let credentials = Credentials(format!("http://{address}/file"));
        let info = client.probe(&credentials).unwrap();
        assert_eq!(info.status_code, 200);
        assert_eq!(info.total_length(), Some(16));
        handle.join().unwrap();
    }
}
