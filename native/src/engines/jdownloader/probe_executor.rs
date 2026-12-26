//! DirectHTTP `requestFileInformation` 的阻塞 HTTP 执行层：把 `connection.rs`/`probe.rs`/
//! `headers.rs` 的纯决策接到可测试的 `ProbeTransport`（生产用 reqwest，单测用内存桩），
//! 覆盖重试、403/405 autoReferer→selfReferer、HEAD→GET 校验、html/pls 跳转、
//! Content-Disposition 文件名、响应头 HashInfo 与元数据落盘。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use std::collections::HashSet;
use std::time::Duration;

use super::connection::PrepareIoAction;
use super::connection::{
    upgrade_http_to_https, PrepareRequestPlan, RequestMethod, SESSION_AUTHORIZATION,
    SESSION_TRUST_HEAD,
};
use super::connection_verifier::ConnectionVerificationInfo;
use super::contract::{link_status, AvailableStatus, DownloadLink, PluginException, PropertyValue};
use super::direct_http::{
    DirectHttp, BYPASS_CLOUDFLARE_BGJ, FIXNAME, IOEXCEPTIONS, PROPERTY_AVOID_HEAD_REQUEST,
    PROPERTY_OPTION_SET, PROPERTY_REQUEST_TYPE, TRY_ALL,
};
use super::headers::{parse_content_range, ResponseHeaders};
use super::plugin::{get_extension_from_connection, parse_disposition_header_auto};
use super::probe::{EmbeddedLinkResult, PlsProbeAction, ProbeIoErrorKind};

/// 与网络解耦的单次 HTTP 响应视图。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProbeHttpResponse {
    pub status: Option<u16>,
    pub final_url: String,
    /// 保序响应头（名称大小写不敏感查询）。
    pub headers: Vec<(String, String)>,
    /// 仅 GET 文本型响应（html/json/pls）读取的响应体。
    pub body: Option<String>,
}

impl ProbeHttpResponse {
    pub fn header_values(&self, name: &str) -> Vec<String> {
        self.headers
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
            .collect()
    }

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

    pub fn content_type(&self) -> Option<String> {
        self.header_first("content-type")
    }

    pub fn url_or<'a>(&'a self, fallback: &'a str) -> &'a str {
        if self.final_url.is_empty() {
            fallback
        } else {
            &self.final_url
        }
    }
}

/// 传输错误分类（Connect/UnknownHost 触发上游超过 2 次后 ERROR_FILE_NOT_FOUND）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeTransportError {
    pub kind: ProbeIoErrorKind,
    pub message: Option<String>,
}

impl ProbeTransportError {
    pub fn other(message: impl Into<String>) -> Self {
        Self {
            kind: ProbeIoErrorKind::Other,
            message: Some(message.into()),
        }
    }
}

pub trait ProbeTransport {
    fn execute(&self, plan: &PrepareRequestPlan) -> Result<ProbeHttpResponse, ProbeTransportError>;

    /// 对应 `handleRateLimit` 中的 `sleep(waitSeconds * 1000l, downloadLink)`；
    /// 测试桩可覆盖以记录等待而不真正阻塞。
    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }

    /// 代理层失败后由执行层立即中断重试循环，任务层读取并写入会话封禁表。
    fn peek_proxy_failure(&self) -> Option<super::proxy::ProxyFailureKind> {
        None
    }
}

/// 默认生产传输：reqwest 阻塞客户端，自动跟随重定向。
pub struct ReqwestProbeTransport {
    client: reqwest::blocking::Client,
    uses_proxy: bool,
    proxy_failure: std::sync::Arc<std::sync::Mutex<Option<super::proxy::ProxyFailureKind>>>,
}

impl ReqwestProbeTransport {
    pub fn new() -> Result<Self, String> {
        Self::with_proxy(None)
    }

    /// 使用 `ProxyController` 选出的代理创建传输；`None` 等同直连。
    pub fn with_proxy(proxy: Option<&super::proxy::HttpProxy>) -> Result<Self, String> {
        let mut builder = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::limited(10))
            .timeout(Duration::from_secs(120))
            .connect_timeout(Duration::from_secs(30));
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

impl ProbeTransport for ReqwestProbeTransport {
    fn execute(&self, plan: &PrepareRequestPlan) -> Result<ProbeHttpResponse, ProbeTransportError> {
        // 对应 Browser 的全局请求间隔：真正发请求前按主机预留时间槽并等待。
        if let Some(host) = url::Url::parse(&plan.url)
            .ok()
            .and_then(|url| url.host_str().map(ToString::to_string))
        {
            let delay = DirectHttp::reserve_global_request_slot(&host);
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
        }
        let method = match plan.method {
            RequestMethod::Head => reqwest::Method::HEAD,
            RequestMethod::Get => reqwest::Method::GET,
            RequestMethod::Post => reqwest::Method::POST,
        };
        let mut request = self.client.request(method, &plan.url);
        for (name, value) in &plan.headers {
            request = request.header(name, value);
        }
        if let Some(post_data) = &plan.post_data {
            request = request.body(post_data.clone());
        }
        let mut response = request.send().map_err(|error| {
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
        let headers: Vec<(String, String)> = response
            .headers()
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_string(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                )
            })
            .collect();
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let body_needed = plan.method != RequestMethod::Head
            && content_type.starts_with("text/html")
            || plan.method != RequestMethod::Head && content_type.starts_with("application/json")
            || plan.method != RequestMethod::Head && content_type.starts_with("application/pls");
        let body = if body_needed {
            response.text().ok()
        } else {
            None
        };
        Ok(ProbeHttpResponse {
            status,
            final_url,
            headers,
            body,
        })
    }

    fn peek_proxy_failure(&self) -> Option<super::proxy::ProxyFailureKind> {
        ReqwestProbeTransport::peek_proxy_failure(self)
    }
}

struct PendingHeadValidation {
    head_final_name: Option<String>,
    head_fixname: Option<String>,
    head_file_size: i64,
    prefer_head_before: bool,
}

fn force_get_next(options: &mut HashSet<String>, link: &mut DownloadLink) {
    if link
        .get_string_property(PROPERTY_REQUEST_TYPE, None)
        .as_deref()
        == Some("HEAD")
    {
        link.remove_property(PROPERTY_REQUEST_TYPE);
    }
    options.insert(PROPERTY_AVOID_HEAD_REQUEST.to_string());
}

fn url_path_of(url: &str) -> String {
    url::Url::parse(url)
        .map(|parsed| parsed.path().to_string())
        .unwrap_or_else(|_| url.split(['?', '#']).next().unwrap_or("").to_string())
}

fn find_video_mp4_source(page: &str) -> Option<String> {
    let regex = regex::Regex::new(r#"source type="video/mp4"\s*src="(https?://.*)""#).ok()?;
    regex
        .captures(page)
        .and_then(|captures| captures.get(1))
        .map(|value| value.as_str().to_string())
}

fn parse_html_refresh(page: &str, base_url: &str) -> Option<String> {
    let regex = regex::Regex::new(
        r#"(?is)<meta[^>]*http-equiv\s*=\s*["']?refresh["']?[^>]*content\s*=\s*["']([^"']*)["']"#,
    )
    .ok()?;
    let content = regex
        .captures(page)
        .and_then(|captures| captures.get(1))
        .map(|value| value.as_str().to_string())
        .or_else(|| {
            let regex = regex::Regex::new(
                r#"(?is)<meta[^>]*content\s*=\s*["']([^"']*)["'][^>]*http-equiv\s*=\s*["']?refresh["']?"#,
            )
            .ok()?;
            regex
                .captures(page)
                .and_then(|captures| captures.get(1))
                .map(|value| value.as_str().to_string())
        })?;
    let lower = content.to_ascii_lowercase();
    let index = lower.find("url=")?;
    let raw = content[index + 4..]
        .trim()
        .trim_matches('"')
        .trim_matches('\'');
    if raw.is_empty() {
        return None;
    }
    url::Url::parse(base_url)
        .ok()
        .and_then(|base| base.join(raw).ok())
        .map(|url| url.to_string())
        .or_else(|| url::Url::parse(raw).ok().map(|url| url.to_string()))
}

impl DirectHttp {
    /// 对应 `requestFileInformation` 中 `prepareConnection` 后的 `handleRateLimit`：
    /// 429 时解析 `Retry-After`、写入全局请求间隔；短等待（<5 秒）休眠后仅重试一次
    /// prepareConnection，仍 429 则抛 `ERROR_HOSTER_TEMPORARILY_UNAVAILABLE`
    /// (`Error 429 rate limit reached`, 5 分钟冷却)。
    fn execute_plan_with_rate_limit<T: ProbeTransport>(
        &self,
        link: &DownloadLink,
        options: &HashSet<String>,
        transport: &T,
        mut plan: PrepareRequestPlan,
    ) -> Result<
        (
            RequestMethod,
            PrepareRequestPlan,
            Result<ProbeHttpResponse, ProbeTransportError>,
        ),
        PluginException,
    > {
        let mut slept_retry = false;
        loop {
            let method = plan.method;
            let result = transport.execute(&plan);
            if let Some(failure) = transport.peek_proxy_failure() {
                return Err(PluginException::with_message(
                    link_status::ERROR_RETRY,
                    format!("proxy failure: {}", failure.as_str()),
                ));
            }
            let is_429 = matches!(&result, Ok(response) if response.status == Some(429));
            if !is_429 {
                return Ok((method, plan, result));
            }
            let retry_after = match &result {
                Ok(response) => response.header_first("retry-after"),
                Err(_) => None,
            };
            // 探针在 LinkChecker 上下文运行，不属于 SingleDownloadController。
            let decision = DirectHttp::retry_after_decision(retry_after.as_deref(), false);
            let host = self.resolve_host(link, None, true);
            DirectHttp::set_request_interval_limit_global(
                &host,
                true,
                decision.request_interval_ms,
            );
            if slept_retry || !decision.sleep_allowed {
                return Err(DirectHttp::rate_limit_exceeded_exception());
            }
            transport.sleep(Duration::from_millis(decision.sleep_ms));
            slept_retry = true;
            plan = self.plan_prepare_connection(link, options)?;
        }
    }

    fn execute_prepare_round<T: ProbeTransport>(
        &mut self,
        link: &mut DownloadLink,
        options: &mut HashSet<String>,
        transport: &T,
        io_exceptions: i32,
    ) -> Result<(RequestMethod, PrepareRequestPlan, ProbeHttpResponse), PluginException> {
        let mut round = 0;
        loop {
            round += 1;
            if round > 10 {
                return Err(PluginException::new(
                    link_status::ERROR_TEMPORARILY_UNAVAILABLE,
                ));
            }
            let plan = self.plan_prepare_connection(link, options)?;
            let (method, plan, result) =
                self.execute_plan_with_rate_limit(link, options, transport, plan)?;
            match result {
                Ok(response) => {
                    let cookie_url = response.url_or(&plan.url).to_string();
                    self.apply_response_cookie_updates(link, &cookie_url, &response.headers);
                    if response.status == Some(401) {
                        let authorization = plan
                            .headers
                            .iter()
                            .find(|(key, _)| key.eq_ignore_ascii_case("Authorization"))
                            .map(|(_, value)| value.clone());
                        let session_auth = self
                            .get_session_value(link, SESSION_AUTHORIZATION)
                            .and_then(|value| match value {
                                PropertyValue::Str(value) => Some(value),
                                _ => None,
                            });
                        let sent_session_auth = session_auth
                            .as_deref()
                            .is_some_and(|auth| authorization.as_deref() == Some(auth));
                        let www_headers: Vec<String> = response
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
                        let auth_realm = digest_challenge
                            .as_ref()
                            .map(|challenge| challenge.realm.clone())
                            .or_else(|| {
                                www_headers
                                    .iter()
                                    .find_map(|header| DirectHttp::parse_basic_realm(header))
                            });
                        let mut allow_auth_retry = authorization.is_none();
                        if sent_session_auth {
                            // 已发送会话凭据仍被拒绝，清除会话避免后续请求携带失效凭据。
                            self.put_session_value(link, Some(SESSION_AUTHORIZATION), None);
                            // Digest nonce 过期（stale=true）允许用新 nonce 重算一次。
                            if digest_challenge
                                .as_ref()
                                .is_some_and(|challenge| challenge.stale)
                            {
                                allow_auth_retry = true;
                            }
                        }
                        if allow_auth_retry {
                            if let Some((username, password)) =
                                self.resolve_credentials(link, &plan.url, auth_realm.as_deref())
                            {
                                if let Some(challenge) = digest_challenge.as_ref() {
                                    let uri = DirectHttp::digest_request_uri(&plan.url);
                                    let cnonce = DirectHttp::next_digest_cnonce();
                                    // Digest response 绑定请求方法；HEAD 挑战后改走 GET，使探测得到的
                                    // Authorization 可直接复用于后续 GET 下载，避免方法不一致被 401。
                                    let mut digest_method = method;
                                    if digest_method == RequestMethod::Head {
                                        force_get_next(options, link);
                                        digest_method = RequestMethod::Get;
                                    }
                                    if let Some(auth) = DirectHttp::digest_authorization(
                                        challenge,
                                        &username,
                                        &password,
                                        digest_method.as_str(),
                                        &uri,
                                        &cnonce,
                                        1,
                                    ) {
                                        self.put_session_value(
                                            link,
                                            Some(SESSION_AUTHORIZATION),
                                            Some(PropertyValue::Str(auth)),
                                        );
                                        continue;
                                    }
                                }
                                if authorization.is_none() && basic_challenge {
                                    let auth =
                                        DirectHttp::basic_authorization(&username, &password);
                                    self.put_session_value(
                                        link,
                                        Some(SESSION_AUTHORIZATION),
                                        Some(PropertyValue::Str(auth)),
                                    );
                                    continue;
                                }
                            }
                        }
                    }
                    if let Some(status) = response.status {
                        match self.classify_prepare_response(link, options, method, status) {
                            super::connection::PrepareResponseAction::Return => {
                                return Ok((method, plan, response));
                            }
                            super::connection::PrepareResponseAction::RetrySameMethod => {
                                continue;
                            }
                            super::connection::PrepareResponseAction::RetryGet => {
                                force_get_next(options, link);
                                continue;
                            }
                        }
                    }
                    return Ok((method, plan, response));
                }
                Err(error) => match Self::prepare_io_error_action(method, &plan.url) {
                    PrepareIoAction::TryGet {
                        upgrade_https_on_failure,
                    } => {
                        let mut get_plan = plan.clone();
                        get_plan.method = RequestMethod::Get;
                        get_plan.post_data = None;
                        let (_, get_plan, get_result) =
                            self.execute_plan_with_rate_limit(link, options, transport, get_plan)?;
                        match get_result {
                            Ok(response) => {
                                self.remember_head_fallback_to_get(link);
                                return Ok((RequestMethod::Get, get_plan, response));
                            }
                            Err(get_error) => {
                                if upgrade_https_on_failure {
                                    if let Some(upgraded) = upgrade_http_to_https(&plan.url) {
                                        self.set_download_url(&upgraded, Some(link))?;
                                        continue;
                                    }
                                }
                                return Err(self.handle_probe_io_exception(
                                    link,
                                    io_exceptions,
                                    false,
                                    get_error.kind,
                                    get_error.message.as_deref(),
                                ));
                            }
                        }
                    }
                    PrepareIoAction::UpgradeHttps => {
                        if let Some(upgraded) = upgrade_http_to_https(&plan.url) {
                            self.set_download_url(&upgraded, Some(link))?;
                            continue;
                        }
                        return Err(self.handle_probe_io_exception(
                            link,
                            io_exceptions,
                            false,
                            error.kind,
                            error.message.as_deref(),
                        ));
                    }
                    PrepareIoAction::Propagate => {
                        return Err(self.handle_probe_io_exception(
                            link,
                            io_exceptions,
                            false,
                            error.kind,
                            error.message.as_deref(),
                        ));
                    }
                },
            }
        }
    }

    /// 对应 `requestFileInformation(downloadLink, 0, optionSet)` 的阻塞执行层。
    pub fn probe_request_file_information<T: ProbeTransport>(
        &mut self,
        link: &mut DownloadLink,
        transport: &T,
    ) -> Result<AvailableStatus, PluginException> {
        let mut options = Self::get_option_set(link);
        // 对应上游 requestFileInformation 开头的 `applyRateLimits(downloadLink, br)`。
        for rule in self.apply_rate_limits(link) {
            DirectHttp::set_request_interval_limit_global(
                &rule.host,
                rule.include_subdomain,
                rule.interval_ms,
            );
        }
        let pre_set_final_name = link.get_final_file_name().map(ToString::to_string);
        let pre_set_fixname = link.get_string_property(FIXNAME, None);
        let io_exceptions = link.get_integer_property(IOEXCEPTIONS, 0);
        link.remove_property(IOEXCEPTIONS);
        let mut retry: i32 = 0;
        let mut pending_head: Option<PendingHeadValidation> = None;
        loop {
            if link.get_boolean_property("OFFLINE", false)
                || link.get_boolean_property("offline", false)
                || retry == 5
            {
                return Err(PluginException::new(link_status::ERROR_FILE_NOT_FOUND));
            }
            let (method, plan, response) =
                self.execute_prepare_round(link, &mut options, transport, io_exceptions)?;
            // 对应上游 requestFileInformation 中 `server.matches("(?i).*Apache/2.2.22.*")`：
            // 该版本对开放结尾 Range 有兼容问题，后续统一避免开放式 Range 请求。
            if response
                .header_first("server")
                .is_some_and(|server| server.to_ascii_lowercase().contains("apache/2.2.22"))
            {
                options.insert("avoidOpenRange".to_string());
            }
            let status = response.status;
            let response_url = response.url_or(&plan.url).to_string();
            let verification_info = ConnectionVerificationInfo {
                url: &response_url,
                status,
                headers: &response.headers,
            };
            let mut verified_plugins = std::collections::HashSet::new();
            let verify_downloadable =
                self.verify_downloadable_content(&mut verified_plugins, &verification_info);

            let content_type = response.content_type();
            let content_type_lower = content_type.as_deref().unwrap_or("").to_ascii_lowercase();
            let disposition = parse_disposition_header_auto(
                response.header_first("content-disposition").as_deref(),
            );
            let disposition_present = disposition.is_some();
            let disposition_filename = disposition
                .as_ref()
                .and_then(|header| header.filename.clone());
            let url_path = url_path_of(&response_url);

            // 对应 upstream `requestFileInformation` 中 `handleRateLimit` 之后的提前重试：
            // `retryConnection(...) || (image && length < 1024) || filename contains "expired"`，
            // 且存在 POSSIBLE_URLPARAM 或当前为 HEAD 时，follow 旧连接后：
            // - 有 POSSIBLE_URLPARAM：拼到当前下载 URL 并清除属性；
            // - 否则 HEAD：setPreferHeadRequest(optionSet, false) 改走 GET；
            // 然后重新 prepareConnection + handleRateLimit。与上游一致，这里不增加 retry 计数。
            let connection_length =
                parse_content_range(response.header_first("content-range").as_deref())
                    .map(|range| {
                        if range[2] >= 0 {
                            range[2]
                        } else {
                            response.content_length()
                        }
                    })
                    .unwrap_or_else(|| response.content_length());
            let connection_filename = disposition_filename
                .clone()
                .or_else(|| super::plugin::extract_file_name_from_url(Some(&response_url)));
            let early_retry = DirectHttp::retry_connection(
                link,
                status.unwrap_or(0),
                method == RequestMethod::Head,
                verify_downloadable,
            ) || (content_type.as_deref().unwrap_or("").contains("image")
                && connection_length < 1024)
                || connection_filename
                    .as_deref()
                    .is_some_and(|name| name.to_ascii_lowercase().contains("expired"));
            let possible_params = DirectHttp::get_possible_url_params(link);
            if early_retry && (possible_params.is_some() || method == RequestMethod::Head) {
                if let Some(params) = possible_params {
                    let new_url = format!("{}{}", self.get_download_url(link)?, params);
                    link.remove_property(super::direct_http::POSSIBLE_URLPARAM);
                    self.set_download_url(&new_url, Some(link))?;
                    continue;
                }
                DirectHttp::set_prefer_head_request(Some(&mut options), false);
                continue;
            }

            if status == Some(401) {
                if response.header_first("www-authenticate").is_none() {
                    return Err(PluginException::new(link_status::ERROR_FILE_NOT_FOUND));
                }
                return Err(PluginException::with_message(
                    link_status::ERROR_FATAL,
                    "HTTP 401 authentication required",
                ));
            }
            DirectHttp::classify_probe_response_code(status, verify_downloadable)?;

            // application/pls + .mp3 分支（先于元数据处理）。
            let is_pls_content = content_type_lower.starts_with("application/pls");
            if is_pls_content && url_path.to_ascii_lowercase().ends_with(".mp3") {
                if method == RequestMethod::Head {
                    force_get_next(&mut options, link);
                    retry += 1;
                    continue;
                }
                let action = Self::classify_pls_probe(
                    content_type.as_deref(),
                    &url_path,
                    response.body.as_deref().unwrap_or(""),
                    self.has_custom_download_url(),
                );
                match action {
                    PlsProbeAction::FollowMp3(mp3_url) => {
                        self.set_download_url(&mp3_url, None)?;
                        retry += 1;
                        continue;
                    }
                    PlsProbeAction::FileNotFound => {
                        return Err(PluginException::new(link_status::ERROR_FILE_NOT_FOUND));
                    }
                    PlsProbeAction::Continue => {}
                }
            }

            // 对应 `length == 0 && RequestMethod.HEAD`：改走 GET 重新探测。
            if method == RequestMethod::Head && response.content_length() == 0 {
                force_get_next(&mut options, link);
                retry += 1;
                continue;
            }

            // 对应 `urlConnection.getHeaderField("cf-bgj") != null && !hasProperty(BYPASS_CLOUDFLARE_BGJ)`：
            // 标记 BGJ 绕过；HEAD 时顺带降级为 GET，然后重新探测。
            if response.header_first("cf-bgj").is_some()
                && link.get_property(BYPASS_CLOUDFLARE_BGJ).is_none()
            {
                if method == RequestMethod::Head {
                    force_get_next(&mut options, link);
                }
                link.set_property(BYPASS_CLOUDFLARE_BGJ, PropertyValue::Bool(true));
                retry += 1;
                continue;
            }

            // 对应上游 streamMod 探测：`X-Mod-H264-Streaming` / `x-swarmify` 头，或 206
            // 返回范围短于完整长度时标记 `limitedRangeLength`；首次发现写入属性并重探。
            let mut stream_mod = response.headers.iter().find_map(|(key, _)| {
                if key.eq_ignore_ascii_case("X-Mod-H264-Streaming")
                    || key.to_ascii_lowercase().starts_with("x-mod-h264-streaming")
                {
                    Some(key.clone())
                } else if key.eq_ignore_ascii_case("x-swarmify")
                    || key.to_ascii_lowercase().starts_with("x-swarmify")
                {
                    Some(key.clone())
                } else {
                    None
                }
            });
            if status == Some(206) {
                if let Some(range) =
                    parse_content_range(response.header_first("content-range").as_deref())
                {
                    if range[2] >= 0 && range[1] < range[2] - 1 {
                        stream_mod = Some("limitedRangeLength".to_string());
                    }
                }
            }
            if let Some(stream_mod) = stream_mod {
                if link.get_property("streamMod").is_none() {
                    link.set_property("streamMod", PropertyValue::Str(stream_mod));
                    if method == RequestMethod::Head {
                        force_get_next(&mut options, link);
                    }
                    retry += 1;
                    continue;
                }
            }

            // text/html / application/json 且无 Content-Disposition：解析跳转/嵌入链接。
            // 绑定了 DIRECTHTTP LinkCrawlerRule 的链接与 `tryall` 一样跳过 HTML 拦截。
            let html_like = content_type_lower.starts_with("text/html")
                || content_type_lower.starts_with("application/json");
            if html_like
                && !disposition_present
                && !link.get_boolean_property(TRY_ALL, false)
                && self.get_direct_http_rule(link).is_none()
            {
                if method == RequestMethod::Head {
                    force_get_next(&mut options, link);
                    retry += 1;
                    continue;
                }
                let page_content = response.body.as_deref().unwrap_or("");
                if response_url.to_ascii_lowercase().ends_with("mp4") {
                    if let Some(video_url) = find_video_mp4_source(page_content) {
                        if !self.has_custom_download_url() {
                            self.set_download_url(&video_url, None)?;
                            link.set_string_set_property(PROPERTY_OPTION_SET, options);
                            return Ok(AvailableStatus::True);
                        }
                    }
                }
                if self.has_custom_download_url() {
                    return Err(PluginException::new(link_status::ERROR_FILE_NOT_FOUND));
                }
                if let Some(refresh_url) = parse_html_refresh(page_content, &response_url) {
                    self.set_download_url(&refresh_url, None)?;
                    retry += 1;
                    continue;
                }
                let embedded_links = Self::find_urls(page_content);
                let original_url = self.get_download_url(link)?;
                let possible_params = Self::get_possible_url_params(link);
                match Self::select_embedded_link(
                    &original_url,
                    &embedded_links,
                    possible_params.as_deref(),
                ) {
                    EmbeddedLinkResult::Found(embedded_link) => {
                        self.set_download_url(&embedded_link, Some(link))?;
                        retry += 1;
                        continue;
                    }
                    EmbeddedLinkResult::RetryWithUrlParams(new_url) => {
                        link.remove_property(super::direct_http::POSSIBLE_URLPARAM);
                        self.set_download_url(&new_url, Some(link))?;
                        retry += 1;
                        continue;
                    }
                    EmbeddedLinkResult::FileNotFound => {
                        return Err(PluginException::new(link_status::ERROR_FILE_NOT_FOUND));
                    }
                }
            }

            let response_headers = ResponseHeaders {
                x_goog_hash: response.header_values("x-goog-hash"),
                x_amz_meta_md5_hash: response.header_values("x-amz-meta-md5-hash"),
                content_encoding: response.header_first("content-encoding"),
                request_range_header: plan
                    .headers
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case("range"))
                    .map(|(_, value)| value.clone()),
                has_x_mod_h264_streaming: response.header_first("x-mod-h264-streaming").is_some(),
                response_range: parse_content_range(
                    response.header_first("content-range").as_deref(),
                ),
                content_length: response.content_length(),
                is_ok: matches!(status, Some(200 | 206)),
                content_sha1: response.header_first("content-sha1"),
                content_md5: response.header_first("content-md5"),
            };
            let complete_length = response_headers.complete_content_length(false);
            let connection_hash_info = response_headers.hash_info_from_headers();
            let connection_extension = get_extension_from_connection(
                disposition_filename.as_deref(),
                content_type.as_deref(),
                Some(url_path.as_str()),
            );
            self.apply_probe_metadata(
                link,
                complete_length,
                connection_hash_info,
                response_headers.content_encoding.as_deref(),
                response_headers.has_x_mod_h264_streaming,
            );
            self.apply_probe_file_name(
                link,
                &response_url,
                disposition_present,
                disposition_filename.as_deref(),
                connection_extension.as_deref(),
            );
            let last_referer = plan
                .headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("referer"))
                .map(|(_, value)| value.clone());
            let allow_origin = response.header_first("access-control-allow-origin");
            let accept_ranges = response.header_first("accept-ranges");
            self.apply_probe_response_headers(
                link,
                last_referer.as_deref(),
                allow_origin.as_deref(),
                accept_ranges.as_deref(),
            );

            if method == RequestMethod::Head {
                let trust_session = matches!(
                    self.get_session_value(link, SESSION_TRUST_HEAD),
                    Some(PropertyValue::Bool(true))
                );
                let has_stored_request_type = link
                    .get_string_property(PROPERTY_REQUEST_TYPE, None)
                    .is_some();
                if !trust_session && !has_stored_request_type {
                    let pending = PendingHeadValidation {
                        head_final_name: link.get_final_file_name().map(ToString::to_string),
                        head_fixname: link.get_string_property(FIXNAME, None),
                        head_file_size: link.get_verified_file_size(),
                        prefer_head_before: DirectHttp::is_prefer_head_request(Some(&options)),
                    };
                    match &pre_set_final_name {
                        Some(value) => {
                            link.set_final_file_name(value.clone());
                        }
                        None => {
                            link.clear_final_file_name();
                        }
                    }
                    match &pre_set_fixname {
                        Some(value) => {
                            link.set_property(FIXNAME, PropertyValue::Str(value.clone()));
                        }
                        None => link.remove_property(FIXNAME),
                    }
                    link.set_verified_file_size(-1);
                    force_get_next(&mut options, link);
                    pending_head = Some(pending);
                    retry += 1;
                    continue;
                }
            } else if let Some(pending) = pending_head.take() {
                let mut trust = true;
                if pending.head_file_size != link.get_verified_file_size() {
                    trust = false;
                }
                if pre_set_final_name.is_none()
                    && pending.head_final_name.as_deref() != link.get_final_file_name()
                {
                    trust = false;
                }
                if pending.prefer_head_before {
                    options.remove(PROPERTY_AVOID_HEAD_REQUEST);
                } else {
                    options.insert(PROPERTY_AVOID_HEAD_REQUEST.to_string());
                }
                if trust {
                    link.set_property(
                        PROPERTY_REQUEST_TYPE,
                        PropertyValue::Str("HEAD".to_string()),
                    );
                    link.set_verified_file_size(pending.head_file_size);
                    if pre_set_final_name.is_none() {
                        if let Some(name) = pending.head_final_name {
                            link.set_final_file_name(name);
                        }
                    }
                    if pre_set_fixname.is_none() {
                        match pending.head_fixname {
                            Some(name) => {
                                link.set_property(FIXNAME, PropertyValue::Str(name));
                            }
                            None => link.remove_property(FIXNAME),
                        }
                    }
                    self.put_session_value(
                        link,
                        Some(SESSION_TRUST_HEAD),
                        Some(PropertyValue::Bool(true)),
                    );
                } else {
                    link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
                    self.put_session_value(
                        link,
                        Some(SESSION_TRUST_HEAD),
                        Some(PropertyValue::Bool(false)),
                    );
                }
            } else {
                link.set_property(
                    PROPERTY_REQUEST_TYPE,
                    PropertyValue::Str(method.as_str().to_string()),
                );
            }
            link.set_string_set_property(PROPERTY_OPTION_SET, options);
            return Ok(AvailableStatus::True);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::jdownloader::connection::{OPEN_RANGE_HEADER_NAME, SESSION_TRUST_HEAD};
    use crate::engines::jdownloader::direct_http::{
        PROPERTY_AUTO_REFERER, PROPERTY_DISABLE_PREFIX, PROPERTY_ENABLE_PREFIX,
    };
    use crate::engines::jdownloader::link_crawler_rule::{
        get_link_crawler_rule, register_link_crawler_rule, remove_link_crawler_rule,
        LinkCrawlerRule, RuleKind, PROPERTY_LCR_ID,
    };
    use std::cell::RefCell;

    struct MockTransport {
        responses: RefCell<Vec<Result<ProbeHttpResponse, ProbeTransportError>>>,
        requests: RefCell<Vec<PrepareRequestPlan>>,
        sleeps: RefCell<Vec<Duration>>,
    }

    impl MockTransport {
        fn new(responses: Vec<Result<ProbeHttpResponse, ProbeTransportError>>) -> Self {
            Self {
                responses: RefCell::new(responses.into_iter().rev().collect()),
                requests: RefCell::new(Vec::new()),
                sleeps: RefCell::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<PrepareRequestPlan> {
            self.requests.borrow().clone()
        }

        fn sleeps(&self) -> Vec<Duration> {
            self.sleeps.borrow().clone()
        }
    }

    impl ProbeTransport for MockTransport {
        fn execute(
            &self,
            plan: &PrepareRequestPlan,
        ) -> Result<ProbeHttpResponse, ProbeTransportError> {
            self.requests.borrow_mut().push(plan.clone());
            self.responses
                .borrow_mut()
                .pop()
                .unwrap_or_else(|| Err(ProbeTransportError::other("no mock response")))
        }

        fn sleep(&self, duration: Duration) {
            self.sleeps.borrow_mut().push(duration);
        }
    }

    fn response(
        status: u16,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> ProbeHttpResponse {
        ProbeHttpResponse {
            status: Some(status),
            final_url: url.to_string(),
            headers: headers
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
            body: body.map(ToString::to_string),
        }
    }

    #[test]
    fn get_probe_applies_metadata_filename_hash_and_headers() {
        let mut plugin = DirectHttp::default();
        let mut link = DownloadLink::new(
            "fallback.bin",
            "https://get-probe.example.com/download?id=1",
            "get-probe.example.com",
        );
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        link.set_property(
            "Referer",
            PropertyValue::Str("https://ref.example/".to_string()),
        );
        let transport = MockTransport::new(vec![Ok(response(
            200,
            "https://get-probe.example.com/download?id=1",
            &[
                ("Content-Length", "5"),
                ("Content-Type", "video/mp4"),
                (
                    "Content-Disposition",
                    "attachment; filename*=UTF-8''%E4%B8%AD%E6%96%87.mp4",
                ),
                ("Content-MD5", "XUFAKrxLKna5cZ2REBfFkg=="),
                ("Accept-Ranges", "none"),
                ("Access-Control-Allow-Origin", "*"),
            ],
            None,
        ))]);
        let status = plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap();
        assert_eq!(status, AvailableStatus::True);
        assert_eq!(link.get_final_file_name(), Some("中文.mp4"));
        assert_eq!(
            link.get_string_property(FIXNAME, None).as_deref(),
            Some("中文.mp4")
        );
        assert_eq!(link.get_download_size(), 5);
        assert_eq!(link.get_verified_file_size(), 5);
        assert_eq!(
            link.get_hash_info().unwrap().hash(),
            "5d41402abc4b2a76b9719d911017c592"
        );
        // `HASHINFO` 只序列化 TYPE|trust|forced|hash，上游 `ConnectionHashInfo`
        // 子类在写入属性再读回后同样退化为普通 HashInfo。
        assert!(!link.get_hash_info().unwrap().is_connection_hash());
        assert_eq!(
            link.get_string_property(PROPERTY_REQUEST_TYPE, None)
                .as_deref(),
            Some("GET")
        );
        assert_eq!(
            link.get_string_property("lastRefURL", None).as_deref(),
            Some("https://ref.example/")
        );
        assert_eq!(
            link.get_string_property("allowOrigin", None).as_deref(),
            Some("*")
        );
        assert!(link.get_boolean_property(super::super::direct_http::NORESUME, false));
        let requests = transport.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, RequestMethod::Get);
        assert!(requests[0]
            .headers
            .get("Referer")
            .is_some_and(|value| value == "https://ref.example/"));
    }

    #[test]
    fn get_probe_auto_decodes_percent_encoded_disposition_filename() {
        let mut plugin = DirectHttp::default();
        let mut link = DownloadLink::new(
            "fallback.bin",
            "https://auto-decode.example.com/download",
            "auto-decode.example.com",
        );
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        let transport = MockTransport::new(vec![Ok(response(
            200,
            "https://auto-decode.example.com/download",
            &[
                ("Content-Length", "5"),
                ("Content-Type", "application/octet-stream"),
                ("Content-Disposition", "attachment; filename=\"caf%E9.txt\""),
            ],
            None,
        ))]);
        let status = plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap();
        assert_eq!(status, AvailableStatus::True);
        // Plugin.parseDispositionHeader 自动按最匹配编码（cp1251）修百分号文件名。
        assert_eq!(link.get_final_file_name(), Some("cafй.txt"));
        assert_eq!(
            link.get_string_property(FIXNAME, None).as_deref(),
            Some("cafй.txt")
        );
    }

    #[test]
    fn head_validation_fetches_get_and_restores_head_when_matching() {
        let mut plugin = DirectHttp::default();
        let mut link = DownloadLink::new(
            "fallback",
            "https://head-validate-match.example.com/file",
            "head-validate-match.example.com",
        );
        let headers = [
            ("Content-Length", "5"),
            ("Content-Type", "video/mp4"),
            ("Content-Disposition", "attachment; filename=\"clip.mp4\""),
        ];
        let transport = MockTransport::new(vec![
            Ok(response(
                200,
                "https://head-validate-match.example.com/file",
                &headers,
                None,
            )),
            Ok(response(
                200,
                "https://head-validate-match.example.com/file",
                &headers,
                None,
            )),
        ]);
        let status = plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap();
        assert_eq!(status, AvailableStatus::True);
        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, RequestMethod::Head);
        assert_eq!(requests[1].method, RequestMethod::Get);
        assert_eq!(link.get_final_file_name(), Some("clip.mp4"));
        assert_eq!(link.get_verified_file_size(), 5);
        assert_eq!(
            link.get_string_property(PROPERTY_REQUEST_TYPE, None)
                .as_deref(),
            Some("HEAD")
        );
        assert!(matches!(
            plugin.get_session_value(&link, SESSION_TRUST_HEAD),
            Some(PropertyValue::Bool(true))
        ));
        plugin.put_session_value(&link, None, None);
    }

    #[test]
    fn head_validation_mismatch_prefers_get_results() {
        let mut plugin = DirectHttp::default();
        let mut link = DownloadLink::new(
            "fallback",
            "https://head-mismatch.example.com/file",
            "head-mismatch.example.com",
        );
        let transport = MockTransport::new(vec![
            Ok(response(
                200,
                "https://head-mismatch.example.com/file",
                &[
                    ("Content-Length", "5"),
                    ("Content-Type", "video/mp4"),
                    ("Content-Disposition", "attachment; filename=\"clip.mp4\""),
                ],
                None,
            )),
            Ok(response(
                200,
                "https://head-mismatch.example.com/file",
                &[
                    ("Content-Length", "6"),
                    ("Content-Type", "video/mp4"),
                    ("Content-Disposition", "attachment; filename=\"clip.mp4\""),
                ],
                None,
            )),
        ]);
        plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap();
        assert_eq!(link.get_verified_file_size(), 6);
        assert_eq!(link.get_download_size(), 6);
        assert_eq!(
            link.get_string_property(PROPERTY_REQUEST_TYPE, None)
                .as_deref(),
            Some("GET")
        );
        assert!(matches!(
            plugin.get_session_value(&link, SESSION_TRUST_HEAD),
            Some(PropertyValue::Bool(false))
        ));
        plugin.put_session_value(&link, None, None);
    }

    #[test]
    fn html_probe_follows_embedded_link_and_refresh() {
        let mut plugin = DirectHttp::default();
        let mut link = DownloadLink::new(
            "page.html",
            "https://html-embed.example.com/page",
            "html-embed.example.com",
        );
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        let transport = MockTransport::new(vec![
            Ok(response(
                200,
                "https://html-embed.example.com/page",
                &[("Content-Type", "text/html; charset=utf-8")],
                Some(r#"<a href="https://cdn.example/file.bin">download</a>"#),
            )),
            Ok(response(
                200,
                "https://cdn.example/file.bin",
                &[
                    ("Content-Length", "1234"),
                    ("Content-Type", "application/octet-stream"),
                    ("Content-Disposition", "attachment; filename=\"file.bin\""),
                ],
                None,
            )),
        ]);
        plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap();
        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].url, "https://html-embed.example.com/page");
        assert_eq!(requests[1].url, "https://cdn.example/file.bin");
        assert_eq!(link.get_final_file_name(), Some("file.bin"));
        assert_eq!(link.get_verified_file_size(), 1234);

        let mut plugin2 = DirectHttp::default();
        let mut link2 = DownloadLink::new(
            "page.html",
            "https://html-refresh.example.com/start",
            "html-refresh.example.com",
        );
        link2.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        let refresh_page =
            r#"<meta http-equiv="refresh" content="0; url=https://cdn.example/real.zip">"#;
        let transport2 = MockTransport::new(vec![
            Ok(response(
                200,
                "https://html-refresh.example.com/start",
                &[("Content-Type", "text/html")],
                Some(refresh_page),
            )),
            Ok(response(
                200,
                "https://cdn.example/real.zip",
                &[("Content-Length", "7")],
                None,
            )),
        ]);
        plugin2
            .probe_request_file_information(&mut link2, &transport2)
            .unwrap();
        let requests2 = transport2.requests();
        assert_eq!(requests2.len(), 2);
        assert_eq!(requests2[1].url, "https://cdn.example/real.zip");
        assert_eq!(link2.get_final_file_name(), Some("real.zip"));
        assert_eq!(link2.get_verified_file_size(), 7);
    }

    #[test]
    fn probe_retries_403_with_auto_referer_chain() {
        let mut plugin = DirectHttp::default();
        let mut link =
            DownloadLink::new("a.bin", "https://referer.example.com/a.bin", "example.com");
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        link.set_property(
            PROPERTY_AUTO_REFERER,
            PropertyValue::Str("https://ref.example/".to_string()),
        );
        let transport = MockTransport::new(vec![
            Ok(response(
                403,
                "https://referer.example.com/a.bin",
                &[],
                None,
            )),
            Ok(response(
                403,
                "https://referer.example.com/a.bin",
                &[],
                None,
            )),
            Ok(response(
                200,
                "https://referer.example.com/a.bin",
                &[("Content-Length", "3")],
                None,
            )),
        ]);
        plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap();
        let requests = transport.requests();
        assert_eq!(requests.len(), 3);
        let options = DirectHttp::get_option_set(&mut link);
        assert!(options.contains(&format!("{PROPERTY_DISABLE_PREFIX}{PROPERTY_AUTO_REFERER}")));
        assert!(options.contains(&format!("{PROPERTY_ENABLE_PREFIX}selfReferer")));
        assert_eq!(link.get_verified_file_size(), 3);
    }

    #[test]
    fn probe_head_io_error_falls_back_to_get_then_https() {
        let mut plugin = DirectHttp::default();
        let mut link = DownloadLink::new(
            "a.bin",
            "http://io-upgrade.example.com/a.bin",
            "io-upgrade.example.com",
        );
        let transport = MockTransport::new(vec![
            Err(ProbeTransportError::other("head failed")),
            Err(ProbeTransportError::other("get failed")),
            Ok(response(
                200,
                "https://io-upgrade.example.com/a.bin",
                &[("Content-Length", "5")],
                None,
            )),
            Ok(response(
                200,
                "https://io-upgrade.example.com/a.bin",
                &[("Content-Length", "5")],
                None,
            )),
        ]);
        plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap();
        let requests = transport.requests();
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[0].url, "http://io-upgrade.example.com/a.bin");
        assert_eq!(requests[0].method, RequestMethod::Head);
        assert_eq!(requests[1].method, RequestMethod::Get);
        assert_eq!(requests[2].url, "https://io-upgrade.example.com/a.bin");
        assert_eq!(requests[2].method, RequestMethod::Head);
        assert_eq!(requests[3].method, RequestMethod::Get);
        assert_eq!(
            link.get_download_url(),
            "https://io-upgrade.example.com/a.bin"
        );
        plugin.put_session_value(&link, None, None);
    }

    #[test]
    fn pls_probe_follows_mp3_url_and_503_is_temporarily_unavailable() {
        let mut plugin = DirectHttp::default();
        let mut link = DownloadLink::new(
            "radio",
            "https://pls-probe.example.com/radio.mp3",
            "pls-probe.example.com",
        );
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        let transport = MockTransport::new(vec![
            Ok(response(
                200,
                "https://pls-probe.example.com/radio.mp3",
                &[("Content-Type", "application/pls+xml")],
                Some("[playlist]\nFile1=https://cdn.example/stream.mp3\n"),
            )),
            Ok(response(
                200,
                "https://cdn.example/stream.mp3",
                &[("Content-Length", "10"), ("Content-Type", "audio/mpeg")],
                None,
            )),
        ]);
        plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap();
        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].url, "https://cdn.example/stream.mp3");
        assert_eq!(link.get_verified_file_size(), 10);
        assert_eq!(link.get_final_file_name(), Some("stream.mp3"));
        plugin.reset_direct_http();

        let mut plugin2 = DirectHttp::default();
        let mut link2 = DownloadLink::new(
            "a.bin",
            "https://probe-503.example.com/a.bin",
            "probe-503.example.com",
        );
        link2.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        let transport2 = MockTransport::new(vec![Ok(response(
            503,
            "https://probe-503.example.com/a.bin",
            &[],
            None,
        ))]);
        let error = plugin2
            .probe_request_file_information(&mut link2, &transport2)
            .unwrap_err();
        assert_eq!(
            error.link_status.status,
            link_status::ERROR_TEMPORARILY_UNAVAILABLE
        );
    }

    #[test]
    fn probe_stream_mod_request_uses_temporary_range_header_without_persisting() {
        let mut plugin = DirectHttp::default();
        let mut link = DownloadLink::new(
            "a.bin",
            "https://stream-probe.example.com/a.bin",
            "example.com",
        );
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        link.set_property("streamMod", PropertyValue::Bool(true));
        let transport = MockTransport::new(vec![Ok(response(
            200,
            "https://stream-probe.example.com/a.bin",
            &[("Content-Length", "5")],
            None,
        ))]);
        plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap();
        let requests = transport.requests();
        assert_eq!(
            requests[0]
                .headers
                .get(OPEN_RANGE_HEADER_NAME)
                .map(String::as_str),
            Some("bytes=0-")
        );
        assert!(requests[0].temporary_range_header);
    }
    #[test]
    fn probe_retries_401_with_basic_auth_from_url_userinfo() {
        let mut plugin = DirectHttp::default();
        let mut link = DownloadLink::new(
            "fallback",
            "https://user:secret@auth.example.com/file.bin",
            "auth.example.com",
        );
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        let transport = MockTransport::new(vec![
            Ok(response(
                401,
                "https://auth.example.com/file.bin",
                &[("WWW-Authenticate", "Basic realm=\"Downloads\"")],
                None,
            )),
            Ok(response(
                200,
                "https://auth.example.com/file.bin",
                &[
                    ("Content-Length", "5"),
                    ("Content-Type", "application/octet-stream"),
                    ("Content-Disposition", "attachment; filename=\"file.bin\""),
                ],
                None,
            )),
        ]);
        let status = plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap();
        assert_eq!(status, AvailableStatus::True);
        assert_eq!(link.get_verified_file_size(), 5);
        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        assert!(!requests[0]
            .headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case("Authorization")));
        assert_eq!(
            requests[1]
                .headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("Authorization"))
                .map(|(_, value)| value.as_str()),
            Some("Basic dXNlcjpzZWNyZXQ=")
        );
        assert!(matches!(
            plugin.get_session_value(&link, SESSION_AUTHORIZATION),
            Some(PropertyValue::Str(ref value)) if value == "Basic dXNlcjpzZWNyZXQ="
        ));
        let headers = plugin.build_request_headers(&link, None);
        assert_eq!(
            headers.get("Authorization").map(String::as_str),
            Some("Basic dXNlcjpzZWNyZXQ=")
        );
        plugin.put_session_value(&link, None, None);
    }

    #[test]
    fn probe_retries_401_with_basic_auth_from_link_properties_and_clears_on_failure() {
        let mut plugin = DirectHttp::default();
        let mut link = DownloadLink::new(
            "fallback",
            "https://props-auth.example.com/file.bin",
            "props-auth.example.com",
        );
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        link.set_property(
            super::super::direct_http::PROPERTY_HTTP_USERNAME,
            PropertyValue::Str("alice".to_string()),
        );
        link.set_property(
            super::super::direct_http::PROPERTY_HTTP_PASSWORD,
            PropertyValue::Str("wonder".to_string()),
        );
        let transport = MockTransport::new(vec![
            Ok(response(
                401,
                "https://props-auth.example.com/file.bin",
                &[("WWW-Authenticate", "Basic realm=\"x\"")],
                None,
            )),
            Ok(response(
                200,
                "https://props-auth.example.com/file.bin",
                &[("Content-Length", "4"), ("Content-Type", "video/mp4")],
                None,
            )),
        ]);
        let status = plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap();
        assert_eq!(status, AvailableStatus::True);
        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1]
                .headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("Authorization"))
                .map(|(_, value)| value.as_str()),
            Some("Basic YWxpY2U6d29uZGVy")
        );
        plugin.put_session_value(&link, None, None);

        let mut failing = DirectHttp::default();
        let mut fail_link = DownloadLink::new(
            "fallback",
            "https://bad-auth.example.com/file.bin",
            "bad-auth.example.com",
        );
        fail_link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        fail_link.set_property(
            super::super::direct_http::PROPERTY_HTTP_PASSWORD,
            PropertyValue::Str("wrong".to_string()),
        );
        let failing_transport = MockTransport::new(vec![
            Ok(response(
                401,
                "https://bad-auth.example.com/file.bin",
                &[("WWW-Authenticate", "Basic realm=\"x\"")],
                None,
            )),
            Ok(response(
                401,
                "https://bad-auth.example.com/file.bin",
                &[("WWW-Authenticate", "Basic realm=\"x\"")],
                None,
            )),
        ]);
        let error = failing
            .probe_request_file_information(&mut fail_link, &failing_transport)
            .unwrap_err();
        assert!(error.link_status.has_status(link_status::ERROR_FATAL));
        assert!(failing
            .get_session_value(&fail_link, SESSION_AUTHORIZATION)
            .is_none());
        failing.put_session_value(&fail_link, None, None);
    }

    #[test]
    fn probe_cf_bgj_sets_bypass_and_retries_with_cache_buster() {
        let mut plugin = DirectHttp::default();
        let mut link = DownloadLink::new(
            "fallback",
            "https://cf-bgj-probe.example.com/a.bin",
            "cf-bgj-probe.example.com",
        );
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        let transport = MockTransport::new(vec![
            Ok(response(
                200,
                "https://cf-bgj-probe.example.com/a.bin",
                &[
                    ("Content-Length", "5"),
                    ("Content-Type", "application/octet-stream"),
                    ("cf-bgj", "1"),
                ],
                None,
            )),
            Ok(response(
                200,
                "https://cf-bgj-probe.example.com/a.bin",
                &[("Content-Length", "5"), ("Content-Type", "video/mp4")],
                None,
            )),
        ]);
        let status = plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap();
        assert_eq!(status, AvailableStatus::True);
        assert!(matches!(
            link.get_property(BYPASS_CLOUDFLARE_BGJ),
            Some(PropertyValue::Bool(true))
        ));
        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        assert!(!requests[0].url.contains("bpcfbgj="));
        assert!(requests[1].url.contains("bpcfbgj="));
    }

    #[test]
    fn probe_stream_mod_header_triggers_open_range_and_does_not_loop() {
        let mut plugin = DirectHttp::default();
        let mut link = DownloadLink::new(
            "fallback",
            "https://stream-mod-probe.example.com/a.bin",
            "stream-mod-probe.example.com",
        );
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        let transport = MockTransport::new(vec![
            Ok(response(
                200,
                "https://stream-mod-probe.example.com/a.bin",
                &[
                    ("Content-Length", "100"),
                    ("Content-Type", "video/mp4"),
                    ("X-Mod-H264-Streaming", "yes"),
                ],
                None,
            )),
            Ok(response(
                206,
                "https://stream-mod-probe.example.com/a.bin",
                &[
                    ("Content-Length", "50"),
                    ("Content-Range", "bytes 0-49/100"),
                    ("Content-Type", "video/mp4"),
                    ("X-Mod-H264-Streaming", "yes"),
                ],
                None,
            )),
        ]);
        let status = plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap();
        assert_eq!(status, AvailableStatus::True);
        assert_eq!(
            link.get_string_property("streamMod", None).as_deref(),
            Some("X-Mod-H264-Streaming")
        );
        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        assert!(!requests[0]
            .headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case(OPEN_RANGE_HEADER_NAME)));
        assert_eq!(
            requests[1]
                .headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(OPEN_RANGE_HEADER_NAME))
                .map(|(_, value)| value.as_str()),
            Some("bytes=0-")
        );
        assert!(requests[1].temporary_range_header);
    }

    #[test]
    fn probe_limited_range_206_marks_stream_mod_and_retries() {
        let mut plugin = DirectHttp::default();
        let mut link = DownloadLink::new(
            "fallback",
            "https://limited-range-probe.example.com/a.bin",
            "limited-range-probe.example.com",
        );
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        let transport = MockTransport::new(vec![
            Ok(response(
                206,
                "https://limited-range-probe.example.com/a.bin",
                &[
                    ("Content-Length", "50"),
                    ("Content-Range", "bytes 0-49/100"),
                    ("Content-Type", "video/mp4"),
                ],
                None,
            )),
            Ok(response(
                206,
                "https://limited-range-probe.example.com/a.bin",
                &[
                    ("Content-Length", "50"),
                    ("Content-Range", "bytes 0-49/100"),
                    ("Content-Type", "video/mp4"),
                ],
                None,
            )),
        ]);
        let status = plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap();
        assert_eq!(status, AvailableStatus::True);
        assert_eq!(
            link.get_string_property("streamMod", None).as_deref(),
            Some("limitedRangeLength")
        );
        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].temporary_range_header);
        assert_eq!(
            requests[1]
                .headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(OPEN_RANGE_HEADER_NAME))
                .map(|(_, value)| value.as_str()),
            Some("bytes=0-")
        );
    }

    #[test]
    fn probe_head_zero_length_falls_back_to_get() {
        let mut plugin = DirectHttp::default();
        let mut link = DownloadLink::new(
            "fallback",
            "https://head-zero-probe.example.com/a.bin",
            "head-zero-probe.example.com",
        );
        let transport = MockTransport::new(vec![
            Ok(response(
                200,
                "https://head-zero-probe.example.com/a.bin",
                &[("Content-Length", "0"), ("Content-Type", "video/mp4")],
                None,
            )),
            Ok(response(
                200,
                "https://head-zero-probe.example.com/a.bin",
                &[("Content-Length", "7"), ("Content-Type", "video/mp4")],
                None,
            )),
        ]);
        let status = plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap();
        assert_eq!(status, AvailableStatus::True);
        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, RequestMethod::Head);
        assert_eq!(requests[1].method, RequestMethod::Get);
        assert_eq!(link.get_verified_file_size(), 7);
    }

    #[test]
    fn probe_apache_2_2_22_marks_avoid_open_range() {
        let mut plugin = DirectHttp::default();
        let mut link = DownloadLink::new(
            "fallback",
            "https://apache-old-probe.example.com/a.bin",
            "apache-old-probe.example.com",
        );
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        let transport = MockTransport::new(vec![Ok(response(
            200,
            "https://apache-old-probe.example.com/a.bin",
            &[
                ("Server", "Apache/2.2.22 (Ubuntu)"),
                ("Content-Length", "5"),
                ("Content-Type", "video/mp4"),
            ],
            None,
        ))]);
        plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap();
        assert!(link
            .get_string_set_property(PROPERTY_OPTION_SET)
            .is_some_and(|options| options.contains("avoidOpenRange")));
    }

    #[test]
    fn probe_html_is_accepted_when_direct_http_rule_is_bound() {
        let mut rule = LinkCrawlerRule::new(720_001, RuleKind::DirectHttp);
        rule.set_cookies(Some(vec![vec!["sid".to_string(), "abc".to_string()]]));
        register_link_crawler_rule(rule);
        let mut plugin = DirectHttp::default();
        let mut link = DownloadLink::new(
            "fallback",
            "https://rule-html-probe.example.com/download",
            "rule-html-probe.example.com",
        );
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        link.set_property(PROPERTY_LCR_ID, PropertyValue::Int(720_001));
        let transport = MockTransport::new(vec![Ok(response(
            200,
            "https://rule-html-probe.example.com/download",
            &[("Content-Length", "25"), ("Content-Type", "text/html")],
            Some("<a href=\"https://other.example.com/file.bin\">x</a>"),
        ))]);
        let status = plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap();
        assert_eq!(status, AvailableStatus::True);
        let requests = transport.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0]
                .headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("Cookie"))
                .map(|(_, value)| value.as_str()),
            Some("sid=abc")
        );
        assert!(remove_link_crawler_rule(720_001).is_some());
    }

    #[test]
    fn probe_set_cookie_updates_registered_rule_for_next_request() {
        let url = "https://rule-cookie-probe.example.com/file.bin";
        let mut rule = LinkCrawlerRule::new(720_002, RuleKind::DirectHttp);
        rule.set_pattern(Some(
            r"https://rule-cookie-probe\.example\.com/.*".to_string(),
        ));
        rule.set_cookies(Some(vec![vec!["sid".to_string(), "old".to_string()]]));
        rule.set_update_cookies(true);
        register_link_crawler_rule(rule);
        let mut plugin = DirectHttp::default();
        let mut link = DownloadLink::new("file.bin", url, "rule-cookie-probe.example.com");
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        link.set_property(PROPERTY_LCR_ID, PropertyValue::Int(720_002));
        let transport = MockTransport::new(vec![
            Ok(response(
                200,
                url,
                &[
                    ("Content-Length", "5"),
                    ("Content-Type", "video/mp4"),
                    ("Set-Cookie", "sid=fresh; Path=/; Max-Age=3600"),
                    ("Set-Cookie", "extra=1; HttpOnly"),
                ],
                None,
            )),
            Ok(response(
                200,
                url,
                &[("Content-Length", "5"), ("Content-Type", "video/mp4")],
                None,
            )),
        ]);
        plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap();
        assert_eq!(
            get_link_crawler_rule(720_002)
                .unwrap()
                .apply_cookies(url, false),
            vec![
                ("sid".to_string(), "fresh".to_string()),
                ("extra".to_string(), "1".to_string()),
            ]
        );
        // 第二次探测复用同一规则，请求头应带更新后的 cookie。
        let mut second = DownloadLink::new("file.bin", url, "rule-cookie-probe.example.com");
        second.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        second.set_property(PROPERTY_LCR_ID, PropertyValue::Int(720_002));
        plugin
            .probe_request_file_information(&mut second, &transport)
            .unwrap();
        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1]
                .headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("Cookie"))
                .map(|(_, value)| value.as_str()),
            Some("sid=fresh; extra=1")
        );
        assert!(remove_link_crawler_rule(720_002).is_some());
    }

    #[test]
    fn probe_429_short_retry_after_sleeps_and_retries_once() {
        let mut plugin = DirectHttp::default();
        let host = "429-short-probe.example.com";
        let mut link = DownloadLink::new("fallback", format!("https://{host}/a.bin"), host);
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        let transport = MockTransport::new(vec![
            Ok(response(
                429,
                &format!("https://{host}/a.bin"),
                &[("Retry-After", "2")],
                None,
            )),
            Ok(response(
                200,
                &format!("https://{host}/a.bin"),
                &[("Content-Length", "5"), ("Content-Type", "video/mp4")],
                None,
            )),
        ]);
        let status = plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap();
        assert_eq!(status, AvailableStatus::True);
        assert_eq!(transport.sleeps(), vec![Duration::from_secs(2)]);
        assert_eq!(transport.requests().len(), 2);
        assert_eq!(DirectHttp::request_interval_limit_global(host), 3000);
        DirectHttp::remove_request_interval_limit_global(host, true);
    }

    #[test]
    fn probe_429_long_retry_after_fails_without_sleeping() {
        let mut plugin = DirectHttp::default();
        let host = "429-long-probe.example.com";
        let mut link = DownloadLink::new("fallback", format!("https://{host}/a.bin"), host);
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        let transport = MockTransport::new(vec![Ok(response(
            429,
            &format!("https://{host}/a.bin"),
            &[("Retry-After", "10")],
            None,
        ))]);
        let error = plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap_err();
        assert_eq!(
            error.link_status.status,
            link_status::ERROR_HOSTER_TEMPORARILY_UNAVAILABLE
        );
        assert_eq!(
            error.link_status.error_message.as_deref(),
            Some("Error 429 rate limit reached")
        );
        assert_eq!(error.link_status.value, 5 * 60 * 1000);
        assert!(transport.sleeps().is_empty());
        assert_eq!(transport.requests().len(), 1);
        assert_eq!(DirectHttp::request_interval_limit_global(host), 4000);
        DirectHttp::remove_request_interval_limit_global(host, true);
    }

    #[test]
    fn probe_429_second_429_after_sleep_fails_immediately() {
        let mut plugin = DirectHttp::default();
        let host = "429-twice-probe.example.com";
        let mut link = DownloadLink::new("fallback", format!("https://{host}/a.bin"), host);
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        let transport = MockTransport::new(vec![
            Ok(response(
                429,
                &format!("https://{host}/a.bin"),
                &[("Retry-After", "1")],
                None,
            )),
            Ok(response(
                429,
                &format!("https://{host}/a.bin"),
                &[("Retry-After", "1")],
                None,
            )),
        ]);
        let error = plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap_err();
        assert_eq!(
            error.link_status.status,
            link_status::ERROR_HOSTER_TEMPORARILY_UNAVAILABLE
        );
        assert_eq!(transport.sleeps(), vec![Duration::from_secs(1)]);
        assert_eq!(transport.requests().len(), 2);
        assert_eq!(DirectHttp::request_interval_limit_global(host), 2000);
        DirectHttp::remove_request_interval_limit_global(host, true);
    }

    #[test]
    fn probe_registers_apply_rate_limits_global_rules() {
        let mut plugin = DirectHttp::default();
        let host = "rate-limit-probe.example.com";
        let mut link = DownloadLink::new("fallback", format!("https://{host}/a.bin"), host);
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        link.set_property(
            super::super::direct_http::PROPERTY_RATE_LIMIT,
            PropertyValue::Int(700),
        );
        let transport = MockTransport::new(vec![Ok(response(
            200,
            &format!("https://{host}/a.bin"),
            &[("Content-Length", "5"), ("Content-Type", "video/mp4")],
            None,
        ))]);
        plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap();
        assert_eq!(DirectHttp::request_interval_limit_global(host), 700);
        DirectHttp::remove_request_interval_limit_global(host, true);
    }

    #[test]
    fn probe_retries_401_with_digest_auth_preferred_over_basic() {
        let mut plugin = DirectHttp::default();
        let host = "digest-probe.example.com";
        let url = format!("https://user:secret@{host}/file.bin");
        let mut link = DownloadLink::new("fallback", url.clone(), host);
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        let transport = MockTransport::new(vec![
            Ok(response(
                401,
                &url,
                &[
                    ("WWW-Authenticate", "Basic realm=\"digest-probe\""),
                    (
                        "WWW-Authenticate",
                        "Digest realm=\"digest-realm\", nonce=\"nonce123\", qop=\"auth\", algorithm=MD5, opaque=\"opaque\"",
                    ),
                ],
                None,
            )),
            Ok(response(
                200,
                &url,
                &[
                    ("Content-Length", "5"),
                    ("Content-Type", "video/mp4"),
                ],
                None,
            )),
        ]);
        let status = plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap();
        assert_eq!(status, AvailableStatus::True);
        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        let auth = requests[1]
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("Authorization"))
            .map(|(_, value)| value.clone())
            .unwrap();
        assert!(auth.starts_with("Digest username=\"user\", realm=\"digest-realm\""));
        assert!(auth.contains("nonce=\"nonce123\""));
        assert!(auth.contains("uri=\"/file.bin\""));
        assert!(auth.contains("qop=auth, nc=00000001"));
        assert!(auth.contains("opaque=\"opaque\""));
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
    }

    #[test]
    fn probe_retries_stale_digest_nonce_once() {
        let mut plugin = DirectHttp::default();
        let host = "digest-stale-probe.example.com";
        let url = format!("https://{host}/file.bin");
        let mut link = DownloadLink::new("fallback", url.clone(), host);
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        link.set_property(
            super::super::direct_http::PROPERTY_HTTP_USERNAME,
            PropertyValue::Str("stale-user".to_string()),
        );
        link.set_property(
            super::super::direct_http::PROPERTY_HTTP_PASSWORD,
            PropertyValue::Str("stale-pass".to_string()),
        );
        let transport = MockTransport::new(vec![
            Ok(response(
                401,
                &url,
                &[(
                    "WWW-Authenticate",
                    "Digest realm=\"stale-realm\", nonce=\"old-nonce\", qop=\"auth\", algorithm=MD5, stale=false",
                )],
                None,
            )),
            Ok(response(
                401,
                &url,
                &[(
                    "WWW-Authenticate",
                    "Digest realm=\"stale-realm\", nonce=\"new-nonce\", qop=\"auth\", algorithm=MD5, stale=true",
                )],
                None,
            )),
            Ok(response(
                200,
                &url,
                &[
                    ("Content-Length", "5"),
                    ("Content-Type", "video/mp4"),
                ],
                None,
            )),
        ]);
        let status = plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap();
        assert_eq!(status, AvailableStatus::True);
        let requests = transport.requests();
        assert_eq!(requests.len(), 3);
        let second_auth = requests[1]
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("Authorization"))
            .map(|(_, value)| value.clone())
            .unwrap();
        let third_auth = requests[2]
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("Authorization"))
            .map(|(_, value)| value.clone())
            .unwrap();
        assert!(second_auth.contains("nonce=\"old-nonce\""));
        assert!(third_auth.contains("nonce=\"new-nonce\""));
        assert_ne!(second_auth, third_auth);
        plugin.put_session_value(&link, None, None);
    }

    #[test]
    fn probe_head_digest_challenge_switches_to_get_for_reusable_auth() {
        let mut plugin = DirectHttp::default();
        let host = "digest-head-probe.example.com";
        let url = format!("https://head-user:head-pass@{host}/file.bin");
        let mut link = DownloadLink::new("fallback", url.clone(), host);
        let transport = MockTransport::new(vec![
            Ok(response(
                401,
                &url,
                &[(
                    "WWW-Authenticate",
                    "Digest realm=\"head-realm\", nonce=\"head-nonce\", qop=\"auth\", algorithm=SHA-256",
                )],
                None,
            )),
            Ok(response(
                200,
                &url,
                &[
                    ("Content-Length", "5"),
                    ("Content-Type", "video/mp4"),
                ],
                None,
            )),
        ]);
        let status = plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap();
        assert_eq!(status, AvailableStatus::True);
        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, RequestMethod::Head);
        assert_eq!(requests[1].method, RequestMethod::Get);
        let auth = requests[1]
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("Authorization"))
            .map(|(_, value)| value.clone())
            .unwrap();
        assert!(auth.starts_with("Digest username=\"head-user\""));
        assert!(auth.contains("algorithm=SHA-256"));
        let download_headers = plugin.build_request_headers(&link, None);
        assert_eq!(
            download_headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("Authorization"))
                .map(|(_, value)| value.as_str()),
            Some(auth.as_str())
        );
        plugin.put_session_value(&link, None, None);
    }

    struct ProbeVerifier {
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl crate::engines::jdownloader::connection_verifier::DownloadConnectionVerifier
        for ProbeVerifier
    {
        fn verify_downloadable_content(
            &mut self,
            plugins: &mut std::collections::HashSet<String>,
            connection: &ConnectionVerificationInfo<'_>,
        ) -> Option<bool> {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            assert!(plugins.contains("DirectHTTP"));
            assert_eq!(connection.content_type(), Some("text/html"));
            Some(false)
        }
    }

    struct ProbeVerifierResolver {
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl crate::engines::jdownloader::connection_verifier::DownloadConnectionVerifierResolver
        for ProbeVerifierResolver
    {
        fn assign_host(&self, host: &str) -> Option<String> {
            (host == "verify.example.com").then(|| "ProbeVerifier".to_string())
        }

        fn new_verifier(
            &self,
            _plugin_id: &str,
        ) -> Option<
            Box<dyn crate::engines::jdownloader::connection_verifier::DownloadConnectionVerifier>,
        > {
            Some(Box::new(ProbeVerifier {
                calls: self.calls.clone(),
            }))
        }
    }

    struct ContentTypeVerifier;

    impl crate::engines::jdownloader::connection_verifier::DownloadConnectionVerifier
        for ContentTypeVerifier
    {
        fn verify_downloadable_content(
            &mut self,
            _plugins: &mut std::collections::HashSet<String>,
            connection: &ConnectionVerificationInfo<'_>,
        ) -> Option<bool> {
            Some(connection.content_type() != Some("text/html"))
        }
    }

    struct ContentTypeVerifierResolver;

    impl crate::engines::jdownloader::connection_verifier::DownloadConnectionVerifierResolver
        for ContentTypeVerifierResolver
    {
        fn assign_host(&self, host: &str) -> Option<String> {
            (host == "retry.example.com").then(|| "ContentTypeVerifier".to_string())
        }

        fn new_verifier(
            &self,
            _plugin_id: &str,
        ) -> Option<
            Box<dyn crate::engines::jdownloader::connection_verifier::DownloadConnectionVerifier>,
        > {
            Some(Box::new(ContentTypeVerifier))
        }
    }

    #[test]
    fn probe_retry_connection_disables_head_when_verifier_rejects_head_response() {
        let mut plugin = DirectHttp::default();
        plugin.set_connection_verifier_resolver(Some(Box::new(ContentTypeVerifierResolver)));
        let url = "https://www.retry.example.com/file.bin";
        let mut link = DownloadLink::new("fallback", url, "retry.example.com");
        let transport = MockTransport::new(vec![
            Ok(response(
                200,
                url,
                &[
                    ("Content-Length", "5"),
                    ("Content-Type", "text/html"),
                    ("Content-Disposition", "inline; filename=error.html"),
                ],
                None,
            )),
            Ok(response(
                200,
                url,
                &[
                    ("Content-Length", "5"),
                    ("Content-Type", "application/octet-stream"),
                ],
                None,
            )),
        ]);
        let status = plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap();
        assert_eq!(status, AvailableStatus::True);
        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, RequestMethod::Head);
        assert_eq!(requests[1].method, RequestMethod::Get);
        assert!(link
            .get_string_set_property(PROPERTY_OPTION_SET)
            .is_some_and(|set| set.contains(PROPERTY_AVOID_HEAD_REQUEST)));
        assert_eq!(link.get_verified_file_size(), 5);
    }

    #[test]
    fn probe_retry_connection_appends_possible_url_params_once() {
        let mut plugin = DirectHttp::default();
        let mut link = DownloadLink::new(
            "fallback",
            "https://retry-param.example.com/download",
            "retry-param.example.com",
        );
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        link.set_property(
            super::super::direct_http::POSSIBLE_URLPARAM,
            PropertyValue::Str("?token=ok".to_string()),
        );
        let transport = MockTransport::new(vec![
            Ok(response(
                410,
                "https://retry-param.example.com/download",
                &[("Content-Length", "0")],
                None,
            )),
            Ok(response(
                200,
                "https://retry-param.example.com/download?token=ok",
                &[("Content-Length", "5"), ("Content-Type", "video/mp4")],
                None,
            )),
        ]);
        let status = plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap();
        assert_eq!(status, AvailableStatus::True);
        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].url, "https://retry-param.example.com/download");
        assert_eq!(
            requests[1].url,
            "https://retry-param.example.com/download?token=ok"
        );
        assert_eq!(
            link.get_download_url(),
            "https://retry-param.example.com/download?token=ok"
        );
        assert_eq!(DirectHttp::get_possible_url_params(&link), None);
    }

    #[test]
    fn probe_consults_download_connection_verifier_and_rejects_false() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut plugin = DirectHttp::default();
        plugin.set_connection_verifier_resolver(Some(Box::new(ProbeVerifierResolver {
            calls: calls.clone(),
        })));
        let mut link = DownloadLink::new(
            "fallback",
            "https://www.verify.example.com/file.bin",
            "verify.example.com",
        );
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        let transport = MockTransport::new(vec![Ok(response(
            200,
            "https://www.verify.example.com/file.bin",
            &[("Content-Length", "5"), ("Content-Type", "text/html")],
            None,
        ))]);
        let error = plugin
            .probe_request_file_information(&mut link, &transport)
            .unwrap_err();
        assert_eq!(
            error.link_status.status,
            crate::engines::jdownloader::link_status::ERROR_FILE_NOT_FOUND
        );
        assert_eq!(error.link_status.error_message.as_deref(), Some("HTTP 200"));
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        let requests = transport.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, RequestMethod::Get);
    }
}
