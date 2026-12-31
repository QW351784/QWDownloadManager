//! DirectHTTP `handleFree` 的阻塞下载执行层：调用 `probe_request_file_information` 后按
//! `prepare_download_plan` 打开真实 HTTP 流，写入 `.part` 并支持 Range 断点续传、
//! 416/403 Range 回退、5xx 冷却、缺失 Content-Length、短读 `ERROR_DOWNLOAD_INCOMPLETE`
//! 与 `handle_download_failure` 的 chunks/range 降级重试。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::chunk::{check_opened_chunk_response, ChunkRange, ChunkValidationOutcome};
use super::chunk_worker::ChunkObserver;
use super::connection::{RequestMethod, SESSION_AUTHORIZATION};
use super::contract::{link_status, AvailableStatus, DownloadLink, PluginException, PropertyValue};
use super::direct_http::{DirectHttp, BYPASS_CLOUDFLARE_BGJ, NORESUME, PROPERTY_REQUEST_TYPE};
use super::download::DownloadFailureAction;
use super::headers::parse_content_range;
use super::multi_chunk::{run_multi_chunk_with_connection, MultiChunkConfig};
use super::probe::ProbeIoErrorKind;
use super::probe_executor::{ProbeTransport, ProbeTransportError};

const DOWNLOAD_BUFFER_SIZE: usize = 64 * 1024;
const MAX_HANDLE_FREE_ATTEMPTS: u32 = 32;

/// 下载请求（方法 + URL + 请求头 + 可选 POST 体）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadRequest {
    pub method: RequestMethod,
    pub url: String,
    pub headers: HashMap<String, String>,
    pub post_data: Option<String>,
}

/// 下载响应头视图。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DownloadResponseHead {
    pub status: Option<u16>,
    pub final_url: String,
    pub headers: Vec<(String, String)>,
}

impl DownloadResponseHead {
    pub fn header_first(&self, name: &str) -> Option<String> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
    }

    pub fn content_length(&self) -> i64 {
        self.header_first("content-length")
            .and_then(|value| value.trim().parse::<i64>().ok())
            .unwrap_or(-1)
    }

    pub fn content_range(&self) -> Option<[i64; 3]> {
        parse_content_range(self.header_first("content-range").as_deref())
    }
}

pub struct DownloadResponse {
    pub head: DownloadResponseHead,
    pub body: Box<dyn Read + Send>,
}

pub trait DownloadTransport {
    fn open(&self, request: &DownloadRequest) -> Result<DownloadResponse, ProbeTransportError>;

    /// 代理层失败时由下载循环立即中断，任务层读取后执行代理封禁/轮换。
    fn peek_proxy_failure(&self) -> Option<super::proxy::ProxyFailureKind> {
        None
    }
}

/// `handleFree` 执行期进度/取消观察者；生产任务层用它把进度回写到任务表并响应暂停/停止。
pub trait DownloadObserver {
    fn on_progress(&self, current: i64, total: i64) {
        let _ = (current, total);
    }

    fn is_cancelled(&self) -> bool {
        false
    }
}

pub struct NoopDownloadObserver;

impl DownloadObserver for NoopDownloadObserver {}

/// 把多分片聚合进度适配回任务层 `DownloadObserver`。
struct DownloadChunkObserver<'a, O: DownloadObserver + Sync + ?Sized> {
    inner: &'a O,
}

impl<O: DownloadObserver + Sync + ?Sized> ChunkObserver for DownloadChunkObserver<'_, O> {
    fn on_total_progress(&self, marked: i64, total: i64) {
        self.inner.on_progress(marked, total);
    }

    fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }
}

/// 生产实现：reqwest 阻塞客户端（自动跟随重定向，仅设置连接超时，不限制总下载时长）。
pub struct ReqwestDownloadTransport {
    client: reqwest::blocking::Client,
    uses_proxy: bool,
    proxy_failure: std::sync::Arc<std::sync::Mutex<Option<super::proxy::ProxyFailureKind>>>,
}

impl ReqwestDownloadTransport {
    pub fn new() -> Result<Self, String> {
        Self::with_proxy(None)
    }

    /// 使用 `ProxyController` 选出的代理创建传输；`None` 等同直连。
    pub fn with_proxy(proxy: Option<&super::proxy::HttpProxy>) -> Result<Self, String> {
        let mut builder = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::limited(10))
            .connect_timeout(std::time::Duration::from_secs(30));
        let uses_proxy = proxy.is_some_and(|proxy| {
            !matches!(
                proxy.proxy_type,
                super::proxy::ProxyType::None | super::proxy::ProxyType::Direct
            )
        });
        if let Some(proxy) = proxy {
            builder = proxy.configure_reqwest_builder(builder)?;
        }
        let client = builder.build().map_err(|error| error.to_string())?;
        Ok(Self {
            client,
            uses_proxy,
            proxy_failure: std::sync::Arc::new(std::sync::Mutex::new(None)),
        })
    }

    fn record_proxy_failure(&self, kind: super::proxy::ProxyFailureKind) {
        let mut failure = self.proxy_failure.lock().unwrap();
        if failure.is_none() {
            *failure = Some(kind);
        }
    }

    pub fn peek_proxy_failure(&self) -> Option<super::proxy::ProxyFailureKind> {
        *self.proxy_failure.lock().unwrap()
    }

    pub fn take_proxy_failure(&self) -> Option<super::proxy::ProxyFailureKind> {
        self.proxy_failure.lock().unwrap().take()
    }
}

impl DownloadTransport for ReqwestDownloadTransport {
    fn open(&self, request: &DownloadRequest) -> Result<DownloadResponse, ProbeTransportError> {
        // 对应 Browser 全局请求间隔：下载连接同样受 applyRateLimits/429 设置的间隔约束。
        if let Some(host) = url::Url::parse(&request.url)
            .ok()
            .and_then(|url| url.host_str().map(ToString::to_string))
        {
            let delay = DirectHttp::reserve_global_request_slot(&host);
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
        }
        let method = match request.method {
            RequestMethod::Head => reqwest::Method::HEAD,
            RequestMethod::Get => reqwest::Method::GET,
            RequestMethod::Post => reqwest::Method::POST,
        };
        let mut builder = self.client.request(method, &request.url);
        for (name, value) in &request.headers {
            builder = builder.header(name, value);
        }
        if let Some(post_data) = &request.post_data {
            builder = builder.body(post_data.clone());
        }
        let response = builder.send().map_err(|error| {
            if self.uses_proxy {
                if let Some(failure) = super::proxy::classify_reqwest_proxy_error(&error) {
                    self.record_proxy_failure(failure);
                }
            }
            let kind = if error.is_connect() {
                ProbeIoErrorKind::Connect
            } else {
                ProbeIoErrorKind::Other
            };
            ProbeTransportError {
                kind,
                message: Some(error.to_string()),
            }
        })?;
        let status = Some(response.status().as_u16());
        if self.uses_proxy && status == Some(407) {
            self.record_proxy_failure(super::proxy::ProxyFailureKind::Auth);
        }
        let final_url = response.url().to_string();
        let headers = response
            .headers()
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_string(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                )
            })
            .collect();
        Ok(DownloadResponse {
            head: DownloadResponseHead {
                status,
                final_url,
                headers,
            },
            body: Box::new(response),
        })
    }

    fn peek_proxy_failure(&self) -> Option<super::proxy::ProxyFailureKind> {
        ReqwestDownloadTransport::peek_proxy_failure(self)
    }
}

/// 对应 `HTTPDownloader.getLastModifiedDate(Downloadable, URLConnectionAdapter)`：
/// 优先取 `DownloadLink.lastModifiedTimestamp`（非 -1），否则解析响应头 `Last-Modified`。
pub fn get_last_modified_date(
    downloadable: &DownloadLink,
    response_head: Option<&DownloadResponseHead>,
) -> Option<SystemTime> {
    let timestamp = downloadable.get_last_modified_timestamp();
    if timestamp >= 0 {
        return UNIX_EPOCH.checked_add(Duration::from_millis(timestamp as u64));
    }
    response_head
        .and_then(|head| head.header_first("last-modified"))
        .and_then(|value| httpdate::parse_http_date(value.trim()).ok())
}

/// 对应 `DownloadLinkDownloadable.rename(File outputPartFile, File outputCompleteFile)`：
/// 先重试 5 次 `renameTo`（每次间隔 1 秒）；全部失败后走复制回退（`IO.copyFile` 成功后删除
/// 源 `.part`）。复制抛错时若目标存在且长度与源不同则删除目标（上游 FileCreationManager.delete）。
/// 对应 `DownloadLinkDownloadable.rename(File outputPartFile, File outputCompleteFile)`：
/// 先重试 5 次 rename（每次间隔 1 秒），全部失败后走复制回退并删除 part。
pub fn rename_output_file(part_path: &Path, output_path: &Path) -> bool {
    rename_output_with(
        part_path,
        output_path,
        5,
        Duration::from_secs(1),
        |from, to| fs::rename(from, to),
        |from, to| fs::copy(from, to),
    )
}

fn rename_output_with(
    part_path: &Path,
    output_path: &Path,
    retries: u32,
    retry_delay: Duration,
    mut rename: impl FnMut(&Path, &Path) -> std::io::Result<()>,
    mut copy: impl FnMut(&Path, &Path) -> std::io::Result<u64>,
) -> bool {
    for _ in 0..retries {
        if rename(part_path, output_path).is_ok() {
            return true;
        }
        std::thread::sleep(retry_delay);
    }
    match copy(part_path, output_path) {
        Ok(_) => {
            let _ = fs::remove_file(part_path);
            true
        }
        Err(_) => {
            let source_len = fs::metadata(part_path).map(|meta| meta.len()).unwrap_or(0);
            if let Ok(meta) = fs::metadata(output_path) {
                if meta.len() != source_len {
                    let _ = fs::remove_file(output_path);
                }
            }
            false
        }
    }
}

impl DirectHttp {
    /// 对应 `HTTPDownloader.finalizeDownload`：把 `.part` 重命名为成品并按设置写回 mtime。
    /// `useOriginalLastModified=true` 且有源时间时写源时间，否则写当前时间；设置 mtime 失败只忽略。
    fn finalize_download(
        &self,
        link: &DownloadLink,
        part_path: &Path,
        output_path: &Path,
        response_head: Option<&DownloadResponseHead>,
    ) -> Result<(), PluginException> {
        if !rename_output_file(part_path, output_path) {
            return Err(PluginException::with_value(
                link_status::ERROR_DOWNLOAD_FAILED,
                Some("Could not rename file"),
                link_status::VALUE_LOCAL_IO_ERROR as i64,
            ));
        }
        let original = self
            .is_use_original_last_modified()
            .then(|| get_last_modified_date(link, response_head))
            .flatten();
        let modified = original.unwrap_or_else(SystemTime::now);
        let _ = fs::set_times(output_path, fs::FileTimes::new().set_modified(modified));
        Ok(())
    }

    /// 下载连接打开时的 HTTP 认证兜底：若 401 响应带 Digest（优先）或 Basic challenge 且
    /// 能解析到凭据，生成对应 `Authorization` 写入会话并重开一次连接；探测阶段已缓存会话
    /// 时正常不会走到这里，用于 nonce/签名过期等下载期才挑战的场景。
    fn open_download_with_auth_retry<D: DownloadTransport + ?Sized>(
        &self,
        link: &mut DownloadLink,
        request: &DownloadRequest,
        download_transport: &D,
    ) -> Result<DownloadResponse, ProbeTransportError> {
        let response = download_transport.open(request)?;
        let cookies_updated =
            self.apply_response_cookie_updates(link, &request.url, &response.head.headers);
        if response.head.status != Some(401) {
            return Ok(response);
        }
        let www_headers: Vec<String> = response
            .head
            .headers
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case("www-authenticate"))
            .map(|(_, value)| value.clone())
            .collect();
        let digest_challenge = www_headers
            .iter()
            .find_map(|header| DirectHttp::parse_digest_challenge(header));
        let basic_challenge = www_headers
            .iter()
            .any(|header| DirectHttp::www_authenticate_offers_basic(header));
        if digest_challenge.is_none() && !basic_challenge {
            return Ok(response);
        }
        let auth_realm = digest_challenge
            .as_ref()
            .map(|challenge| challenge.realm.clone())
            .or_else(|| {
                www_headers
                    .iter()
                    .find_map(|header| DirectHttp::parse_basic_realm(header))
            });
        let Some((username, password)) =
            self.resolve_credentials(link, &request.url, auth_realm.as_deref())
        else {
            return Ok(response);
        };
        let authorization = digest_challenge
            .as_ref()
            .and_then(|challenge| {
                let uri = DirectHttp::digest_request_uri(&request.url);
                let cnonce = DirectHttp::next_digest_cnonce();
                DirectHttp::digest_authorization(
                    challenge,
                    &username,
                    &password,
                    request.method.as_str(),
                    &uri,
                    &cnonce,
                    1,
                )
            })
            .or_else(|| {
                basic_challenge.then(|| DirectHttp::basic_authorization(&username, &password))
            });
        let Some(authorization) = authorization else {
            return Ok(response);
        };
        self.put_session_value(
            link,
            Some(SESSION_AUTHORIZATION),
            Some(PropertyValue::Str(authorization.clone())),
        );
        let mut retry = request.clone();
        set_header(&mut retry.headers, "Authorization", authorization);
        if cookies_updated {
            if let Some(rule) = self.get_direct_http_rule(link) {
                let cookies = rule.apply_cookies(&request.url, false);
                if !cookies.is_empty() {
                    let merged = DirectHttp::merge_cookie_header(
                        header_get(&retry.headers, "Cookie").as_deref(),
                        &cookies,
                    );
                    set_header(&mut retry.headers, "Cookie", merged);
                }
            }
        }
        let retried = download_transport.open(&retry)?;
        self.apply_response_cookie_updates(link, &retry.url, &retried.head.headers);
        Ok(retried)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandleFreeOutcome {
    pub output_path: PathBuf,
    pub final_status: AvailableStatus,
    pub total_bytes: i64,
    pub resumed_from: i64,
    pub attempts: u32,
    pub range_ignored: bool,
}

fn proxy_failure_exception(kind: super::proxy::ProxyFailureKind) -> PluginException {
    PluginException::with_message(
        link_status::ERROR_RETRY,
        format!("proxy failure: {}", kind.as_str()),
    )
}

fn header_has(headers: &HashMap<String, String>, name: &str) -> bool {
    headers.keys().any(|key| key.eq_ignore_ascii_case(name))
}

fn set_header(headers: &mut HashMap<String, String>, name: &str, value: impl Into<String>) {
    if let Some(existing) = headers
        .keys()
        .find(|key| key.eq_ignore_ascii_case(name))
        .cloned()
    {
        headers.remove(&existing);
    }
    headers.insert(name.to_string(), value.into());
}

fn header_get(headers: &HashMap<String, String>, name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.clone())
}

fn short_part_path(output_path: &Path) -> PathBuf {
    let file_name = output_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download.bin".to_string());
    output_path.with_file_name(format!("{file_name}.part"))
}

fn follow_url_connection(link: &mut DownloadLink, head: &DownloadResponseHead) {
    if !head.final_url.is_empty() && head.final_url != link.get_download_url() {
        link.set_url_download(head.final_url.clone());
    }
}

impl DirectHttp {
    fn download_request_method(link: &DownloadLink) -> RequestMethod {
        if link.get_string_property("post", None).is_some()
            || link
                .get_string_property(PROPERTY_REQUEST_TYPE, None)
                .as_deref()
                == Some("POST")
        {
            RequestMethod::Post
        } else {
            RequestMethod::Get
        }
    }

    /// 对应 `HTTPDownloader.startDownload` 的哈希校验段：下载完成后计算文件摘要，
    /// 匹配时回写 `verifiedFileSize`（文件长度），不匹配且 HashInfo 可信时抛
    /// `ERROR_DOWNLOAD_FAILED`（上游 `system_download_doCRC2_failed(type)`）。
    fn verify_download_hash(
        &self,
        link: &mut DownloadLink,
        part_path: &Path,
    ) -> Result<(), PluginException> {
        if link.get_hash_info().is_none() {
            if let Some(hash_info) = super::hash::resolve_hash_info(link, part_path.parent()) {
                link.set_hash_info(Some(hash_info));
            }
        }
        let mut progress = |_current: i64| {};
        let result = super::hash::get_download_hash_result(link, part_path, &mut progress)
            .ok()
            .flatten();
        if let Some(mut hash_result) = result {
            // 对应 DirectHTTP.newDownloadable 的匿名 DownloadLinkDownloadable 覆写：
            // `bpCfBgj` 绕过模式下摘要不匹配时，用文件实际摘要重建 HashInfo/HashResult。
            if DirectHttp::should_retry_hash_without_header(
                hash_result.matches(),
                link.get_property(BYPASS_CLOUDFLARE_BGJ).is_some(),
            ) {
                let file_hash = hash_result.file_hash().to_string();
                if let Some(parsed_hash) = super::hash::HashInfo::parse_simple(&file_hash) {
                    link.set_hash_info(Some(parsed_hash.clone()));
                    hash_result = super::hash::HashResult::new(parsed_hash, file_hash);
                }
            }
            let matched = hash_result.matches();
            let trustworthy = hash_result.hash_info().is_trustworthy();
            let digest = hash_result.hash_info().hash_type().digest();
            let result_hash_info = hash_result.hash_info().clone();
            link.set_hash_result(Some(hash_result));
            if matched {
                // 对应 DownloadInterface.getHashResult 在 FinalLinkState 为 Finished 时
                // 调用 downloadable.setHashInfo(result.getHashInfo())。
                super::hash::set_trustworthy_hash_info(link, Some(result_hash_info));
                if let Ok(meta) = fs::metadata(part_path) {
                    link.set_verified_file_size(meta.len() as i64);
                }
            } else if trustworthy {
                return Err(PluginException::with_message(
                    link_status::ERROR_DOWNLOAD_FAILED,
                    format!("system_download_doCRC2_failed({digest})"),
                ));
            }
        }
        Ok(())
    }

    fn handle_free_failure(
        &self,
        link: &mut DownloadLink,
        error: PluginException,
        stream_mod: Option<&str>,
        download_current_raw: i64,
        hfs_400: bool,
    ) -> DownloadFailureAction {
        self.handle_download_failure(
            link,
            error,
            stream_mod,
            download_current_raw,
            false,
            hfs_400,
        )
    }

    /// 对应 `handleFree` 的完整阻塞执行：探测（`requestFileInformation`）→
    /// `prepare_download_plan` → openDownload 循环 → 写 `.part` → 完成 rename。
    pub fn handle_free<P: ProbeTransport, D: DownloadTransport + Sync>(
        &mut self,
        link: &mut DownloadLink,
        probe_transport: &P,
        download_transport: &D,
        output_path: &Path,
    ) -> Result<HandleFreeOutcome, PluginException> {
        self.handle_free_with_observer(
            link,
            probe_transport,
            download_transport,
            output_path,
            &NoopDownloadObserver,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn handle_free_with_observer<
        P: ProbeTransport,
        D: DownloadTransport + Sync,
        O: DownloadObserver + Sync + ?Sized,
    >(
        &mut self,
        link: &mut DownloadLink,
        probe_transport: &P,
        download_transport: &D,
        output_path: &Path,
        observer: &O,
    ) -> Result<HandleFreeOutcome, PluginException> {
        self.handle_free_impl(
            link,
            probe_transport,
            download_transport,
            output_path,
            observer,
            1,
        )
    }

    /// 生产任务层入口：`max_connections > 1` 且探测到可 Range 续传的已知大小 GET 时，
    /// 先走 `HTTPDownloader.download` 多分片调度（`run_multi_chunk`），失败再按
    /// `handle_download_failure` 降级回单流。
    #[allow(clippy::too_many_arguments)]
    pub fn handle_free_multi_with_observer<
        P: ProbeTransport,
        D: DownloadTransport + Sync,
        O: DownloadObserver + Sync + ?Sized,
    >(
        &mut self,
        link: &mut DownloadLink,
        probe_transport: &P,
        download_transport: &D,
        output_path: &Path,
        max_connections: i32,
        observer: &O,
    ) -> Result<HandleFreeOutcome, PluginException> {
        self.handle_free_impl(
            link,
            probe_transport,
            download_transport,
            output_path,
            observer,
            max_connections.max(1),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_free_impl<
        P: ProbeTransport,
        D: DownloadTransport + Sync,
        O: DownloadObserver + Sync + ?Sized,
    >(
        &mut self,
        link: &mut DownloadLink,
        probe_transport: &P,
        download_transport: &D,
        output_path: &Path,
        observer: &O,
        max_connections: i32,
    ) -> Result<HandleFreeOutcome, PluginException> {
        let probe_status = self.probe_request_file_information(link, probe_transport)?;
        if probe_status == AvailableStatus::Uncheckable {
            return Err(PluginException::with_message(
                link_status::ERROR_TEMPORARILY_UNAVAILABLE,
                "uncheckable",
            ));
        }
        let part_path = short_part_path(output_path);
        if let Some(parent) = part_path.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                let _ = fs::create_dir_all(parent);
            }
        }
        let mut attempts: u32 = 0;
        let mut range_ignored = false;
        let mut last_resumed_from = 0i64;
        let mut download_current_raw = link.get_download_current_raw();
        loop {
            attempts += 1;
            if attempts > MAX_HANDLE_FREE_ATTEMPTS {
                return Err(PluginException::with_message(
                    link_status::ERROR_RETRY,
                    format!("handleFree exceeded {MAX_HANDLE_FREE_ATTEMPTS} attempts"),
                ));
            }
            let mut options = DirectHttp::get_option_set(link);
            let plan = self.prepare_download_plan(link, &mut options)?;
            let mut headers = plan.headers.clone();
            set_header(&mut headers, "Accept-Encoding", "identity");
            let existing_len = fs::metadata(&part_path)
                .map(|meta| meta.len() as i64)
                .unwrap_or(0);
            let want_range = plan.resume && existing_len > 0;
            let requested_offset = if want_range { existing_len } else { 0 };
            if want_range {
                set_header(&mut headers, "Range", format!("bytes={requested_offset}-"));
            } else if header_has(&headers, "Range") {
                if let Some(existing) = headers
                    .keys()
                    .find(|key| key.eq_ignore_ascii_case("Range"))
                    .cloned()
                {
                    headers.remove(&existing);
                }
            }
            let request = DownloadRequest {
                method: Self::download_request_method(link),
                url: plan.url.clone(),
                headers,
                post_data: link.get_string_property("post", None),
            };
            let multi_total = link.get_verified_file_size();
            let can_multi = max_connections > 1
                && plan.resume
                && plan.server_compatible_for_byte_range
                && !link.get_boolean_property(super::direct_http::NOCHUNKS, false)
                && !link.get_boolean_property(super::direct_http::FORCE_NOCHUNKS, false)
                && request.method == RequestMethod::Get
                && multi_total > 0;
            if can_multi {
                let chunk_num = if plan.chunks > 1 {
                    plan.chunks.min(max_connections)
                } else {
                    max_connections
                };
                // 对应 HTTPDownloader.connect()/openConnection：先打开首连接（可复用为第一个分片），
                // 再把首连接响应头作为后续分片 validateConnection 的内容一致性基准。
                let mut initial_request = request.clone();
                if !header_has(&initial_request.headers, "Range") {
                    set_header(
                        &mut initial_request.headers,
                        "Range",
                        format!("bytes={requested_offset}-"),
                    );
                }
                let initial_response = match self.open_download_with_auth_retry(
                    link,
                    &initial_request,
                    download_transport,
                ) {
                    Ok(response) => response,
                    Err(error) => {
                        if let Some(kind) = download_transport.peek_proxy_failure() {
                            return Err(proxy_failure_exception(kind));
                        }
                        let exception = PluginException::with_message(
                            link_status::ERROR_DOWNLOAD_FAILED,
                            format!(
                                "initial open failed: {}",
                                error.message.unwrap_or_else(|| "unknown".to_string())
                            ),
                        );
                        match self.handle_free_failure(
                            link,
                            exception,
                            plan.stream_mod.as_deref(),
                            download_current_raw,
                            false,
                        ) {
                            DownloadFailureAction::InstantRetry
                            | DownloadFailureAction::Retry(_) => {
                                download_current_raw = link.get_download_current();
                                continue;
                            }
                            DownloadFailureAction::Rethrow(error) => return Err(error),
                        }
                    }
                };
                if let Some(kind) = download_transport.peek_proxy_failure() {
                    return Err(proxy_failure_exception(kind));
                }
                let initial_head = initial_response.head.clone();
                let initial_status = initial_response.head.status;
                let initial_code = initial_status.unwrap_or(0);
                let initial_length = initial_response.head.content_length();
                let initial_range = initial_response.head.content_range();
                let initial_complete_length = match (initial_status, initial_range) {
                    (Some(206), Some(range)) if range[2] >= 0 => range[2],
                    _ => initial_length,
                };
                if initial_code != 0 {
                    let action = self.classify_download_response(
                        link,
                        initial_code,
                        true,
                        if matches!(initial_status, Some(200 | 206)) {
                            initial_complete_length
                        } else {
                            -1
                        },
                    );
                    match action {
                        super::download::DownloadResponseAction::Retry(_) => {
                            if (initial_code == 416 || initial_code == 403)
                                && initial_request
                                    .headers
                                    .keys()
                                    .any(|key| key.eq_ignore_ascii_case("Range"))
                            {
                                follow_url_connection(link, &initial_response.head);
                            }
                            download_current_raw = link.get_download_current();
                            continue;
                        }
                        super::download::DownloadResponseAction::TemporarilyUnavailable(error) => {
                            return Err(error);
                        }
                        super::download::DownloadResponseAction::Continue => {}
                    }
                }
                if !matches!(initial_status, Some(200 | 206)) {
                    let hfs_400 = initial_code == 400
                        && initial_response
                            .head
                            .header_first("server")
                            .is_some_and(|value| value.to_ascii_uppercase().contains("HFS"));
                    let exception = PluginException::with_message(
                        link_status::ERROR_DOWNLOAD_FAILED,
                        format!(
                            "HTTP {}",
                            initial_status
                                .map(|code| code.to_string())
                                .unwrap_or_else(|| "null".to_string())
                        ),
                    );
                    match self.handle_free_failure(
                        link,
                        exception,
                        plan.stream_mod.as_deref(),
                        download_current_raw,
                        hfs_400,
                    ) {
                        DownloadFailureAction::InstantRetry | DownloadFailureAction::Retry(_) => {
                            download_current_raw = link.get_download_current();
                            continue;
                        }
                        DownloadFailureAction::Rethrow(error) => return Err(error),
                    }
                }
                let encoding_identity = initial_response
                    .head
                    .header_first("content-encoding")
                    .is_none_or(|value| value.eq_ignore_ascii_case("identity"));
                if !encoding_identity && initial_status == Some(206) {
                    let exception = PluginException::with_message(
                        link_status::ERROR_DOWNLOAD_FAILED,
                        "UNSUPPORTED: resume content-Encoding",
                    );
                    match self.handle_free_failure(
                        link,
                        exception,
                        plan.stream_mod.as_deref(),
                        download_current_raw,
                        false,
                    ) {
                        DownloadFailureAction::InstantRetry | DownloadFailureAction::Retry(_) => {
                            download_current_raw = link.get_download_current();
                            continue;
                        }
                        DownloadFailureAction::Rethrow(error) => return Err(error),
                    }
                }
                let range_ok = match initial_status {
                    Some(206) => initial_range.is_some_and(|range| {
                        range[0] == requested_offset && (range[2] < 0 || range[2] == multi_total)
                    }),
                    Some(200) => requested_offset == 0,
                    _ => false,
                };
                if !range_ok {
                    if initial_status == Some(200) && requested_offset > 0 {
                        // 服务器忽略 Range 返回整份 200：交给单流路径截断重下。
                        link.set_property(NORESUME, PropertyValue::Bool(true));
                        continue;
                    }
                    let exception = PluginException::with_message(
                        link_status::ERROR_DOWNLOAD_FAILED,
                        format!(
                            "RangeError: {initial_range:?}|bytes={requested_offset}-|VerifiedFileSize:{multi_total}"
                        ),
                    );
                    match self.handle_free_failure(
                        link,
                        exception,
                        plan.stream_mod.as_deref(),
                        download_current_raw,
                        false,
                    ) {
                        DownloadFailureAction::InstantRetry | DownloadFailureAction::Retry(_) => {
                            download_current_raw = link.get_download_current();
                            continue;
                        }
                        DownloadFailureAction::Rethrow(error) => return Err(error),
                    }
                }
                let accept_ranges_is_bytes = initial_response
                    .head
                    .header_first("accept-ranges")
                    .is_some_and(|value| value.eq_ignore_ascii_case("bytes"));
                let range_supported = encoding_identity
                    && match initial_status {
                        Some(206) => true,
                        Some(200) => accept_ranges_is_bytes,
                        _ => false,
                    };
                let mut multi_total = multi_total;
                if encoding_identity {
                    let response_total = match initial_status {
                        Some(206) => {
                            initial_range.and_then(|range| (range[2] >= 0).then_some(range[2]))
                        }
                        Some(200) => Some(initial_length).filter(|length| *length >= 0),
                        _ => None,
                    };
                    if let Some(response_total) = response_total.filter(|total| *total > 0) {
                        multi_total = response_total;
                        if link.get_verified_file_size() != multi_total {
                            link.set_verified_file_size(multi_total);
                        }
                    }
                }
                let config = MultiChunkConfig {
                    chunk_num,
                    range_request_supported: range_supported,
                    ..MultiChunkConfig::default()
                };
                let chunk_observer = DownloadChunkObserver { inner: observer };
                let outcome = run_multi_chunk_with_connection(
                    download_transport,
                    &request,
                    &part_path,
                    multi_total,
                    &config,
                    &chunk_observer,
                    Some(initial_response),
                );
                if outcome.completed {
                    self.verify_download_hash(link, &part_path)?;
                    self.finalize_download(link, &part_path, output_path, Some(&initial_head))?;
                    link.set_download_current(multi_total);
                    link.set_download_current_raw(multi_total);
                    if link.get_verified_file_size() < 0 {
                        link.set_verified_file_size(multi_total);
                    }
                    if link.get_download_size() <= 0 {
                        link.set_download_size(multi_total);
                    }
                    observer.on_progress(multi_total, multi_total);
                    let resumed_from = if existing_len > 0 {
                        existing_len.min(multi_total)
                    } else {
                        0
                    };
                    return Ok(HandleFreeOutcome {
                        output_path: output_path.to_path_buf(),
                        final_status: AvailableStatus::True,
                        total_bytes: multi_total,
                        resumed_from,
                        attempts,
                        range_ignored,
                    });
                }
                if let Some(kind) = download_transport.peek_proxy_failure() {
                    return Err(proxy_failure_exception(kind));
                }
                if outcome.cancelled || observer.is_cancelled() {
                    return Err(PluginException::with_message(
                        link_status::ERROR_RETRY,
                        "cancelled",
                    ));
                }
                let current = outcome.bytes_marked.clamp(0, multi_total);
                link.set_download_current(current);
                link.set_download_current_raw(current);
                observer.on_progress(current, multi_total);
                let detail = outcome
                    .last_error_message
                    .clone()
                    .unwrap_or_else(|| format!("multi-chunk failed: {:?}", outcome.final_errors));
                let exception =
                    PluginException::with_message(link_status::ERROR_DOWNLOAD_FAILED, detail);
                match self.handle_free_failure(
                    link,
                    exception,
                    plan.stream_mod.as_deref(),
                    current,
                    false,
                ) {
                    DownloadFailureAction::InstantRetry | DownloadFailureAction::Retry(_) => {
                        download_current_raw = link.get_download_current();
                        continue;
                    }
                    DownloadFailureAction::Rethrow(error) => return Err(error),
                }
            }
            let has_range_header = header_has(&request.headers, "Range");
            let response =
                match self.open_download_with_auth_retry(link, &request, download_transport) {
                    Ok(response) => response,
                    Err(error) => {
                        if let Some(kind) = download_transport.peek_proxy_failure() {
                            return Err(proxy_failure_exception(kind));
                        }
                        let exception = PluginException::with_message(
                            link_status::ERROR_DOWNLOAD_FAILED,
                            format!(
                                "open failed: {}",
                                error.message.unwrap_or_else(|| "unknown".to_string())
                            ),
                        );
                        match self.handle_free_failure(
                            link,
                            exception,
                            plan.stream_mod.as_deref(),
                            download_current_raw,
                            false,
                        ) {
                            DownloadFailureAction::InstantRetry
                            | DownloadFailureAction::Retry(_) => {
                                download_current_raw = link.get_download_current();
                                continue;
                            }
                            DownloadFailureAction::Rethrow(error) => return Err(error),
                        }
                    }
                };
            if let Some(kind) = download_transport.peek_proxy_failure() {
                return Err(proxy_failure_exception(kind));
            }
            let DownloadResponse { head, mut body } = response;
            let status = head.status;
            let content_length = head.content_length();
            let response_range = head.content_range();
            let complete_content_length = match (status, response_range) {
                (Some(206), Some(range)) if range[2] >= 0 => range[2],
                _ => content_length,
            };
            let is_200_or_206 = matches!(status, Some(200 | 206));
            let response_code = status.unwrap_or(0);

            // openDownload 的即时响应处理（416/403 Range、>=500、缺失 Content-Length）。
            if response_code != 0 {
                let action = self.classify_download_response(
                    link,
                    response_code,
                    has_range_header,
                    if is_200_or_206 {
                        complete_content_length
                    } else {
                        -1
                    },
                );
                match action {
                    super::download::DownloadResponseAction::Retry(_) => {
                        if (response_code == 416 || response_code == 403) && has_range_header {
                            follow_url_connection(link, &head);
                        }
                        download_current_raw = link.get_download_current();
                        continue;
                    }
                    super::download::DownloadResponseAction::TemporarilyUnavailable(error) => {
                        return Err(error);
                    }
                    super::download::DownloadResponseAction::Continue => {}
                }
            }

            if !is_200_or_206 {
                let hfs_400 = response_code == 400
                    && head
                        .header_first("server")
                        .is_some_and(|value| value.to_ascii_uppercase().contains("HFS"));
                let exception = PluginException::with_message(
                    link_status::ERROR_DOWNLOAD_FAILED,
                    format!(
                        "HTTP {}",
                        status
                            .map(|code| code.to_string())
                            .unwrap_or_else(|| "null".to_string())
                    ),
                );
                match self.handle_free_failure(
                    link,
                    exception,
                    plan.stream_mod.as_deref(),
                    download_current_raw,
                    hfs_400,
                ) {
                    DownloadFailureAction::InstantRetry | DownloadFailureAction::Retry(_) => {
                        download_current_raw = link.get_download_current();
                        continue;
                    }
                    DownloadFailureAction::Rethrow(error) => return Err(error),
                }
            }

            // 解析续传偏移与 Range 校验。
            let mut truncate = false;
            let mut offset;
            if has_range_header {
                if status == Some(200) {
                    // 服务器忽略 Range 返回整份 200：丢弃旧 part 从头写入，并禁用后续续传。
                    offset = 0;
                    truncate = true;
                    range_ignored = true;
                    link.set_property(NORESUME, PropertyValue::Bool(true));
                } else {
                    let range = response_range;
                    if range.is_none() && requested_offset > 0 {
                        let exception = PluginException::with_message(
                            link_status::ERROR_DOWNLOAD_FAILED,
                            format!(
                                "RangeError(Missing):None|bytes={requested_offset}-|VerifiedFileSize:{}",
                                link.get_verified_file_size()
                            ),
                        );
                        match self.handle_free_failure(
                            link,
                            exception,
                            plan.stream_mod.as_deref(),
                            download_current_raw,
                            false,
                        ) {
                            DownloadFailureAction::InstantRetry
                            | DownloadFailureAction::Retry(_) => {
                                download_current_raw = link.get_download_current();
                                continue;
                            }
                            DownloadFailureAction::Rethrow(error) => return Err(error),
                        }
                    }
                    let chunk_range = ChunkRange::from_start(requested_offset)
                        .map_err(|_| PluginException::new(link_status::ERROR_PLUGIN_DEFECT))?;
                    let check = check_opened_chunk_response(
                        &chunk_range,
                        link.get_verified_file_size(),
                        true,
                        range,
                        status,
                        content_length,
                        false,
                        ChunkValidationOutcome::Ok,
                    );
                    if !check.accepted || check.error != super::chunk::ChunkError::None {
                        let exception = PluginException::with_message(
                            link_status::ERROR_DOWNLOAD_FAILED,
                            format!(
                                "RangeError({:?}):{range:?}|{chunk_range}|VerifiedFileSize:{}",
                                check.error,
                                link.get_verified_file_size()
                            ),
                        );
                        match self.handle_free_failure(
                            link,
                            exception,
                            plan.stream_mod.as_deref(),
                            download_current_raw,
                            false,
                        ) {
                            DownloadFailureAction::InstantRetry
                            | DownloadFailureAction::Retry(_) => {
                                download_current_raw = link.get_download_current();
                                continue;
                            }
                            DownloadFailureAction::Rethrow(error) => return Err(error),
                        }
                    }
                    offset = requested_offset;
                }
            } else {
                offset = 0;
                truncate = true;
                if status == Some(206) {
                    if let Some(range) = response_range {
                        if range[0] > 0 {
                            offset = range[0];
                            truncate = false;
                        }
                    }
                }
            }
            if want_range && !range_ignored && offset > 0 {
                last_resumed_from = offset;
            } else if !want_range || range_ignored {
                last_resumed_from = 0;
            }

            // 打开并定位 part 文件。
            let mut file = match OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(truncate)
                .open(&part_path)
            {
                Ok(file) => file,
                Err(error) => {
                    return Err(PluginException::with_message(
                        link_status::ERROR_FATAL,
                        format!("cannot open part file: {error}"),
                    ));
                }
            };
            if !truncate {
                let len = file.metadata().map(|meta| meta.len() as i64).unwrap_or(0);
                if len != offset {
                    let adjusted = len.min(offset);
                    let _ = file.set_len(adjusted.max(0) as u64);
                    offset = adjusted;
                }
            }
            if let Err(error) = file.seek(SeekFrom::Start(offset as u64)) {
                return Err(PluginException::with_message(
                    link_status::ERROR_FATAL,
                    format!("cannot seek part file: {error}"),
                ));
            }
            let mut chunk_range = ChunkRange::from_start(offset)
                .map_err(|_| PluginException::new(link_status::ERROR_PLUGIN_DEFECT))?;
            let progress_total = match (status, response_range) {
                (Some(206), Some(range)) if range[2] >= 0 => range[2],
                _ if content_length >= 0 => content_length,
                _ => link.get_verified_file_size(),
            };
            let progress_total = if progress_total > 0 {
                progress_total
            } else {
                0
            };
            observer.on_progress(offset, progress_total);
            let mut buffer = vec![0u8; DOWNLOAD_BUFFER_SIZE];
            let mut stream_error: Option<String> = None;
            loop {
                if observer.is_cancelled() {
                    let _ = file.flush();
                    let current = offset + chunk_range.loaded();
                    link.set_download_current(current);
                    link.set_download_current_raw(current);
                    return Err(PluginException::with_message(
                        link_status::ERROR_RETRY,
                        "cancelled",
                    ));
                }
                match body.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        if let Err(error) = file.write_all(&buffer[..read]) {
                            return Err(PluginException::with_message(
                                link_status::ERROR_FATAL,
                                format!("write failed: {error}"),
                            ));
                        }
                        chunk_range.inc_loaded(read as i64);
                        let current = offset + chunk_range.loaded();
                        link.set_download_current(current);
                        link.set_download_current_raw(current);
                        observer.on_progress(current, progress_total);
                    }
                    Err(error) => {
                        stream_error = Some(error.to_string());
                        break;
                    }
                }
            }
            let loaded_this_attempt = chunk_range.loaded();
            let total_written = offset + loaded_this_attempt;
            let mut failure_exception: Option<PluginException> = None;
            let mut short_incomplete = false;
            if let Some(message) = stream_error {
                failure_exception = Some(PluginException::with_message(
                    link_status::ERROR_DOWNLOAD_FAILED,
                    format!("Downloading failed! {message}"),
                ));
            } else if chunk_range.finish_on_eof().is_err() {
                failure_exception = Some(PluginException::with_message(
                    link_status::ERROR_DOWNLOAD_FAILED,
                    "Downloading failed! No bytes read!",
                ));
            } else if status == Some(206) {
                let range = response_range;
                let range_len =
                    range.and_then(|value| (value[1] >= 0).then_some(value[1] - offset + 1));
                let range_total = range.map(|value| value[2]).unwrap_or(-1);
                let body_short = (content_length >= 0 && loaded_this_attempt < content_length)
                    || range_len.is_some_and(|len| loaded_this_attempt < len)
                    || (range_total >= 0 && total_written < range_total);
                if body_short {
                    short_incomplete = true;
                    failure_exception =
                        Some(PluginException::new(link_status::ERROR_DOWNLOAD_INCOMPLETE));
                }
            } else if content_length >= 0 && total_written != content_length {
                short_incomplete = true;
                failure_exception =
                    Some(PluginException::new(link_status::ERROR_DOWNLOAD_INCOMPLETE));
            }
            if let Some(exception) = failure_exception {
                let _ = file.flush();
                drop(file);
                // 截断失败时把真实已落盘进度同步给 link（供 limitedRangeLength 判断）。
                link.set_download_current(total_written);
                if !short_incomplete {
                    link.set_download_current_raw(total_written);
                }
                match self.handle_free_failure(
                    link,
                    exception,
                    plan.stream_mod.as_deref(),
                    download_current_raw,
                    false,
                ) {
                    DownloadFailureAction::InstantRetry => {
                        download_current_raw = link.get_download_current_raw();
                        continue;
                    }
                    DownloadFailureAction::Retry(_) => {
                        download_current_raw = link.get_download_current();
                        continue;
                    }
                    DownloadFailureAction::Rethrow(error) => return Err(error),
                }
            }
            if let Err(error) = file.flush() {
                return Err(PluginException::with_message(
                    link_status::ERROR_FATAL,
                    format!("flush failed: {error}"),
                ));
            }
            drop(file);
            self.verify_download_hash(link, &part_path)?;
            self.finalize_download(link, &part_path, output_path, Some(&head))?;
            link.set_download_current(total_written);
            link.set_download_current_raw(total_written);
            if link.get_verified_file_size() < 0 {
                link.set_verified_file_size(total_written);
            }
            if link.get_download_size() <= 0 {
                link.set_download_size(total_written);
            }
            observer.on_progress(total_written, total_written);
            return Ok(HandleFreeOutcome {
                output_path: output_path.to_path_buf(),
                final_status: AvailableStatus::True,
                total_bytes: total_written,
                resumed_from: last_resumed_from,
                attempts,
                range_ignored,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::jdownloader::authentication::{
        AuthenticationController, AuthenticationInfo,
    };
    use crate::engines::jdownloader::contract::DownloadLink;
    use crate::engines::jdownloader::link_crawler_rule::{
        register_link_crawler_rule, remove_link_crawler_rule, LinkCrawlerRule, RuleKind,
        PROPERTY_LCR_ID,
    };
    use crate::engines::jdownloader::probe_executor::ProbeHttpResponse;
    use std::io::Cursor;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_output(tag: &str) -> PathBuf {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "qw-jd-download-{}-{}-{id}",
            std::process::id(),
            tag
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("result.bin")
    }

    struct MockProbeTransport {
        responses: Mutex<Vec<ProbeHttpResponse>>,
    }

    impl MockProbeTransport {
        fn single(response: ProbeHttpResponse) -> Self {
            Self {
                responses: Mutex::new(vec![response]),
            }
        }
    }

    impl ProbeTransport for MockProbeTransport {
        fn execute(
            &self,
            _plan: &super::super::connection::PrepareRequestPlan,
        ) -> Result<ProbeHttpResponse, ProbeTransportError> {
            self.responses
                .lock()
                .unwrap()
                .pop()
                .ok_or_else(|| ProbeTransportError::other("no probe response"))
        }
    }

    struct MockDownloadTransport {
        responses: Mutex<Vec<Result<(DownloadResponseHead, Vec<u8>), ProbeTransportError>>>,
        requests: Mutex<Vec<DownloadRequest>>,
    }

    impl MockDownloadTransport {
        fn new(
            responses: Vec<Result<(DownloadResponseHead, Vec<u8>), ProbeTransportError>>,
        ) -> Self {
            Self {
                responses: Mutex::new(responses.into_iter().rev().collect()),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<DownloadRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl DownloadTransport for MockDownloadTransport {
        fn open(&self, request: &DownloadRequest) -> Result<DownloadResponse, ProbeTransportError> {
            self.requests.lock().unwrap().push(request.clone());
            match self.responses.lock().unwrap().pop() {
                Some(Ok((head, body))) => Ok(DownloadResponse {
                    head,
                    body: Box::new(Cursor::new(body)),
                }),
                Some(Err(error)) => Err(error),
                None => Err(ProbeTransportError::other("no download response")),
            }
        }
    }

    fn head(status: u16, url: &str, headers: &[(&str, &str)]) -> DownloadResponseHead {
        DownloadResponseHead {
            status: Some(status),
            final_url: url.to_string(),
            headers: headers
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
        }
    }

    fn probe_ok(content_length: &str) -> ProbeHttpResponse {
        ProbeHttpResponse {
            status: Some(200),
            final_url: "https://dl.example.com/file.bin".to_string(),
            headers: vec![
                ("Content-Length".to_string(), content_length.to_string()),
                (
                    "Content-Type".to_string(),
                    "application/octet-stream".to_string(),
                ),
                (
                    "Content-Disposition".to_string(),
                    "attachment; filename=\"file.bin\"".to_string(),
                ),
            ],
            body: None,
        }
    }

    fn sample_link(url: &str) -> DownloadLink {
        let mut link = DownloadLink::new("file.bin", url, "dl.example.com");
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        link
    }

    struct FlagObserver {
        cancelled: std::sync::atomic::AtomicBool,
    }

    impl DownloadObserver for FlagObserver {
        fn is_cancelled(&self) -> bool {
            self.cancelled.load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    #[test]
    fn handle_free_observer_cancellation_preserves_part_for_resume() {
        let mut plugin = DirectHttp::default();
        let mut link = sample_link("https://dl.example.com/file.bin");
        let output = temp_output("cancel");
        let probe = MockProbeTransport::single(probe_ok("5"));
        let download = MockDownloadTransport::new(vec![Ok((
            head(
                200,
                "https://dl.example.com/file.bin",
                &[("Content-Length", "5")],
            ),
            b"hello".to_vec(),
        ))]);
        let observer = FlagObserver {
            cancelled: std::sync::atomic::AtomicBool::new(true),
        };
        let error = plugin
            .handle_free_with_observer(&mut link, &probe, &download, &output, &observer)
            .unwrap_err();
        assert_eq!(
            error.link_status.error_message.as_deref(),
            Some("cancelled")
        );
        assert!(!output.exists());
        assert!(short_part_path(&output).exists());
        let _ = fs::remove_dir_all(output.parent().unwrap());
    }

    #[test]
    fn reqwest_transports_download_from_local_http_server() {
        use std::io::{BufRead, BufReader, Write as IoWrite};
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_thread = stop.clone();
        let server = thread::spawn(move || {
            // Windows CI 并行跑全量测试时线程调度较慢；服务器需活到测试结束，
            // 不能只等 10 秒导致请求前监听线程先退出。
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
            while !stop_thread.load(Ordering::Relaxed) && std::time::Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut line = String::new();
                        loop {
                            line.clear();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                break;
                            }
                            if line == "\r\n" {
                                break;
                            }
                        }
                        let body = b"hello world";
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"local.bin\"\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.write_all(body);
                        let _ = stream.flush();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        let mut plugin = DirectHttp::default();
        let mut link = sample_link(&format!("http://{addr}/file.bin"));
        let output = temp_output("local-http");
        let probe = super::super::probe_executor::ReqwestProbeTransport::new().unwrap();
        let download = ReqwestDownloadTransport::new().unwrap();
        let outcome = plugin
            .handle_free(&mut link, &probe, &download, &output)
            .unwrap();
        stop.store(true, Ordering::Relaxed);
        let _ = server.join();
        assert_eq!(outcome.total_bytes, 11);
        assert_eq!(fs::read(&output).unwrap(), b"hello world");
        assert_eq!(link.get_final_file_name(), Some("local.bin"));
        let _ = fs::remove_dir_all(output.parent().unwrap());
    }

    #[test]
    fn handle_free_downloads_fresh_file_to_output() {
        let mut plugin = DirectHttp::default();
        let mut link = sample_link("https://dl.example.com/file.bin");
        let probe = MockProbeTransport::single(probe_ok("5"));
        let download = MockDownloadTransport::new(vec![Ok((
            head(
                200,
                "https://dl.example.com/file.bin",
                &[("Content-Length", "5")],
            ),
            b"hello".to_vec(),
        ))]);
        let output = temp_output("fresh");
        let outcome = plugin
            .handle_free(&mut link, &probe, &download, &output)
            .unwrap();
        assert_eq!(outcome.total_bytes, 5);
        assert_eq!(outcome.resumed_from, 0);
        assert_eq!(outcome.attempts, 1);
        assert!(!outcome.range_ignored);
        assert_eq!(fs::read(&output).unwrap(), b"hello");
        assert!(!short_part_path(&output).exists());
        let requests = download.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, RequestMethod::Get);
        assert_eq!(requests[0].url, "https://dl.example.com/file.bin");
        assert_eq!(
            header_get(&requests[0].headers, "Accept-Encoding").as_deref(),
            Some("identity")
        );
        assert!(!header_has(&requests[0].headers, "Range"));
        let _ = fs::remove_dir_all(output.parent().unwrap());
    }

    #[test]
    fn handle_free_resumes_existing_part_with_range() {
        let mut plugin = DirectHttp::default();
        let mut link = sample_link("https://dl.example.com/file.bin");
        let output = temp_output("resume");
        fs::write(short_part_path(&output), b"hel").unwrap();
        let probe = MockProbeTransport::single(probe_ok("5"));
        let download = MockDownloadTransport::new(vec![Ok((
            head(
                206,
                "https://dl.example.com/file.bin",
                &[("Content-Length", "2"), ("Content-Range", "bytes 3-4/5")],
            ),
            b"lo".to_vec(),
        ))]);
        let outcome = plugin
            .handle_free(&mut link, &probe, &download, &output)
            .unwrap();
        assert_eq!(outcome.total_bytes, 5);
        assert_eq!(outcome.resumed_from, 3);
        assert_eq!(fs::read(&output).unwrap(), b"hello");
        let requests = download.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            header_get(&requests[0].headers, "Range").as_deref(),
            Some("bytes=3-")
        );
        let _ = fs::remove_dir_all(output.parent().unwrap());
    }

    #[test]
    fn handle_free_retries_416_without_range_and_follows_url() {
        let mut plugin = DirectHttp::default();
        let mut link = sample_link("https://dl.example.com/old.bin");
        let output = temp_output("range416");
        fs::write(short_part_path(&output), b"hello").unwrap();
        link.set_verified_file_size(5);
        let probe = MockProbeTransport::single(ProbeHttpResponse {
            status: Some(200),
            final_url: "https://dl.example.com/old.bin".to_string(),
            headers: vec![
                ("Content-Length".to_string(), "5".to_string()),
                (
                    "Content-Disposition".to_string(),
                    "attachment; filename=\"file.bin\"".to_string(),
                ),
            ],
            body: None,
        });
        let download = MockDownloadTransport::new(vec![
            Ok((
                head(
                    416,
                    "https://cdn.example.com/new.bin",
                    &[("Content-Length", "0")],
                ),
                Vec::new(),
            )),
            Ok((
                head(
                    200,
                    "https://cdn.example.com/new.bin",
                    &[("Content-Length", "5")],
                ),
                b"hello".to_vec(),
            )),
        ]);
        let outcome = plugin
            .handle_free(&mut link, &probe, &download, &output)
            .unwrap();
        assert_eq!(outcome.attempts, 2);
        assert_eq!(outcome.total_bytes, 5);
        assert_eq!(fs::read(&output).unwrap(), b"hello");
        assert!(link.get_boolean_property(NORESUME, false));
        assert_eq!(link.get_download_url(), "https://cdn.example.com/new.bin");
        let requests = download.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            header_get(&requests[0].headers, "Range").as_deref(),
            Some("bytes=5-")
        );
        assert!(!header_has(&requests[1].headers, "Range"));
        let _ = fs::remove_dir_all(output.parent().unwrap());
    }

    #[test]
    fn handle_free_restarts_when_server_ignores_range_and_503_is_temporarily_unavailable() {
        let mut plugin = DirectHttp::default();
        let mut link = sample_link("https://dl.example.com/file.bin");
        let output = temp_output("ignore-range");
        fs::write(short_part_path(&output), b"hel").unwrap();
        let probe = MockProbeTransport::single(probe_ok("5"));
        let download = MockDownloadTransport::new(vec![Ok((
            head(
                200,
                "https://dl.example.com/file.bin",
                &[("Content-Length", "5")],
            ),
            b"hello".to_vec(),
        ))]);
        let outcome = plugin
            .handle_free(&mut link, &probe, &download, &output)
            .unwrap();
        assert!(outcome.range_ignored);
        assert_eq!(outcome.resumed_from, 0);
        assert_eq!(outcome.total_bytes, 5);
        assert_eq!(fs::read(&output).unwrap(), b"hello");
        assert!(link.get_boolean_property(NORESUME, false));
        let _ = fs::remove_dir_all(output.parent().unwrap());

        let mut plugin2 = DirectHttp::default();
        let mut link2 = sample_link("https://dl.example.com/file.bin");
        let probe2 = MockProbeTransport::single(probe_ok("5"));
        let download2 = MockDownloadTransport::new(vec![Ok((
            head(
                503,
                "https://dl.example.com/file.bin",
                &[("Content-Length", "0")],
            ),
            Vec::new(),
        ))]);
        let output2 = temp_output("503");
        let error = plugin2
            .handle_free(&mut link2, &probe2, &download2, &output2)
            .unwrap_err();
        assert_eq!(
            error.link_status.status,
            link_status::ERROR_TEMPORARILY_UNAVAILABLE
        );
        let _ = fs::remove_dir_all(output2.parent().unwrap());
    }

    #[test]
    fn handle_free_retries_missing_content_length_when_verified_size_known() {
        let mut plugin = DirectHttp::default();
        let mut link = sample_link("https://dl.example.com/file.bin");
        let output = temp_output("missing-length");
        let probe = MockProbeTransport::single(probe_ok("5"));
        let download = MockDownloadTransport::new(vec![
            Ok((
                head(200, "https://dl.example.com/file.bin", &[]),
                b"hello".to_vec(),
            )),
            Ok((
                head(
                    200,
                    "https://dl.example.com/file.bin",
                    &[("Content-Length", "5")],
                ),
                b"hello".to_vec(),
            )),
        ]);
        let outcome = plugin
            .handle_free(&mut link, &probe, &download, &output)
            .unwrap();
        assert_eq!(outcome.attempts, 2);
        assert_eq!(outcome.total_bytes, 5);
        assert!(
            link.get_boolean_property(super::super::direct_http::FORCE_NOVERIFIEDFILESIZE, false)
        );
        assert_eq!(fs::read(&output).unwrap(), b"hello");
        let _ = fs::remove_dir_all(output.parent().unwrap());
    }

    #[test]
    fn handle_free_truncated_body_degrades_chunks_then_resumes_remaining() {
        let mut plugin = DirectHttp::default();
        let mut link = sample_link("https://dl.example.com/file.bin");
        let output = temp_output("truncated");
        let probe = MockProbeTransport::single(probe_ok("10"));
        let download = MockDownloadTransport::new(vec![
            Ok((
                head(
                    200,
                    "https://dl.example.com/file.bin",
                    &[("Content-Length", "10")],
                ),
                b"hello".to_vec(),
            )),
            Ok((
                head(
                    206,
                    "https://dl.example.com/file.bin",
                    &[("Content-Length", "5"), ("Content-Range", "bytes 5-9/10")],
                ),
                b"world".to_vec(),
            )),
        ]);
        let outcome = plugin
            .handle_free(&mut link, &probe, &download, &output)
            .unwrap();
        assert_eq!(outcome.attempts, 2);
        assert_eq!(outcome.total_bytes, 10);
        assert_eq!(outcome.resumed_from, 5);
        assert_eq!(fs::read(&output).unwrap(), b"helloworld");
        assert!(link.get_boolean_property(super::super::direct_http::NOCHUNKS, false));
        let requests = download.requests();
        assert_eq!(requests.len(), 2);
        assert!(!header_has(&requests[0].headers, "Range"));
        assert_eq!(
            header_get(&requests[1].headers, "Range").as_deref(),
            Some("bytes=5-")
        );
        let _ = fs::remove_dir_all(output.parent().unwrap());
    }

    struct MultiRangeDownloadTransport {
        data: Vec<u8>,
        requests: std::sync::atomic::AtomicUsize,
    }

    impl MultiRangeDownloadTransport {
        fn new(data: Vec<u8>) -> Self {
            Self {
                data,
                requests: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    impl DownloadTransport for MultiRangeDownloadTransport {
        fn open(&self, request: &DownloadRequest) -> Result<DownloadResponse, ProbeTransportError> {
            use std::sync::atomic::Ordering;
            self.requests.fetch_add(1, Ordering::SeqCst);
            let total = self.data.len() as i64;
            let range_header = request
                .headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("Range"))
                .map(|(_, value)| value.clone());
            if let Some(range_header) = range_header {
                let spec = range_header.trim_start_matches("bytes=");
                let mut parts = spec.split('-');
                let from = parts.next().unwrap_or("0").parse::<usize>().unwrap_or(0);
                let to = parts
                    .next()
                    .filter(|value| !value.is_empty())
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or(self.data.len().saturating_sub(1))
                    .min(self.data.len().saturating_sub(1));
                let body = if from <= to && from < self.data.len() {
                    self.data[from..=to].to_vec()
                } else {
                    Vec::new()
                };
                return Ok(DownloadResponse {
                    head: DownloadResponseHead {
                        status: Some(206),
                        final_url: request.url.clone(),
                        headers: vec![
                            (
                                "Content-Range".to_string(),
                                format!("bytes {from}-{to}/{total}"),
                            ),
                            ("Content-Length".to_string(), body.len().to_string()),
                            (
                                "Last-Modified".to_string(),
                                "Wed, 21 Oct 2015 07:28:00 GMT".to_string(),
                            ),
                        ],
                    },
                    body: Box::new(Cursor::new(body)),
                });
            }
            Ok(DownloadResponse {
                head: DownloadResponseHead {
                    status: Some(200),
                    final_url: request.url.clone(),
                    headers: vec![
                        ("Content-Length".to_string(), total.to_string()),
                        (
                            "Last-Modified".to_string(),
                            "Wed, 21 Oct 2015 07:28:00 GMT".to_string(),
                        ),
                    ],
                },
                body: Box::new(Cursor::new(self.data.clone())),
            })
        }
    }

    struct RecordingObserver {
        last: Mutex<(i64, i64)>,
    }

    impl DownloadObserver for RecordingObserver {
        fn on_progress(&self, current: i64, total: i64) {
            *self.last.lock().unwrap() = (current, total);
        }
    }

    #[test]
    fn handle_free_multi_with_observer_uses_parallel_chunks_and_resume() {
        let size = 4 * 1024 * 1024usize;
        let data: Vec<u8> = (0..size).map(|index| (index % 251) as u8).collect();
        let transport = MultiRangeDownloadTransport::new(data.clone());
        let output = temp_output("multi");
        let prefix = 1024 * 1024usize;
        fs::write(short_part_path(&output), &data[..prefix]).unwrap();
        let probe = MockProbeTransport::single(probe_ok(&size.to_string()));
        let observer = RecordingObserver {
            last: Mutex::new((0, 0)),
        };
        let mut plugin = DirectHttp::default();
        plugin.set_use_original_last_modified(true);
        let mut link = sample_link("https://dl.example.com/file.bin");
        let outcome = plugin
            .handle_free_multi_with_observer(&mut link, &probe, &transport, &output, 2, &observer)
            .unwrap();
        let expected_mtime = httpdate::parse_http_date("Wed, 21 Oct 2015 07:28:00 GMT").unwrap();
        assert_eq!(
            fs::metadata(&output).unwrap().modified().unwrap(),
            expected_mtime
        );
        assert_eq!(outcome.total_bytes, size as i64);
        assert_eq!(outcome.resumed_from, prefix as i64);
        assert_eq!(outcome.final_status, AvailableStatus::True);
        assert_eq!(fs::read(&output).unwrap(), data);
        assert!(!short_part_path(&output).exists());
        assert!(transport.requests.load(std::sync::atomic::Ordering::SeqCst) >= 1);
        assert_eq!(*observer.last.lock().unwrap(), (size as i64, size as i64));
        let _ = fs::remove_dir_all(output.parent().unwrap());
    }

    #[test]
    fn handle_free_range_mismatch_degrades_to_single_full_request() {
        let mut plugin = DirectHttp::default();
        let mut link = sample_link("https://dl.example.com/file.bin");
        let output = temp_output("range-mismatch");
        fs::write(short_part_path(&output), b"hel").unwrap();
        let probe = MockProbeTransport::single(probe_ok("5"));
        let download = MockDownloadTransport::new(vec![
            Ok((
                head(
                    206,
                    "https://dl.example.com/file.bin",
                    &[("Content-Length", "2"), ("Content-Range", "bytes 0-1/5")],
                ),
                b"he".to_vec(),
            )),
            Ok((
                head(
                    206,
                    "https://dl.example.com/file.bin",
                    &[("Content-Length", "2"), ("Content-Range", "bytes 0-1/5")],
                ),
                b"he".to_vec(),
            )),
            Ok((
                head(
                    200,
                    "https://dl.example.com/file.bin",
                    &[("Content-Length", "5")],
                ),
                b"hello".to_vec(),
            )),
        ]);
        let outcome = plugin
            .handle_free(&mut link, &probe, &download, &output)
            .unwrap();
        assert_eq!(outcome.attempts, 3);
        assert_eq!(outcome.total_bytes, 5);
        assert_eq!(fs::read(&output).unwrap(), b"hello");
        assert!(link.get_boolean_property(super::super::direct_http::NOCHUNKS, false));
        assert!(link.get_boolean_property(NORESUME, false));
        let requests = download.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            header_get(&requests[0].headers, "Range").as_deref(),
            Some("bytes=3-")
        );
        assert!(!header_has(&requests[2].headers, "Range"));
        let _ = fs::remove_dir_all(output.parent().unwrap());
    }

    #[test]
    fn handle_free_resolves_sidecar_md5_when_link_has_no_hash_info() {
        let mut plugin = DirectHttp::default();
        let mut link = sample_link("https://dl.example.com/file.bin");
        assert!(link.get_hash_info().is_none());
        let output = temp_output("sidecar-md5");
        fs::write(
            output.parent().unwrap().join("file.bin.md5"),
            "5d41402abc4b2a76b9719d911017c592  file.bin\n",
        )
        .unwrap();
        let probe = MockProbeTransport::single(probe_ok("5"));
        let download = MockDownloadTransport::new(vec![Ok((
            head(
                200,
                "https://dl.example.com/file.bin",
                &[("Content-Length", "5")],
            ),
            b"hello".to_vec(),
        ))]);
        let outcome = plugin
            .handle_free(&mut link, &probe, &download, &output)
            .unwrap();
        assert_eq!(outcome.total_bytes, 5);
        assert!(link
            .get_hash_result()
            .is_some_and(|result| result.matches()));
        let resolved = link.get_hash_info().unwrap();
        assert_eq!(resolved.hash_type(), super::super::hash::HashType::Md5);
        assert!(resolved.is_trustworthy());
        let _ = fs::remove_dir_all(output.parent().unwrap());
    }

    #[test]
    fn handle_free_verifies_md5_and_rejects_mismatch() {
        let mut plugin = DirectHttp::default();
        let mut link = sample_link("https://dl.example.com/file.bin");
        link.set_hash_info(Some(
            super::super::hash::HashInfo::with_defaults(
                "5d41402abc4b2a76b9719d911017c592",
                super::super::hash::HashType::Md5,
            )
            .unwrap(),
        ));
        let output = temp_output("hash-ok");
        let probe = MockProbeTransport::single(probe_ok("5"));
        let download = MockDownloadTransport::new(vec![Ok((
            head(
                200,
                "https://dl.example.com/file.bin",
                &[("Content-Length", "5")],
            ),
            b"hello".to_vec(),
        ))]);
        let outcome = plugin
            .handle_free(&mut link, &probe, &download, &output)
            .unwrap();
        assert_eq!(outcome.total_bytes, 5);
        assert!(link.get_hash_result().unwrap().matches());
        assert_eq!(link.get_verified_file_size(), 5);
        let _ = fs::remove_dir_all(output.parent().unwrap());

        let mut link_bad = sample_link("https://dl.example.com/file.bin");
        link_bad.set_hash_info(Some(
            super::super::hash::HashInfo::with_defaults(
                "00000000000000000000000000000000",
                super::super::hash::HashType::Md5,
            )
            .unwrap(),
        ));
        let output_bad = temp_output("hash-bad");
        let probe_bad = MockProbeTransport::single(probe_ok("5"));
        let download_bad = MockDownloadTransport::new(vec![Ok((
            head(
                200,
                "https://dl.example.com/file.bin",
                &[("Content-Length", "5")],
            ),
            b"hello".to_vec(),
        ))]);
        let error = plugin
            .handle_free(&mut link_bad, &probe_bad, &download_bad, &output_bad)
            .unwrap_err();
        assert_eq!(error.link_status.status, link_status::ERROR_DOWNLOAD_FAILED);
        assert!(error
            .to_string()
            .contains("system_download_doCRC2_failed(MD5)"));
        assert!(!output_bad.exists());
        assert!(link_bad
            .get_hash_result()
            .is_some_and(|result| !result.matches()));
        let _ = fs::remove_dir_all(output_bad.parent().unwrap());
    }
    #[test]
    fn handle_free_bp_cf_bgj_uses_actual_file_hash_on_mismatch() {
        let mut plugin = DirectHttp::default();
        let mut link = sample_link("https://dl.example.com/file.bin");
        link.set_hash_info(Some(
            super::super::hash::HashInfo::with_defaults(
                "00000000000000000000000000000000",
                super::super::hash::HashType::Md5,
            )
            .unwrap(),
        ));
        link.set_property(BYPASS_CLOUDFLARE_BGJ, PropertyValue::Bool(true));
        let output = temp_output("bgj-hash");
        let probe = MockProbeTransport::single(probe_ok("5"));
        let download = MockDownloadTransport::new(vec![Ok((
            head(
                200,
                "https://dl.example.com/file.bin",
                &[("Content-Length", "5")],
            ),
            b"hello".to_vec(),
        ))]);
        let outcome = plugin
            .handle_free(&mut link, &probe, &download, &output)
            .unwrap();
        assert_eq!(outcome.total_bytes, 5);
        assert_eq!(fs::read(&output).unwrap(), b"hello");
        let hash_result = link.get_hash_result().unwrap();
        assert!(hash_result.matches());
        assert_eq!(
            link.get_hash_info().unwrap().hash(),
            "5d41402abc4b2a76b9719d911017c592"
        );
        let _ = fs::remove_dir_all(output.parent().unwrap());
    }

    #[test]
    fn handle_free_multi_reuses_initial_full_response_when_range_unsupported() {
        struct NoRangeTransport {
            data: Vec<u8>,
            requests: std::sync::atomic::AtomicUsize,
        }
        impl DownloadTransport for NoRangeTransport {
            fn open(
                &self,
                request: &DownloadRequest,
            ) -> Result<DownloadResponse, ProbeTransportError> {
                self.requests
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(DownloadResponse {
                    head: head(
                        200,
                        &request.url,
                        &[("Content-Length", &self.data.len().to_string())],
                    ),
                    body: Box::new(Cursor::new(self.data.clone())),
                })
            }
        }
        let size = 2 * 1024 * 1024usize;
        let data: Vec<u8> = (0..size).map(|index| (index % 251) as u8).collect();
        let transport = NoRangeTransport {
            data: data.clone(),
            requests: std::sync::atomic::AtomicUsize::new(0),
        };
        let output = temp_output("multi-no-range");
        let probe = MockProbeTransport::single(probe_ok(&size.to_string()));
        let mut plugin = DirectHttp::default();
        let mut link = sample_link("https://dl.example.com/file.bin");
        let outcome = plugin
            .handle_free_multi_with_observer(
                &mut link,
                &probe,
                &transport,
                &output,
                2,
                &NoopDownloadObserver,
            )
            .unwrap();
        assert_eq!(outcome.total_bytes, size as i64);
        assert_eq!(fs::read(&output).unwrap(), data);
        assert_eq!(
            transport.requests.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        let _ = fs::remove_dir_all(output.parent().unwrap());
    }

    #[test]
    fn download_401_uses_authentication_controller_login_matching_realm() {
        let host = "dl-controller-auth.example.com";
        let url = format!("https://{host}/file.bin");
        let mut plugin = DirectHttp::default();
        let mut link = DownloadLink::new("file.bin", &url, host);
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        let mut info = AuthenticationInfo::new();
        info.set_hostmask(Some(host.to_string()));
        info.set_realm(Some("controller-realm".to_string()));
        info.set_username(Some("ctl-user".to_string()));
        info.set_password(Some("ctl-pass".to_string()));
        assert!(AuthenticationController::add(&info));
        let probe = MockProbeTransport::single(ProbeHttpResponse {
            status: Some(200),
            final_url: url.clone(),
            headers: vec![
                ("Content-Length".to_string(), "5".to_string()),
                (
                    "Content-Type".to_string(),
                    "application/octet-stream".to_string(),
                ),
                (
                    "Content-Disposition".to_string(),
                    "attachment; filename=\"file.bin\"".to_string(),
                ),
            ],
            body: None,
        });
        let download = MockDownloadTransport::new(vec![
            Ok((
                head(
                    401,
                    &url,
                    &[("WWW-Authenticate", "Basic realm=\"controller-realm\"")],
                ),
                Vec::new(),
            )),
            Ok((
                head(200, &url, &[("Content-Length", "5")]),
                b"hello".to_vec(),
            )),
        ]);
        let output = temp_output("download-controller-auth");
        let outcome = plugin
            .handle_free(&mut link, &probe, &download, &output)
            .unwrap();
        assert_eq!(outcome.total_bytes, 5);
        let requests = download.requests();
        assert_eq!(requests.len(), 2);
        let auth = requests[1]
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("Authorization"))
            .map(|(_, value)| value.clone());
        assert_eq!(
            auth.as_deref(),
            Some(DirectHttp::basic_authorization("ctl-user", "ctl-pass").as_str())
        );
        plugin.put_session_value(&mut link, None, None);
        assert!(AuthenticationController::remove(&info));
        let _ = fs::remove_dir_all(output.parent().unwrap());
    }

    #[test]
    fn handle_free_retries_download_401_with_digest_auth() {
        let mut plugin = DirectHttp::default();
        let url = "https://dl-user:dl-pass@dl-digest.example.com/file.bin";
        let mut link = DownloadLink::new("file.bin", url, "dl-digest.example.com");
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        let probe = MockProbeTransport::single(ProbeHttpResponse {
            status: Some(200),
            final_url: url.to_string(),
            headers: vec![
                ("Content-Length".to_string(), "5".to_string()),
                (
                    "Content-Type".to_string(),
                    "application/octet-stream".to_string(),
                ),
                (
                    "Content-Disposition".to_string(),
                    "attachment; filename=\"file.bin\"".to_string(),
                ),
            ],
            body: None,
        });
        let download = MockDownloadTransport::new(vec![
            Ok((
                head(
                    401,
                    url,
                    &[(
                        "WWW-Authenticate",
                        "Digest realm=\"download-realm\", nonce=\"download-nonce\", qop=\"auth\", algorithm=MD5",
                    )],
                ),
                Vec::new(),
            )),
            Ok((
                head(200, url, &[("Content-Length", "5")]),
                b"hello".to_vec(),
            )),
        ]);
        let output = temp_output("download-digest-auth");
        let outcome = plugin
            .handle_free(&mut link, &probe, &download, &output)
            .unwrap();
        assert_eq!(outcome.total_bytes, 5);
        assert_eq!(fs::read(&output).unwrap(), b"hello");
        let requests = download.requests();
        assert_eq!(requests.len(), 2);
        assert!(!requests[0]
            .headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case("Authorization")));
        let auth = requests[1]
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("Authorization"))
            .map(|(_, value)| value.clone())
            .unwrap();
        assert!(auth.starts_with("Digest username=\"dl-user\", realm=\"download-realm\""));
        assert!(auth.contains("nonce=\"download-nonce\""));
        assert!(auth.contains("uri=\"/file.bin\""));
        assert!(auth.contains("qop=auth, nc=00000001"));
        assert_eq!(
            plugin
                .get_session_value(&link, SESSION_AUTHORIZATION)
                .and_then(|value| match value {
                    PropertyValue::Str(value) => Some(value),
                    _ => None,
                })
                .as_deref(),
            Some(auth.as_str())
        );
        plugin.put_session_value(&link, None, None);
        let _ = fs::remove_dir_all(output.parent().unwrap());
    }

    #[test]
    fn download_401_set_cookie_updates_rule_and_auth_retry_uses_new_cookie() {
        let url = "https://dl-user:dl-pass@dl-cookie.example.com/file.bin";
        let mut rule = LinkCrawlerRule::new(730_001, RuleKind::DirectHttp);
        rule.set_pattern(Some(r"https://dl-cookie\.example\.com/.*".to_string()));
        rule.set_cookies(Some(vec![vec!["sid".to_string(), "old".to_string()]]));
        rule.set_update_cookies(true);
        register_link_crawler_rule(rule);
        let mut plugin = DirectHttp::default();
        let mut link = DownloadLink::new("file.bin", url, "dl-cookie.example.com");
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        link.set_property(PROPERTY_LCR_ID, PropertyValue::Int(730_001));
        let probe = MockProbeTransport::single(ProbeHttpResponse {
            status: Some(200),
            final_url: url.to_string(),
            headers: vec![
                ("Content-Length".to_string(), "5".to_string()),
                (
                    "Content-Type".to_string(),
                    "application/octet-stream".to_string(),
                ),
                (
                    "Content-Disposition".to_string(),
                    "attachment; filename=\"file.bin\"".to_string(),
                ),
            ],
            body: None,
        });
        let download = MockDownloadTransport::new(vec![
            Ok((
                head(
                    401,
                    url,
                    &[
                        ("WWW-Authenticate", "Basic realm=\"cookie-realm\""),
                        ("Set-Cookie", "sid=fresh; Path=/; Max-Age=3600"),
                        ("Set-Cookie", "extra=1; HttpOnly"),
                    ],
                ),
                Vec::new(),
            )),
            Ok((
                head(200, url, &[("Content-Length", "5")]),
                b"hello".to_vec(),
            )),
        ]);
        let output = temp_output("download-cookie-auth");
        let outcome = plugin
            .handle_free(&mut link, &probe, &download, &output)
            .unwrap();
        assert_eq!(outcome.total_bytes, 5);
        assert_eq!(fs::read(&output).unwrap(), b"hello");
        let requests = download.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0]
                .headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("Cookie"))
                .map(|(_, value)| value.as_str()),
            Some("sid=old")
        );
        assert_eq!(
            requests[1]
                .headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("Cookie"))
                .map(|(_, value)| value.as_str()),
            Some("sid=fresh; extra=1")
        );
        assert!(requests[1]
            .headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case("Authorization")));
        assert!(remove_link_crawler_rule(730_001).is_some());
        plugin.put_session_value(&link, None, None);
        let _ = fs::remove_dir_all(output.parent().unwrap());
    }

    #[test]
    fn get_last_modified_date_prefers_link_timestamp_then_header() {
        let mut link = sample_link("https://dl.example.com/file.bin");
        let response_head = head(
            200,
            "https://dl.example.com/file.bin",
            &[("Last-Modified", "Wed, 21 Oct 2015 07:28:00 GMT")],
        );
        assert_eq!(
            get_last_modified_date(&link, Some(&response_head)),
            Some(httpdate::parse_http_date("Wed, 21 Oct 2015 07:28:00 GMT").unwrap())
        );
        link.set_last_modified_timestamp(1_700_000_000_123);
        assert_eq!(
            get_last_modified_date(&link, Some(&response_head)),
            Some(UNIX_EPOCH + Duration::from_millis(1_700_000_000_123))
        );
        let mut link_without_source = sample_link("https://dl.example.com/file.bin");
        link_without_source.set_last_modified_timestamp(-1);
        assert_eq!(get_last_modified_date(&link_without_source, None), None);
    }

    #[test]
    fn finalize_download_sets_original_or_current_mtime() {
        let last_modified = "Wed, 21 Oct 2015 07:28:00 GMT";
        let expected = httpdate::parse_http_date(last_modified).unwrap();
        let mut plugin = DirectHttp::default();
        plugin.set_use_original_last_modified(true);
        let mut link = sample_link("https://dl.example.com/file.bin");
        let probe = MockProbeTransport::single(probe_ok("5"));
        let download = MockDownloadTransport::new(vec![Ok((
            head(
                200,
                "https://dl.example.com/file.bin",
                &[("Content-Length", "5"), ("Last-Modified", last_modified)],
            ),
            b"hello".to_vec(),
        ))]);
        let output = temp_output("original-mtime");
        plugin
            .handle_free(&mut link, &probe, &download, &output)
            .unwrap();
        assert_eq!(fs::metadata(&output).unwrap().modified().unwrap(), expected);
        let _ = fs::remove_dir_all(output.parent().unwrap());

        // 默认 GeneralSettings.isUseOriginalLastModified=false：写入当前时间。
        let mut plugin = DirectHttp::default();
        let mut link = sample_link("https://dl.example.com/file.bin");
        let probe = MockProbeTransport::single(probe_ok("5"));
        let download = MockDownloadTransport::new(vec![Ok((
            head(
                200,
                "https://dl.example.com/file.bin",
                &[("Content-Length", "5"), ("Last-Modified", last_modified)],
            ),
            b"hello".to_vec(),
        ))]);
        let output = temp_output("current-mtime");
        let before = SystemTime::now() - Duration::from_secs(2);
        plugin
            .handle_free(&mut link, &probe, &download, &output)
            .unwrap();
        let modified = fs::metadata(&output).unwrap().modified().unwrap();
        assert!(modified >= before);
        assert!(modified > expected);
        let _ = fs::remove_dir_all(output.parent().unwrap());

        // DownloadLink.lastModifiedTimestamp 优先于 Last-Modified 头。
        let mut plugin = DirectHttp::default();
        plugin.set_use_original_last_modified(true);
        let mut link = sample_link("https://dl.example.com/file.bin");
        link.set_last_modified_timestamp(1_700_000_000_000);
        let probe = MockProbeTransport::single(probe_ok("5"));
        let download = MockDownloadTransport::new(vec![Ok((
            head(
                200,
                "https://dl.example.com/file.bin",
                &[("Content-Length", "5"), ("Last-Modified", last_modified)],
            ),
            b"hello".to_vec(),
        ))]);
        let output = temp_output("link-mtime");
        plugin
            .handle_free(&mut link, &probe, &download, &output)
            .unwrap();
        assert_eq!(
            fs::metadata(&output).unwrap().modified().unwrap(),
            UNIX_EPOCH + Duration::from_secs(1_700_000_000)
        );
        let _ = fs::remove_dir_all(output.parent().unwrap());
    }
    #[test]
    fn rename_output_retries_then_copy_fallback() {
        let root = std::env::temp_dir().join(format!(
            "qw_jd_rename_retry_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let part = root.join("file.part");
        let out = root.join("file.bin");
        fs::write(&part, b"payload").unwrap();
        // 前 4 次 rename 失败、第 5 次成功：恰好重试 5 次，不进入复制回退。
        let mut rename_calls = 0;
        let mut copy_calls = 0;
        let ok = rename_output_with(
            &part,
            &out,
            5,
            Duration::ZERO,
            |from, to| {
                rename_calls += 1;
                if rename_calls < 5 {
                    Err(std::io::Error::new(std::io::ErrorKind::Other, "locked"))
                } else {
                    fs::rename(from, to)
                }
            },
            |from, to| {
                copy_calls += 1;
                fs::copy(from, to)
            },
        );
        assert!(ok);
        assert_eq!(rename_calls, 5);
        assert_eq!(copy_calls, 0);
        assert_eq!(fs::read(&out).unwrap(), b"payload");
        assert!(!part.exists());

        // 5 次 rename 全失败后走复制回退并删除 part。
        fs::write(&part, b"second").unwrap();
        let mut copy_calls = 0;
        let ok = rename_output_with(
            &part,
            &out,
            5,
            Duration::ZERO,
            |_, _| Err(std::io::Error::new(std::io::ErrorKind::Other, "locked")),
            |from, to| {
                copy_calls += 1;
                fs::copy(from, to)
            },
        );
        assert!(ok);
        assert_eq!(copy_calls, 1);
        assert_eq!(fs::read(&out).unwrap(), b"second");
        assert!(!part.exists());

        // 复制也失败且目标长度不同：删除不完整目标，返回 false。
        fs::write(&part, b"third-longer").unwrap();
        fs::write(&out, b"x").unwrap();
        let ok = rename_output_with(
            &part,
            &out,
            2,
            Duration::ZERO,
            |_, _| Err(std::io::Error::new(std::io::ErrorKind::Other, "locked")),
            |_, _| Err(std::io::Error::new(std::io::ErrorKind::Other, "copy")),
        );
        assert!(!ok);
        assert!(!out.exists());
        assert!(part.exists());
        fs::remove_dir_all(&root).unwrap();
    }
}
