//! 逐行移植自 JDownloader 2 `src/jd/controlling/proxy/` 与
//! `src/org/jdownloader/updatev2/{FilterList.java,ProxyData.java}`：
//! `FilterList`（黑白名单、账号@主机正则、通配符与子串回退）、`AbstractProxySelectorImpl`
//! （启停、过滤、断点续传能力、会话封禁表、按 URL 选择钩子）、`SingleBasicProxySelectorImpl`
//! （HTTP/HTTPS/SOCKS4/4A/5、临时认证、导出串、ProxyData 往返）、`NoProxySelector`、
//! `SelectedProxy`、各类 `ConnectionBan`（认证失败、通用连接异常、插件/端点连接异常）与
//! `ProxyController`（进程内代理列表、三阶段回退选择、NTLM 原生实现优先、无代理回退、事件记录）。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植（依赖 GUI/配置存储/插件查找器）：代理认证弹窗交互、PAC 自动配置脚本解析、
//! 代理配置持久化/导入导出文件、按插件域名映射更新 FilterList、PluginFinder 域名归属判定。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use regex::RegexBuilder;
use sha2::{Digest, Sha256};

use super::direct_http::DirectHttp;

/// 对应 `org.appwork.utils.net.httpconnection.HTTPProxy.TYPE`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProxyType {
    None,
    Direct,
    Socks4,
    Socks4a,
    Socks5,
    Http,
    Https,
    Pac,
}

impl ProxyType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Direct => "direct",
            Self::Socks4 => "socks4",
            Self::Socks4a => "socks4a",
            Self::Socks5 => "socks5",
            Self::Http => "http",
            Self::Https => "https",
            Self::Pac => "pac",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "direct" => Some(Self::Direct),
            "socks4" => Some(Self::Socks4),
            "socks4a" => Some(Self::Socks4a),
            "socks5" => Some(Self::Socks5),
            "http" => Some(Self::Http),
            "https" => Some(Self::Https),
            "pac" => Some(Self::Pac),
            _ => None,
        }
    }
}

/// 对应 `org.appwork.utils.net.httpconnection.HTTPProxy` 的数据子集。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpProxy {
    pub proxy_type: ProxyType,
    pub host: String,
    pub port: i32,
    pub user: Option<String>,
    pub password: Option<String>,
    pub local: Option<String>,
    pub prefer_native_implementation: bool,
    pub connect_method_preferred: bool,
}

impl HttpProxy {
    pub fn new(proxy_type: ProxyType, host: impl Into<String>, port: i32) -> Self {
        Self {
            proxy_type,
            host: host.into(),
            port,
            user: None,
            password: None,
            local: None,
            prefer_native_implementation: false,
            connect_method_preferred: false,
        }
    }

    pub fn none() -> Self {
        Self::new(ProxyType::None, "none", 0)
    }

    pub fn with_auth(mut self, user: impl Into<String>, password: impl Into<String>) -> Self {
        self.user = Some(user.into());
        self.password = Some(password.into());
        self
    }

    pub fn with_local(mut self, local: impl Into<String>) -> Self {
        self.local = Some(local.into());
        self
    }

    /// 对应 `HTTPProxy.equalsWithSettings`：在代理相等基础上再比较原生实现偏好等设置。
    pub fn equals_with_settings(&self, other: &Self) -> bool {
        self == other
    }

    /// 对应 `AbstractBan.proxyEquals`：只比较类型、主机、端口。
    pub fn endpoint_equals(&self, other: &Self) -> bool {
        self.proxy_type == other.proxy_type && self.host == other.host && self.port == other.port
    }

    pub fn display_uri(&self) -> String {
        if self.proxy_type == ProxyType::Direct {
            if let Some(local) = &self.local {
                return format!("direct://{local}");
            }
        }
        if self.proxy_type == ProxyType::None {
            return "none://".to_string();
        }
        format!("{}://{}:{}", self.proxy_type.as_str(), self.host, self.port)
    }

    /// 对应 `HTTPProxy._toString()`（历史记录/网关摘要使用的无凭据描述）。
    pub fn to_status_string(&self) -> String {
        let host_port = format!("{}:{}", self.host, self.port);
        match self.proxy_type {
            ProxyType::None => "Direct".to_string(),
            ProxyType::Direct => format!("Direct {}", self.local.as_deref().unwrap_or("null")),
            ProxyType::Http => {
                let mut ret = format!("{host_port} (Http Proxy)");
                if self.prefer_native_implementation {
                    ret.push_str("(prefer native)");
                }
                ret
            }
            ProxyType::Https => {
                let mut ret = format!("{host_port} (Https Proxy)");
                if self.prefer_native_implementation {
                    ret.push_str("(prefer native)");
                }
                ret
            }
            ProxyType::Socks5 => format!("{host_port} (Socks5 Proxy)"),
            ProxyType::Socks4 => format!("{host_port} (Socks4 Proxy)"),
            ProxyType::Socks4a | ProxyType::Pac => "UNKNOWN".to_string(),
        }
    }

    /// 对应 `HTTPProxy.toString()`：包含脱敏凭据（空密码显示 `-`，非空显示 `*****`）。
    pub fn to_display_string(&self) -> String {
        let mut host = self.host.clone();
        if let Some(user) = self.user.as_deref().filter(|value| !value.is_empty()) {
            let masked = if self.password.as_deref().is_none_or(str::is_empty) {
                "-"
            } else {
                "*****"
            };
            host = format!("{user}:{masked}@{}", self.host);
        }
        let host_port = format!("{host}:{}", self.port);
        match self.proxy_type {
            ProxyType::None => "Direct".to_string(),
            ProxyType::Direct => format!("Direct {}", self.local.as_deref().unwrap_or("null")),
            ProxyType::Http => {
                let mut ret = format!("{host_port} (Http Proxy)");
                if self.prefer_native_implementation {
                    ret.push_str("(prefer native)");
                }
                ret
            }
            ProxyType::Https => {
                let mut ret = format!("{host_port} (Https Proxy)");
                if self.prefer_native_implementation {
                    ret.push_str("(prefer native)");
                }
                ret
            }
            ProxyType::Socks5 => format!("{host_port} (Socks5 Proxy)"),
            ProxyType::Socks4 => format!("{host_port} (Socks4 Proxy)"),
            ProxyType::Socks4a | ProxyType::Pac => "UNKNOWN".to_string(),
        }
    }

    /// 解析 `local` 绑定地址；为空或 Direct/None 时返回 `None`。
    pub fn local_ip(&self) -> Result<Option<std::net::IpAddr>, String> {
        let Some(local) = self
            .local
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        else {
            return Ok(None);
        };
        local
            .parse::<std::net::IpAddr>()
            .map(Some)
            .map_err(|_| format!("无效的本地绑定地址: {local}"))
    }

    /// 将 JDownloader `HTTPProxy` 映射为 reqwest 代理。
    /// `None`/`Direct` 返回 `None`；HTTP/HTTPS/SOCKS4/4A/5 映射到对应协议；
    /// `Pac` 依赖脚本解析，执行层暂不支持并显式报错。
    pub fn reqwest_proxy(&self) -> Result<Option<reqwest::Proxy>, String> {
        let endpoint = match self.proxy_type {
            ProxyType::None | ProxyType::Direct => return Ok(None),
            ProxyType::Pac => return Err("暂不支持 PAC 代理".to_string()),
            ProxyType::Http
            | ProxyType::Https
            | ProxyType::Socks4
            | ProxyType::Socks4a
            | ProxyType::Socks5 => {
                let host = self.host.trim();
                if host.is_empty() {
                    return Err("代理主机不能为空".to_string());
                }
                if !(1..=65535).contains(&self.port) {
                    return Err(format!("无效的代理端口: {}", self.port));
                }
                format!("{}://{host}:{}", self.proxy_type.as_str(), self.port)
            }
        };
        let mut proxy = reqwest::Proxy::all(&endpoint)
            .map_err(|error| format!("初始化 {endpoint} 代理失败: {error}"))?;
        if let Some(user) = self.user.as_deref().filter(|value| !value.is_empty()) {
            proxy = proxy.basic_auth(user, self.password.as_deref().unwrap_or(""));
        }
        Ok(Some(proxy))
    }

    /// 把代理与可选的本地绑定地址应用到 reqwest 客户端构造器。
    pub fn configure_reqwest_builder(
        &self,
        mut builder: reqwest::blocking::ClientBuilder,
    ) -> Result<reqwest::blocking::ClientBuilder, String> {
        if let Some(proxy) = self.reqwest_proxy()? {
            builder = builder.proxy(proxy);
        }
        if let Some(local) = self.local_ip()? {
            builder = builder.local_address(local);
        }
        Ok(builder)
    }
}

impl std::fmt::Display for HttpProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.display_uri())
    }
}

/// 对应 `org.jdownloader.updatev2.ProxyData`。
#[derive(Clone, Debug)]
pub struct ProxyData {
    pub proxy: HttpProxy,
    pub range_requests_supported: bool,
    pub filter: Option<FilterList>,
    pub pac: bool,
    pub reconnect_supported: bool,
    pub enabled: bool,
}

impl ProxyData {
    /// 上游 `ProxyData(HTTPProxyStorable)` 构造后布尔默认值：range=true，其余 false。
    pub fn new(proxy: HttpProxy) -> Self {
        Self {
            proxy,
            range_requests_supported: true,
            filter: None,
            pac: false,
            reconnect_supported: false,
            enabled: false,
        }
    }

    /// 解析任务 options 中的 `"proxy"` 对象：`type`/`proxyType` 必填，
    /// 可选 `host`、`port`、`user`、`password`、`local`、`preferNative`、
    /// `connectMethodPreferred`、`filter`（`type` + `entries`，可选 `enabled`）。
    /// 任务显式提供代理时默认启用该选择器。
    pub fn from_task_json(value: &serde_json::Value) -> Result<Self, String> {
        let object = value
            .as_object()
            .ok_or_else(|| "proxy 配置必须是对象".to_string())?;
        let type_text = object
            .get("type")
            .or_else(|| object.get("proxyType"))
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| "proxy.type 不能为空".to_string())?;
        let proxy_type =
            ProxyType::parse(type_text).ok_or_else(|| format!("未知的代理类型: {type_text}"))?;
        let host = object
            .get("host")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let port = object
            .get("port")
            .and_then(|value| {
                value
                    .as_i64()
                    .or_else(|| value.as_str()?.trim().parse::<i64>().ok())
            })
            .unwrap_or(0) as i32;
        if matches!(
            proxy_type,
            ProxyType::Http
                | ProxyType::Https
                | ProxyType::Socks4
                | ProxyType::Socks4a
                | ProxyType::Socks5
        ) && (host.is_empty() || !(1..=65535).contains(&port))
        {
            return Err("代理需要有效的 host 与 port".to_string());
        }
        let mut proxy = HttpProxy::new(proxy_type, host, port);
        proxy.user = object
            .get("user")
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        proxy.password = object
            .get("password")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        proxy.local = object
            .get("local")
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_string);
        proxy.prefer_native_implementation = object
            .get("preferNative")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        proxy.connect_method_preferred = object
            .get("connectMethodPreferred")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let filter = match object.get("filter") {
            None | Some(serde_json::Value::Null) => None,
            Some(value) => {
                let filter_object = value
                    .as_object()
                    .ok_or_else(|| "proxy.filter 必须是对象".to_string())?;
                let filter_type = match filter_object
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("blacklist")
                    .trim()
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "whitelist" => FilterType::Whitelist,
                    "blacklist" => FilterType::Blacklist,
                    other => return Err(format!("未知的过滤器类型: {other}")),
                };
                let entries = filter_object
                    .get("entries")
                    .and_then(serde_json::Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| item.as_str().map(str::to_string))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                Some(FilterList::new(filter_type, &entries))
            }
        };
        Ok(Self {
            proxy,
            range_requests_supported: object
                .get("rangeRequestsSupported")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true),
            filter,
            pac: proxy_type == ProxyType::Pac,
            reconnect_supported: object
                .get("reconnectSupported")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            enabled: object
                .get("enabled")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true),
        })
    }
}

/// 对应 `org.jdownloader.updatev2.FilterList.Type`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterType {
    Whitelist,
    Blacklist,
}

/// 对应 `org.jdownloader.updatev2.FilterList`。
#[derive(Clone, Debug)]
pub struct FilterList {
    filter_type: FilterType,
    entries: Vec<String>,
    /// 每项 `(accountPattern, domainPattern)`；注释/空行为 `(None, None)`。
    patterns: Vec<(Option<regex::Regex>, Option<regex::Regex>)>,
    valid_entries: usize,
}

impl FilterList {
    pub fn new(filter_type: FilterType, entries: &[String]) -> Self {
        let mut list = Self {
            filter_type,
            entries: Vec::new(),
            patterns: Vec::new(),
            valid_entries: 0,
        };
        list.set_entries(entries);
        list
    }

    pub fn filter_type(&self) -> FilterType {
        self.filter_type
    }

    pub fn set_filter_type(&mut self, filter_type: FilterType) {
        self.filter_type = filter_type;
    }

    pub fn entries(&self) -> &[String] {
        &self.entries
    }

    pub fn size(&self) -> usize {
        self.valid_entries
    }

    /// 对应 `FilterList.setEntries`：跳过空行与 `//`/`#` 注释；含 `@` 时 `@` 前为账号正则、
    /// 后为主机正则（取最后一个 `@`）；正则编译失败时账号退回 `.*quote(user).*`，
    /// 主机先尝试把 `*` 替换为 `.*`，再退回 `.*quote(host).*`。
    pub fn set_entries(&mut self, entries: &[String]) {
        self.valid_entries = 0;
        self.entries = entries.to_vec();
        let mut compiled = Vec::with_capacity(entries.len());
        for raw in entries {
            let entry = raw.trim();
            if entry.is_empty() || entry.starts_with("//") || entry.starts_with('#') {
                compiled.push((None, None));
                continue;
            }
            self.valid_entries += 1;
            if let Some(index) = entry.rfind('@') {
                if index + 1 < entry.len() {
                    let username = &entry[..index];
                    let host = &entry[index + 1..];
                    let account_pattern = compile_account_pattern(username);
                    let domain_pattern = compile_domain_pattern(host);
                    compiled.push((account_pattern, domain_pattern));
                    continue;
                }
            }
            compiled.push((None, compile_domain_pattern(entry)));
        }
        self.patterns = compiled;
    }

    /// 对应 `FilterList.validate(String host, String user)`：
    /// 黑名单命中则拒绝；白名单命中则允许，白名单没有任何有效项时放行全部。
    pub fn validate(&self, host: Option<&str>, user: Option<&str>) -> bool {
        let host = host.unwrap_or("");
        let user = user.unwrap_or("");
        match self.filter_type {
            FilterType::Blacklist => {
                for (account, domain) in &self.patterns {
                    if let Some(domain) = domain {
                        let domain_hit = domain.is_match(host);
                        let account_hit = account.as_ref().is_none_or(|p| p.is_match(user));
                        if domain_hit && account_hit {
                            return false;
                        }
                    }
                }
                true
            }
            FilterType::Whitelist => {
                for (account, domain) in &self.patterns {
                    if let Some(domain) = domain {
                        let domain_hit = domain.is_match(host);
                        let account_hit = account.as_ref().is_none_or(|p| p.is_match(user));
                        if domain_hit && account_hit {
                            return true;
                        }
                    }
                }
                self.valid_entries == 0
            }
        }
    }
}

fn compile_case_insensitive(pattern: &str) -> Option<regex::Regex> {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .build()
        .ok()
}

fn compile_account_pattern(pattern: &str) -> Option<regex::Regex> {
    compile_case_insensitive(pattern).or_else(|| {
        let escaped = regex::escape(pattern);
        compile_case_insensitive(&format!(".*{escaped}.*"))
    })
}

fn compile_domain_pattern(pattern: &str) -> Option<regex::Regex> {
    if let Some(regex) = compile_case_insensitive(pattern) {
        return Some(regex);
    }
    if pattern.contains('*') {
        if let Some(regex) = compile_case_insensitive(&pattern.replace('*', ".*")) {
            return Some(regex);
        }
    }
    let escaped = regex::escape(pattern);
    compile_case_insensitive(&format!(".*{escaped}.*"))
}

/// 对应 `jd.controlling.proxy.SelectedProxy`：携带来源选择器 id 的代理副本。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectedProxy {
    pub selector_id: u64,
    pub proxy: HttpProxy,
}

impl SelectedProxy {
    pub fn new(selector_id: u64, proxy: HttpProxy) -> Self {
        Self { selector_id, proxy }
    }

    pub fn selector_id(&self) -> u64 {
        self.selector_id
    }

    pub fn get_proxy(&self) -> &HttpProxy {
        &self.proxy
    }
}

/// 对应 `jd.controlling.proxy.ConnectionBan` 的封禁类型。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BanKind {
    AuthExceptionGeneric,
    GenericConnectException,
    PluginRelated { host: String },
    ConnectExceptionInPlugin { host: String },
    EndPointConnectException { url: String },
}

/// 对应 `AbstractBan` 及其五个具体子类。
#[derive(Clone, Debug)]
pub struct ConnectionBan {
    pub selector_id: u64,
    pub proxy: HttpProxy,
    pub auth_hash: String,
    pub kind: BanKind,
    pub url: Option<String>,
    created_ms: u64,
}

impl ConnectionBan {
    pub fn new(selector_id: u64, proxy: HttpProxy, kind: BanKind, url: Option<String>) -> Self {
        Self::with_created_ms(selector_id, proxy, kind, url, now_millis())
    }

    pub fn with_created_ms(
        selector_id: u64,
        proxy: HttpProxy,
        kind: BanKind,
        url: Option<String>,
        created_ms: u64,
    ) -> Self {
        Self {
            selector_id,
            auth_hash: proxy_auth_hash(&proxy),
            proxy,
            kind,
            url,
            created_ms,
        }
    }

    pub fn auth_exception_generic(selector_id: u64, proxy: HttpProxy, url: &str) -> Self {
        Self::new(
            selector_id,
            proxy,
            BanKind::AuthExceptionGeneric,
            Some(url.to_string()),
        )
    }

    pub fn generic_connect_exception(selector_id: u64, proxy: HttpProxy, url: &str) -> Self {
        Self::new(
            selector_id,
            proxy,
            BanKind::GenericConnectException,
            Some(url.to_string()),
        )
    }

    pub fn plugin_related(selector_id: u64, proxy: HttpProxy, plugin_host: &str) -> Self {
        Self::new(
            selector_id,
            proxy,
            BanKind::PluginRelated {
                host: plugin_host.to_string(),
            },
            None,
        )
    }

    pub fn connect_exception_in_plugin(
        selector_id: u64,
        proxy: HttpProxy,
        plugin_host: &str,
    ) -> Self {
        Self::new(
            selector_id,
            proxy,
            BanKind::ConnectExceptionInPlugin {
                host: plugin_host.to_string(),
            },
            None,
        )
    }

    pub fn endpoint_connect_exception(selector_id: u64, proxy: HttpProxy, url: &str) -> Self {
        Self::new(
            selector_id,
            proxy,
            BanKind::EndPointConnectException {
                url: url.to_string(),
            },
            Some(url.to_string()),
        )
    }

    pub fn created_ms(&self) -> u64 {
        self.created_ms
    }

    pub fn expire_timeout_ms(&self) -> Option<u64> {
        match self.kind {
            BanKind::GenericConnectException
            | BanKind::ConnectExceptionInPlugin { .. }
            | BanKind::EndPointConnectException { .. } => Some(15 * 60 * 1000),
            _ => None,
        }
    }

    pub fn is_expired(&self) -> bool {
        if let Some(timeout) = self.expire_timeout_ms() {
            if now_millis().saturating_sub(self.created_ms) > timeout {
                return true;
            }
        }
        false
    }

    fn bump_created(&mut self, other_ms: u64) {
        self.created_ms = self.created_ms.max(other_ms);
    }

    /// 对应各 `canSwallow`：同维度封禁时保留旧记录（或合并创建时间），避免列表膨胀。
    pub fn can_swallow(&mut self, other: &ConnectionBan) -> bool {
        match self.kind {
            BanKind::AuthExceptionGeneric => {
                matches!(
                    other.kind,
                    BanKind::AuthExceptionGeneric | BanKind::GenericConnectException
                ) && self.proxy.endpoint_equals(&other.proxy)
            }
            BanKind::GenericConnectException => {
                matches!(
                    other.kind,
                    BanKind::AuthExceptionGeneric | BanKind::GenericConnectException
                ) && self.proxy.endpoint_equals(&other.proxy)
                    && matches!(other.kind, BanKind::GenericConnectException)
                    && {
                        self.bump_created(other.created_ms);
                        true
                    }
            }
            BanKind::PluginRelated { .. } => match &other.kind {
                BanKind::PluginRelated { host } | BanKind::ConnectExceptionInPlugin { host } => {
                    let self_host = match &self.kind {
                        BanKind::PluginRelated { host } => host,
                        _ => "",
                    };
                    self.proxy.endpoint_equals(&other.proxy) && self_host.eq_ignore_ascii_case(host)
                }
                _ => false,
            },
            BanKind::ConnectExceptionInPlugin { .. } => {
                let self_host = match &self.kind {
                    BanKind::ConnectExceptionInPlugin { host } => host.clone(),
                    _ => String::new(),
                };
                let base_ok = match &other.kind {
                    BanKind::PluginRelated { host }
                    | BanKind::ConnectExceptionInPlugin { host } => {
                        self.proxy.endpoint_equals(&other.proxy)
                            && self_host.eq_ignore_ascii_case(host)
                    }
                    _ => false,
                };
                if base_ok && matches!(other.kind, BanKind::ConnectExceptionInPlugin { .. }) {
                    self.bump_created(other.created_ms);
                    true
                } else {
                    false
                }
            }
            BanKind::EndPointConnectException { .. } => {
                if !matches!(other.kind, BanKind::EndPointConnectException { .. }) {
                    return false;
                }
                let (Some(self_parts), Some(other_parts)) = (
                    self.url.as_deref().and_then(url_parts),
                    other.url.as_deref().and_then(url_parts),
                ) else {
                    return false;
                };
                if self.proxy.endpoint_equals(&other.proxy)
                    && self_parts.2 == other_parts.2
                    && self_parts.1.eq_ignore_ascii_case(&other_parts.1)
                    && self_parts.0.eq_ignore_ascii_case(&other_parts.0)
                {
                    self.bump_created(other.created_ms);
                    true
                } else {
                    false
                }
            }
        }
    }

    pub fn is_selector_banned_by_plugin(
        &self,
        plugin_host: Option<&str>,
        ignore_connect_bans: bool,
    ) -> bool {
        match &self.kind {
            BanKind::AuthExceptionGeneric | BanKind::PluginRelated { .. } => true,
            BanKind::GenericConnectException | BanKind::ConnectExceptionInPlugin { .. } => {
                !ignore_connect_bans
            }
            BanKind::EndPointConnectException { .. } => {
                if ignore_connect_bans {
                    return false;
                }
                let Some(plugin_host) = plugin_host else {
                    return false;
                };
                let Some(ban_host) = self.url.as_deref().and_then(url_parts).map(|parts| parts.1)
                else {
                    return false;
                };
                ban_host
                    .to_ascii_lowercase()
                    .contains(&plugin_host.to_ascii_lowercase())
            }
        }
    }

    pub fn is_proxy_banned_by_url_or_plugin(
        &self,
        org_reference: &HttpProxy,
        url: &str,
        ignore_connect_bans: bool,
    ) -> bool {
        match &self.kind {
            BanKind::AuthExceptionGeneric => self.proxy == *org_reference,
            BanKind::GenericConnectException | BanKind::ConnectExceptionInPlugin { .. } => {
                !ignore_connect_bans && self.proxy == *org_reference
            }
            BanKind::PluginRelated { .. } => self.proxy == *org_reference,
            BanKind::EndPointConnectException { .. } => {
                if ignore_connect_bans || !self.proxy.endpoint_equals(org_reference) {
                    return false;
                }
                let (Some(ban_parts), Some(url_parts)) =
                    (self.url.as_deref().and_then(url_parts), url_parts(url))
                else {
                    return false;
                };
                ban_parts.2 == url_parts.2
                    && ban_parts.1.eq_ignore_ascii_case(&url_parts.1)
                    && ban_parts.0.eq_ignore_ascii_case(&url_parts.0)
            }
        }
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn proxy_auth_hash(proxy: &HttpProxy) -> String {
    let mut hasher = Sha256::new();
    hasher.update(
        format!(
            "{}:{}",
            proxy.user.as_deref().unwrap_or(""),
            proxy.password.as_deref().unwrap_or("")
        )
        .as_bytes(),
    );
    format!("{:x}", hasher.finalize())
}

/// 返回 `(protocol, host, port)`；端口缺省按 http=80、https=443、ftp=21 解析。
fn url_parts(url: &str) -> Option<(String, String, i32)> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let protocol = parsed.scheme().to_ascii_lowercase();
    let port = parsed.port_or_known_default()? as i32;
    Some((protocol, host, port))
}

/// 对应 `jd.controlling.proxy.SelectProxyByURLHook`。
pub trait SelectProxyByUrlHook: Send + Sync {
    fn on_proxy_chosen(&self, url: &str, proxies: &mut Vec<SelectedProxy>);
}

impl<F> SelectProxyByUrlHook for F
where
    F: Fn(&str, &mut Vec<SelectedProxy>) + Send + Sync,
{
    fn on_proxy_chosen(&self, url: &str, proxies: &mut Vec<SelectedProxy>) {
        self(url, proxies);
    }
}

static NEXT_SELECTOR_ID: AtomicU64 = AtomicU64::new(1);

fn next_selector_id() -> u64 {
    NEXT_SELECTOR_ID.fetch_add(1, Ordering::Relaxed)
}

/// 对应 `AbstractProxySelectorImpl` 中与具体代理类型无关的状态。
pub struct SelectorBase {
    pub id: u64,
    enabled: AtomicBool,
    filter: Mutex<Option<FilterList>>,
    resume_allowed: AtomicBool,
    reconnect_supported: AtomicBool,
    ban_list: Mutex<Vec<ConnectionBan>>,
    hooks: Mutex<Vec<Arc<dyn SelectProxyByUrlHook>>>,
}

impl SelectorBase {
    pub fn new() -> Self {
        Self {
            id: next_selector_id(),
            enabled: AtomicBool::new(true),
            filter: Mutex::new(None),
            resume_allowed: AtomicBool::new(true),
            reconnect_supported: AtomicBool::new(false),
            ban_list: Mutex::new(Vec::new()),
            hooks: Mutex::new(Vec::new()),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn set_enabled(&self, enabled: bool) -> bool {
        let previous = self.enabled.swap(enabled, Ordering::Relaxed);
        if enabled {
            self.clear_ban_list();
        }
        previous
    }

    pub fn filter(&self) -> Option<FilterList> {
        self.filter.lock().unwrap().clone()
    }

    pub fn set_filter(&self, filter: Option<FilterList>) {
        *self.filter.lock().unwrap() = filter;
    }

    pub fn is_allowed_by_filter(&self, host: &str, account_user: Option<&str>) -> bool {
        let guard = self.filter.lock().unwrap();
        guard
            .as_ref()
            .is_none_or(|filter| filter.validate(Some(host), account_user))
    }

    pub fn resume_allowed(&self) -> bool {
        self.resume_allowed.load(Ordering::Relaxed)
    }

    pub fn set_resume_allowed(&self, allowed: bool) {
        self.resume_allowed.store(allowed, Ordering::Relaxed);
    }

    pub fn reconnect_supported(&self) -> bool {
        self.reconnect_supported.load(Ordering::Relaxed)
    }

    pub fn set_reconnect_supported(&self, supported: bool) {
        self.reconnect_supported.store(supported, Ordering::Relaxed);
    }

    pub fn clear_ban_list(&self) {
        self.ban_list.lock().unwrap().clear();
    }

    pub fn add_session_ban(&self, mut new_ban: ConnectionBan) {
        if new_ban.selector_id != self.id {
            new_ban.selector_id = self.id;
        }
        let mut bans = self.ban_list.lock().unwrap();
        let mut add_flag = true;
        let mut index = 0;
        while index < bans.len() {
            if bans[index].is_expired() {
                bans.remove(index);
                continue;
            }
            if bans[index].can_swallow(&new_ban) {
                add_flag = false;
                index += 1;
            } else if new_ban.can_swallow(&bans[index]) {
                bans.remove(index);
            } else {
                index += 1;
            }
        }
        if add_flag {
            bans.push(new_ban);
        }
    }

    pub fn get_ban_list(&self) -> Vec<ConnectionBan> {
        self.ban_list.lock().unwrap().clone()
    }

    pub fn check_proxy_banned_for(
        &self,
        org_reference: &HttpProxy,
        url: &str,
        ignore_connect_bans: bool,
    ) -> bool {
        let mut bans = self.ban_list.lock().unwrap();
        let mut index = 0;
        while index < bans.len() {
            if bans[index].is_expired() {
                bans.remove(index);
                continue;
            }
            if bans[index].is_proxy_banned_by_url_or_plugin(org_reference, url, ignore_connect_bans)
            {
                return true;
            }
            index += 1;
        }
        false
    }

    pub fn check_selector_banned_for(
        &self,
        plugin_host: Option<&str>,
        ignore_connect_bans: bool,
    ) -> bool {
        let mut bans = self.ban_list.lock().unwrap();
        let mut index = 0;
        while index < bans.len() {
            if bans[index].is_expired() {
                bans.remove(index);
                continue;
            }
            if bans[index].is_selector_banned_by_plugin(plugin_host, ignore_connect_bans) {
                return true;
            }
            index += 1;
        }
        false
    }

    pub fn add_select_proxy_by_url_hook(&self, hook: Arc<dyn SelectProxyByUrlHook>) {
        let mut hooks = self.hooks.lock().unwrap();
        if !hooks.iter().any(|existing| Arc::ptr_eq(existing, &hook)) {
            hooks.push(hook);
        }
    }

    pub fn remove_select_proxy_by_url_hook(&self, hook: &Arc<dyn SelectProxyByUrlHook>) {
        self.hooks
            .lock()
            .unwrap()
            .retain(|existing| !Arc::ptr_eq(existing, hook));
    }

    pub fn run_proxy_hooks(&self, url: &str, proxies: &mut Vec<SelectedProxy>) {
        let hooks: Vec<Arc<dyn SelectProxyByUrlHook>> = self.hooks.lock().unwrap().clone();
        for hook in hooks {
            hook.on_proxy_chosen(url, proxies);
        }
    }
}

impl Default for SelectorBase {
    fn default() -> Self {
        Self::new()
    }
}

/// 对应 `AbstractProxySelectorImpl` 的公开行为。
pub trait ProxySelector: Send + Sync {
    fn base(&self) -> &SelectorBase;
    fn selected_proxy(&self) -> SelectedProxy;
    fn proxy_type(&self) -> ProxyType;
    /// 对应 `setType(Type)`；不允许修改的选择器返回 Err。
    fn set_proxy_type(&self, value: ProxyType) -> Result<(), String>;
    fn get_proxies_by_url(&self, url: &str) -> Vec<SelectedProxy>;
    fn details_string(&self) -> String;
    fn to_export_string(&self) -> Option<String>;
    fn is_local(&self) -> bool;
    fn is_reconnect_supported(&self) -> bool {
        self.base().reconnect_supported()
    }
    fn set_reconnect_supported(&self, supported: bool) {
        self.base().set_reconnect_supported(supported);
    }
    fn is_prefer_native_implementation(&self) -> bool;
    fn set_prefer_native_implementation(&self, value: bool) -> Result<(), String>;
    /// 对应 `SingleBasicProxySelectorImpl.setTempAuth`；无代理选择器不支持。
    fn set_temp_auth(&self, user: Option<&str>, pass: Option<&str>) -> Result<(), String>;

    fn id(&self) -> u64 {
        self.base().id
    }

    fn is_enabled(&self) -> bool {
        self.base().enabled()
    }

    fn set_enabled(&self, enabled: bool) -> bool {
        self.base().set_enabled(enabled)
    }

    fn filter(&self) -> Option<FilterList> {
        self.base().filter()
    }

    fn set_filter(&self, filter: Option<FilterList>) {
        self.base().set_filter(filter);
    }

    fn is_allowed_by_filter(&self, host: &str, account_user: Option<&str>) -> bool {
        self.base().is_allowed_by_filter(host, account_user)
    }

    fn is_resume_allowed(&self) -> bool {
        self.is_local() || self.base().resume_allowed()
    }

    fn set_resume_allowed(&self, allowed: bool) {
        self.base().set_resume_allowed(allowed);
    }

    fn clear_ban_list(&self) {
        self.base().clear_ban_list();
    }

    fn add_session_ban(&self, ban: ConnectionBan) {
        self.base().add_session_ban(ban);
    }

    fn get_ban_list(&self) -> Vec<ConnectionBan> {
        self.base().get_ban_list()
    }

    fn is_proxy_banned_for(
        &self,
        org_reference: &HttpProxy,
        url: &str,
        ignore_connect_bans: bool,
    ) -> bool {
        self.base()
            .check_proxy_banned_for(org_reference, url, ignore_connect_bans)
    }

    fn is_selector_banned_for(&self, plugin_host: Option<&str>, ignore_connect_bans: bool) -> bool {
        self.base()
            .check_selector_banned_for(plugin_host, ignore_connect_bans)
    }

    fn add_select_proxy_by_url_hook(&self, hook: Arc<dyn SelectProxyByUrlHook>) {
        self.base().add_select_proxy_by_url_hook(hook);
    }

    fn remove_select_proxy_by_url_hook(&self, hook: &Arc<dyn SelectProxyByUrlHook>) {
        self.base().remove_select_proxy_by_url_hook(hook);
    }
}

struct SingleSelectorState {
    proxy: HttpProxy,
    username: Option<String>,
    password: Option<String>,
    temp_user: Option<String>,
    temp_pass: Option<String>,
}

/// 对应 `jd.controlling.proxy.SingleBasicProxySelectorImpl`（并兼容 `SingleDirectGatewaySelector`）。
pub struct SingleBasicProxySelector {
    base: SelectorBase,
    state: Mutex<SingleSelectorState>,
}

impl SingleBasicProxySelector {
    pub fn new(raw_proxy: HttpProxy) -> Self {
        let selector = Self {
            base: SelectorBase::new(),
            state: Mutex::new(SingleSelectorState {
                username: raw_proxy.user.clone(),
                password: raw_proxy.password.clone(),
                proxy: raw_proxy,
                temp_user: None,
                temp_pass: None,
            }),
        };
        selector
    }

    pub fn from_proxy_data(proxy_data: &ProxyData) -> Self {
        let selector = Self::new(proxy_data.proxy.clone());
        {
            let mut state = selector.state.lock().unwrap();
            state.username = proxy_data.proxy.user.clone();
            state.password = proxy_data.proxy.password.clone();
            state.proxy.connect_method_preferred = proxy_data.proxy.connect_method_preferred;
        }
        selector.set_filter(proxy_data.filter.clone());
        selector.set_resume_allowed(proxy_data.range_requests_supported);
        selector.base.set_enabled(proxy_data.enabled);
        selector
            .base
            .set_reconnect_supported(proxy_data.reconnect_supported);
        selector
    }

    pub fn to_proxy_data(&self) -> ProxyData {
        let state = self.state.lock().unwrap();
        let mut proxy = state.proxy.clone();
        proxy.user = state.username.clone();
        proxy.password = state.password.clone();
        let reconnect = self.base.reconnect_supported();
        let enabled = self.base.enabled();
        let filter = self.filter();
        let resume = self.base.resume_allowed();
        ProxyData {
            proxy,
            range_requests_supported: resume,
            filter,
            pac: false,
            reconnect_supported: reconnect,
            enabled,
        }
    }

    pub fn proxy_host(&self) -> String {
        self.state.lock().unwrap().proxy.host.clone()
    }

    pub fn proxy_port(&self) -> i32 {
        self.state.lock().unwrap().proxy.port
    }

    pub fn set_host(&self, value: &str) {
        let mut state = self.state.lock().unwrap();
        if state.proxy.host != value {
            state.proxy.host = value.to_string();
            drop(state);
            self.clear_ban_list();
        }
    }

    pub fn set_port(&self, port: i32) {
        let mut state = self.state.lock().unwrap();
        if state.proxy.port != port {
            state.proxy.port = port;
            drop(state);
            self.clear_ban_list();
        }
    }

    pub fn set_user(&self, user: Option<&str>) {
        let mut state = self.state.lock().unwrap();
        if state.proxy.user.as_deref() != user {
            state.proxy.user = user.map(str::to_string);
            state.username = user.map(str::to_string);
            state.temp_user = None;
            state.temp_pass = None;
            drop(state);
            self.clear_ban_list();
        }
    }

    pub fn set_password(&self, password: Option<&str>) {
        let mut state = self.state.lock().unwrap();
        if state.proxy.password.as_deref() != password {
            state.proxy.password = password.map(str::to_string);
            state.password = password.map(str::to_string);
            state.temp_user = None;
            state.temp_pass = None;
            drop(state);
            self.clear_ban_list();
        }
    }

    pub fn username(&self) -> Option<String> {
        let state = self.state.lock().unwrap();
        match &state.temp_user {
            Some(user) => Some(format!("(Temp){user}")),
            None => state.username.clone(),
        }
    }

    pub fn password(&self) -> Option<String> {
        let state = self.state.lock().unwrap();
        match &state.temp_pass {
            Some(pass) => Some(format!("(Temp){pass}")),
            None => state.password.clone(),
        }
    }

    pub fn _get_username(&self) -> Option<String> {
        let state = self.state.lock().unwrap();
        match &state.temp_user {
            Some(user) => Some(user.clone()),
            None => state.username.clone(),
        }
    }

    pub fn _get_password(&self) -> Option<String> {
        let state = self.state.lock().unwrap();
        match &state.temp_pass {
            Some(pass) => Some(pass.clone()),
            None => state.password.clone(),
        }
    }

    pub fn set_temp_auth_impl(&self, user: Option<&str>, pass: Option<&str>) {
        let mut state = self.state.lock().unwrap();
        state.proxy.user = user.map(str::to_string).or(state.username.clone());
        state.proxy.password = pass.map(str::to_string).or(state.password.clone());
        state.temp_user = user.map(str::to_string);
        state.temp_pass = pass.map(str::to_string);
        let clear = user.is_some() || pass.is_some();
        drop(state);
        if clear {
            self.clear_ban_list();
        }
    }

    fn export_string_for(
        &self,
        proxy: &HttpProxy,
        username: Option<&str>,
        password: Option<&str>,
    ) -> Option<String> {
        let mut out = String::new();
        match proxy.proxy_type {
            ProxyType::Http => out.push_str("http://"),
            ProxyType::Https => out.push_str("https://"),
            ProxyType::Socks4 => out.push_str("socks4://"),
            ProxyType::Socks4a => out.push_str("socks4a://"),
            ProxyType::Socks5 => out.push_str("socks5://"),
            ProxyType::Direct => {
                if let Some(local) = &proxy.local {
                    return Some(format!("direct://{local}"));
                }
                return None;
            }
            _ => return None,
        }
        let mut has_user_info = false;
        if let Some(user) = username {
            if !user.is_empty() {
                out.push_str(user);
                has_user_info = true;
            }
        }
        if let Some(pass) = password {
            if !pass.is_empty() {
                if has_user_info {
                    out.push(':');
                }
                has_user_info = true;
                out.push_str(pass);
            }
        }
        if has_user_info {
            out.push('@');
        }
        out.push_str(&proxy.host);
        if proxy.port > 0 {
            out.push(':');
            out.push_str(&proxy.port.to_string());
        }
        Some(out)
    }
}

impl ProxySelector for SingleBasicProxySelector {
    fn base(&self) -> &SelectorBase {
        &self.base
    }

    fn selected_proxy(&self) -> SelectedProxy {
        SelectedProxy::new(self.base.id, self.state.lock().unwrap().proxy.clone())
    }

    fn proxy_type(&self) -> ProxyType {
        self.state.lock().unwrap().proxy.proxy_type
    }

    fn set_proxy_type(&self, value: ProxyType) -> Result<(), String> {
        match value {
            ProxyType::Http
            | ProxyType::Https
            | ProxyType::Socks4
            | ProxyType::Socks4a
            | ProxyType::Socks5 => {
                let mut state = self.state.lock().unwrap();
                // SingleDirectGatewaySelector 禁止改类型/主机/端口。
                if state.proxy.proxy_type == ProxyType::Direct {
                    return Err(value.as_str().to_string());
                }
                state.proxy.proxy_type = value;
                Ok(())
            }
            _ => Err(value.as_str().to_string()),
        }
    }

    fn get_proxies_by_url(&self, url: &str) -> Vec<SelectedProxy> {
        let mut list = vec![self.selected_proxy()];
        self.base.run_proxy_hooks(url, &mut list);
        list
    }

    fn details_string(&self) -> String {
        let proxy = self.selected_proxy().proxy;
        let ret = proxy.to_display_string();
        match self.username() {
            Some(user) if !user.is_empty() => format!("{user}@{ret}"),
            _ => ret,
        }
    }

    fn to_export_string(&self) -> Option<String> {
        let state = self.state.lock().unwrap();
        let username = state.temp_user.as_deref().or(state.username.as_deref());
        let password = state.temp_pass.as_deref().or(state.password.as_deref());
        self.export_string_for(&state.proxy, username, password)
    }

    fn is_local(&self) -> bool {
        let kind = self.state.lock().unwrap().proxy.proxy_type;
        kind == ProxyType::Direct || kind == ProxyType::None
    }

    fn is_reconnect_supported(&self) -> bool {
        // SingleDirectGatewaySelector 显式返回 false，其余沿用基类开关。
        if self.proxy_type() == ProxyType::Direct {
            return false;
        }
        self.base.reconnect_supported()
    }

    fn is_prefer_native_implementation(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .proxy
            .prefer_native_implementation
    }

    fn set_prefer_native_implementation(&self, value: bool) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        if state.proxy.prefer_native_implementation != value {
            state.proxy.prefer_native_implementation = value;
            drop(state);
            self.clear_ban_list();
        }
        Ok(())
    }

    fn set_temp_auth(&self, user: Option<&str>, pass: Option<&str>) -> Result<(), String> {
        self.set_temp_auth_impl(user, pass);
        Ok(())
    }

    fn is_proxy_banned_for(
        &self,
        org_reference: &HttpProxy,
        url: &str,
        ignore_connect_bans: bool,
    ) -> bool {
        if self.selected_proxy().proxy != *org_reference {
            return false;
        }
        self.base
            .check_proxy_banned_for(org_reference, url, ignore_connect_bans)
    }

    fn is_selector_banned_for(&self, plugin_host: Option<&str>, ignore_connect_bans: bool) -> bool {
        self.base
            .check_selector_banned_for(plugin_host, ignore_connect_bans)
    }
}

/// 对应 `jd.controlling.proxy.NoProxySelector`。
pub struct NoProxySelector {
    inner: SingleBasicProxySelector,
}

impl NoProxySelector {
    pub fn new() -> Self {
        let inner = SingleBasicProxySelector::new(HttpProxy::none());
        inner.base.set_reconnect_supported(true);
        Self { inner }
    }

    pub fn from_proxy_data(proxy_data: &ProxyData) -> Self {
        let selector = Self::new();
        selector.inner.set_enabled(proxy_data.enabled);
        selector.inner.set_filter(proxy_data.filter.clone());
        selector
    }
}

impl Default for NoProxySelector {
    fn default() -> Self {
        Self::new()
    }
}

impl ProxySelector for NoProxySelector {
    fn base(&self) -> &SelectorBase {
        &self.inner.base
    }

    fn selected_proxy(&self) -> SelectedProxy {
        self.inner.selected_proxy()
    }

    fn proxy_type(&self) -> ProxyType {
        if self.inner.proxy_type() == ProxyType::None {
            ProxyType::None
        } else {
            self.inner.proxy_type()
        }
    }

    fn set_proxy_type(&self, value: ProxyType) -> Result<(), String> {
        Err(value.as_str().to_string())
    }

    fn get_proxies_by_url(&self, url: &str) -> Vec<SelectedProxy> {
        self.inner.get_proxies_by_url(url)
    }

    fn details_string(&self) -> String {
        self.inner.details_string()
    }

    fn to_export_string(&self) -> Option<String> {
        Some("none://".to_string())
    }

    fn is_local(&self) -> bool {
        true
    }

    fn is_reconnect_supported(&self) -> bool {
        true
    }

    fn set_reconnect_supported(&self, _supported: bool) {
        // NoProxySelector 恒为可重连。
    }

    fn is_prefer_native_implementation(&self) -> bool {
        self.inner.is_prefer_native_implementation()
    }

    fn set_prefer_native_implementation(&self, value: bool) -> Result<(), String> {
        self.inner.set_prefer_native_implementation(value)
    }

    fn set_temp_auth(&self, _user: Option<&str>, _pass: Option<&str>) -> Result<(), String> {
        Err("NoProxySelector".to_string())
    }
}

/// 对应 `jd.controlling.proxy.ProxyEvent.Types`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyEventType {
    Added,
    Removed,
    Refresh,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyEvent {
    pub event_type: ProxyEventType,
    pub selector_id: Option<u64>,
}

/// 代理连接失败分类（对应 `ProxyConnectException` / `ProxyEndpointConnectException` /
/// `ProxyAuthException` 三种上游异常）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyFailureKind {
    EndpointConnect,
    Connect,
    Auth,
}

impl ProxyFailureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EndpointConnect => "endpoint-connect",
            Self::Connect => "connect",
            Self::Auth => "auth",
        }
    }
}

/// 从 reqwest 错误链判断是否为代理层连接失败；`None` 表示与代理无关。
pub fn classify_reqwest_proxy_error(error: &reqwest::Error) -> Option<ProxyFailureKind> {
    let mut text = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        text.push(' ');
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("proxy authentication") || lower.contains("407") {
        return Some(ProxyFailureKind::Auth);
    }
    if error.is_connect() || error.is_timeout() {
        if lower.contains("proxy")
            || lower.contains("socks")
            || lower.contains("tunnel")
            || error.is_connect()
        {
            return Some(ProxyFailureKind::Connect);
        }
    }
    if lower.contains("proxy")
        && (lower.contains("connect")
            || lower.contains("refused")
            || lower.contains("timed out")
            || lower.contains("timeout")
            || lower.contains("unreachable"))
    {
        return Some(ProxyFailureKind::Connect);
    }
    None
}

/// 对应 `jd.controlling.proxy.ProxyController`（去掉 Swing/JSonStorage/Queue 调度外壳，
/// 保留同步状态机与选择算法）。
pub struct ProxyController {
    selectors: Mutex<Vec<Arc<dyn ProxySelector>>>,
    events: Mutex<Vec<ProxyEvent>>,
    update_lock: Mutex<()>,
}

static GLOBAL_PROXY_CONTROLLER: OnceLock<ProxyController> = OnceLock::new();

impl ProxyController {
    pub fn new() -> Self {
        Self {
            selectors: Mutex::new(Vec::new()),
            events: Mutex::new(Vec::new()),
            update_lock: Mutex::new(()),
        }
    }

    pub fn instance() -> &'static Self {
        GLOBAL_PROXY_CONTROLLER.get_or_init(Self::new)
    }

    fn push_event(&self, event_type: ProxyEventType, selector_id: Option<u64>) {
        self.events.lock().unwrap().push(ProxyEvent {
            event_type,
            selector_id,
        });
    }

    pub fn get_events(&self) -> Vec<ProxyEvent> {
        self.events.lock().unwrap().clone()
    }

    pub fn get_list(&self) -> Vec<Arc<dyn ProxySelector>> {
        self.selectors.lock().unwrap().clone()
    }

    pub fn index_of(&self, selector: &Arc<dyn ProxySelector>) -> i32 {
        let list = self.selectors.lock().unwrap();
        list.iter()
            .position(|item| item.id() == selector.id())
            .map(|index| index as i32)
            .unwrap_or(-1)
    }

    pub fn add_proxy(&self, selector: Arc<dyn ProxySelector>) -> bool {
        let mut list = self.selectors.lock().unwrap();
        if list.iter().any(|item| item.id() == selector.id()) {
            return false;
        }
        list.push(selector);
        let id = list.last().map(|item| item.id());
        drop(list);
        self.push_event(ProxyEventType::Added, id);
        true
    }

    /// 对应 `setProxy`：加入自定义代理，并禁用现有的 NoProxy 选择器。
    pub fn set_proxy(&self, selector: Arc<dyn ProxySelector>) -> bool {
        let added = self.add_proxy(selector);
        if added {
            let enabled = self
                .selectors
                .lock()
                .unwrap()
                .last()
                .map(|item| item.is_enabled())
                .unwrap_or(false);
            if enabled {
                let none = self.get_none_selector();
                if none.is_enabled() {
                    self.set_enabled(&none, false);
                }
            }
        }
        added
    }

    pub fn remove_proxy(&self, selector: &Arc<dyn ProxySelector>) -> bool {
        let mut list = self.selectors.lock().unwrap();
        let Some(index) = list.iter().position(|item| item.id() == selector.id()) else {
            return false;
        };
        list.remove(index);
        let id = selector.id();
        drop(list);
        self.push_event(ProxyEventType::Removed, Some(id));
        true
    }

    /// 对应 `move(List<AbstractProxySelectorImpl>, int)`：把选中项移到 drop_row（0 起始）。
    pub fn move_selectors(&self, transfer: &[Arc<dyn ProxySelector>], drop_row: i32) {
        if transfer.is_empty() {
            return;
        }
        let transfer_ids: Vec<u64> = transfer.iter().map(|item| item.id()).collect();
        let mut list = self.selectors.lock().unwrap();
        let drop_index = if drop_row < 0 {
            0
        } else {
            drop_row.min(list.len() as i32) as usize
        };
        let mut before: Vec<Arc<dyn ProxySelector>> = list
            .iter()
            .take(drop_index)
            .filter(|item| !transfer_ids.contains(&item.id()))
            .cloned()
            .collect();
        let after: Vec<Arc<dyn ProxySelector>> = list
            .iter()
            .skip(drop_index)
            .filter(|item| !transfer_ids.contains(&item.id()))
            .cloned()
            .collect();
        before.extend(
            list.iter()
                .filter(|item| transfer_ids.contains(&item.id()))
                .cloned(),
        );
        before.extend(after);
        *list = before;
        drop(list);
        self.push_event(ProxyEventType::Refresh, None);
    }

    fn get_none_selector(&self) -> Arc<dyn ProxySelector> {
        if let Some(found) = self
            .selectors
            .lock()
            .unwrap()
            .iter()
            .find(|item| item.proxy_type() == ProxyType::None)
            .cloned()
        {
            return found;
        }
        let none: Arc<dyn ProxySelector> = Arc::new(NoProxySelector::new());
        self.add_proxy(none.clone());
        none
    }

    pub fn get_none_proxy(&self) -> SelectedProxy {
        self.get_none_selector().selected_proxy()
    }

    pub fn convert(&self, proxy: &HttpProxy) -> Option<Arc<dyn ProxySelector>> {
        match proxy.proxy_type {
            ProxyType::None => Some(Arc::new(NoProxySelector::new())),
            ProxyType::Direct => {
                if proxy.local.is_none() {
                    Some(Arc::new(NoProxySelector::new()))
                } else {
                    Some(Arc::new(SingleBasicProxySelector::new(proxy.clone())))
                }
            }
            ProxyType::Http
            | ProxyType::Https
            | ProxyType::Socks4
            | ProxyType::Socks4a
            | ProxyType::Socks5 => Some(Arc::new(SingleBasicProxySelector::new(proxy.clone()))),
            ProxyType::Pac => None,
        }
    }

    /// 对应 `getProxySelectors(DownloadLinkCandidate, ...)` 的选择部分：按 host 列表过滤，
    /// 每个选择器最多贡献一次，未开启代理轮换时最多返回 1 个。
    pub fn get_proxy_selectors(
        &self,
        plugin_host: &str,
        hosts: &[String],
        account_user: Option<&str>,
        proxy_rotation_enabled: bool,
        ignore_connect_bans: bool,
        ignore_all_bans: bool,
    ) -> Vec<Arc<dyn ProxySelector>> {
        let mut max_results = if proxy_rotation_enabled { i32::MAX } else { 1 };
        let mut selectors = self.get_list();
        let mut result: Vec<Arc<dyn ProxySelector>> = Vec::new();
        for host in hosts {
            if selectors.is_empty() || max_results == 0 {
                break;
            }
            let mut index = 0;
            while index < selectors.len() {
                if max_results == 0 {
                    break;
                }
                let selector = selectors[index].clone();
                if !selector.is_enabled() {
                    selectors.remove(index);
                    continue;
                }
                if selector.is_allowed_by_filter(host, account_user) {
                    max_results -= 1;
                    selectors.remove(index);
                    if ignore_all_bans
                        || !selector.is_selector_banned_for(Some(plugin_host), ignore_connect_bans)
                    {
                        if !result.iter().any(|item| item.id() == selector.id()) {
                            result.push(selector);
                        }
                    }
                } else {
                    index += 1;
                }
            }
        }
        result
    }

    fn hosts_for_url(url: &str, plugin_host: Option<&str>) -> Vec<String> {
        if let Some(host) = plugin_host {
            return vec![host.to_string()];
        }
        let mut hosts = Vec::new();
        if let Some(tld_host) = DirectHttp::site_host(url, false) {
            hosts.push(tld_host);
        }
        if let Some(full_host) = DirectHttp::site_host(url, true) {
            if !hosts
                .iter()
                .any(|host| host.eq_ignore_ascii_case(&full_host))
            {
                hosts.insert(0, full_host);
            }
        }
        hosts
    }

    pub fn get_proxies_by_url(&self, url: &str) -> Vec<SelectedProxy> {
        let first = self.get_proxies_by_url_with(url, false, false, None, None, true);
        if !first.is_empty() {
            return first;
        }
        let second = self.get_proxies_by_url_with(url, true, false, None, None, true);
        if !second.is_empty() {
            return second;
        }
        self.get_proxies_by_url_with(url, true, true, None, None, true)
    }

    /// 对应带 `ignoreConnectionBans`/`ignoreAllBans` 参数的 `getProxiesByURL(URL, boolean, boolean)`。
    pub fn get_proxies_by_url_with(
        &self,
        url: &str,
        ignore_connection_bans: bool,
        ignore_all_bans: bool,
        plugin_host: Option<&str>,
        account_user: Option<&str>,
        proxy_rotation_enabled: bool,
    ) -> Vec<SelectedProxy> {
        let mut result: Vec<SelectedProxy> = Vec::new();
        let hosts = Self::hosts_for_url(url, plugin_host);
        let mut selectors = self.get_list();
        for host in hosts {
            if selectors.is_empty() {
                break;
            }
            let mut index = 0;
            while index < selectors.len() {
                let selector = selectors[index].clone();
                if !selector.is_enabled() {
                    selectors.remove(index);
                    continue;
                }
                if selector.is_allowed_by_filter(&host, account_user) {
                    selectors.remove(index);
                    let list = selector.get_proxies_by_url(url);
                    for selected in list {
                        if ignore_all_bans
                            || !selector.is_proxy_banned_for(
                                &selected.proxy,
                                url,
                                ignore_connection_bans,
                            )
                        {
                            if !result
                                .iter()
                                .any(|existing| existing.proxy == selected.proxy)
                            {
                                result.push(selected);
                            }
                        } else if !proxy_rotation_enabled {
                            return result;
                        }
                    }
                } else {
                    index += 1;
                }
            }
        }
        result
    }

    /// 对应 `getProxiesWithNoneFallBack`：无可用代理时补入 NoProxy（必要时创建）。
    pub fn get_proxies_with_none_fallback(
        &self,
        url: &str,
        include_none_fallback: bool,
    ) -> Vec<SelectedProxy> {
        let mut result = self.get_proxies_by_url(url);
        if result.is_empty() && include_none_fallback {
            let none = self.get_none_selector();
            if let Some(selected) = none.get_proxies_by_url(url).into_iter().next() {
                if !result.iter().any(|item| item.proxy == selected.proxy) {
                    result.push(selected);
                }
            }
        }
        result
    }

    fn find_selector(&self, selector_id: u64) -> Option<Arc<dyn ProxySelector>> {
        self.selectors
            .lock()
            .unwrap()
            .iter()
            .find(|item| item.id() == selector_id)
            .cloned()
    }

    /// 对应 `ProxyController.getSelectedProxy(HTTPProxy)`：按代理对象反查当前选择器。
    pub fn get_selected_proxy(&self, proxy: &HttpProxy) -> Option<SelectedProxy> {
        self.selectors
            .lock()
            .unwrap()
            .iter()
            .map(|selector| selector.selected_proxy())
            .find(|selected| selected.proxy == *proxy)
    }

    /// 对应 `ProxyController.reportHTTPProxyException`：把 HTTP 代理异常按
    /// EndpointConnect / Connect / Auth 写入对应选择器的会话封禁表。
    pub fn report_http_proxy_exception(
        &self,
        selected: &SelectedProxy,
        url: &str,
        kind: ProxyFailureKind,
    ) -> bool {
        let Some(selector) = self.find_selector(selected.selector_id) else {
            return false;
        };
        let ban = match kind {
            ProxyFailureKind::EndpointConnect => ConnectionBan::endpoint_connect_exception(
                selector.id(),
                selected.proxy.clone(),
                url,
            ),
            ProxyFailureKind::Connect => {
                ConnectionBan::generic_connect_exception(selector.id(), selected.proxy.clone(), url)
            }
            ProxyFailureKind::Auth => {
                ConnectionBan::auth_exception_generic(selector.id(), selected.proxy.clone(), url)
            }
        };
        selector.add_session_ban(ban);
        true
    }

    /// 对应 `ProxyController.reportConnectException`：认证异常返回 false 由认证流程处理；
    /// 插件上下文存在时写入 ConnectExceptionInPluginBan，否则按端点/通用连接异常封禁。
    pub fn report_connect_exception(
        &self,
        selected: &SelectedProxy,
        url: &str,
        plugin_host: Option<&str>,
        kind: ProxyFailureKind,
    ) -> bool {
        if kind == ProxyFailureKind::Auth {
            return false;
        }
        let Some(selector) = self.find_selector(selected.selector_id) else {
            return false;
        };
        let ban = if let Some(plugin_host) = plugin_host.filter(|host| !host.is_empty()) {
            ConnectionBan::connect_exception_in_plugin(
                selector.id(),
                selected.proxy.clone(),
                plugin_host,
            )
        } else {
            match kind {
                ProxyFailureKind::EndpointConnect => ConnectionBan::endpoint_connect_exception(
                    selector.id(),
                    selected.proxy.clone(),
                    url,
                ),
                _ => ConnectionBan::generic_connect_exception(
                    selector.id(),
                    selected.proxy.clone(),
                    url,
                ),
            }
        };
        selector.add_session_ban(ban);
        true
    }

    /// 对应 `updateProxy(SelectedProxy, HTTPProxy, proxyAuths, URL, retryCounter)`：
    /// 代理设置不一致直接要求重连；NTLM 且未启用原生实现时切换为原生实现；
    /// 否则交给 `prompt_auth` 弹窗回调，返回是否发生变化。
    pub fn update_proxy(
        &self,
        selected: &SelectedProxy,
        proxy_ref: Option<&HttpProxy>,
        proxy_auths: &[String],
        url: &str,
        retry_counter: i32,
        prompt_auth: &mut dyn FnMut(&Arc<dyn ProxySelector>, &str) -> bool,
    ) -> bool {
        let _guard = self.update_lock.lock().unwrap();
        let Some(selector) = self.find_selector(selected.selector_id) else {
            return false;
        };
        if let Some(proxy) = proxy_ref {
            if !proxy.equals_with_settings(&selector.selected_proxy().proxy) {
                return true;
            }
        }
        if retry_counter >= 10 {
            return false;
        }
        if proxy_ref.is_some()
            && proxy_auths
                .iter()
                .any(|method| method.eq_ignore_ascii_case("NTLM"))
            && !selector.is_prefer_native_implementation()
        {
            let _ = selector.set_prefer_native_implementation(true);
            return true;
        }
        let mut updated = prompt_auth(&selector, url);
        if updated {
            if let Some(proxy) = proxy_ref {
                if proxy.equals_with_settings(&selector.selected_proxy().proxy) {
                    updated = false;
                }
            }
        }
        updated
    }

    /// 对应 `updateProxyAuthForUpdater`：循环应用认证更新，直到代理对象出现新设置。
    pub fn update_proxy_auth_for_updater(
        &self,
        selected: &SelectedProxy,
        proxy_ref: &HttpProxy,
        proxy_auths: &[String],
        url: &str,
        retries: i32,
        prompt_auth: &mut dyn FnMut(&Arc<dyn ProxySelector>, &str) -> bool,
    ) -> Option<SelectedProxy> {
        if retries >= 10 {
            return None;
        }
        let mut retry = retries;
        let Some(selector) = self.find_selector(selected.selector_id) else {
            return None;
        };
        while self.update_proxy(
            selected,
            Some(proxy_ref),
            proxy_auths,
            url,
            retry,
            prompt_auth,
        ) {
            let current = selector.selected_proxy();
            if !current.proxy.equals_with_settings(proxy_ref) {
                return Some(current);
            }
            if retry > 10 {
                return None;
            }
            retry += 1;
        }
        None
    }

    /// 对应 `setEnabled(AbstractProxySelectorImpl, boolean)`：关闭全部代理时自动启用 NoProxy。
    pub fn set_enabled(&self, selector: &Arc<dyn ProxySelector>, value: bool) {
        let previous = selector.set_enabled(value);
        if previous == value {
            return;
        }
        if !value {
            self.validate_gateways();
        }
        self.push_event(ProxyEventType::Refresh, None);
    }

    fn validate_gateways(&self) {
        let any_enabled = self
            .selectors
            .lock()
            .unwrap()
            .iter()
            .any(|item| item.is_enabled());
        if !any_enabled {
            let none = self.get_none_selector();
            none.set_enabled(true);
        }
    }
}

impl Default for ProxyController {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selector(proxy: HttpProxy) -> Arc<SingleBasicProxySelector> {
        Arc::new(SingleBasicProxySelector::new(proxy))
    }

    #[test]
    fn filter_list_blacklist_whitelist_and_account_patterns() {
        let blacklist = FilterList::new(
            FilterType::Blacklist,
            &[
                "# comment".to_string(),
                "// comment".to_string(),
                String::new(),
                "badhost\\.com".to_string(),
                "alice@example\\.com".to_string(),
                "*.ads\\.example".to_string(),
            ],
        );
        assert_eq!(blacklist.size(), 3);
        assert!(!blacklist.validate(Some("sub.badhost.com"), None));
        assert!(blacklist.validate(Some("good.com"), None));
        assert!(!blacklist.validate(Some("example.com"), Some("alice")));
        assert!(blacklist.validate(Some("example.com"), Some("bob")));
        assert!(!blacklist.validate(Some("x.ads.example"), None));

        let whitelist = FilterList::new(
            FilterType::Whitelist,
            &["allowed\\.net".to_string(), "u[ser@ok\\.org".to_string()],
        );
        assert!(whitelist.validate(Some("allowed.net"), None));
        assert!(!whitelist.validate(Some("other.net"), None));
        // 非法账号正则退回包含匹配，主机部分仍生效。
        assert!(whitelist.validate(Some("ok.org"), Some("xxu[seryy")));
        let empty = FilterList::new(FilterType::Whitelist, &["# none".to_string()]);
        assert!(empty.validate(Some("anything"), None));
    }

    #[test]
    fn single_basic_selector_export_details_and_temp_auth() {
        let proxy =
            HttpProxy::new(ProxyType::Http, "proxy.local", 8080).with_auth("alice", "secret");
        let s = SingleBasicProxySelector::new(proxy);
        assert_eq!(s.proxy_type(), ProxyType::Http);
        assert_eq!(
            s.details_string(),
            "alice@alice:*****@proxy.local:8080 (Http Proxy)"
        );
        assert_eq!(
            s.to_export_string().as_deref(),
            Some("http://alice:secret@proxy.local:8080")
        );
        s.set_temp_auth(Some("bob"), Some("pw")).unwrap();
        assert_eq!(s.username().as_deref(), Some("(Temp)bob"));
        assert_eq!(s._get_username().as_deref(), Some("bob"));
        assert_eq!(s.password().as_deref(), Some("(Temp)pw"));
        assert_eq!(s._get_password().as_deref(), Some("pw"));
        assert_eq!(
            s.details_string(),
            "(Temp)bob@bob:*****@proxy.local:8080 (Http Proxy)"
        );
        assert_eq!(
            s.to_export_string().as_deref(),
            Some("http://bob:pw@proxy.local:8080")
        );

        let socks = SingleBasicProxySelector::new(
            HttpProxy::new(ProxyType::Socks5, "127.0.0.1", 0).with_auth("u", ""),
        );
        assert_eq!(
            socks.to_export_string().as_deref(),
            Some("socks5://u@127.0.0.1")
        );
        let direct = SingleBasicProxySelector::new(
            HttpProxy::new(ProxyType::Direct, "gw", 0).with_local("127.0.0.1"),
        );
        assert_eq!(
            direct.to_export_string().as_deref(),
            Some("direct://127.0.0.1")
        );
        assert!(direct.is_local());
        assert!(!direct.is_reconnect_supported());
        assert_eq!(direct.set_proxy_type(ProxyType::Http).is_err(), true);
    }

    #[test]
    fn single_basic_proxy_data_roundtrip_and_setter_bans() {
        let mut data = ProxyData::new(
            HttpProxy::new(ProxyType::Socks5, "p.example", 1080).with_auth("u", "p"),
        );
        data.enabled = true;
        data.range_requests_supported = false;
        data.reconnect_supported = true;
        data.proxy.prefer_native_implementation = true;
        data.filter = Some(FilterList::new(
            FilterType::Blacklist,
            &["blocked\\.test".to_string()],
        ));
        let s = SingleBasicProxySelector::from_proxy_data(&data);
        assert!(s.is_enabled());
        assert!(!s.is_resume_allowed());
        assert!(s.is_reconnect_supported());
        assert!(s.is_prefer_native_implementation());
        assert!(!s.is_allowed_by_filter("blocked.test", None));

        s.add_session_ban(ConnectionBan::auth_exception_generic(
            s.id(),
            s.selected_proxy().proxy,
            "http://p.example/file",
        ));
        assert_eq!(s.get_ban_list().len(), 1);
        s.set_port(1081);
        assert_eq!(s.proxy_port(), 1081);
        assert!(s.get_ban_list().is_empty());
        s.set_host("other.example");
        s.set_user(Some("new"));
        s.set_password(Some("newpw"));
        let encoded = s.to_proxy_data();
        assert_eq!(encoded.proxy.host, "other.example");
        assert_eq!(encoded.proxy.user.as_deref(), Some("new"));
        assert_eq!(encoded.proxy.password.as_deref(), Some("newpw"));
        assert!(encoded.enabled);
        assert!(!encoded.range_requests_supported);
        assert!(encoded.reconnect_supported);
        assert!(encoded.filter.is_some());
    }

    #[test]
    fn no_proxy_selector_semantics() {
        let none = NoProxySelector::new();
        assert_eq!(none.proxy_type(), ProxyType::None);
        assert!(none.is_local());
        assert!(none.is_resume_allowed());
        assert!(none.is_reconnect_supported());
        assert_eq!(none.to_export_string().as_deref(), Some("none://"));
        assert!(none.set_proxy_type(ProxyType::Http).is_err());
        assert!(none.set_temp_auth(Some("u"), None).is_err());
        let selected = none.selected_proxy();
        assert_eq!(selected.proxy.proxy_type, ProxyType::None);
        assert_eq!(none.get_proxies_by_url("http://x").len(), 1);
    }

    #[test]
    fn connection_bans_swallow_and_expire() {
        let s = selector(HttpProxy::new(ProxyType::Http, "p", 8080));
        let proxy = s.selected_proxy().proxy;
        let now = now_millis();
        let old = ConnectionBan::with_created_ms(
            s.id(),
            proxy.clone(),
            BanKind::GenericConnectException,
            Some("http://a".to_string()),
            now - 16 * 60 * 1000,
        );
        assert!(old.is_expired());

        let first = ConnectionBan::generic_connect_exception(s.id(), proxy.clone(), "http://a");
        s.add_session_ban(first);
        let second = ConnectionBan::generic_connect_exception(s.id(), proxy.clone(), "http://b");
        s.add_session_ban(second);
        assert_eq!(s.get_ban_list().len(), 1);
        assert!(s.is_proxy_banned_for(&proxy, "http://a", false));
        assert!(!s.is_proxy_banned_for(&proxy, "http://a", true));
        assert!(s.is_selector_banned_for(Some("a"), false));
        assert!(!s.is_selector_banned_for(Some("a"), true));

        let s2 = selector(HttpProxy::new(ProxyType::Http, "p2", 3128));
        let p2 = s2.selected_proxy().proxy;
        s2.add_session_ban(ConnectionBan::endpoint_connect_exception(
            s2.id(),
            p2.clone(),
            "https://target.example:443/file",
        ));
        assert!(s2.is_proxy_banned_for(&p2, "https://target.example/other", false));
        assert!(!s2.is_proxy_banned_for(&p2, "http://target.example/other", false));
        assert!(!s2.is_proxy_banned_for(&p2, "https://target.example/other", true));
        assert!(s2.is_selector_banned_for(Some("target.example"), false));
        assert!(!s2.is_selector_banned_for(Some("target.example"), true));

        let auth = selector(HttpProxy::new(ProxyType::Http, "p3", 8080));
        let p3 = auth.selected_proxy().proxy;
        auth.add_session_ban(ConnectionBan::auth_exception_generic(
            auth.id(),
            p3.clone(),
            "http://x",
        ));
        assert!(auth.is_selector_banned_for(Some("anything"), true));
        assert!(auth.is_proxy_banned_for(&p3, "http://x", true));
    }

    #[test]
    fn controller_selects_filters_bans_and_rotation() {
        let controller = ProxyController::new();
        let s1: Arc<dyn ProxySelector> = Arc::new(SingleBasicProxySelector::new(HttpProxy::new(
            ProxyType::Http,
            "p1",
            8080,
        )));
        let s2: Arc<dyn ProxySelector> = Arc::new(SingleBasicProxySelector::from_proxy_data(&{
            let mut d = ProxyData::new(HttpProxy::new(ProxyType::Socks5, "p2", 1080));
            d.enabled = true;
            d.filter = Some(FilterList::new(
                FilterType::Whitelist,
                &["good\\.example".to_string()],
            ));
            d
        }));
        controller.add_proxy(s1.clone());
        controller.add_proxy(s2.clone());

        let all = controller.get_proxies_by_url("http://good.example/file");
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].proxy.host, "p1");
        assert_eq!(all[1].proxy.host, "p2");

        // blocked.example 只命中 s1 的封禁，s2 被白名单过滤；三阶段回退后忽略连接封禁返回 s1。
        let blocked = controller.get_proxies_by_url("http://blocked.example/file");
        assert_eq!(blocked.len(), 1);
        assert_eq!(blocked[0].proxy.host, "p1");

        // 插件 host 过滤 + 账号白名单。
        let by_account = controller.get_proxies_by_url_with(
            "http://other.example/file",
            false,
            false,
            None,
            Some("alice"),
            true,
        );
        assert_eq!(by_account.len(), 1);
        assert_eq!(by_account[0].proxy.host, "p1");
        assert_eq!(by_account[0].selector_id, s1.id());
    }

    #[test]
    fn controller_none_fallback_set_enabled_and_events() {
        let controller = ProxyController::new();
        let s = Arc::new(SingleBasicProxySelector::new(HttpProxy::new(
            ProxyType::Http,
            "p",
            8080,
        )));
        let s_dyn: Arc<dyn ProxySelector> = s.clone();
        assert!(controller.set_proxy(s_dyn.clone()));
        // setProxy 已像上游那样补入 NoProxy 并因自定义代理启用而将其禁用。
        let list = controller.get_list();
        assert_eq!(list.len(), 2);
        let none = list
            .iter()
            .find(|item| item.proxy_type() == ProxyType::None)
            .unwrap();
        assert!(!none.is_enabled());
        controller.set_enabled(&s_dyn, false);
        assert!(!s_dyn.is_enabled());
        // 禁用最后一个代理后自动重新启用 NoProxy。
        let list = controller.get_list();
        assert_eq!(list.len(), 2);
        let none = list
            .iter()
            .find(|item| item.proxy_type() == ProxyType::None)
            .unwrap();
        assert!(none.is_enabled());
        let proxies = controller.get_proxies_by_url("http://anything/file");
        assert_eq!(proxies.len(), 1);
        assert_eq!(proxies[0].proxy.proxy_type, ProxyType::None);
        assert!(controller
            .get_events()
            .iter()
            .any(|e| e.event_type == ProxyEventType::Refresh));

        let fresh = ProxyController::new();
        let fallback = fresh.get_proxies_with_none_fallback("http://x/file", true);
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].proxy.proxy_type, ProxyType::None);
        assert_eq!(fresh.get_list().len(), 1);

        // setProxy 启用自定义代理时会关闭已有 NoProxy。
        let s2: Arc<dyn ProxySelector> = Arc::new(SingleBasicProxySelector::new(HttpProxy::new(
            ProxyType::Http,
            "q",
            3128,
        )));
        assert!(controller.set_proxy(s2));
        let list = controller.get_list();
        let none = list
            .iter()
            .find(|item| item.proxy_type() == ProxyType::None)
            .unwrap();
        assert!(!none.is_enabled());
    }

    #[test]
    fn controller_ntlm_native_preference_and_auth_prompt() {
        let controller = ProxyController::new();
        let s = Arc::new(SingleBasicProxySelector::new(HttpProxy::new(
            ProxyType::Http,
            "p",
            8080,
        )));
        let s_dyn: Arc<dyn ProxySelector> = s.clone();
        controller.add_proxy(s_dyn.clone());
        let selected = s.selected_proxy();
        let proxy_ref = selected.proxy.clone();
        let mut prompt_calls = 0;
        let updated = controller.update_proxy(
            &selected,
            Some(&proxy_ref),
            &["NTLM".to_string()],
            "http://host/file",
            0,
            &mut |_selector, _url| {
                prompt_calls += 1;
                false
            },
        );
        assert!(updated);
        assert_eq!(prompt_calls, 0);
        assert!(s.is_prefer_native_implementation());

        // 原生实现已开启后不再短路，进入弹窗回调；未改设置时返回 false。
        let selected_after = s.selected_proxy();
        let proxy_after = selected_after.proxy.clone();
        let updated = controller.update_proxy(
            &selected_after,
            Some(&proxy_after),
            &["NTLM".to_string()],
            "http://host/file",
            0,
            &mut |_selector, _url| {
                prompt_calls += 1;
                true
            },
        );
        assert!(!updated);
        assert_eq!(prompt_calls, 1);

        // 回调写入临时认证后代理设置变化，返回 true。
        let updated = controller.update_proxy(
            &selected_after,
            Some(&proxy_after),
            &[],
            "http://host/file",
            1,
            &mut |selector, _url| {
                prompt_calls += 1;
                selector.set_temp_auth(Some("u"), Some("p")).unwrap();
                true
            },
        );
        assert!(updated);
        assert_eq!(prompt_calls, 2);
        assert_eq!(s._get_username().as_deref(), Some("u"));

        // 重试次数 >= 10 后不再处理。
        let selected_now = s.selected_proxy();
        let proxy_now = selected_now.proxy.clone();
        let updated = controller.update_proxy(
            &selected_now,
            Some(&proxy_now),
            &["NTLM".to_string()],
            "http://host/file",
            10,
            &mut |_selector, _url| {
                prompt_calls += 1;
                true
            },
        );
        assert!(!updated);
        assert_eq!(prompt_calls, 2);

        // updater 循环：设置发生变化后返回新的 SelectedProxy。
        let s2 = Arc::new(SingleBasicProxySelector::new(HttpProxy::new(
            ProxyType::Http,
            "p2",
            8080,
        )));
        let s2_dyn: Arc<dyn ProxySelector> = s2.clone();
        controller.add_proxy(s2_dyn);
        let selected2 = s2.selected_proxy();
        let proxy2 = selected2.proxy.clone();
        let result = controller.update_proxy_auth_for_updater(
            &selected2,
            &proxy2,
            &["NTLM".to_string()],
            "http://host/file",
            0,
            &mut |_selector, _url| false,
        );
        let changed = result.unwrap();
        assert!(changed.proxy.prefer_native_implementation);
    }

    #[test]
    fn controller_move_and_convert() {
        let controller = ProxyController::new();
        let a: Arc<dyn ProxySelector> = Arc::new(SingleBasicProxySelector::new(HttpProxy::new(
            ProxyType::Http,
            "a",
            1,
        )));
        let b: Arc<dyn ProxySelector> = Arc::new(SingleBasicProxySelector::new(HttpProxy::new(
            ProxyType::Socks5,
            "b",
            2,
        )));
        let c: Arc<dyn ProxySelector> = Arc::new(SingleBasicProxySelector::new(HttpProxy::new(
            ProxyType::Https,
            "c",
            3,
        )));
        controller.add_proxy(a.clone());
        controller.add_proxy(b.clone());
        controller.add_proxy(c.clone());
        controller.move_selectors(&[c.clone()], 0);
        let hosts: Vec<String> = controller
            .get_list()
            .iter()
            .map(|s| s.selected_proxy().proxy.host)
            .collect();
        assert_eq!(hosts, vec!["c", "a", "b"]);
        assert!(controller.remove_proxy(&a));
        assert_eq!(controller.index_of(&a), -1);
        assert!(controller
            .get_events()
            .iter()
            .any(|e| e.event_type == ProxyEventType::Removed));

        let none = controller.convert(&HttpProxy::none()).unwrap();
        assert_eq!(none.proxy_type(), ProxyType::None);
        let direct = controller
            .convert(&HttpProxy::new(ProxyType::Direct, "", 0).with_local("192.168.1.1"))
            .unwrap();
        assert_eq!(direct.proxy_type(), ProxyType::Direct);
        assert!(direct.is_local());
        assert!(controller
            .convert(&HttpProxy::new(ProxyType::Pac, "pac", 0))
            .is_none());
    }

    #[test]
    fn task_proxy_json_and_reqwest_transport_mapping() {
        let data = ProxyData::from_task_json(&serde_json::json!({
            "type": "http",
            "host": "proxy.local",
            "port": 3128,
            "user": "alice",
            "password": "secret",
            "filter": {"type": "whitelist", "entries": ["*.example.com"]}
        }))
        .unwrap();
        assert!(data.enabled);
        assert!(data.range_requests_supported);
        assert_eq!(data.proxy.user.as_deref(), Some("alice"));
        let filter = data.filter.as_ref().unwrap();
        assert!(filter.validate(Some("sub.example.com"), None));
        assert!(!filter.validate(Some("other.test"), None));

        let controller = ProxyController::new();
        let selector = Arc::new(SingleBasicProxySelector::from_proxy_data(&data));
        assert!(controller.set_proxy(selector));
        let selected = controller
            .get_proxies_with_none_fallback("http://sub.example.com/file.bin", true)
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(selected.proxy.host, "proxy.local");
        let fallback = controller
            .get_proxies_with_none_fallback("http://other.test/file.bin", true)
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(fallback.proxy.proxy_type, ProxyType::None);

        let reqwest_proxy = data.proxy.reqwest_proxy().unwrap().unwrap();
        drop(reqwest_proxy);
        let client = data
            .proxy
            .configure_reqwest_builder(reqwest::blocking::Client::builder())
            .unwrap()
            .build();
        assert!(client.is_ok());
        assert!(
            super::super::probe_executor::ReqwestProbeTransport::with_proxy(Some(&data.proxy))
                .is_ok()
        );
        assert!(
            super::super::download_executor::ReqwestDownloadTransport::with_proxy(Some(
                &data.proxy
            ))
            .is_ok()
        );

        for proxy_type in [
            ProxyType::Socks4,
            ProxyType::Socks4a,
            ProxyType::Socks5,
            ProxyType::Https,
        ] {
            let proxy = HttpProxy::new(proxy_type, "127.0.0.1", 1080);
            assert!(proxy.reqwest_proxy().unwrap().is_some());
        }
        assert!(HttpProxy::new(ProxyType::Pac, "pac.local", 1)
            .reqwest_proxy()
            .is_err());
        let bad = HttpProxy::new(ProxyType::Http, "", 0);
        assert!(bad.reqwest_proxy().is_err());

        let local = HttpProxy::new(ProxyType::Direct, "", 0).with_local("127.0.0.1");
        assert_eq!(
            local.local_ip().unwrap(),
            Some("127.0.0.1".parse::<std::net::IpAddr>().unwrap())
        );
        assert!(HttpProxy::new(ProxyType::Direct, "", 0)
            .with_local("not-an-ip")
            .local_ip()
            .is_err());

        assert!(
            ProxyData::from_task_json(&serde_json::json!({"type": "http", "host": "x"})).is_err()
        );
        let direct =
            ProxyData::from_task_json(&serde_json::json!({"type": "direct", "local": "127.0.0.1"}))
                .unwrap();
        assert_eq!(direct.proxy.proxy_type, ProxyType::Direct);
        assert_eq!(direct.proxy.local.as_deref(), Some("127.0.0.1"));
    }

    #[test]
    fn controller_reports_proxy_failures_into_session_bans() {
        let controller = ProxyController::new();
        let s = Arc::new(SingleBasicProxySelector::new(HttpProxy::new(
            ProxyType::Http,
            "p",
            8080,
        )));
        let selected = s.selected_proxy();
        let s_dyn: Arc<dyn ProxySelector> = s.clone();
        controller.set_proxy(s_dyn);
        assert_eq!(
            controller
                .get_selected_proxy(&selected.proxy)
                .unwrap()
                .proxy,
            selected.proxy
        );
        assert!(controller.report_http_proxy_exception(
            &selected,
            "http://example.com/file",
            ProxyFailureKind::EndpointConnect
        ));
        let bans = s.get_ban_list();
        assert_eq!(bans.len(), 1);
        assert!(matches!(
            bans[0].kind,
            BanKind::EndPointConnectException { .. }
        ));
        // 端点封禁只匹配同端点，其他 URL 仍可用该代理。
        assert!(s.is_proxy_banned_for(&selected.proxy, "http://example.com/other", false));
        assert!(!s.is_proxy_banned_for(&selected.proxy, "http://other.example/file", false));

        let s2 = Arc::new(SingleBasicProxySelector::new(HttpProxy::new(
            ProxyType::Http,
            "q",
            8080,
        )));
        let selected2 = s2.selected_proxy();
        controller.set_proxy(s2.clone());
        // reportConnectException: Auth 返回 false；插件上下文写 ConnectExceptionInPluginBan。
        assert!(!controller.report_connect_exception(
            &selected2,
            "http://example.com/file",
            Some("DirectHTTP"),
            ProxyFailureKind::Auth
        ));
        assert!(s2.get_ban_list().is_empty());
        assert!(controller.report_connect_exception(
            &selected2,
            "http://example.com/file",
            Some("DirectHTTP"),
            ProxyFailureKind::Connect
        ));
        let bans = s2.get_ban_list();
        assert!(matches!(
            &bans[0].kind,
            BanKind::ConnectExceptionInPlugin { host } if host == "DirectHTTP"
        ));
        assert!(s2.is_selector_banned_for(Some("DirectHTTP"), false));

        let s3 = Arc::new(SingleBasicProxySelector::new(HttpProxy::new(
            ProxyType::Http,
            "r",
            8080,
        )));
        let selected3 = s3.selected_proxy();
        controller.set_proxy(s3.clone());
        assert!(controller.report_connect_exception(
            &selected3,
            "http://example.com/file",
            None,
            ProxyFailureKind::Connect
        ));
        assert!(matches!(
            s3.get_ban_list()[0].kind,
            BanKind::GenericConnectException
        ));
    }

    #[test]
    fn reqwest_proxy_transport_records_connect_and_http_407_failures() {
        use super::super::connection::{PrepareRequestPlan, RequestMethod};
        use super::super::download_executor::{DownloadRequest, DownloadTransport};
        use super::super::probe_executor::{ProbeTransport, ReqwestProbeTransport};
        use std::collections::HashMap;

        // 绑定后立即释放得到稳定拒绝连接的本地端口。
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port() as i32;
        drop(listener);
        let dead = HttpProxy::new(ProxyType::Http, "127.0.0.1", port);
        let plan = PrepareRequestPlan {
            method: RequestMethod::Get,
            url: "http://example.invalid/file.bin".to_string(),
            headers: HashMap::new(),
            post_data: None,
            temporary_range_header: false,
        };
        let probe = ReqwestProbeTransport::with_proxy(Some(&dead)).unwrap();
        assert!(probe.execute(&plan).is_err());
        assert_eq!(probe.peek_proxy_failure(), Some(ProxyFailureKind::Connect));
        assert_eq!(probe.take_proxy_failure(), Some(ProxyFailureKind::Connect));
        assert_eq!(probe.peek_proxy_failure(), None);

        let download =
            super::super::download_executor::ReqwestDownloadTransport::with_proxy(Some(&dead))
                .unwrap();
        let request = DownloadRequest {
            method: RequestMethod::Get,
            url: "http://example.invalid/file.bin".to_string(),
            headers: HashMap::new(),
            post_data: None,
        };
        assert!(download.open(&request).is_err());
        assert_eq!(
            download.peek_proxy_failure(),
            Some(ProxyFailureKind::Connect)
        );

        // 代理返回 407 时记录 Auth，并让探测执行层立即中断重试。
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let handle = std::thread::spawn(move || {
            for _ in 0..2 {
                let req = server.recv().unwrap();
                let _ = req.respond(tiny_http::Response::empty(407));
            }
        });
        let auth_proxy = HttpProxy::new(ProxyType::Http, addr.ip().to_string(), addr.port() as i32);
        let probe = ReqwestProbeTransport::with_proxy(Some(&auth_proxy)).unwrap();
        let response = probe.execute(&plan).unwrap();
        assert_eq!(response.status, Some(407));
        assert_eq!(probe.peek_proxy_failure(), Some(ProxyFailureKind::Auth));
        let download = super::super::download_executor::ReqwestDownloadTransport::with_proxy(Some(
            &auth_proxy,
        ))
        .unwrap();
        assert!(download.open(&request).is_ok());
        assert_eq!(download.peek_proxy_failure(), Some(ProxyFailureKind::Auth));
        let _ = handle.join();
    }

    #[test]
    fn reqwest_http_proxy_routes_request_and_sends_auth() {
        use std::time::Duration;
        use tiny_http::{Response, Server};

        let server = Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let handle = std::thread::spawn(move || {
            let request = server.recv().unwrap();
            let seen_url = request.url().to_string();
            let auth = request
                .headers()
                .iter()
                .find(|header| header.field.equiv("proxy-authorization"))
                .map(|header| header.value.as_str().to_string());
            let _ = request.respond(Response::from_string("proxied"));
            (seen_url, auth)
        });
        let proxy = HttpProxy::new(ProxyType::Http, addr.ip().to_string(), addr.port() as i32)
            .with_auth("alice", "secret");
        let client = proxy
            .configure_reqwest_builder(
                reqwest::blocking::Client::builder().timeout(Duration::from_secs(10)),
            )
            .unwrap()
            .build()
            .unwrap();
        let response = client
            .get("http://example.invalid/via-proxy")
            .send()
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(response.text().unwrap(), "proxied");
        let (seen_url, auth) = handle.join().unwrap();
        assert!(seen_url.contains("example.invalid"), "{seen_url}");
        assert!(seen_url.contains("/via-proxy"), "{seen_url}");
        assert!(
            auth.as_deref()
                .is_some_and(|value| value.starts_with("Basic ")),
            "{auth:?}"
        );
    }

    #[test]
    fn http_proxy_status_and_display_strings_match_upstream() {
        assert_eq!(HttpProxy::none().to_status_string(), "Direct");
        assert_eq!(HttpProxy::none().to_display_string(), "Direct");
        let direct = HttpProxy::new(ProxyType::Direct, "gw", 0).with_local("127.0.0.1");
        assert_eq!(direct.to_status_string(), "Direct 127.0.0.1");
        assert_eq!(
            HttpProxy::new(ProxyType::Direct, "gw", 0).to_status_string(),
            "Direct null"
        );
        let http =
            HttpProxy::new(ProxyType::Http, "proxy.local", 8080).with_auth("alice", "secret");
        assert_eq!(http.to_status_string(), "proxy.local:8080 (Http Proxy)");
        assert_eq!(
            http.to_display_string(),
            "alice:*****@proxy.local:8080 (Http Proxy)"
        );
        let no_pass = HttpProxy::new(ProxyType::Https, "proxy.local", 8443).with_auth("alice", "");
        assert_eq!(no_pass.to_status_string(), "proxy.local:8443 (Https Proxy)");
        assert_eq!(
            no_pass.to_display_string(),
            "alice:-@proxy.local:8443 (Https Proxy)"
        );
        let mut native = HttpProxy::new(ProxyType::Http, "proxy.local", 3128);
        native.prefer_native_implementation = true;
        assert_eq!(
            native.to_status_string(),
            "proxy.local:3128 (Http Proxy)(prefer native)"
        );
        assert_eq!(
            native.to_display_string(),
            "proxy.local:3128 (Http Proxy)(prefer native)"
        );
        assert_eq!(
            HttpProxy::new(ProxyType::Socks4, "s4.local", 1080).to_status_string(),
            "s4.local:1080 (Socks4 Proxy)"
        );
        assert_eq!(
            HttpProxy::new(ProxyType::Socks5, "s5.local", 1080).to_status_string(),
            "s5.local:1080 (Socks5 Proxy)"
        );
        assert_eq!(
            HttpProxy::new(ProxyType::Socks4a, "s4a.local", 1080).to_status_string(),
            "UNKNOWN"
        );
        assert_eq!(
            HttpProxy::new(ProxyType::Pac, "pac.local", 80).to_status_string(),
            "UNKNOWN"
        );
    }
}
