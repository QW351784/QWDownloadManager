//! Gopeed HTTP 解析阶段，对应上游 `internal/protocol/http/fetcher.go` 的 `Resolve`。
//!
//! 解析请求不带 Range 头，拿到 200/206 后把响应体保留给 Start 复用（一次性
//! URL 只能访问一次）。重试走同一套 `RetryPolicy`，错误分类、文件名、大小、
//! Range 判定与 If-Range 校验器均按上游逐行对齐。

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use reqwest::blocking::Client;
use reqwest::header::{
    HeaderMap, HeaderValue, ACCEPT_RANGES, AUTHORIZATION, CONTENT_DISPOSITION, CONTENT_LENGTH,
    CONTENT_RANGE, CONTENT_TYPE, COOKIE, HOST, LOCATION, REFERER, REFERRER_POLICY, USER_AGENT,
};
use reqwest::{Method, Proxy, Url};

use crate::engines::gopeed::base::{FileInfo, Request, Resource};
use crate::engines::gopeed::fetcher::{
    CONNECT_TIMEOUT, ERR_RESPONSE_HEADER_TIMEOUT, RESPONSE_HEADER_TIMEOUT,
};
use crate::engines::gopeed::helper::{
    append_filename_extension, may_confirm_range, parse_filename, parse_range_response,
};
use crate::engines::gopeed::http::{
    build_request_parts, build_request_parts_full, extract_if_range_validator, Config,
};
use crate::engines::gopeed::response::HttpResponse;
use crate::engines::gopeed::retry::{RetryOutcome, RetryPolicy};

pub const ERR_REQUEST_FAIL: &str = "http request fail";

#[derive(Clone, Debug)]
pub struct ResolveError {
    pub message: String,
    pub terminal: bool,
    pub status: Option<u16>,
}

impl ResolveError {
    pub fn retryable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            terminal: false,
            status: None,
        }
    }

    pub fn terminal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            terminal: true,
            status: None,
        }
    }
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ResolveError {}

/// 上游 `Resolve` 产出的元数据；响应体由调用方继续持有。
#[derive(Clone, Debug)]
pub struct ResolveMeta {
    /// 上游 `meta.Req`：后续 Range 连接继续沿用原请求的方法/头/体。
    pub req: Request,
    pub resource: Resource,
    pub redirect_url: String,
    /// 上游 `redirectNoReferer`：重定向链的 Referrer-Policy 抑制了 Referer，
    /// 后续连接复用缓存重定向 URL 时要删掉 `Referer`。
    pub redirect_no_referer: bool,
    pub status: u16,
    pub if_range: String,
    pub last_modified: Option<String>,
    pub size_known: bool,
    pub sequential_size_unknown: bool,
    pub range_pending: bool,
    /// 206 且不是从 0 开始，响应体不能当作前缀复用。
    pub reuse_resolve_body: bool,
}

pub struct ResolveOutcome {
    pub meta: ResolveMeta,
    /// 非 Range 路径保留的响应体；Range 路径已交给后台预取。
    pub response: Option<HttpResponse>,
    /// 上游 `asyncPrefetch`：Resolve 响应体的后台预取句柄。
    pub prefetch: Option<crate::engines::gopeed::prefetch::Prefetch>,
}

/// 上游 Resolve 尾段：支持 Range 且响应体可当前缀复用（200 或 206 从 0 开始）
/// 时启动后台预取，否则把响应体留给 Start。
fn finish_resolve(meta: ResolveMeta, response: HttpResponse) -> ResolveOutcome {
    if meta.resource.range && meta.reuse_resolve_body {
        match crate::engines::gopeed::prefetch::Prefetch::try_start(response) {
            Ok(prefetch) => ResolveOutcome {
                meta,
                response: None,
                prefetch: Some(prefetch),
            },
            Err((_message, response)) => ResolveOutcome {
                meta,
                response: Some(response),
                prefetch: None,
            },
        }
    } else {
        ResolveOutcome {
            meta,
            response: Some(response),
            prefetch: None,
        }
    }
}

/// 上游 `Resolve`：带重试地拿到首个 200/206，解析资源信息并保留响应体。
pub fn resolve(
    req: &Request,
    config: &Config,
    cancelled: &AtomicBool,
) -> Result<ResolveOutcome, ResolveError> {
    req.validate().map_err(ResolveError::terminal)?;

    let policy = RetryPolicy::new(
        config.max_retries,
        Duration::from_secs(1),
        Duration::from_secs(30),
        None,
    );
    policy.join(0);

    let client = build_client(req)?;
    let mut last_error: Option<ResolveError>;

    loop {
        if cancelled.load(Ordering::SeqCst) {
            return Err(ResolveError::terminal("resolve cancelled"));
        }
        policy.attempt(0);

        match send_once(&client, req, &config.user_agent) {
            Ok((request, response)) => {
                let status = response.status().as_u16();
                if status != 200 && status != 206 {
                    let error = ResolveError {
                        message: format!("{ERR_REQUEST_FAIL}, code:{status}"),
                        terminal: false,
                        status: Some(status),
                    };
                    last_error = Some(error);
                } else if status == 206 {
                    let length = response.content_length().map(|value| value as i64);
                    match parse_range_response(
                        response
                            .headers()
                            .get(CONTENT_RANGE)
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or(""),
                        length,
                    ) {
                        Ok(_) => {}
                        Err(message) => return Err(ResolveError::terminal(message)),
                    }
                    policy.success(0);
                    let meta =
                        build_resolve_meta(req, &request, &response, response.url().as_str())?;
                    return Ok(finish_resolve(meta, response));
                } else {
                    policy.success(0);
                    let meta =
                        build_resolve_meta(req, &request, &response, response.url().as_str())?;
                    return Ok(finish_resolve(meta, response));
                }
            }
            Err(error) => {
                if error.terminal {
                    return Err(ResolveError::terminal(error.message));
                }
                last_error = Some(ResolveError::retryable(error.message));
            }
        }

        if let Some(error) = &last_error {
            if error.terminal {
                return Err(error.clone());
            }
        }

        match policy.next(0, cancelled) {
            RetryOutcome::GiveUp => {
                return Err(
                    last_error.unwrap_or_else(|| ResolveError::retryable("resolve request failed"))
                )
            }
            RetryOutcome::Delay(delay) => {
                if !sleep_cancellable(delay, cancelled) {
                    return Err(ResolveError::terminal("resolve cancelled"));
                }
            }
        }
    }
}

pub(crate) fn build_client(req: &Request) -> Result<Client, ResolveError> {
    let mut builder = Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        // 上游 4.7.3/Gopeed b1c5681：由 response::HttpResponse 统一处理内容编码，
        // 避免 reqwest 自动解压把 206 压缩区间误当普通内容接受。
        .no_gzip()
        .no_deflate()
        .no_brotli()
        .no_zstd()
        .danger_accept_invalid_certs(req.skip_verify_cert);
    if let Some(proxy) = &req.proxy {
        match proxy.mode {
            crate::engines::gopeed::base::RequestProxyMode::None => {
                builder = builder.no_proxy();
            }
            crate::engines::gopeed::base::RequestProxyMode::Custom => {
                let scheme = if proxy.scheme.is_empty() {
                    "http"
                } else {
                    &proxy.scheme
                };
                let mut url = format!("{scheme}://{}", proxy.host);
                if !proxy.usr.is_empty() {
                    url = format!("{scheme}://{}:{}@{}", proxy.usr, proxy.pwd, proxy.host);
                }
                let proxy = Proxy::all(url)
                    .map_err(|error| ResolveError::terminal(format!("invalid proxy: {error}")))?;
                builder = builder.proxy(proxy);
            }
            crate::engines::gopeed::base::RequestProxyMode::Follow => {}
        }
    }
    builder
        .build()
        .map_err(|error| ResolveError::terminal(format!("build HTTP client: {error}")))
}

#[derive(Debug)]
pub(crate) struct SendError {
    pub message: String,
    pub terminal: bool,
}

/// 上游 `redirectSuppressesReferer`：沿重定向响应链检查 `Referrer-Policy`；
/// 每跳最后一个可识别策略生效，`no-referrer` 抑制后续所有 Referer；任一跳抑制即为真。
pub(crate) fn redirect_suppresses_referer(responses: &[HeaderMap]) -> bool {
    for headers in responses.iter().rev() {
        let mut suppress = false;
        for value in headers.get_all(REFERRER_POLICY).iter() {
            let Ok(text) = value.to_str() else {
                continue;
            };
            for token in text.split(',') {
                match token.trim().to_ascii_lowercase().as_str() {
                    "no-referrer" => suppress = true,
                    "no-referrer-when-downgrade"
                    | "origin"
                    | "origin-when-cross-origin"
                    | "same-origin"
                    | "strict-origin"
                    | "strict-origin-when-cross-origin"
                    | "unsafe-url" => suppress = false,
                    _ => {}
                }
            }
        }
        if suppress {
            return true;
        }
    }
    false
}

fn is_redirect_status(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

fn referer_for_url(url: &Url) -> String {
    let mut clean = url.clone();
    clean.set_fragment(None);
    let _ = clean.set_username("");
    let _ = clean.set_password(None);
    clean.to_string()
}

fn same_origin_host(a: &Url, b: &Url) -> bool {
    a.host_str().map(str::to_ascii_lowercase) == b.host_str().map(str::to_ascii_lowercase)
}

struct Hop {
    url: Url,
    method: Method,
    headers: HeaderMap,
    body: Option<String>,
    host: Option<String>,
}

fn execute_hop(
    client: &Client,
    hop: &Hop,
) -> Result<reqwest::blocking::Response, SendError> {
    let mut builder = client.request(hop.method.clone(), hop.url.clone());
    for (name, value) in hop.headers.iter() {
        if name == HOST {
            continue;
        }
        builder = builder.header(name, value);
    }
    if let Some(host) = &hop.host {
        builder = builder.header(HOST, host);
    }
    if let Some(body) = &hop.body {
        builder = builder.body(body.clone());
    }
    let request = builder
        .build()
        .map_err(|error| SendError { message: error.to_string(), terminal: false })?;
    let client = client.clone();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(client.execute(request));
    });
    match receiver.recv_timeout(RESPONSE_HEADER_TIMEOUT) {
        Ok(Ok(response)) => Ok(response),
        Ok(Err(error)) => Err(SendError { message: error.to_string(), terminal: false }),
        Err(_) => Err(SendError {
            message: ERR_RESPONSE_HEADER_TIMEOUT.to_string(),
            terminal: false,
        }),
    }
}

/// `send_once` 实际执行一条请求链：手动跟随最多 10 次重定向（上游 `checkDownloadRedirect`
/// 的 10 跳上限 + `Referrer-Policy` 抑制 Referer），并把抑制状态写入 `PreparedRequest`。
pub(crate) fn send_once(
    client: &Client,
    req: &Request,
    user_agent: &str,
) -> Result<(PreparedRequest, HttpResponse), SendError> {
    // 上游 `buildRequestWithURL` 取配置里的 UserAgent；缺省时再回落到默认 UA。
    let user_agent = if user_agent.is_empty() {
        crate::engines::gopeed::http::DEFAULT_USER_AGENT
    } else {
        user_agent
    };
    let mut parts = build_request_parts(req, None, user_agent)
        .map_err(|error| SendError { message: format!("build request: {error}"), terminal: false })?;
    // 上游 doRequest：优先要可直接按字节寻址的表示；没有 Accept-Encoding
    // 或携带 Range 时强制 identity，绝不请求压缩偏移量。
    let has_range_header = parts.headers.contains_key(reqwest::header::RANGE);
    let accept_encoding = parts
        .headers
        .get(reqwest::header::ACCEPT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if accept_encoding.is_empty() || has_range_header {
        parts.headers.insert(
            reqwest::header::ACCEPT_ENCODING,
            reqwest::header::HeaderValue::from_static("identity"),
        );
    }
    let initial_method = Method::from_bytes(parts.method.as_bytes()).map_err(|error| SendError {
        message: format!("invalid HTTP method {}: {error}", parts.method),
        terminal: false,
    })?;
    let initial_url = Url::parse(&parts.url)
        .map_err(|error| SendError { message: format!("parse url: {error}"), terminal: false })?;
    let explicit_referer = parts
        .headers
        .get(REFERER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let mut hop = Hop {
        url: initial_url,
        method: initial_method,
        headers: parts.headers,
        body: parts.body,
        host: parts.host,
    };
    let mut redirect_responses: Vec<HeaderMap> = Vec::new();
    let mut followed = 0usize;
    let raw = loop {
        let response = execute_hop(client, &hop)?;
        let status = response.status().as_u16();
        let location = response
            .headers()
            .get(LOCATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let Some(location) = location.filter(|_| is_redirect_status(status)) else {
            break response;
        };
        // 上游 checkDownloadRedirect：安装自定义 CheckRedirect 后默认 10 跳上限仍保留。
        if followed + 1 >= 10 {
            return Err(SendError {
                message: "stopped after 10 redirects".to_string(),
                terminal: false,
            });
        }
        redirect_responses.push(response.headers().clone());
        drop(response);
        let next_url = hop.url.join(&location).map_err(|error| SendError {
            message: format!("resolve redirect: {error}"),
            terminal: false,
        })?;
        let next_method = match status {
            301 | 302 | 303 => {
                if hop.method == Method::GET || hop.method == Method::HEAD {
                    hop.method.clone()
                } else {
                    Method::GET
                }
            }
            _ => hop.method.clone(),
        };
        let next_headers_changed = next_method != hop.method;
        let mut headers = hop.headers.clone();
        if next_headers_changed {
            headers.remove(CONTENT_LENGTH);
            headers.remove(CONTENT_TYPE);
        }
        if !same_origin_host(&hop.url, &next_url) {
            headers.remove(AUTHORIZATION);
            headers.remove(COOKIE);
        }
        let referer = if hop.url.scheme() == "https" && next_url.scheme() != "https" {
            None
        } else if let Some(explicit) = &explicit_referer {
            Some(explicit.clone())
        } else {
            Some(referer_for_url(&hop.url))
        };
        match referer.and_then(|value| HeaderValue::from_str(&value).ok()) {
            Some(value) => {
                headers.insert(REFERER, value);
            }
            None => {
                headers.remove(REFERER);
            }
        }
        if redirect_suppresses_referer(&redirect_responses) {
            headers.remove(REFERER);
        }
        hop = Hop {
            url: next_url,
            method: next_method,
            headers,
            body: if next_headers_changed { None } else { hop.body.clone() },
            host: None,
        };
        followed += 1;
    };
    let method_name = hop.method.as_str().to_string();
    let has_range_header = hop.headers.contains_key(reqwest::header::RANGE);
    let redirect_no_referer = redirect_suppresses_referer(&redirect_responses);
    let response = HttpResponse::from_reqwest(raw).map_err(|error| SendError {
        message: error.message,
        terminal: error.terminal,
    })?;
    Ok((
        PreparedRequest {
            method: method_name,
            has_range_header,
            redirect_no_referer,
        },
        response,
    ))
}

#[derive(Clone, Debug)]
pub(crate) struct PreparedRequest {
    pub method: String,
    pub has_range_header: bool,
    pub redirect_no_referer: bool,
}

/// 上游 `Resolve` 解析响应头的纯函数部分，便于差分测试。
pub(crate) fn build_resolve_meta(
    req: &Request,
    request: &PreparedRequest,
    response: &HttpResponse,
    final_url: &str,
) -> Result<ResolveMeta, ResolveError> {
    let headers = response.headers();
    let status = response.status().as_u16();
    let content_length = response.content_length().map(|value| value as i64);

    let mut resource = Resource {
        range: false,
        files: Vec::new(),
        ..Resource::default()
    };

    let accept_ranges = header_str(headers, ACCEPT_RANGES.as_str());
    let content_range = header_str(headers, CONTENT_RANGE.as_str());
    if accept_ranges.eq_ignore_ascii_case("bytes") || content_range.starts_with("bytes") {
        resource.range = true;
    }

    let mut reuse_resolve_body = true;
    if status == 206 {
        let (start, _, total) =
            parse_range_response(&content_range, content_length).map_err(ResolveError::terminal)?;
        resource.size = total;
        resource.range = true;
        resource.files = vec![FileInfo {
            size: total,
            ..FileInfo::default()
        }];
        reuse_resolve_body = start == 0;
    } else {
        if let Some(length) = content_length {
            resource.size = length;
        }
        resource.files = vec![FileInfo {
            size: resource.size,
            ..FileInfo::default()
        }];
    }

    let known = status == 206 || content_length.is_some();
    let sequential_size_unknown = !resource.range && !known;

    let last_modified = {
        let value = header_str(headers, "last-modified");
        if value.is_empty() {
            None
        } else {
            Some(value)
        }
    };
    let if_range = extract_if_range_validator(headers);

    let mut filename = String::new();
    let content_disposition = header_str(headers, CONTENT_DISPOSITION.as_str());
    if !content_disposition.is_empty() {
        filename = parse_filename(&content_disposition);
    }
    let from_disposition = !filename.is_empty();
    if filename.is_empty() {
        filename = url_filename(final_url);
    }
    if filename.is_empty() || filename == "/" || filename == "." {
        filename = Url::parse(final_url)
            .ok()
            .and_then(|url| url.host_str().map(|host| host.to_string()))
            .unwrap_or_default();
    }
    if !from_disposition {
        filename =
            append_filename_extension(&filename, &header_str(headers, CONTENT_TYPE.as_str()));
    }

    if let Some(file) = resource.files.first_mut() {
        file.name = filename;
        file.ctime = last_modified.clone();
    }

    let range_pending = !resource.range
        && may_confirm_range(
            status,
            content_length,
            &accept_ranges,
            &request.method,
            request.has_range_header,
        );

    Ok(ResolveMeta {
        req: req.clone(),
        resource,
        redirect_url: final_url.to_string(),
        redirect_no_referer: request.redirect_no_referer,
        status,
        if_range,
        last_modified,
        size_known: known,
        sequential_size_unknown,
        range_pending,
        reuse_resolve_body,
    })
}

fn header_str(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_string()
}

fn url_filename(final_url: &str) -> String {
    let Ok(url) = Url::parse(final_url) else {
        return String::new();
    };
    let path = url.path().trim_end_matches('/');
    let basename = path.rsplit('/').next().unwrap_or("");
    let decoded = percent_encoding::percent_decode_str(basename)
        .decode_utf8_lossy()
        .into_owned();
    decoded
}

fn sleep_cancellable(delay: Duration, cancelled: &AtomicBool) -> bool {
    let step = Duration::from_millis(50);
    let mut slept = Duration::ZERO;
    while slept < delay {
        if cancelled.load(Ordering::SeqCst) {
            return false;
        }
        let remaining = delay.saturating_sub(slept);
        let now = remaining.min(step);
        std::thread::sleep(now);
        slept += now;
    }
    !cancelled.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiny_http::{Header, Response, Server};

    fn header(name: &str, value: &str) -> Header {
        Header::from_bytes(name.as_bytes(), value.as_bytes()).unwrap()
    }

    fn serve(responses: Vec<(u16, Vec<Header>, Vec<u8>)>) -> String {
        let server = Server::http("127.0.0.1:0").unwrap();
        let address = format!("http://{}", server.server_addr());
        std::thread::spawn(move || {
            for (status, headers, body) in responses {
                let Ok(Some(request)) = server.recv_timeout(Duration::from_secs(10)) else {
                    return;
                };
                let mut response = Response::from_data(body).with_status_code(status);
                for header in headers {
                    response.add_header(header);
                }
                let _ = request.respond(response);
            }
        });
        address
    }

    fn request(url: String) -> Request {
        Request {
            raw_url: url.clone(),
            url,
            ..Request::default()
        }
    }

    #[test]
    fn resolve_reads_filename_size_and_keeps_body() {
        let url = serve(vec![(
            200,
            vec![
                header(
                    "Content-Disposition",
                    "attachment; filename*=UTF-8''%E4%B8%AD%E6%96%87.txt",
                ),
                header("Content-Type", "application/octet-stream"),
            ],
            b"hello".to_vec(),
        )]);
        let outcome = resolve(
            &request(format!("{url}/download")),
            &Config::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(outcome.meta.status, 200);
        assert_eq!(outcome.meta.resource.size, 5);
        assert_eq!(outcome.meta.resource.files[0].name, "中文.txt");
        assert!(outcome.meta.size_known);
        assert!(outcome.meta.reuse_resolve_body);
        assert!(!outcome.meta.resource.range);
        assert!(
            outcome.meta.range_pending,
            "没有 Accept-Ranges 时可确认 Range"
        );
        assert_eq!(outcome.response.unwrap().text().unwrap(), "hello");
    }

    #[test]
    fn resolve_prefetches_range_body_for_reuse() {
        // Range 资源：响应体交给后台预取，finish 后写到目标文件开头。
        let body: Vec<u8> = (0..200_000u32).map(|index| (index % 251) as u8).collect();
        let body_for_server = body.clone();
        let server = Server::http("127.0.0.1:0").unwrap();
        let address = format!("http://{}", server.server_addr());
        std::thread::spawn(move || {
            while let Ok(Some(request)) = server.recv_timeout(Duration::from_secs(5)) {
                let response = Response::from_data(body_for_server.clone())
                    .with_header(header("Accept-Ranges", "bytes"));
                let _ = request.respond(response);
            }
        });
        let outcome = resolve(
            &request(format!("{address}/big.bin")),
            &Config::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(outcome.meta.resource.range);
        assert!(outcome.response.is_none(), "预取启动后响应体不再外露");
        let prefetch = outcome.prefetch.expect("Range 资源应启动预取");
        // 等后台线程至少读到一个块，避免 stop 抢在首次 read 之前（合法但会让断言落空）。
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while prefetch.prefetched() == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(prefetch.prefetched() > 0, "预取线程应读到数据");
        let dir =
            std::env::temp_dir().join(format!("qwget-gopeed-prefetch-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let target = dir.join("prefix.bin");
        let copied = prefetch.finish(&target).unwrap();
        assert!(copied > 0, "预取至少读到一个字节块");
        let got = std::fs::read(&target).unwrap();
        assert_eq!(got.len() as i64, copied);
        assert_eq!(got, body[..copied as usize]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_parses_partial_content_and_skips_nonzero_prefix_reuse() {
        let url = serve(vec![(
            206,
            vec![header("Content-Range", "bytes 10-19/100")],
            b"0123456789".to_vec(),
        )]);
        let outcome = resolve(
            &request(format!("{url}/part")),
            &Config::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(outcome.meta.resource.size, 100);
        assert!(outcome.meta.resource.range);
        assert!(!outcome.meta.reuse_resolve_body, "206 从 10 开始不能当前缀");
        assert_eq!(outcome.meta.resource.files[0].size, 100);
    }

    #[test]
    fn resolve_ignores_explicit_accept_ranges_none() {
        let url = serve(vec![(
            200,
            vec![header("Accept-Ranges", "none")],
            b"hello".to_vec(),
        )]);
        let outcome = resolve(
            &request(format!("{url}/no-range")),
            &Config::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(!outcome.meta.resource.range);
        assert!(!outcome.meta.range_pending);
    }

    #[test]
    fn url_filename_decodes_once_and_preserves_literal_percent() {
        assert_eq!(url_filename("https://example.com/a%2520b.txt"), "a%20b.txt");
        assert_eq!(url_filename("https://example.com/100%25.txt"), "100%.txt");
        assert_eq!(
            url_filename("https://example.com/%E4%B8%AD%E6%96%87.txt"),
            "中文.txt"
        );
    }
    fn policy_headers(values: &[&str]) -> Vec<HeaderMap> {
        values
            .iter()
            .map(|value| {
                let mut headers = HeaderMap::new();
                headers.insert(
                    REFERRER_POLICY,
                    HeaderValue::from_str(value).unwrap(),
                );
                headers
            })
            .collect()
    }

    #[test]
    fn referrer_policy_chain_matches_upstream() {
        assert!(redirect_suppresses_referer(&policy_headers(&["no-referrer"])));
        assert!(redirect_suppresses_referer(&policy_headers(&["No-Referrer"])));
        assert!(redirect_suppresses_referer(&policy_headers(&["origin, no-referrer"])));
        assert!(!redirect_suppresses_referer(&policy_headers(&[
            "no-referrer, unsafe-url, unknown"
        ])));
        assert!(!redirect_suppresses_referer(&policy_headers(&[""])));
        assert!(!redirect_suppresses_referer(&policy_headers(&[
            "no-referrer-when-downgrade"
        ])));
        // 任一跳抑制即保留抑制；最近一跳给出可识别 false 不洗掉更早的抑制。
        assert!(redirect_suppresses_referer(&policy_headers(&[
            "origin",
            "no-referrer"
        ])));
        assert!(redirect_suppresses_referer(&policy_headers(&[
            "no-referrer",
            "unsafe-url"
        ])));
        assert!(!redirect_suppresses_referer(&[]));
    }

    #[test]
    fn resolve_follows_redirect_chain_and_suppresses_referer() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let address = format!("http://{}", server.server_addr());
        let (tx, rx) = std::sync::mpsc::channel::<(String, String)>();
        std::thread::spawn(move || {
            while let Ok(Some(request)) = server.recv_timeout(Duration::from_secs(5)) {
                let path = request.url().to_string();
                let referer = request
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv("Referer"))
                    .map(|h| h.value.as_str().to_string())
                    .unwrap_or_default();
                let _ = tx.send((path.clone(), referer));
                let response = if path == "/short" {
                    Response::from_data(Vec::new()).with_status_code(302)
                        .with_header(header("Location", "/next"))
                        .with_header(header("Referrer-Policy", "no-referrer"))
                } else if path == "/next" {
                    Response::from_data(Vec::new()).with_status_code(302).with_header(header("Location", "/file"))
                } else {
                    Response::from_data(b"abcdef".to_vec())
                };
                let _ = request.respond(response);
            }
        });
        let outcome = resolve(
            &request(format!("{address}/short")),
            &Config::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(outcome.meta.status, 200);
        assert_eq!(outcome.meta.redirect_url, format!("{address}/file"));
        assert!(outcome.meta.redirect_no_referer);
        let seen: Vec<(String, String)> = rx.try_iter().collect();
        assert!(seen.iter().any(|(path, referer)| path == "/short" && referer.is_empty()));
        assert!(seen.iter().any(|(path, referer)| path == "/next" && referer.is_empty()));
        assert!(seen.iter().any(|(path, referer)| path == "/file" && referer.is_empty()));
    }

    #[test]
    fn resolve_follows_redirect_chain_with_default_referer() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let address = format!("http://{}", server.server_addr());
        let (tx, rx) = std::sync::mpsc::channel::<(String, String)>();
        std::thread::spawn(move || {
            while let Ok(Some(request)) = server.recv_timeout(Duration::from_secs(5)) {
                let path = request.url().to_string();
                let referer = request
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv("Referer"))
                    .map(|h| h.value.as_str().to_string())
                    .unwrap_or_default();
                let _ = tx.send((path.clone(), referer));
                let response = if path == "/short" {
                    Response::from_data(Vec::new()).with_status_code(302)
                        .with_header(header("Location", "/next"))
                        .with_header(header("Referrer-Policy", "origin, no-referrer-when-downgrade"))
                } else if path == "/next" {
                    Response::from_data(Vec::new()).with_status_code(302).with_header(header("Location", "/file"))
                } else {
                    Response::from_data(b"abcdef".to_vec())
                };
                let _ = request.respond(response);
            }
        });
        let outcome = resolve(
            &request(format!("{address}/short")),
            &Config::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(!outcome.meta.redirect_no_referer);
        let seen: Vec<(String, String)> = rx.try_iter().collect();
        assert!(seen.contains(&("/next".to_string(), format!("{address}/short"))), "{seen:?}");
        assert!(seen.contains(&("/file".to_string(), format!("{address}/next"))), "{seen:?}");
    }

    #[test]
    fn build_request_parts_full_drops_referer_when_suppressed() {
        let mut req = request("https://example.com/source".into());
        req.extra = Some(crate::engines::gopeed::http::ReqExtra {
            header: [("Referer".to_string(), "https://example.com/source".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        });
        let parts = build_request_parts_full(
            &req,
            Some("https://example.com/final"),
            "UA/1.0",
            true,
        )
        .unwrap();
        assert!(!parts.headers.contains_key(REFERER));
        let parts = build_request_parts_full(
            &req,
            Some("https://example.com/final"),
            "UA/1.0",
            false,
        )
        .unwrap();
        assert_eq!(parts.headers.get(REFERER).unwrap(), "https://example.com/source");
    }

}
