//! 上游 `network/http/impl/HttpClientImpl.kt` 的 Range GET 客户端。
//!
//! 只负责一次请求和响应包装；重试、分片状态由 `HttpChunkRetriever` 负责。

use std::collections::HashMap;
use std::io::Read;
use std::time::{Duration, UNIX_EPOCH};

use super::models::HeaderMap;
use super::response::{HttpResponseMeta, HttpResponseReader};
use super::retriever::{XdmClientError, XdmHttpClient};

#[derive(Clone, Debug)]
pub struct ReqwestXdmClient {
    client: reqwest::blocking::Client,
    user_agent: String,
}

impl Default for ReqwestXdmClient {
    fn default() -> Self {
        Self::new("XDM/9.0.12")
    }
}

impl ReqwestXdmClient {
    pub fn new(user_agent: impl Into<String>) -> Self {
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(300))
            .build()
            .unwrap_or_else(|_| reqwest::blocking::Client::new());
        Self {
            client,
            user_agent: user_agent.into(),
        }
    }
}

impl ReqwestXdmClient {
    fn send_request(
        &self,
        url: &str,
        headers: Option<&HeaderMap>,
        cookie: Option<&str>,
        range_header: Option<String>,
    ) -> Result<HttpResponseReader, XdmClientError> {
        let mut request = self
            .client
            .get(url)
            .header(reqwest::header::USER_AGENT, &self.user_agent);
        if let Some(headers) = headers {
            for (key, value) in headers {
                if key.eq_ignore_ascii_case("range") {
                    continue;
                }
                request = request.header(key, value);
            }
        }
        if let Some(cookie) = cookie {
            request = request.header(reqwest::header::COOKIE, cookie);
        }
        if let Some(range_header) = range_header {
            request = request.header(reqwest::header::RANGE, range_header);
        }
        let response = request.send().map_err(|error| {
            let message = error.to_string();
            if message.to_ascii_lowercase().contains("certificate")
                || message.to_ascii_lowercase().contains("tls")
            {
                XdmClientError::Tls(message)
            } else {
                XdmClientError::Network(message)
            }
        })?;

        let status_code = response.status().as_u16() as i32;
        let final_url = response.url().to_string();
        let final_url = if final_url != url {
            Some(final_url)
        } else {
            None
        };
        let mut response_headers: HashMap<String, String> = response
            .headers()
            .iter()
            .filter_map(|(key, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (key.as_str().to_ascii_lowercase(), value.to_string()))
            })
            .collect();
        let mut content_length = response.content_length().map(|value| value as i64);
        if content_length.is_none() {
            if let Some((start, end)) = response_headers
                .get("content-range")
                .and_then(|value| parse_content_range(value))
            {
                content_length = Some(end - start + 1);
                response_headers
                    .insert("content-length".into(), content_length.unwrap().to_string());
            }
        }
        let content_disposition = response_headers.get("content-disposition").cloned();
        let content_type = response_headers.get("content-type").cloned();
        let validator = response_headers.get("last-modified").cloned();
        let last_modified_millis = validator.as_deref().and_then(|value| {
            httpdate::parse_http_date(value)
                .ok()
                .and_then(|date| date.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        });
        let source: Box<dyn Read + Send> = Box::new(response);
        Ok(HttpResponseReader::new(
            HttpResponseMeta {
                status_code,
                content_length,
                final_url,
                content_disposition,
                content_type,
                last_modified_millis,
                validator,
                headers: response_headers,
            },
            source,
        ))
    }
}

impl XdmHttpClient for ReqwestXdmClient {
    fn get_response(
        &self,
        url: &str,
        headers: Option<&HeaderMap>,
        cookie: Option<&str>,
        start: i64,
        end: Option<i64>,
    ) -> Result<HttpResponseReader, XdmClientError> {
        let range = match end {
            Some(end) => format!("bytes={start}-{}", end.saturating_sub(1)),
            None => format!("bytes={start}-"),
        };
        self.send_request(url, headers, cookie, Some(range))
    }

    fn get_response_range(
        &self,
        url: &str,
        headers: Option<&HeaderMap>,
        cookie: Option<&str>,
        range: Option<(i64, Option<i64>)>,
    ) -> Result<HttpResponseReader, XdmClientError> {
        let range_header = match range {
            None => None,
            Some((start, Some(end))) if end > 0 => Some(format!("bytes={start}-{end}")),
            Some((start, _)) => Some(format!("bytes={start}-")),
        };
        self.send_request(url, headers, cookie, range_header)
    }
}

fn parse_content_range(value: &str) -> Option<(i64, i64)> {
    let value = value.trim();
    let value = value.strip_prefix("bytes ").unwrap_or(value);
    let (range, _) = value.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    Some((start.trim().parse().ok()?, end.trim().parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn fetches_a_range_and_reports_metadata() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
        let body = (0u8..64).collect::<Vec<_>>();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let body2 = body.clone();
        let handle = thread::spawn(move || {
            while !stop2.load(Ordering::SeqCst) {
                if let Ok(Some(request)) = server.recv_timeout(Duration::from_millis(100)) {
                    let range = request
                        .headers()
                        .iter()
                        .find(|header| header.field.equiv("Range"))
                        .map(|header| header.value.as_str().to_string())
                        .unwrap_or_default();
                    let (start, end) = range
                        .strip_prefix("bytes=")
                        .and_then(|value| value.split_once('-'))
                        .map(|(start, end)| {
                            (
                                start.parse::<usize>().unwrap_or(0),
                                end.parse::<usize>().unwrap_or(body2.len() - 1),
                            )
                        })
                        .unwrap_or((0, body2.len() - 1));
                    let slice = body2[start..=end.min(body2.len() - 1)].to_vec();
                    let response = tiny_http::Response::from_data(slice)
                        .with_status_code(206)
                        .with_header(
                            tiny_http::Header::from_bytes(
                                &b"Content-Range"[..],
                                format!("bytes {start}-{end}/{}", body2.len()).as_bytes(),
                            )
                            .unwrap(),
                        )
                        .with_header(
                            tiny_http::Header::from_bytes(
                                &b"Last-Modified"[..],
                                &b"Wed, 21 Oct 2015 07:28:00 GMT"[..],
                            )
                            .unwrap(),
                        );
                    let _ = request.respond(response);
                }
            }
        });
        let client = ReqwestXdmClient::default();
        let mut response = client
            .get_response(&format!("{addr}/file"), None, None, 8, Some(24))
            .unwrap();
        assert_eq!(response.meta.status_code, 206);
        assert_eq!(response.meta.content_length, Some(16));
        assert_eq!(
            response.meta.validator.as_deref(),
            Some("Wed, 21 Oct 2015 07:28:00 GMT")
        );
        let mut data = Vec::new();
        response.source.read_to_end(&mut data).unwrap();
        assert_eq!(data, body[8..24]);
        stop.store(true, Ordering::SeqCst);
        handle.join().unwrap();
    }
}
